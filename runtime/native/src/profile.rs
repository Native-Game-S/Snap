//! Default-OFF Native Diagnostic Profiler (`GTA6_PROFILE=1`).
//!
//! Strictly opt-in via environment variable `GTA6_PROFILE=1` (default OFF: single `OnceLock<bool>`
//! branch, zero allocations, zero threads, zero overhead in normal runs).
//!
//! Collects during the 3D steady-state window (`t_anc = GTA6_PROF_START_SEC .. GTA6_PROF_END_SEC`,
//! default `6.0 .. 36.0` seconds after `WORLD_ANCHOR` where `mesh >= 50`):
//!   1. Per-queue hardware D3D12 `ID3D12QueryHeap(TIMESTAMP)` GPU timings (`Q_DIRECT_0`,
//!      `Q_COMPUTE_0..3`, `Q_UPLOAD`) resolved on each command list's own queue at `Close()`.
//!   2. 500 Hz lock-free `RtlVirtualUnwind` CPU stack sampler + `dbghelp.dll` PDB symbol/line
//!      resolver across Render/Present thread (100% wall-clock) and all active worker threads
//!      (cycle-weighted CPU-ms/frame), classifying every function into:
//!        - `运行时拷贝/翻译`
//!        - `原生 D3D12 本身`
//!        - `游戏自身`
//!   3. Exact per-frame deltas for all 7 zero-target metrics + D3D12 call statistics.
//!   4. Full `CreateToolhelp32Snapshot(TH32CS_SNAPMODULE)` loaded-module audit verifying
//!      zero Xbox DLLs in the process address space.

#![allow(non_snake_case)]

use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use std::ffi::c_void;
use std::fmt::Write as _;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::{
    DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL,
    DXGI_QUERY_VIDEO_MEMORY_INFO,
};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW, GetProcAddress, LoadLibraryW,
};
use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThread, GetCurrentThreadId, OpenThread,
    ResumeThread, SuspendThread, THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION,
    THREAD_SUSPEND_RESUME, TerminateProcess,
};

use crate::{big0, cmdlist, descriptors, device, pipeline, present, safety, tex_cooked};

pub const DEFAULT_START_SEC: f64 = 6.0;
pub const DEFAULT_END_SEC: f64 = 36.0;

#[inline]
fn prof_mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| {
        let m = if std::env::var("GTA6_FRAME_TRACE").is_ok_and(|v| v.trim() == "1") {
            3u8
        } else {
            match std::env::var("GTA6_PROFILE").ok().as_deref().map(str::trim) {
                Some("1") => 1u8,
                Some("lite") | Some("LITE") | Some("2") => 2u8,
                Some("trace") | Some("TRACE") | Some("3") => 3u8,
                _ => 0u8,
            }
        };
        if m == 1 {
            PROF_ENABLED_FAST.store(true, Ordering::Relaxed);
        }
        m
    })
}

#[inline]
pub fn enabled() -> bool {
    prof_mode() != 0
}

#[inline]
pub fn full_enabled() -> bool {
    prof_mode() == 1
}

#[inline]
pub fn lite_mode() -> bool {
    prof_mode() == 2
}

#[inline]
pub fn trace_mode() -> bool {
    prof_mode() == 3
}

/// Default-OFF microsecond low-frame forensic mode (`GTA6_DIAG_LOWFRAME=1`):
/// zero overhead when unset (`OnceLock<bool>`). When combined with `GTA6_FRAME_TRACE=1`,
/// enables zero-perturbation on-spike stack capture (only fires when `rt_rec` crosses 18 ms),
/// per-frame `QueryThreadCycleTime` on `RT`/`MAIN`, and texture/DMA/heap stall histograms.
#[inline]
pub fn diag_lowframe_enabled() -> bool {
    static EN: OnceLock<bool> = OnceLock::new();
    *EN.get_or_init(|| std::env::var("GTA6_DIAG_LOWFRAME").is_ok_and(|v| v.trim() == "1"))
}

/// Default-OFF per-GFX-PSO GPU timestamp breakdown (`GTA6_PROF_PER_PSO=1`).
/// When enabled alongside `GTA6_PROFILE=1`, splits graphics timestamp spans whenever
/// `gfx_prog_hash` changes inside an RT epoch and emits `[3G] Per-GFX-PSO Breakdown`
/// using `assets/shaders.gfx_names.w{wave}.tsv` (zero overhead when unset).
#[inline]
pub fn prof_per_pso_enabled() -> bool {
    static EN: OnceLock<bool> = OnceLock::new();
    *EN.get_or_init(|| std::env::var("GTA6_PROF_PER_PSO").is_ok_and(|v| v.trim() == "1"))
}

static PREV_MAIN_SYNC_EXIT_QPC: AtomicU64 = AtomicU64::new(0);
static PREV_MAIN_SYNC_EXIT_CYC: AtomicU64 = AtomicU64::new(0);
static PREV_RT_EXEC_END_QPC: AtomicU64 = AtomicU64::new(0);
static RT_TID: AtomicU32 = AtomicU32::new(0);
static RT_ACTIVE_START_QPC: AtomicU64 = AtomicU64::new(0);
static RT_FENCE_WAIT_ACTIVE: AtomicBool = AtomicBool::new(false);
static RT_POST_FENCE_QPC: AtomicU64 = AtomicU64::new(0);
static LF_LAST_SUB_EXEC_QPC: AtomicU64 = AtomicU64::new(0);
static REC_WORKER_TIDS: [AtomicU32; 16] = [const { AtomicU32::new(0) }; 16];

#[inline]
pub fn lowframe_note_fence_wait(enter: bool) {
    if !diag_lowframe_enabled() {
        return;
    }
    let tid = unsafe { GetCurrentThreadId() };
    if tid != 0 && tid == RT_TID.load(Ordering::Relaxed) {
        if enter {
            RT_FENCE_WAIT_ACTIVE.store(true, Ordering::Release);
        } else {
            RT_POST_FENCE_QPC.store(qpc_now(), Ordering::Release);
            RT_FENCE_WAIT_ACTIVE.store(false, Ordering::Release);
        }
    }
}

#[inline]
pub fn lowframe_note_sub_exec() {
    if diag_lowframe_enabled() {
        LF_LAST_SUB_EXEC_QPC.store(qpc_now(), Ordering::Release);
    }
}

#[inline]
pub fn note_rec_worker_tid() {
    if !diag_lowframe_enabled() {
        return;
    }
    let tid = unsafe { GetCurrentThreadId() };
    if tid == 0
        || tid == RT_TID.load(Ordering::Relaxed)
        || tid == MAIN_TID.load(Ordering::Relaxed)
        || tid == PRESENT_TID.load(Ordering::Relaxed)
    {
        return;
    }
    for slot in &REC_WORKER_TIDS {
        let cur = slot.load(Ordering::Relaxed);
        if cur == tid {
            return;
        }
        if cur == 0
            && slot
                .compare_exchange(0, tid, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            return;
        }
    }
}

pub fn wrap_main_sync(orig: extern "C" fn(u8) -> u64, wait_flag: u8) -> u64 {
    MAIN_TID.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
    crate::stutter::note_main_tid();
    crate::diag_desc_audit::note_main_tid();
    let t0 = qpc_now();
    let cyc_on = diag_lowframe_enabled() || trace_mode();
    let c0 = if cyc_on {
        thread_cycle_time(unsafe { GetCurrentThread() })
    } else {
        0
    };
    let prev = PREV_MAIN_SYNC_EXIT_QPC.load(Ordering::Relaxed);
    let prev_c = PREV_MAIN_SYNC_EXIT_CYC.load(Ordering::Relaxed);
    crate::stutter::deep_event(crate::stutter::DEV_MAIN_SYNC_IN, wait_flag as u64, 0);
    let ret = orig(wait_flag);
    let t1 = qpc_now();
    let c1 = if cyc_on {
        thread_cycle_time(unsafe { GetCurrentThread() })
    } else {
        0
    };
    PREV_MAIN_SYNC_EXIT_QPC.store(t1, Ordering::Relaxed);
    if cyc_on {
        PREV_MAIN_SYNC_EXIT_CYC.store(c1, Ordering::Relaxed);
        let hz = TSC_HZ.load(Ordering::Relaxed);
        if hz > 0 && prev_c > 0 && c0 >= prev_c {
            let upd_cyc_us = ((c0 - prev_c) as f64 * 1e6 / (hz as f64)) as u64;
            crate::stutter::note_main_cyc_us(upd_cyc_us);
        }
    }
    let qf = qpc_freq();
    let upd_us = if prev > 0 && t0 >= prev { ((t0 - prev) as f64 * 1e6 / qf) as u64 } else { 0 };
    let sync_us = if t1 >= t0 { ((t1 - t0) as f64 * 1e6 / qf) as u64 } else { 0 };
    crate::stutter::deep_event(crate::stutter::DEV_MAIN_SYNC_OUT, upd_us, sync_us);
    crate::stutter::note_main_thread_us(upd_us, sync_us);
    ret
}

pub fn wrap_rt_exec(orig: extern "C" fn(*mut c_void) -> u64, ctx: *mut c_void) -> u64 {
    RT_TID.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
    crate::stutter::mark_render_thread();
    crate::stutter::note_rt_exec_tid();
    crate::diag_desc_audit::note_rt_tid();
    let t0 = qpc_now();
    let lf = diag_lowframe_enabled();
    let cyc_on = lf || trace_mode();
    let c0 = if cyc_on {
        thread_cycle_time(unsafe { GetCurrentThread() })
    } else {
        0
    };
    if lf {
        RT_FENCE_WAIT_ACTIVE.store(false, Ordering::Release);
        RT_POST_FENCE_QPC.store(0, Ordering::Release);
        RT_ACTIVE_START_QPC.store(t0, Ordering::Release);
    }
    let prev = PREV_RT_EXEC_END_QPC.load(Ordering::Relaxed);
    crate::stutter::deep_event(crate::stutter::DEV_RT_EXEC_IN, 0, 0);
    let ret = orig(ctx);
    let t1 = qpc_now();
    if lf {
        RT_ACTIVE_START_QPC.store(0, Ordering::Release);
        RT_POST_FENCE_QPC.store(0, Ordering::Release);
        RT_FENCE_WAIT_ACTIVE.store(false, Ordering::Release);
    }
    if cyc_on {
        let c1 = thread_cycle_time(unsafe { GetCurrentThread() });
        let hz = TSC_HZ.load(Ordering::Relaxed);
        if hz > 0 && c1 >= c0 {
            let cyc_us = ((c1 - c0) as f64 * 1e6 / (hz as f64)) as u64;
            crate::stutter::note_rt_cyc_us(cyc_us);
        }
    }
    PREV_RT_EXEC_END_QPC.store(t1, Ordering::Relaxed);
    let qf = qpc_freq();
    let idle_us = if prev > 0 && t0 >= prev { ((t0 - prev) as f64 * 1e6 / qf) as u64 } else { 0 };
    let rec_us = if t1 >= t0 { ((t1 - t0) as f64 * 1e6 / qf) as u64 } else { 0 };
    crate::stutter::deep_event(crate::stutter::DEV_RT_EXEC_OUT, rec_us, idle_us);
    crate::stutter::note_rt_thread_us(rec_us, idle_us);
    ret
}

/// Opt-in per-frame itemized VA lookup & IA dummy-zero fallback counters (default OFF).
/// Enabled when `GTA6_VA_STATS=1`.
#[inline]
pub fn va_stats_enabled() -> bool {
    static EN: OnceLock<bool> = OnceLock::new();
    *EN.get_or_init(|| std::env::var("GTA6_VA_STATS").is_ok_and(|v| v.trim() == "1"))
}

#[inline]
pub fn start_sec() -> f64 {
    static V: OnceLock<f64> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_PROF_START_SEC")
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .unwrap_or(DEFAULT_START_SEC)
    })
}

#[inline]
pub fn end_sec() -> f64 {
    static V: OnceLock<f64> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_PROF_END_SEC")
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .unwrap_or(DEFAULT_END_SEC)
    })
}

#[inline]
pub fn effective_window_secs() -> Option<(f64, f64)> {
    if let Some((off_s, dur_s)) = present::prof_after_settle_cfg() {
        let base = present::teleport_settled_anc_sec()?;
        Some((base + off_s, base + off_s + dur_s))
    } else {
        Some((start_sec(), end_sec()))
    }
}

#[inline]
pub fn auto_exit_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("GTA6_PROF_AUTO_EXIT").is_ok_and(|v| v.trim() == "1"))
}

#[inline]
pub fn report_written() -> bool {
    REPORT_WRITTEN.load(Ordering::Acquire)
}

#[inline]
fn report_path() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("GTA6_PROF_OUT") {
        let t = p.trim();
        if !t.is_empty() {
            return std::path::PathBuf::from(t);
        }
    }
    safety::build_dir().join("profile_report.txt")
}

pub static PROF_ENABLED_FAST: AtomicBool = AtomicBool::new(false);
pub static IN_WINDOW: AtomicBool = AtomicBool::new(false);
pub static LITE_WINDOW: AtomicBool = AtomicBool::new(false);
static ONDEMAND_PASS_ACTIVE: AtomicBool = AtomicBool::new(false);
static ONDEMAND_PASS_DRAINING: AtomicBool = AtomicBool::new(false);
static OSD_GPU_TS_ON: AtomicBool = AtomicBool::new(false);
static WINDOW_DONE: AtomicBool = AtomicBool::new(false);

struct OnDemandPassCapture {
    out_path: std::path::PathBuf,
    reason: &'static str,
    duration_sec: f64,
    start_qpc: u64,
    end_qpc: u64,
    start_frame: u64,
    end_frame: u64,
    hw_start: crate::osd::GpuHwSensorSnapshot,
}

static ONDEMAND_PASS_STATE: Mutex<Option<OnDemandPassCapture>> = Mutex::new(None);

pub fn set_osd_gpu_ts_active(on: bool) {
    OSD_GPU_TS_ON.store(on, Ordering::Release);
}
static REPORT_WRITTEN: AtomicBool = AtomicBool::new(false);

static PRESENT_TID: AtomicU32 = AtomicU32::new(0);
static MAIN_TID: AtomicU32 = AtomicU32::new(0);
static ACTIVE_BUILDING_FRAME: AtomicU64 = AtomicU64::new(1);
static TSC_HZ: AtomicU64 = AtomicU64::new(0);
static WIN_START_QPC: AtomicU64 = AtomicU64::new(0);
static WIN_END_QPC: AtomicU64 = AtomicU64::new(0);
static WIN_START_FRAME: AtomicU64 = AtomicU64::new(0);
static WIN_END_FRAME: AtomicU64 = AtomicU64::new(0);
static WIN_FRAMES: AtomicU64 = AtomicU64::new(0);

#[inline]
fn active_building_frame() -> u64 {
    let f = ACTIVE_BUILDING_FRAME.load(Ordering::Acquire);
    let cur = present::current_frame();
    if f > cur { f } else { cur.max(1) }
}

/// `true` ONLY during a full `GTA6_PROFILE=1` capture window (heavy CPU descriptor/buffer/DXR
/// profiling). On-demand 3 s `PASS_TOP_CAPTURE` bursts (`F9` / `auto_lowfps`) intentionally do
/// NOT enable `in_window()` — they use [`pass_ts_active()`] & [`lite_in_window()`] so GPU pass
/// timestamp bursts stay zero-CPU-overhead.
#[inline]
pub fn in_window() -> bool {
    full_enabled() && IN_WINDOW.load(Ordering::Relaxed)
}

/// `true` whenever GPU pass timestamps should be emitted on command lists — during either a full
/// `GTA6_PROFILE=1` window or an on-demand `PASS_TOP_CAPTURE` burst (`F9` / `auto_lowfps`).
#[inline]
pub fn pass_ts_active() -> bool {
    in_window() || ONDEMAND_PASS_ACTIVE.load(Ordering::Relaxed)
}

#[inline]
pub fn lite_in_window() -> bool {
    (enabled() && LITE_WINDOW.load(Ordering::Relaxed))
        || ONDEMAND_PASS_ACTIVE.load(Ordering::Relaxed)
}

/// Starts a short, zero-idle-overhead hardware GPU Pass Top burst capture (e.g. 3.0 s on F9
/// or sustained low-FPS auto-capture) without requiring any environment variables.
/// Returns `true` if a new burst was armed, `false` if full profiling or another burst is active.
pub fn trigger_ondemand_pass_capture(
    out_path: std::path::PathBuf,
    reason: &'static str,
    duration_sec: f64,
) -> bool {
    if full_enabled() || safety::adapter_is_warp() {
        return false;
    }
    if ONDEMAND_PASS_ACTIVE.load(Ordering::Acquire) || ONDEMAND_PASS_DRAINING.load(Ordering::Acquire)
    {
        return false;
    }
    let Some(ts) = gpu_ts_init() else {
        return false;
    };
    let mut guard = ONDEMAND_PASS_STATE.lock();
    if guard.is_some() {
        return false;
    }
    // Reset totals & unsealed buckets cleanly before opening the burst window.
    {
        let mut tot = ts.totals.lock();
        *tot = GpuTsTotals::default();
    }
    {
        let mut b = ts.buckets.lock();
        for bk in b.iter_mut() {
            bk.frame = 0;
            bk.used = 0;
            bk.sealed = false;
            bk.gi_seq = 0;
            bk.spans.clear();
            bk.pass_spans.clear();
            bk.rtas_batches.clear();
        }
    }
    let cur_f = present::current_frame();
    ACTIVE_BUILDING_FRAME.store(cur_f + 1, Ordering::Release);
    let hw_start = crate::osd::query_gpu_hw_sensors_oneshot();
    *guard = Some(OnDemandPassCapture {
        out_path: out_path.clone(),
        reason,
        duration_sec: duration_sec.clamp(1.0, 10.0),
        start_qpc: qpc_now(),
        end_qpc: 0,
        start_frame: cur_f,
        end_frame: 0,
        hw_start,
    });
    ONDEMAND_PASS_ACTIVE.store(true, Ordering::Release);
    safety::log_line(&format!(
        "PASS_TOP_CAPTURE[{reason}]: armed {:.1}s burst at Frame #{cur_f} -> {}",
        duration_sec.clamp(1.0, 10.0),
        out_path.display()
    ));
    true
}

fn format_opt_i32(v: Option<i32>, unit: &str) -> String {
    match v {
        Some(n) => format!("{n} {unit}"),
        None => "N/A".to_string(),
    }
}

fn format_hw_sensor_line(tag: &str, hw: &crate::osd::GpuHwSensorSnapshot) -> String {
    let vram = match (hw.vram_used_mib, hw.vram_budget_mib) {
        (Some(u), Some(b)) => format!("{u:.1} / {b:.1} MiB ({:.1}%)", 100.0 * u / b.max(1.0)),
        _ => "N/A".to_string(),
    };
    format!(
        "  {tag}: GPU={} (vendor={:#06x}) | source={} | VRAM={} | GfxClk={} | MemClk={} | Temp={} | Power={} | Util={}",
        if hw.adapter_name.is_empty() { "unknown" } else { hw.adapter_name.as_str() },
        hw.vendor_id,
        hw.source,
        vram,
        format_opt_i32(hw.gpu_clk_mhz, "MHz"),
        format_opt_i32(hw.mem_clk_mhz, "MHz"),
        format_opt_i32(hw.temp_c, "C"),
        format_opt_i32(hw.power_w, "W"),
        format_opt_i32(hw.gpu_util_pct, "%"),
    )
}

fn finalize_ondemand_pass_capture(cap: OnDemandPassCapture, flush_reason: &str) {
    let cur_f = present::current_frame();
    let Some(ts) = gpu_ts_init() else {
        return;
    };
    seal_and_harvest_gpu_ts_with(ts, cur_f, true);
    let hw_end = crate::osd::query_gpu_hw_sensors_oneshot();
    let tot = {
        let mut t = ts.totals.lock();
        std::mem::take(&mut *t)
    };
    let end_qpc = if cap.end_qpc > cap.start_qpc {
        cap.end_qpc
    } else {
        qpc_now()
    };
    let elapsed_s = (end_qpc.saturating_sub(cap.start_qpc) as f64) / qpc_freq();
    let gf = tot.frames.max(1) as f64;
    let ms_per_frame = if tot.frames > 0 {
        (elapsed_s * 1000.0) / gf
    } else {
        0.0
    };
    let fps = if ms_per_frame > 0.0 {
        1000.0 / ms_per_frame
    } else {
        0.0
    };

    let mut out = String::with_capacity(16 * 1024);
    let _ = writeln!(out, "=== snap Automatic GPU Pass Top Summary ({}) ===", cap.reason);
    let _ = writeln!(
        out,
        "Window: frames={} (Frame #{}..#{}, {:.2}s, flush={}) | avg={:.2} ms/f ({:.1} fps)",
        tot.frames,
        cap.start_frame,
        if cap.end_frame > 0 { cap.end_frame } else { cur_f },
        elapsed_s,
        flush_reason,
        ms_per_frame,
        fps,
    );
    let _ = writeln!(out, "{}", format_hw_sensor_line("Sensors[start]", &cap.hw_start));
    let _ = writeln!(out, "{}", format_hw_sensor_line("Sensors[end]  ", &hw_end));

    let d_ms = tot.direct_union_ns / (1e6 * gf);
    let c_ms = tot.compute_union_ns / (1e6 * gf);
    let u_ms = tot.upload_union_ns / (1e6 * gf);
    let g_ms = tot.global_union_ns / (1e6 * gf);
    let _ = writeln!(
        out,
        "\nQueue GPU Busy Union (ms/frame): Global={g_ms:.3} | Direct={d_ms:.3} | Compute={c_ms:.3} | Upload={u_ms:.3}"
    );

    let all_rows = [
        RtasRow::BlasStaticFull,
        RtasRow::BlasStaticUpdate,
        RtasRow::BlasDynamicFull,
        RtasRow::BlasDynamicUpdate,
        RtasRow::TlasFull,
        RtasRow::TlasUpdate,
        RtasRow::Compaction,
        RtasRow::PostbuildQuery,
    ];
    let rtas_sum_ns: f64 = all_rows.iter().map(|&r| tot.rtas_row_ns[r as usize]).sum();
    let gi_sum_ns: f64 = tot.gi_rows.values().map(|v| v.0).sum();
    let cs_sum_ns: f64 = tot.cs_rows.values().map(|v| v.0).sum();
    let gfx_sum_ns: f64 = tot.gfx_rows.values().map(|v| v.0).sum();
    let sp_sum_ns: f64 = tot.special_ns.iter().sum();
    let all_pass_sum_ms = (rtas_sum_ns + gi_sum_ns + cs_sum_ns + gfx_sum_ns + sp_sum_ns) / (1e6 * gf);
    let _ = writeln!(
        out,
        "Category Sum (ms/frame, unmerged): Total={all_pass_sum_ms:.3} | GFX={:.3} | Compute={:.3} | GI_RayQuery={:.3} | RTAS={:.3} | Special={:.3}",
        gfx_sum_ns / (1e6 * gf),
        cs_sum_ns / (1e6 * gf),
        gi_sum_ns / (1e6 * gf),
        rtas_sum_ns / (1e6 * gf),
        sp_sum_ns / (1e6 * gf),
    );

    struct BurstRow {
        name: String,
        queue_tag: &'static str,
        ms: f64,
        cnt: f64,
    }
    let mut rows: Vec<BurstRow> = Vec::with_capacity(128);
    for r in all_rows {
        let ms = tot.rtas_row_ns[r as usize] / (1e6 * gf);
        let cnt = tot.rtas_row_cnt[r as usize] as f64 / gf;
        if ms > 0.0 || cnt > 0.0 {
            rows.push(BurstRow {
                name: r.label().to_string(),
                queue_tag: "RTAS",
                ms,
                cnt,
            });
        }
    }
    let mut gi_sorted: Vec<_> = tot.gi_rows.iter().collect();
    gi_sorted.sort_by_key(|(k, _)| (k.ordinal, k.queue_kind, k.gx, k.gy, k.gz));
    for (gk, val) in &gi_sorted {
        let (ns, cnt_tot) = **val;
        let sname = crate::shaders::lookup_name(&gk.cs_key).unwrap_or("<unnamed_gi_cs>");
        let dstr = if gk.is_indirect {
            format!("ExecInd(max={})", gk.gx)
        } else {
            format!("{}x{}x{}", gk.gx, gk.gy, gk.gz)
        };
        rows.push(BurstRow {
            name: format!("GI #{}: {} [{}, {}]", gk.ordinal, sname, dstr, hex_short_key(&gk.cs_key)),
            queue_tag: if gk.queue_kind == 2 { "Q_COMP" } else { "Q_DIR" },
            ms: ns / (1e6 * gf),
            cnt: cnt_tot as f64 / gf,
        });
    }
    let mut cs_grouped: FxHashMap<(u8, String), (f64, u64)> = FxHashMap::default();
    for (ck, val) in &tot.cs_rows {
        let (ns, cnt_tot) = *val;
        let gname = classify_cs_group(crate::shaders::lookup_name(&ck.cs_key), &ck.cs_key);
        let e = cs_grouped.entry((ck.queue_kind, gname)).or_insert((0.0, 0));
        e.0 += ns;
        e.1 += cnt_tot;
    }
    for ((qk, gname), (ns, cnt_tot)) in cs_grouped {
        rows.push(BurstRow {
            name: gname,
            queue_tag: if qk == 2 { "Q_COMP" } else { "Q_DIR" },
            ms: ns / (1e6 * gf),
            cnt: cnt_tot as f64 / gf,
        });
    }
    let mut gfx_grouped: FxHashMap<String, (f64, u64)> = FxHashMap::default();
    for (gk, &(ns, draws, mesh_d)) in &tot.gfx_rows {
        let gname = classify_gfx_group(gk, crate::shaders::lookup_name(&gk.primary_key));
        let e = gfx_grouped.entry(gname).or_insert((0.0, 0));
        e.0 += ns;
        e.1 += draws + mesh_d;
    }
    for (gname, (ns, cnt_tot)) in gfx_grouped {
        rows.push(BurstRow {
            name: gname,
            queue_tag: "Q_DIR",
            ms: ns / (1e6 * gf),
            cnt: cnt_tot as f64 / gf,
        });
    }
    for sp_op in [
        SpecialGpuOp::T1MaterialDepthPs,
        SpecialGpuOp::PresentSwapChainBlit,
        SpecialGpuOp::ClearTargets,
        SpecialGpuOp::GameCopy,
        SpecialGpuOp::SrClearRadiance,
        SpecialGpuOp::CpuReadbackCopy,
    ] {
        let ms = tot.special_ns[sp_op as usize] / (1e6 * gf);
        let cnt = tot.special_cnt[sp_op as usize] as f64 / gf;
        if ms > 0.0 || cnt > 0.0 {
            rows.push(BurstRow {
                name: sp_op.label().to_string(),
                queue_tag: "Q_DIR/CP",
                ms,
                cnt,
            });
        }
    }
    rows.sort_by(|a, b| b.ms.total_cmp(&a.ms));
    let _ = writeln!(out, "\n[Top-30 GPU Passes / Dispatch Groups (Sorted by GPU ms/frame)]");
    let _ = writeln!(
        out,
        "  {:>3} | {:<8} | {:68} | {:>9} | {:>8} | {:>8} | {:>10}",
        "#", "Queue", "Pass / Dispatch Group", "ms/frame", "%Frame", "%GPUSum", "Draws|Disp/f"
    );
    let _ = writeln!(out, "  {}", "-".repeat(128));
    for (idx, r) in rows.iter().take(30).enumerate() {
        let pf = 100.0 * r.ms / ms_per_frame.max(1e-6);
        let pg = 100.0 * r.ms / all_pass_sum_ms.max(1e-6);
        let _ = writeln!(
            out,
            "  {:3} | {:<8} | {:68} | {:9.3} | {:7.2}% | {:7.2}% | {:10.2}",
            idx + 1,
            r.queue_tag,
            r.name,
            r.ms,
            pf,
            pg,
            r.cnt
        );
    }

    let mut indiv_cs: Vec<_> = tot.cs_rows.iter().collect();
    indiv_cs.sort_by(|a, b| b.1.0.total_cmp(&a.1.0));
    let _ = writeln!(out, "\n[Top-15 Individual Non-RT Compute Shaders]");
    for (idx, (ck, val)) in indiv_cs.iter().take(15).enumerate() {
        let (ns, cnt_tot) = **val;
        let ms = ns / (1e6 * gf);
        let cnt = cnt_tot as f64 / gf;
        let qtag = if ck.queue_kind == 2 { "Q_COMP" } else { "Q_DIR" };
        let sname = crate::shaders::lookup_name(&ck.cs_key).unwrap_or("<unnamed_cs>");
        let _ = writeln!(
            out,
            "  #{:2} [{qtag:6}] {ms:8.3} ms/f ({:5.2}% frame, {cnt:7.2}/f) {} ({})",
            idx + 1,
            100.0 * ms / ms_per_frame.max(1e-6),
            sname,
            hex_full_key(&ck.cs_key)
        );
    }

    if let Some(parent) = cap.out_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let ok = std::fs::write(&cap.out_path, out.as_bytes()).is_ok();
    safety::log_line(&format!(
        "PASS_TOP_CAPTURE[{}]: saved ok={} frames={} global_gpu={g_ms:.2}ms/f pass_sum={all_pass_sum_ms:.2}ms/f path={}",
        cap.reason,
        ok,
        tot.frames,
        cap.out_path.display()
    ));
}

fn step_ondemand_pass_capture(frame: u64) {
    let active = ONDEMAND_PASS_ACTIVE.load(Ordering::Relaxed);
    let draining = ONDEMAND_PASS_DRAINING.load(Ordering::Relaxed);
    if !active && !draining {
        return;
    }
    seal_and_harvest_gpu_ts(frame, false);
    ACTIVE_BUILDING_FRAME.store(frame + 1, Ordering::Release);
    if active {
        let mut guard = ONDEMAND_PASS_STATE.lock();
        if let Some(ref mut cap) = *guard {
            let elapsed = (qpc_now().saturating_sub(cap.start_qpc) as f64) / qpc_freq();
            let frames_done = frame.saturating_sub(cap.start_frame);
            if elapsed >= cap.duration_sec || frames_done >= 240 {
                cap.end_qpc = qpc_now();
                cap.end_frame = frame;
                ONDEMAND_PASS_ACTIVE.store(false, Ordering::Release);
                ONDEMAND_PASS_DRAINING.store(true, Ordering::Release);
            }
        }
    } else if draining {
        let finished = {
            let mut guard = ONDEMAND_PASS_STATE.lock();
            if guard.as_ref().is_some_and(|c| frame >= c.end_frame + 5) {
                ONDEMAND_PASS_DRAINING.store(false, Ordering::Release);
                guard.take()
            } else {
                None
            }
        };
        if let Some(cap) = finished {
            finalize_ondemand_pass_capture(cap, "burst_complete");
        }
    }
}

#[inline]
fn qpc_now() -> u64 {
    let mut v = 0i64;
    unsafe { QueryPerformanceCounter(&mut v) };
    v as u64
}

#[inline]
fn qpc_freq() -> f64 {
    static F: OnceLock<f64> = OnceLock::new();
    *F.get_or_init(|| {
        let mut f = 1i64;
        unsafe { QueryPerformanceFrequency(&mut f) };
        (f as f64).max(1.0)
    })
}

#[inline(always)]
fn rdtsc() -> u64 {
    unsafe { core::arch::x86_64::_rdtsc() }
}

pub(crate) fn tsc_hz() -> f64 {
    ensure_tsc_calibrated()
}

fn ensure_tsc_calibrated() -> f64 {
    let cur = TSC_HZ.load(Ordering::Acquire);
    if cur != 0 {
        return cur as f64;
    }
    let q0 = qpc_now();
    let t0 = rdtsc();
    std::thread::sleep(std::time::Duration::from_millis(40));
    let q1 = qpc_now();
    let t1 = rdtsc();
    let secs = (q1.saturating_sub(q0)) as f64 / qpc_freq();
    let hz = ((t1.saturating_sub(t0)) as f64 / secs.max(0.001)) as u64;
    let hz = hz.max(1_000_000_000);
    TSC_HZ.store(hz, Ordering::Release);
    hz as f64
}

// =============================================================================
// 1. Itemized VA Lookup Counters + Zero-Target & D3D12 Call Counters
// =============================================================================

pub const VA_STAT_COUNT: usize = 15;

const VA_STAT_META: [(&str, &str); VA_STAT_COUNT] = [
    ("buf_resolve_va", "buffer::resolve_va [deleted in Step 11]"),
    ("buf_resolve_res", "buffer::resolve_res [deleted in Step 13]"),
    ("buf_lookup_alias", "buffer::Registry::lookup_alias [deleted in Step 11]"),
    ("buf_lookup_fast_slab_va", "buffer::lookup_fast_slab_va [deleted in Step 11]"),
    ("buf_lookup_fast_slab_res", "buffer::lookup_fast_slab_res [deleted in Step 13]"),
    ("big0_resolve_va", "big0::resolve_va [deleted in Step 11]"),
    ("big0_va_to_cpu", "big0::va_to_cpu [deleted in Step 11]"),
    ("big0_resolve_res_aligned", "big0::resolve_res_aligned [deleted in Step 15]"),
    ("big0_resolve_res", "big0::resolve_res [deleted in Step 11]"),
    (
        "desc_resolve_any_native_res",
        "descriptors::resolve_any_native_res [deleted in Step 12]",
    ),
    (
        "desc_resolve_any_native_res_aligned",
        "descriptors::resolve_any_native_res_aligned [deleted in Step 13]",
    ),
    (
        "set_ib_dummy_zero_gpu_va",
        "cmdlist::gta6_native_cl_set_ib -> dummy_zero_gpu_va [deleted in Step 2]",
    ),
    (
        "set_vbs_dummy_zero_gpu_va",
        "cmdlist::gta6_native_cl_set_vbs -> dummy_zero_gpu_va [deleted in Step 2]",
    ),
    (
        "root_view_dummy_zero_gpu_va",
        "cmdlist::flush_root_state -> dummy_zero_gpu_va [deleted in Step 11]",
    ),
    (
        "root_view_dummy_uav_gpu_va",
        "cmdlist::flush_root_state -> dummy_uav_gpu_va [deleted in Step 11]",
    ),
];

static VA_STAT_ALL: [AtomicU64; VA_STAT_COUNT] = [const { AtomicU64::new(0) }; VA_STAT_COUNT];
static VA_STAT_WIN: [AtomicU64; VA_STAT_COUNT] = [const { AtomicU64::new(0) }; VA_STAT_COUNT];
static VA_PREV_FRAME: [AtomicU64; VA_STAT_COUNT] = [const { AtomicU64::new(0) }; VA_STAT_COUNT];
static VA_LAST_1F: [AtomicU64; VA_STAT_COUNT] = [const { AtomicU64::new(0) }; VA_STAT_COUNT];
static VA_PREV_INTERVAL: [AtomicU64; VA_STAT_COUNT] = [const { AtomicU64::new(0) }; VA_STAT_COUNT];

pub fn on_present_va_frame() {
    if !va_stats_enabled() {
        return;
    }
    for i in 0..VA_STAT_COUNT {
        let cur = VA_STAT_ALL[i].load(Ordering::Relaxed);
        let prev = VA_PREV_FRAME[i].swap(cur, Ordering::Relaxed);
        VA_LAST_1F[i].store(cur.saturating_sub(prev), Ordering::Relaxed);
    }
}

pub fn log_va_stats_interval(frame: u64, df: u64) {
    if !va_stats_enabled() {
        return;
    }
    let denom = df.max(1) as f64;
    let mut line_1f = format!("VA_STATS_1F #{frame} (exact 1-frame):");
    let mut line_avg = format!("VA_STATS_AVG #{frame} ({df}f avg/f):");
    for i in 0..VA_STAT_COUNT {
        let key = VA_STAT_META[i].0;
        let c1 = VA_LAST_1F[i].load(Ordering::Relaxed);
        let cur = VA_STAT_ALL[i].load(Ordering::Relaxed);
        let prev = VA_PREV_INTERVAL[i].swap(cur, Ordering::Relaxed);
        let delta = cur.saturating_sub(prev);
        let _ = write!(line_1f, " {key}={c1}");
        let _ = write!(line_avg, " {key}={:.2}/f({delta})", delta as f64 / denom);
    }
    safety::log_line(&line_1f);
    safety::log_line(&line_avg);
}

static Z_RUNTIME_COPY_BUF_BYTES: AtomicU64 = AtomicU64::new(0);
static Z_RUNTIME_COPY_BUF_CALLS: AtomicU64 = AtomicU64::new(0);
static Z_RUNTIME_SHADER_COMPILES: AtomicU64 = AtomicU64::new(0);
static Z_DYN_CBV_CREATED: AtomicU64 = AtomicU64::new(0);
static Z_BOUNDED_RSRV_CREATED: AtomicU64 = AtomicU64::new(0);
static Z_REUP_CALLS: AtomicU64 = AtomicU64::new(0);
static Z_UPRING_BYTES: AtomicU64 = AtomicU64::new(0);
static Z_UPRING_WRAPS: AtomicU64 = AtomicU64::new(0);
static Z_DEPTH_BLITS: AtomicU64 = AtomicU64::new(0);

static D3D_EXEC_CL: AtomicU64 = AtomicU64::new(0);
static D3D_DRAWS: AtomicU64 = AtomicU64::new(0);
static D3D_DISPATCHES: AtomicU64 = AtomicU64::new(0);
static D3D_MESH_DISPATCHES: AtomicU64 = AtomicU64::new(0);
static D3D_EXEC_INDIRECT: AtomicU64 = AtomicU64::new(0);
static D3D_BARRIERS: AtomicU64 = AtomicU64::new(0);
static D3D_COPY_DESCS: AtomicU64 = AtomicU64::new(0);
static TABLE_COPIES: AtomicU64 = AtomicU64::new(0);
static TABLE_COPY_NS: AtomicU64 = AtomicU64::new(0);
static SCENE_TLAS: AtomicU64 = AtomicU64::new(0);
static EMPTY_TLAS: AtomicU64 = AtomicU64::new(0);

pub fn note_tlas_root(va: u64) {
    if in_window() {
        let counter = if va == 0 || va == crate::dxr::empty_tlas_va() { &EMPTY_TLAS } else { &SCENE_TLAS };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn note_pc_table_copy(ns: u64) {
    if in_window() {
        TABLE_COPIES.fetch_add(1, Ordering::Relaxed);
        TABLE_COPY_NS.fetch_add(ns, Ordering::Relaxed);
    }
}
static D3D_GAME_COPY_BUF: AtomicU64 = AtomicU64::new(0);
static D3D_GAME_COPY_TEX: AtomicU64 = AtomicU64::new(0);
static FG_PSO_FRESH_COMPILES: AtomicU64 = AtomicU64::new(0);
static FG_PSO_FRESH_US: AtomicU64 = AtomicU64::new(0);
static FG_PSO_FRESH_GFX_COMPILES: AtomicU64 = AtomicU64::new(0);
static FG_PSO_FRESH_GFX_US: AtomicU64 = AtomicU64::new(0);
static FG_PSO_FRESH_MESH_COMPILES: AtomicU64 = AtomicU64::new(0);
static FG_PSO_FRESH_MESH_US: AtomicU64 = AtomicU64::new(0);
static FG_PSO_FRESH_COMP_COMPILES: AtomicU64 = AtomicU64::new(0);
static FG_PSO_FRESH_COMP_US: AtomicU64 = AtomicU64::new(0);

#[allow(dead_code)]
#[inline]
pub fn note_runtime_copy_buf(bytes: u64) {
    if in_window() {
        Z_RUNTIME_COPY_BUF_CALLS.fetch_add(1, Ordering::Relaxed);
        Z_RUNTIME_COPY_BUF_BYTES.fetch_add(bytes, Ordering::Relaxed);
    }
}

#[allow(dead_code)]
#[inline]
pub fn note_depth_blit() {
    if in_window() {
        Z_DEPTH_BLITS.fetch_add(1, Ordering::Relaxed);
    }
}

#[inline]
pub fn note_d3d_exec_cl() {
    if in_window() {
        D3D_EXEC_CL.fetch_add(1, Ordering::Relaxed);
    }
}
#[inline]
pub fn note_d3d_draw() {
    if in_window() {
        D3D_DRAWS.fetch_add(1, Ordering::Relaxed);
    }
}
#[inline]
pub fn note_d3d_dispatch() {
    if in_window() {
        D3D_DISPATCHES.fetch_add(1, Ordering::Relaxed);
    }
}
#[inline]
pub fn note_d3d_mesh_dispatch() {
    if in_window() {
        D3D_MESH_DISPATCHES.fetch_add(1, Ordering::Relaxed);
    }
}

pub const DESC_NEW_SRV: usize = 0;
pub const DESC_NEW_UAV: usize = 1;
pub const DESC_NEW_CBV: usize = 2;
pub const DESC_NEW_RTV: usize = 3;
pub const DESC_NEW_DSV: usize = 4;
pub const DESC_NEW_SAMPLER: usize = 5;
pub const DESC_NEW_BIG0_SRV: usize = 6;
pub const DESC_NEW_BIG0_UAV: usize = 7;
pub const DESC_NEW_KIND_COUNT: usize = 8;

static DESC_NEW_BY_KIND: [AtomicU64; DESC_NEW_KIND_COUNT] =
    [const { AtomicU64::new(0) }; DESC_NEW_KIND_COUNT];

#[inline]
pub fn note_new_desc_created(kind: usize) {
    if kind < DESC_NEW_KIND_COUNT {
        DESC_NEW_BY_KIND[kind].fetch_add(1, Ordering::Relaxed);
    }
}

#[inline]
pub fn note_new_desc_created_batch(kind: usize, count: u64) {
    if kind < DESC_NEW_KIND_COUNT && count != 0 {
        DESC_NEW_BY_KIND[kind].fetch_add(count, Ordering::Relaxed);
    }
}

// Buckets: 0=>1, 1=>2..4, 2=>5..16, 3=>17..64, 4=>65..256, 5=>257..1024, 6=>1025+
static EI_MAX_BUCKETS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
static EI_COMPUTE_CALLS: AtomicU64 = AtomicU64::new(0);
static EI_GFX_CALLS: AtomicU64 = AtomicU64::new(0);
static EI_WITH_CNT_BUF: AtomicU64 = AtomicU64::new(0);
static EI_EXACT_MAP: OnceLock<Mutex<FxHashMap<(u32, bool, bool), u64>>> = OnceLock::new();

#[cold]
pub fn note_d3d_exec_indirect_detail(max_cnt: u32, is_compute: bool, has_cnt_buf: bool) {
    D3D_EXEC_INDIRECT.fetch_add(1, Ordering::Relaxed);
    if is_compute {
        EI_COMPUTE_CALLS.fetch_add(1, Ordering::Relaxed);
    } else {
        EI_GFX_CALLS.fetch_add(1, Ordering::Relaxed);
    }
    if has_cnt_buf {
        EI_WITH_CNT_BUF.fetch_add(1, Ordering::Relaxed);
    }
    let b = match max_cnt {
        0..=1 => 0,
        2..=4 => 1,
        5..=16 => 2,
        17..=64 => 3,
        65..=256 => 4,
        257..=1024 => 5,
        _ => 6,
    };
    EI_MAX_BUCKETS[b].fetch_add(1, Ordering::Relaxed);
    let mtx = EI_EXACT_MAP.get_or_init(|| Mutex::new(FxHashMap::default()));
    *mtx.lock().entry((max_cnt, is_compute, has_cnt_buf)).or_insert(0) += 1;
}

#[derive(Clone, Copy, Default)]
struct WinMemTelemetry {
    sampled_frames: u64,
    over_budget_frames: u64,
    start_local_u: u64,
    start_local_b: u64,
    min_local_u: u64,
    max_local_u: u64,
    end_local_u: u64,
    min_local_b: u64,
    max_local_b: u64,
    end_local_b: u64,
    max_over_budget_bytes: i64,
    start_nonlocal_u: u64,
    min_nonlocal_u: u64,
    max_nonlocal_u: u64,
    end_nonlocal_u: u64,
    end_nonlocal_b: u64,
    start_commit: u64,
    min_commit: u64,
    max_commit: u64,
    end_commit: u64,
    peak_commit: u64,
    start_ws: u64,
    min_ws: u64,
    max_ws: u64,
    end_ws: u64,
    peak_ws: u64,
    start_unmap_evict_cnt: u64,
    start_unmap_evict_bytes: u64,
    end_unmap_evict_cnt: u64,
    end_unmap_evict_bytes: u64,
}

static WIN_MEM_TELEM: OnceLock<Mutex<WinMemTelemetry>> = OnceLock::new();

fn sample_win_mem_frame(is_first: bool) {
    let (ws_b, peak_ws_b, cm_b, peak_cm_b) = safety::process_memory_bytes();
    let mut loc = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    let mut nonloc = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    if let Some(g) = device::try_gpu() {
        let _ = unsafe {
            g.adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut loc)
        };
        let _ = unsafe {
            g.adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut nonloc)
        };
    }
    let mut ts = tex_cooked::NativeTexStats::default();
    tex_cooked::read_stats(&mut ts, false);
    let mtx = WIN_MEM_TELEM.get_or_init(|| Mutex::new(WinMemTelemetry::default()));
    let mut m = mtx.lock();
    if is_first || m.sampled_frames == 0 {
        m.start_local_u = loc.CurrentUsage;
        m.start_local_b = loc.Budget;
        m.min_local_u = loc.CurrentUsage;
        m.max_local_u = loc.CurrentUsage;
        m.min_local_b = loc.Budget;
        m.max_local_b = loc.Budget;
        m.max_over_budget_bytes = (loc.CurrentUsage as i64) - (loc.Budget as i64);
        m.start_nonlocal_u = nonloc.CurrentUsage;
        m.min_nonlocal_u = nonloc.CurrentUsage;
        m.max_nonlocal_u = nonloc.CurrentUsage;
        m.start_commit = cm_b;
        m.min_commit = cm_b;
        m.max_commit = cm_b;
        m.start_ws = ws_b;
        m.min_ws = ws_b;
        m.max_ws = ws_b;
        m.start_unmap_evict_cnt = ts.unmap_evicted_count;
        m.start_unmap_evict_bytes = ts.unmap_evicted_bytes;
    } else {
        m.min_local_u = m.min_local_u.min(loc.CurrentUsage);
        m.max_local_u = m.max_local_u.max(loc.CurrentUsage);
        m.min_local_b = m.min_local_b.min(loc.Budget);
        m.max_local_b = m.max_local_b.max(loc.Budget);
        let diff = (loc.CurrentUsage as i64) - (loc.Budget as i64);
        if diff > m.max_over_budget_bytes {
            m.max_over_budget_bytes = diff;
        }
        m.min_nonlocal_u = m.min_nonlocal_u.min(nonloc.CurrentUsage);
        m.max_nonlocal_u = m.max_nonlocal_u.max(nonloc.CurrentUsage);
        m.min_commit = m.min_commit.min(cm_b);
        m.max_commit = m.max_commit.max(cm_b);
        m.min_ws = m.min_ws.min(ws_b);
        m.max_ws = m.max_ws.max(ws_b);
    }
    if loc.Budget > 0 && loc.CurrentUsage > loc.Budget {
        m.over_budget_frames += 1;
    }
    m.end_local_u = loc.CurrentUsage;
    m.end_local_b = loc.Budget;
    m.end_nonlocal_u = nonloc.CurrentUsage;
    m.end_nonlocal_b = nonloc.Budget;
    m.end_commit = cm_b;
    m.peak_commit = m.peak_commit.max(peak_cm_b);
    m.end_ws = ws_b;
    m.peak_ws = m.peak_ws.max(peak_ws_b);
    m.end_unmap_evict_cnt = ts.unmap_evicted_count;
    m.end_unmap_evict_bytes = ts.unmap_evicted_bytes;
    m.sampled_frames += 1;
}
#[inline]
pub fn note_d3d_barrier(n: u64) {
    if in_window() {
        D3D_BARRIERS.fetch_add(n, Ordering::Relaxed);
    }
}
#[inline]
pub fn note_d3d_copy_descs(n: u64) {
    if in_window() {
        D3D_COPY_DESCS.fetch_add(n, Ordering::Relaxed);
    }
}
#[inline]
pub fn note_d3d_game_copy_tex() {
    if in_window() {
        D3D_GAME_COPY_TEX.fetch_add(1, Ordering::Relaxed);
    }
}

#[inline]
pub fn note_fg_pso_fresh_compile(is_compute: bool, is_mesh: bool, elapsed_us: u64) {
    if in_window() {
        FG_PSO_FRESH_COMPILES.fetch_add(1, Ordering::Relaxed);
        FG_PSO_FRESH_US.fetch_add(elapsed_us, Ordering::Relaxed);
        if is_compute {
            FG_PSO_FRESH_COMP_COMPILES.fetch_add(1, Ordering::Relaxed);
            FG_PSO_FRESH_COMP_US.fetch_add(elapsed_us, Ordering::Relaxed);
        } else if is_mesh {
            FG_PSO_FRESH_MESH_COMPILES.fetch_add(1, Ordering::Relaxed);
            FG_PSO_FRESH_MESH_US.fetch_add(elapsed_us, Ordering::Relaxed);
        } else {
            FG_PSO_FRESH_GFX_COMPILES.fetch_add(1, Ordering::Relaxed);
            FG_PSO_FRESH_GFX_US.fetch_add(elapsed_us, Ordering::Relaxed);
        }
    }
}

// =============================================================================
// 2. Per-Queue Hardware D3D12 GPU Timestamps (`ID3D12QueryHeap(TIMESTAMP)`)
// =============================================================================

pub const GPU_TAG_GAME_DIRECT_CL: u8 = 0;
pub const GPU_TAG_GAME_ASYNC_COMP_CL: u8 = 1;
pub const GPU_TAG_RUNTIME_BIG0_DMA: u8 = 2;
pub const GPU_TAG_RUNTIME_REUP_DMA: u8 = 3;
pub const GPU_TAG_NATIVE_PRESENT_BLIT: u8 = 4;
pub const GPU_TAG_COUNT: usize = 5;

fn gpu_tag_meta(tag: u8) -> (&'static str, &'static str) {
    match tag {
        GPU_TAG_GAME_DIRECT_CL => ("GPU Q_DIRECT_0: Game Graphics/Mesh/Compute CLs", "游戏自身"),
        GPU_TAG_GAME_ASYNC_COMP_CL => ("GPU Q_COMPUTE_0..3: Game Async Compute CLs", "游戏自身"),
        GPU_TAG_RUNTIME_BIG0_DMA => ("GPU Q_UPLOAD: BIG0 CPU->DEFAULT Copy DMA", "运行时拷贝/翻译"),
        GPU_TAG_RUNTIME_REUP_DMA => ("GPU Q_DIRECT_0: Reup Texture Re-upload CLs", "运行时拷贝/翻译"),
        GPU_TAG_NATIVE_PRESENT_BLIT => ("GPU Q_DIRECT_0: SwapChain Present Copy/Blit", "原生 D3D12 本身"),
        _ => ("GPU Other", "原生 D3D12 本身"),
    }
}

const TS_RING_FRAMES: usize = 8;
const TS_SLOTS_PER_FRAME: u32 = 32768;
const TS_TOTAL_SLOTS: u32 = (TS_RING_FRAMES as u32) * TS_SLOTS_PER_FRAME;
const TS_CHUNK_SLOTS: u32 = 128;

#[derive(Clone, Copy)]
pub struct GpuTsSpan {
    pub ring: usize,
    pub q0: u32,
    pub queue_kind: u8, // 0=direct, 1=upload, 2=compute
    pub tag: u8,
    pub from_osd: bool,
}

#[derive(Clone, Copy)]
struct RecordedSpan {
    q0: u32,
    queue_kind: u8,
    tag: u8,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum RtasRow {
    BlasStaticFull = 0,
    BlasStaticUpdate = 1,
    BlasDynamicFull = 2,
    BlasDynamicUpdate = 3,
    TlasFull = 4,
    TlasUpdate = 5,
    Compaction = 6,
    PostbuildQuery = 7,
}

pub const RTAS_ROW_COUNT: usize = 8;

impl RtasRow {
    fn label(self) -> &'static str {
        match self {
            Self::BlasStaticFull => "RTAS: BLAS Build (Static, Full Build)",
            Self::BlasStaticUpdate => "RTAS: BLAS Build (Static, PERFORM_UPDATE)",
            Self::BlasDynamicFull => "RTAS: BLAS Build (Dynamic Skin/Deform, Full Build)",
            Self::BlasDynamicUpdate => "RTAS: BLAS Build (Dynamic Skin/Deform, PERFORM_UPDATE)",
            Self::TlasFull => "RTAS: TLAS Build (Full Build)",
            Self::TlasUpdate => "RTAS: TLAS Build (PERFORM_UPDATE)",
            Self::Compaction => "RTAS: Compaction (CopyRaytracingAccelerationStructure)",
            Self::PostbuildQuery => "RTAS: Postbuild Info Query (COMPACTED_SIZE + Readback)",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum SpecialGpuOp {
    T1MaterialDepthPs = 0,
    PresentSwapChainBlit = 1,
    ClearTargets = 2,
    GameCopy = 3,
    SrClearRadiance = 4,
    CpuReadbackCopy = 5,
}

impl SpecialGpuOp {
    fn label(self) -> &'static str {
        match self {
            Self::T1MaterialDepthPs => "Native: T1 PS_T1MaterialDepth (Direct SV_Depth)",
            Self::PresentSwapChainBlit => "Native: SwapChain Present Copy/Blit",
            Self::ClearTargets => "GFX: ClearRenderTargetView / ClearDepthStencilView",
            Self::GameCopy => "Copy: Game CopyBuffer / CopyTexture / Readback",
            Self::SrClearRadiance => "Native: SR Radiance UAV Clear (sr_clear_radiance)",
            Self::CpuReadbackCopy => "Native: CPU Readback CopyTextureRegion",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct RtasSiteKey {
    leaf_rva: u32,
    caller1_rva: u32,
    caller2_rva: u32,
    queue_kind: u8,
    is_copy: bool,
    is_top: bool,
    raw_flags: u8,
    has_postbuild: bool,
    vb_kind: u8, // 0=n/a, 1=reg_gpu(.g6rg/dedicated), 2=slab_gpu, 3=big0_gpu, 4=other
}

#[derive(Default, Clone)]
struct RtasSiteAcc {
    batches: u64,
    items: u64,
    postbuild_descs: u64,
    total_geoms: u64,
    min_geoms: u32,
    max_geoms: u32,
    total_tris: u64,
    gpu_ns: f64,
}

#[derive(Clone)]
struct RtasBatchDetail {
    row_items: [u16; RTAS_ROW_COUNT],
    row_weight: [u32; RTAS_ROW_COUNT],
    postbuild_cnt: u16,
    homogeneous: bool,
    sites: Vec<(RtasSiteKey, u16, u16, u32, u32, u32, u64)>, // (key, items, postbuild, sum_geoms, min_g, max_g, sum_tris)
}

#[derive(Clone, Copy)]
enum PassPayload {
    RtasBatch {
        meta_idx: u32,
    },
    RtasSingleRow {
        row: RtasRow,
        cnt: u16,
    },
    GiDispatch {
        rec_seq: u32,
        is_indirect: bool,
        gx: u32,
        gy: u16,
        gz: u16,
        cs_key: [u8; 16],
    },
    ComputeCs {
        cs_key: [u8; 16],
        cnt: u16,
    },
    GfxPass {
        rt_epoch: u32,
        rtv_cnt: u8,
        has_dsv: bool,
        vp_w: u16,
        vp_h: u16,
        stage: u8,
        primary_key: [u8; 16],
        draws: u16,
        mesh_draws: u16,
    },
    Special {
        op: SpecialGpuOp,
        cnt: u16,
    },
}

#[derive(Clone, Copy)]
struct RecordedPassSpan {
    ring: usize,
    q0: u32,
    queue_kind: u8,
    payload: PassPayload,
}

#[derive(Default)]
pub struct ClPassState {
    target_viewport: (u16, u16),
    queue_kind: u8,
    saw_rtas_on_cl: bool,
    rtv_cnt: u8,
    has_dsv: bool,
    rt_epoch: u32,
    cur_ring: usize,
    cur_base: u32,
    cur_used: u32,
    cur_cap: u32,
    chunks: Vec<(usize, u32, u32)>,
    open: Option<RecordedPassSpan>,
    spans: Vec<RecordedPassSpan>,
}

impl ClPassState {
    #[inline]
    pub fn reset_fast(&mut self) {
        self.queue_kind = 0;
        self.saw_rtas_on_cl = false;
        self.rtv_cnt = 0;
        self.target_viewport = (0, 0);
        self.has_dsv = false;
        self.rt_epoch = 0;
        self.cur_ring = 0;
        self.cur_base = 0;
        self.cur_used = 0;
        self.cur_cap = 0;
        if !self.chunks.is_empty() {
            self.chunks.clear();
        }
        self.open = None;
        if !self.spans.is_empty() {
            self.spans.clear();
        }
    }

    #[inline]
    pub fn has_pending(&self) -> bool {
        self.open.is_some() || self.cur_used > 0 || !self.chunks.is_empty() || !self.spans.is_empty()
    }

    #[inline]
    pub fn set_queue_kind(&mut self, qk: u8) {
        self.queue_kind = qk;
    }
}

struct TsFrameBucket {
    frame: u64,
    used: u32,
    sealed: bool,
    gi_seq: u32,
    fvs: safety::AllQueueFvs,
    spans: Vec<RecordedSpan>,
    pass_spans: Vec<RecordedPassSpan>,
    rtas_batches: Vec<RtasBatchDetail>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct GiRowKey {
    ordinal: u16,
    queue_kind: u8,
    is_indirect: bool,
    gx: u32,
    gy: u16,
    gz: u16,
    cs_key: [u8; 16],
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct CsRowKey {
    queue_kind: u8,
    cs_key: [u8; 16],
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct GfxRowKey {
    rtv_cnt: u8,
    has_dsv: bool,
    vp_w: u16,
    vp_h: u16,
    stage: u8,
    primary_key: [u8; 16],
}

#[derive(Default, Clone, Copy)]
pub struct FrameGpuSnap {
    pub harvested: bool,
    pub global_union_ms: f64,
    pub global_span_ms: f64,
    pub direct_union_ms: f64,
    pub direct_span_ms: f64,
    pub compute_union_ms: f64,
    pub compute_span_ms: f64,
    pub upload_union_ms: f64,
    pub rtas_gpu_ms: f64,
    pub gi_gpu_ms: f64,
}

#[derive(Default)]
struct GpuTsTotals {
    frames: u64,
    dropped_slots: u64,
    tag_ns: [f64; GPU_TAG_COUNT],
    tag_cnt: [u64; GPU_TAG_COUNT],
    direct_union_ns: f64,
    compute_union_ns: f64,
    upload_union_ns: f64,
    global_union_ns: f64,
    rtas_row_ns: [f64; RTAS_ROW_COUNT],
    rtas_row_cnt: [u64; RTAS_ROW_COUNT],
    rtas_row_fms: [Vec<f32>; RTAS_ROW_COUNT],
    rtas_homog_batches: u64,
    rtas_mixed_batches: u64,
    rtas_sites: FxHashMap<RtasSiteKey, RtasSiteAcc>,
    gi_rows: FxHashMap<GiRowKey, (f64, u64)>,
    gi_row_fms: FxHashMap<GiRowKey, Vec<f32>>,
    cs_rows: FxHashMap<CsRowKey, (f64, u64)>,
    cs_group_fms: FxHashMap<(u8, String), Vec<f32>>,
    gfx_rows: FxHashMap<GfxRowKey, (f64, u64, u64)>, // (ns, draws, mesh_draws)
    gfx_group_fms: FxHashMap<String, Vec<f32>>,
    special_ns: [f64; 6],
    special_cnt: [u64; 6],
    special_fms: [Vec<f32>; 6],
    per_frame_gpu: FxHashMap<u64, FrameGpuSnap>,
}

struct GpuTsState {
    qh: ID3D12QueryHeap,
    qh_copy: Option<ID3D12QueryHeap>,
    rb: ID3D12Resource,
    rb_ptr: *const u64,
    freq_direct: f64,
    freq_compute: f64,
    freq_upload: f64,
    buckets: Mutex<[TsFrameBucket; TS_RING_FRAMES]>,
    totals: Mutex<GpuTsTotals>,
}
unsafe impl Send for GpuTsState {}
unsafe impl Sync for GpuTsState {}

static GPU_TS: OnceLock<Option<GpuTsState>> = OnceLock::new();

fn gpu_ts_init() -> Option<&'static GpuTsState> {
    GPU_TS
        .get_or_init(|| {
            let g = device::gpu()?;
            let qd = D3D12_QUERY_HEAP_DESC {
                Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                Count: TS_TOTAL_SLOTS,
                NodeMask: 0,
            };
            let mut qh_opt: Option<ID3D12QueryHeap> = None;
            unsafe { g.device.CreateQueryHeap(&qd, &mut qh_opt).ok()? };
            let qh = qh_opt?;
            let qh_copy: Option<ID3D12QueryHeap> = if !g.caps.is_warp {
                let mut opt3 = windows::Win32::Graphics::Direct3D12::D3D12_FEATURE_DATA_D3D12_OPTIONS3::default();
                let ok3 = unsafe {
                    g.device.CheckFeatureSupport(
                        windows::Win32::Graphics::Direct3D12::D3D12_FEATURE_D3D12_OPTIONS3,
                        (&mut opt3 as *mut _) as *mut c_void,
                        std::mem::size_of_val(&opt3) as u32,
                    )
                }.is_ok();
                if ok3 && opt3.CopyQueueTimestampQueriesSupported.as_bool() {
                    let qdc = D3D12_QUERY_HEAP_DESC {
                        Type: windows::Win32::Graphics::Direct3D12::D3D12_QUERY_HEAP_TYPE_COPY_QUEUE_TIMESTAMP,
                        Count: TS_TOTAL_SLOTS,
                        NodeMask: 0,
                    };
                    let mut qhc: Option<ID3D12QueryHeap> = None;
                    let _ = unsafe { g.device.CreateQueryHeap(&qdc, &mut qhc) };
                    qhc
                } else {
                    None
                }
            } else {
                None
            };
            let hp = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_READBACK,
                ..Default::default()
            };
            let rd = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Alignment: 0,
                Width: (TS_TOTAL_SLOTS as u64) * 8,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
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
            if crate::diag_ar::prio_enabled() {
                crate::diag_ar::maybe_prio(&g.device, &rb, &hp, rd.Flags);
            }
            if crate::vram_ledger::enabled() {
                crate::vram_ledger::track_resource(&g.device, &rb, crate::vram_ledger::Cat::Diag);
            }
            let mut ptr: *mut c_void = std::ptr::null_mut();
            unsafe { rb.Map(0, None, Some(&mut ptr)).ok()? };
            let fd = unsafe { g.direct_queue.GetTimestampFrequency().unwrap_or(100_000_000) } as f64;
            let fc =
                unsafe { g.compute_queue.GetTimestampFrequency().unwrap_or(100_000_000) } as f64;
            let fu = if qh_copy.is_some() {
                (unsafe { g.tex_copy_queue.GetTimestampFrequency().unwrap_or(100_000_000) }) as f64
            } else {
                (unsafe { g.upload_queue.GetTimestampFrequency().unwrap_or(100_000_000) }) as f64
            };
            safety::log_line(&format!(
                "PROFILE: GPU Timestamp QueryHeap ready (slots={TS_TOTAL_SLOTS}, per_frame={TS_SLOTS_PER_FRAME}, freq direct={:.1}MHz compute={:.1}MHz upload={:.1}MHz)",
                fd / 1e6,
                fc / 1e6,
                fu / 1e6
            ));
            let mk = || TsFrameBucket {
                frame: 0,
                used: 0,
                sealed: false,
                gi_seq: 0,
                fvs: [0; safety::MAX_WATCHED_QUEUES],
                spans: Vec::with_capacity(256),
                pass_spans: Vec::with_capacity(2048),
                rtas_batches: Vec::with_capacity(32),
            };
            Some(GpuTsState {
                qh,
                qh_copy,
                rb,
                rb_ptr: ptr.cast::<u64>(),
                freq_direct: fd.max(1.0),
                freq_compute: fc.max(1.0),
                freq_upload: fu.max(1.0),
                buckets: Mutex::new([mk(), mk(), mk(), mk(), mk(), mk(), mk(), mk()]),
                totals: Mutex::new(GpuTsTotals::default()),
            })
        })
        .as_ref()
}

#[inline]
fn gpu_ts() -> Option<&'static GpuTsState> {
    if !enabled()
        && !ONDEMAND_PASS_ACTIVE.load(Ordering::Relaxed)
        && !ONDEMAND_PASS_DRAINING.load(Ordering::Relaxed)
    {
        return None;
    }
    gpu_ts_init()
}

fn ensure_bucket_for_frame(bk: &mut TsFrameBucket, frame: u64) -> bool {
    if bk.frame != frame {
        if bk.sealed {
            return false;
        }
        bk.frame = frame;
        bk.used = 0;
        bk.sealed = false;
        bk.gi_seq = 0;
        bk.fvs = [0; safety::MAX_WATCHED_QUEUES];
        bk.spans.clear();
        bk.pass_spans.clear();
        bk.rtas_batches.clear();
    }
    true
}

static LITE_Q_FRAME: [[AtomicU64; 2]; TS_RING_FRAMES] =
    [const { [AtomicU64::new(0), AtomicU64::new(0)] }; TS_RING_FRAMES];

// Lightweight per-CL timestamp ring for OSD-only mode (2048 slots/frame x 8 frames = 128 KB).
// Supports up to 1,024 Direct+Compute CLs per frame (GTA VI 3D submits ~225 CLs/frame).
// Each CL writes both begin(q0) and end(q0+1)+ResolveQueryData inside the SAME command list,
// guaranteeing zero cross-CL unresolved queries and exact per-frame merge_union_ns parity.
// Allocated lazily ONLY when OSD is turned ON while `GTA6_PROFILE` is OFF or outside its window.
const OSD_TS_SLOTS_PER_FRAME: u32 = 2048;
const OSD_TS_TOTAL_SLOTS: u32 = (TS_RING_FRAMES as u32) * OSD_TS_SLOTS_PER_FRAME;

struct OsdTsBucket {
    frame: u64,
    used: u32,
    sealed: bool,
    fvs: [u64; safety::MAX_WATCHED_QUEUES],
    spans: Vec<(u32, u8)>, // (q0, queue_kind)
}

struct OsdGpuTsState {
    qh: ID3D12QueryHeap,
    _rb: ID3D12Resource,
    rb_ptr: *mut u64,
    freq_direct: f64,
    freq_compute: f64,
    buckets: Mutex<[OsdTsBucket; TS_RING_FRAMES]>,
}
unsafe impl Send for OsdGpuTsState {}
unsafe impl Sync for OsdGpuTsState {}

static OSD_GPU_TS: OnceLock<Option<OsdGpuTsState>> = OnceLock::new();

fn osd_gpu_ts() -> Option<&'static OsdGpuTsState> {
    OSD_GPU_TS
        .get_or_init(|| {
            let g = device::gpu()?;
            let qd = D3D12_QUERY_HEAP_DESC {
                Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                Count: OSD_TS_TOTAL_SLOTS,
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
                Width: (OSD_TS_TOTAL_SLOTS as u64) * 8,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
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
            if crate::vram_ledger::enabled() {
                crate::vram_ledger::track_resource(&g.device, &rb, crate::vram_ledger::Cat::Diag);
            }
            let mut ptr: *mut c_void = std::ptr::null_mut();
            unsafe { rb.Map(0, None, Some(&mut ptr)).ok()? };
            let fd = unsafe { g.direct_queue.GetTimestampFrequency().unwrap_or(100_000_000) } as f64;
            let fc = unsafe { g.compute_queue.GetTimestampFrequency().unwrap_or(100_000_000) } as f64;
            let mk = || OsdTsBucket {
                frame: 0,
                used: 0,
                sealed: false,
                fvs: [0; safety::MAX_WATCHED_QUEUES],
                spans: Vec::with_capacity(256),
            };
            Some(OsdGpuTsState {
                qh,
                _rb: rb,
                rb_ptr: ptr.cast::<u64>(),
                freq_direct: fd.max(1.0),
                freq_compute: fc.max(1.0),
                buckets: Mutex::new([mk(), mk(), mk(), mk(), mk(), mk(), mk(), mk()]),
            })
        })
        .as_ref()
}

fn osd_gpu_ts_begin(cl: &ID3D12GraphicsCommandList, queue_kind: u8, tag: u8) -> Option<GpuTsSpan> {
    if queue_kind != 0 && queue_kind != 2 {
        return None;
    }
    let ts = osd_gpu_ts()?;
    let frame = active_building_frame();
    let ring = (frame as usize) & (TS_RING_FRAMES - 1);
    let q0 = {
        let mut b = ts.buckets.lock();
        let bk = &mut b[ring];
        if bk.frame != frame {
            if bk.sealed {
                return None;
            }
            bk.frame = frame;
            bk.used = 0;
            bk.sealed = false;
            bk.fvs = [0; safety::MAX_WATCHED_QUEUES];
            bk.spans.clear();
        }
        if bk.used + 2 > OSD_TS_SLOTS_PER_FRAME {
            return None;
        }
        let local = bk.used;
        bk.used += 2;
        (ring as u32) * OSD_TS_SLOTS_PER_FRAME + local
    };
    unsafe {
        // Zero slots before recording so abandoned/unexecuted CLs are ignored on harvest.
        *ts.rb_ptr.add(q0 as usize) = 0;
        *ts.rb_ptr.add((q0 + 1) as usize) = 0;
        cl.EndQuery(&ts.qh, D3D12_QUERY_TYPE_TIMESTAMP, q0);
    }
    Some(GpuTsSpan {
        ring,
        q0,
        queue_kind,
        tag,
        from_osd: true,
    })
}

fn osd_gpu_ts_harvest(cur_frame: u64) {
    let Some(ts) = OSD_GPU_TS.get().and_then(|o| o.as_ref()) else {
        return;
    };
    let seal_upto = cur_frame.saturating_sub(1);
    {
        let mut b = ts.buckets.lock();
        for bk in b.iter_mut() {
            if bk.frame > 0 && bk.frame <= seal_upto && !bk.sealed && !bk.spans.is_empty() {
                bk.fvs = safety::capture_all_queue_fvs();
                bk.sealed = true;
            }
        }
    }
    for r in 0..TS_RING_FRAMES {
        let ready = {
            let mut b = ts.buckets.lock();
            let bk = &mut b[r];
            if bk.sealed
                && bk.frame + 3 <= cur_frame
                && safety::all_queues_completed(&bk.fvs) == Some(true)
            {
                bk.sealed = false;
                let bf = bk.frame;
                let sp = std::mem::take(&mut bk.spans);
                Some((bf, sp))
            } else {
                None
            }
        };
        if let Some((bframe, spans)) = ready {
            if spans.is_empty() {
                continue;
            }
            let mut iv_all: Vec<(f64, f64)> = Vec::with_capacity(spans.len());
            for (q0, qk) in spans {
                let t0_raw = unsafe { *ts.rb_ptr.add(q0 as usize) };
                let t1_raw = unsafe { *ts.rb_ptr.add((q0 + 1) as usize) };
                if t0_raw == 0 || t1_raw < t0_raw {
                    continue;
                }
                let freq = if qk == 2 {
                    ts.freq_compute
                } else {
                    ts.freq_direct
                };
                let t0 = (t0_raw as f64) * 1e9 / freq;
                let t1 = (t1_raw as f64) * 1e9 / freq;
                let dt = t1 - t0;
                if dt <= 5e9 {
                    iv_all.push((t0, t1));
                }
            }
            if !iv_all.is_empty() {
                let g_u = merge_union_ns(&mut iv_all);
                crate::osd::record_gpu_busy_ms(bframe, g_u / 1e6);
            }
        }
    }
}

pub fn gpu_ts_begin(
    cl: &ID3D12GraphicsCommandList,
    queue_kind: u8,
    tag: u8,
) -> Option<GpuTsSpan> {
    if !lite_in_window() {
        if OSD_GPU_TS_ON.load(Ordering::Relaxed) {
            return osd_gpu_ts_begin(cl, queue_kind, tag);
        }
        return None;
    }
    let ts = gpu_ts()?;
    let frame = active_building_frame();
    let ring = (frame as usize) & (TS_RING_FRAMES - 1);
    if lite_mode() {
        let qi = match queue_kind {
            0 => 0usize,
            2 => 1usize,
            _ => return None,
        };
        let slot_base = (ring as u32) * TS_SLOTS_PER_FRAME + (qi as u32) * 2;
        if tag == GPU_TAG_NATIVE_PRESENT_BLIT {
            if LITE_Q_FRAME[ring][0].load(Ordering::Acquire) == frame {
                return Some(GpuTsSpan {
                    ring,
                    q0: slot_base,
                    queue_kind: 0,
                    tag,
                    from_osd: false,
                });
            }
            return None;
        }
        if LITE_Q_FRAME[ring][qi].load(Ordering::Acquire) == frame {
            return if queue_kind == 2 {
                Some(GpuTsSpan {
                    ring,
                    q0: slot_base,
                    queue_kind: 2,
                    tag,
                    from_osd: false,
                })
            } else {
                None
            };
        }
        let mut is_first = false;
        {
            let mut b = ts.buckets.lock();
            let bk = &mut b[ring];
            if !ensure_bucket_for_frame(bk, frame) {
                return None;
            }
            if LITE_Q_FRAME[ring][qi].load(Ordering::Acquire) != frame {
                if bk.used < 4 {
                    bk.used = 4;
                }
                bk.spans.push(RecordedSpan {
                    q0: slot_base,
                    queue_kind,
                    tag,
                });
                LITE_Q_FRAME[ring][qi].store(frame, Ordering::Release);
                is_first = true;
            }
        }
        if is_first {
            unsafe {
                cl.EndQuery(&ts.qh, D3D12_QUERY_TYPE_TIMESTAMP, slot_base);
            }
        }
        return if queue_kind == 2 {
            Some(GpuTsSpan {
                ring,
                q0: slot_base,
                queue_kind: 2,
                tag,
                from_osd: false,
            })
        } else {
            None
        };
    }
    let qh_ref = if queue_kind == 1 {
        ts.qh_copy.as_ref()?
    } else {
        &ts.qh
    };
    let q0 = {
        let mut b = ts.buckets.lock();
        let bk = &mut b[ring];
        if !ensure_bucket_for_frame(bk, frame) || bk.used + 2 > TS_SLOTS_PER_FRAME {
            return None;
        }
        let local = bk.used;
        bk.used += 2;
        (ring as u32) * TS_SLOTS_PER_FRAME + local
    };
    unsafe {
        cl.EndQuery(qh_ref, D3D12_QUERY_TYPE_TIMESTAMP, q0);
    }
    Some(GpuTsSpan {
        ring,
        q0,
        queue_kind,
        tag,
        from_osd: false,
    })
}

pub fn gpu_ts_end(cl: &ID3D12GraphicsCommandList, span: GpuTsSpan) {
    if span.from_osd {
        let Some(ts) = OSD_GPU_TS.get().and_then(|o| o.as_ref()) else {
            return;
        };
        unsafe {
            cl.EndQuery(&ts.qh, D3D12_QUERY_TYPE_TIMESTAMP, span.q0 + 1);
            cl.ResolveQueryData(
                &ts.qh,
                D3D12_QUERY_TYPE_TIMESTAMP,
                span.q0,
                2,
                &ts._rb,
                (span.q0 as u64) * 8,
            );
        }
        let mut b = ts.buckets.lock();
        b[span.ring].spans.push((span.q0, span.queue_kind));
        return;
    }
    let Some(ts) = gpu_ts() else { return };
    let qh_ref = if span.queue_kind == 1 {
        let Some(c) = ts.qh_copy.as_ref() else { return };
        c
    } else {
        &ts.qh
    };
    unsafe {
        cl.EndQuery(qh_ref, D3D12_QUERY_TYPE_TIMESTAMP, span.q0 + 1);
        cl.ResolveQueryData(
            qh_ref,
            D3D12_QUERY_TYPE_TIMESTAMP,
            span.q0,
            2,
            &ts.rb,
            (span.q0 as u64) * 8,
        );
    }
    if lite_mode() {
        return;
    }
    let mut b = ts.buckets.lock();
    let bk = &mut b[span.ring];
    bk.spans.push(RecordedSpan {
        q0: span.q0,
        queue_kind: span.queue_kind,
        tag: span.tag,
    });
    if span.tag == GPU_TAG_NATIVE_PRESENT_BLIT {
        bk.pass_spans.push(RecordedPassSpan {
            ring: span.ring,
            q0: span.q0,
            queue_kind: span.queue_kind,
            payload: PassPayload::Special {
                op: SpecialGpuOp::PresentSwapChainBlit,
                cnt: 1,
            },
        });
    }
}

#[inline]
fn close_open_pass(cl: &ID3D12GraphicsCommandList, ts: &GpuTsState, st: &mut ClPassState) {
    if let Some(open) = st.open.take() {
        unsafe {
            cl.EndQuery(&ts.qh, D3D12_QUERY_TYPE_TIMESTAMP, open.q0 + 1);
        }
        st.spans.push(open);
    }
}

fn alloc_pass_pair(ts: &GpuTsState, st: &mut ClPassState) -> Option<(usize, u32)> {
    let frame = active_building_frame();
    let want_ring = (frame as usize) & (TS_RING_FRAMES - 1);
    if st.cur_used + 2 <= st.cur_cap && st.cur_ring == want_ring {
        let q0 = st.cur_base + st.cur_used;
        st.cur_used += 2;
        return Some((st.cur_ring, q0));
    }
    if st.cur_used > 0 {
        st.chunks.push((st.cur_ring, st.cur_base, st.cur_used));
        st.cur_used = 0;
        st.cur_cap = 0;
    }
    let mut b = ts.buckets.lock();
    let bk = &mut b[want_ring];
    if !ensure_bucket_for_frame(bk, frame) {
        return None;
    }
    let rem = TS_SLOTS_PER_FRAME.saturating_sub(bk.used) & !1;
    if rem < 2 {
        drop(b);
        ts.totals.lock().dropped_slots += 2;
        return None;
    }
    let grab = rem.min(TS_CHUNK_SLOTS);
    let base = (want_ring as u32) * TS_SLOTS_PER_FRAME + bk.used;
    bk.used += grab;
    st.cur_ring = want_ring;
    st.cur_base = base;
    st.cur_cap = grab;
    st.cur_used = 2;
    Some((want_ring, base))
}

fn start_pass_span(
    cl: &ID3D12GraphicsCommandList,
    ts: &GpuTsState,
    st: &mut ClPassState,
    payload: PassPayload,
) -> bool {
    close_open_pass(cl, ts, st);
    let Some((ring, q0)) = alloc_pass_pair(ts, st) else {
        return false;
    };
    unsafe {
        cl.EndQuery(&ts.qh, D3D12_QUERY_TYPE_TIMESTAMP, q0);
    }
    st.open = Some(RecordedPassSpan {
        ring,
        q0,
        queue_kind: st.queue_kind,
        payload,
    });
    true
}

pub fn pass_ts_on_cl_close(cl: &ID3D12GraphicsCommandList, st: &mut ClPassState) {
    let Some(ts) = gpu_ts() else {
        st.reset_fast();
        return;
    };
    close_open_pass(cl, ts, st);
    if st.cur_used > 0 {
        st.chunks.push((st.cur_ring, st.cur_base, st.cur_used));
        st.cur_used = 0;
        st.cur_cap = 0;
    }
    for &(_ring, base, used) in &st.chunks {
        if used > 0 {
            unsafe {
                cl.ResolveQueryData(
                    &ts.qh,
                    D3D12_QUERY_TYPE_TIMESTAMP,
                    base,
                    used,
                    &ts.rb,
                    (base as u64) * 8,
                );
            }
        }
    }
    st.chunks.clear();
    if !st.spans.is_empty() {
        let mut b = ts.buckets.lock();
        for sp in st.spans.drain(..) {
            if sp.ring < TS_RING_FRAMES {
                b[sp.ring].pass_spans.push(sp);
            }
        }
    }
    st.saw_rtas_on_cl = false;
}

pub fn pass_ts_on_set_rtvs(
    cl: &ID3D12GraphicsCommandList,
    st: &mut ClPassState,
    rtv_cnt: u8,
    has_dsv: bool,
    viewport: &D3D12_VIEWPORT,
) {
    let Some(ts) = gpu_ts() else { return };
    close_open_pass(cl, ts, st);
    st.rtv_cnt = rtv_cnt;
    st.target_viewport = (viewport.Width as u16, viewport.Height as u16);
    st.has_dsv = has_dsv;
    st.rt_epoch = st.rt_epoch.wrapping_add(1);
}

pub fn pass_ts_begin_special(
    cl: &ID3D12GraphicsCommandList,
    st: &mut ClPassState,
    op: SpecialGpuOp,
) -> bool {
    let Some(ts) = gpu_ts() else { return false };
    start_pass_span(cl, ts, st, PassPayload::Special { op, cnt: 1 })
}

pub fn pass_ts_end_special(cl: &ID3D12GraphicsCommandList, st: &mut ClPassState) {
    let Some(ts) = gpu_ts() else { return };
    close_open_pass(cl, ts, st);
}

pub fn pass_ts_before_clear(cl: &ID3D12GraphicsCommandList, st: &mut ClPassState) {
    let Some(ts) = gpu_ts() else { return };
    if let Some(ref mut open) = st.open {
        if let PassPayload::Special {
            op: SpecialGpuOp::ClearTargets,
            ref mut cnt,
        } = open.payload
        {
            *cnt = cnt.saturating_add(1);
            return;
        }
    }
    let _ = start_pass_span(
        cl,
        ts,
        st,
        PassPayload::Special {
            op: SpecialGpuOp::ClearTargets,
            cnt: 1,
        },
    );
}

pub fn pass_ts_before_copy(
    cl: &ID3D12GraphicsCommandList,
    st: &mut ClPassState,
    is_small_buf_8_16: bool,
) {
    let Some(ts) = gpu_ts() else { return };
    if is_small_buf_8_16 && st.saw_rtas_on_cl {
        if let Some(ref mut open) = st.open {
            if let PassPayload::RtasSingleRow {
                row: RtasRow::PostbuildQuery,
                ref mut cnt,
            } = open.payload
            {
                *cnt = cnt.saturating_add(1);
                return;
            }
        }
        let _ = start_pass_span(
            cl,
            ts,
            st,
            PassPayload::RtasSingleRow {
                row: RtasRow::PostbuildQuery,
                cnt: 1,
            },
        );
        return;
    }
    if let Some(ref mut open) = st.open {
        if let PassPayload::Special {
            op: SpecialGpuOp::GameCopy,
            ref mut cnt,
        } = open.payload
        {
            *cnt = cnt.saturating_add(1);
            return;
        }
    }
    let _ = start_pass_span(
        cl,
        ts,
        st,
        PassPayload::Special {
            op: SpecialGpuOp::GameCopy,
            cnt: 1,
        },
    );
}

#[inline]
fn extract_gfx_primary_key(prog_hash: u64) -> (u8, [u8; 16]) {
    if prog_hash == 0 {
        return (0xFF, [0u8; 16]);
    }
    let mut k = [0u8; 16];
    k[0..8].copy_from_slice(&prog_hash.to_le_bytes());
    (0, k)
}

static PROF_SPLIT_GFX_PSO: OnceLock<bool> = OnceLock::new();

#[inline]
fn split_gfx_pso_enabled() -> bool {
    *PROF_SPLIT_GFX_PSO
        .get_or_init(|| std::env::var("GTA6_PROF_SPLIT_GFX_PSO").is_ok_and(|v| v.trim() == "1"))
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ProfReadbackKey {
    site: &'static str,
    w: u32,
    h: u32,
    fmt: u32,
    bytes: u64,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ProfImgMapKey {
    caller_chain: String,
    w: u32,
    h: u32,
    fmt: u32,
    subres: u32,
    bytes: u64,
    copy_compat: bool,
}

static PROF_READBACK_CENSUS: OnceLock<Mutex<FxHashMap<ProfReadbackKey, (u64, u64)>>> =
    OnceLock::new();
static PROF_IMG_MAP_CENSUS: OnceLock<Mutex<FxHashMap<ProfImgMapKey, (u64, u64)>>> =
    OnceLock::new();

pub fn note_prof_readback(site: &'static str, w: u32, h: u32, fmt: u32, bytes: u64) {
    if !in_window() {
        return;
    }
    let m = PROF_READBACK_CENSUS.get_or_init(|| Mutex::new(FxHashMap::default()));
    let mut g = m.lock();
    let e = g
        .entry(ProfReadbackKey {
            site,
            w,
            h,
            fmt,
            bytes,
        })
        .or_insert((0, 0));
    e.0 += 1;
    e.1 += bytes;
}

pub fn note_prof_img_map(
    w: u32,
    h: u32,
    fmt: u32,
    subres: u32,
    bytes: u64,
    copy_compat: bool,
) {
    if !in_window() {
        return;
    }
    let (_, _, chain) = unwind_current_ia_caller();
    let key = ProfImgMapKey {
        caller_chain: if chain.is_empty() {
            "<no-exe-chain>".to_string()
        } else {
            chain
        },
        w,
        h,
        fmt,
        subres,
        bytes,
        copy_compat,
    };
    let m = PROF_IMG_MAP_CENSUS.get_or_init(|| Mutex::new(FxHashMap::default()));
    let mut g = m.lock();
    let e = g.entry(key).or_insert((0, 0));
    e.0 += 1;
    e.1 += bytes;
}

pub fn pass_ts_before_gfx(
    cl: &ID3D12GraphicsCommandList,
    st: &mut ClPassState,
    prog_hash: u64,
    is_mesh: bool,
) {
    let Some(ts) = gpu_ts() else { return };
    let split_pso = split_gfx_pso_enabled() || prof_per_pso_enabled();
    let (stage, primary_key) = extract_gfx_primary_key(prog_hash);
    if let Some(ref mut open) = st.open {
        if let PassPayload::GfxPass {
            rt_epoch,
            primary_key: open_key,
            ref mut draws,
            ref mut mesh_draws,
            ..
        } = open.payload
        {
            if rt_epoch == st.rt_epoch && (!split_pso || open_key == primary_key) {
                if is_mesh {
                    *mesh_draws = mesh_draws.saturating_add(1);
                } else {
                    *draws = draws.saturating_add(1);
                }
                return;
            }
        }
    }
    let _ = start_pass_span(
        cl,
        ts,
        st,
        PassPayload::GfxPass {
            rt_epoch: st.rt_epoch,
            rtv_cnt: st.rtv_cnt,
            has_dsv: st.has_dsv,
            vp_w: st.target_viewport.0,
            vp_h: st.target_viewport.1,
            stage,
            primary_key,
            draws: u16::from(!is_mesh),
            mesh_draws: u16::from(is_mesh),
        },
    );
}

pub fn pass_ts_before_compute(
    cl: &ID3D12GraphicsCommandList,
    st: &mut ClPassState,
    cs_key: &[u8; 16],
    is_rt: bool,
    is_indirect: bool,
    dx: u32,
    dy: u32,
    dz: u32,
) -> bool {
    let Some(ts) = gpu_ts() else { return false };
    if is_rt {
        close_open_pass(cl, ts, st);
        let Some((ring, q0)) = alloc_pass_pair(ts, st) else {
            return false;
        };
        let rec_seq = {
            let mut b = ts.buckets.lock();
            let bk = &mut b[ring];
            bk.gi_seq = bk.gi_seq.saturating_add(1);
            bk.gi_seq
        };
        unsafe {
            cl.EndQuery(&ts.qh, D3D12_QUERY_TYPE_TIMESTAMP, q0);
        }
        st.open = Some(RecordedPassSpan {
            ring,
            q0,
            queue_kind: st.queue_kind,
            payload: PassPayload::GiDispatch {
                rec_seq,
                is_indirect,
                gx: dx,
                gy: dy.min(u16::MAX as u32) as u16,
                gz: dz.min(u16::MAX as u32) as u16,
                cs_key: *cs_key,
            },
        });
        return true;
    }

    if let Some(ref mut open) = st.open {
        if let PassPayload::ComputeCs {
            cs_key: ref prev_key,
            ref mut cnt,
        } = open.payload
        {
            if prev_key == cs_key {
                *cnt = cnt.saturating_add(1);
                return false;
            }
        }
    }
    let _ = start_pass_span(
        cl,
        ts,
        st,
        PassPayload::ComputeCs {
            cs_key: *cs_key,
            cnt: 1,
        },
    );
    false
}

pub fn pass_ts_after_gi_dispatch(cl: &ID3D12GraphicsCommandList, st: &mut ClPassState) {
    let Some(ts) = gpu_ts() else { return };
    close_open_pass(cl, ts, st);
}

fn unwind_and_inspect_rtas(queue_kind: u8) -> RtasBatchDetail {
    let mut detail = RtasBatchDetail {
        row_items: [0; RTAS_ROW_COUNT],
        row_weight: [0; RTAS_ROW_COUNT],
        postbuild_cnt: 0,
        homogeneous: true,
        sites: Vec::with_capacity(2),
    };
    let mut ctx = Context64::new_ctrl_int();
    unsafe { RtlCaptureContext((&mut ctx as *mut Context64).cast()) };
    let exe_lo = big0::exe_base() as u64;
    let exe_hi = exe_lo.saturating_add(0x1000_0000);
    let Some((stack_lo, stack_hi)) = committed_stack_bounds(ctx.rsp()) else {
        return detail;
    };

    let mut leaf_rva = 0u32;
    let mut caller1_rva = 0u32;
    let mut caller2_rva = 0u32;
    let mut is_copy = false;
    let mut num_descs = 0u32;
    let mut descs_ptr = 0u64;
    let mut exe_frames_seen = 0u32;
    let mut saw_raw_pop = false;

    for step in 0..14 {
        let mut rip = ctx.rip();
        if rip < 0x10000 {
            break;
        }
        if step >= 1 && rip >= exe_lo && rip < exe_hi {
            let ret_rva = (rip - exe_lo) as u32;
            if exe_frames_seen == 0 {
                if (0x00fe_4fec..=0x00fe_4ff6).contains(&ret_rva) {
                    leaf_rva = 0x00fe_4fec;
                    num_descs = ctx.gpr(3) as u32;
                    descs_ptr = ctx.gpr(12);
                } else if (0x00fe_5221..=0x00fe_5227).contains(&ret_rva) {
                    leaf_rva = 0x00fe_5221;
                    num_descs = 16;
                    descs_ptr = ctx.gpr(12);
                } else if (0x00fe_5352..=0x00fe_535c).contains(&ret_rva) {
                    leaf_rva = 0x00fe_5352;
                    num_descs = ctx.gpr(3) as u32;
                    descs_ptr = ctx.gpr(12);
                } else if (0x00fe_5500..=0x00fe_550a).contains(&ret_rva) {
                    leaf_rva = 0x00fe_5500;
                    let r15 = ctx.gpr(15) as u32;
                    num_descs = if r15 > 0 { ((r15 - 1) & 0xF) + 1 } else { 0 };
                    descs_ptr = ctx.gpr(12);
                } else if (0x0249_02ac..=0x0249_02b6).contains(&ret_rva) {
                    leaf_rva = 0x0249_02ac;
                    num_descs = ctx.gpr(3) as u32;
                    descs_ptr = ctx.gpr(12);
                } else if (0x0249_04e1..=0x0249_04e7).contains(&ret_rva) {
                    leaf_rva = 0x0249_04e1;
                    num_descs = 16;
                    descs_ptr = ctx.gpr(12);
                } else if (0x0249_0612..=0x0249_061c).contains(&ret_rva) {
                    leaf_rva = 0x0249_0612;
                    num_descs = ctx.gpr(3) as u32;
                    descs_ptr = ctx.gpr(12);
                } else if (0x0249_07c0..=0x0249_07ca).contains(&ret_rva) {
                    leaf_rva = 0x0249_07c0;
                    let r15 = ctx.gpr(15) as u32;
                    num_descs = if r15 > 0 { ((r15 - 1) & 0xF) + 1 } else { 0 };
                    descs_ptr = ctx.gpr(12);
                } else if (0x00bd_9709..=0x00bd_9713).contains(&ret_rva) {
                    leaf_rva = 0x00bd_9709;
                    is_copy = true;
                    num_descs = 1;
                } else if (0x0249_0959..=0x0249_0963).contains(&ret_rva) {
                    leaf_rva = 0x0249_0959;
                    is_copy = true;
                    num_descs = 1;
                } else {
                    leaf_rva = ret_rva;
                }
            } else if exe_frames_seen == 1 {
                caller1_rva = ret_rva;
            } else if exe_frames_seen == 2 {
                caller2_rva = ret_rva;
                break;
            }
            exe_frames_seen += 1;
        }
        let mut img_base = 0u64;
        let f_entry = unsafe { RtlLookupFunctionEntry(rip, &mut img_base, std::ptr::null_mut()) };
        let old_rsp = ctx.rsp();
        match unsafe {
            precheck_unwind_step(
                &mut ctx,
                &mut rip,
                img_base,
                f_entry,
                stack_lo,
                stack_hi,
                saw_raw_pop,
            )
        } {
            None => break,
            Some(false) => {
                if f_entry.is_null() {
                    saw_raw_pop = true;
                }
            }
            Some(true) => {
                let mut hdata: *mut c_void = std::ptr::null_mut();
                let mut est_frame = 0u64;
                unsafe {
                    RtlVirtualUnwind(
                        0,
                        img_base,
                        rip,
                        f_entry,
                        (&mut ctx as *mut Context64).cast(),
                        &mut hdata,
                        &mut est_frame,
                        std::ptr::null_mut(),
                    );
                }
                if ctx.rsp() < old_rsp || ctx.rsp() > stack_hi {
                    break;
                }
            }
        }
    }

    if is_copy {
        detail.row_items[RtasRow::Compaction as usize] = 1;
        detail.row_weight[RtasRow::Compaction as usize] = 1;
        let sk = RtasSiteKey {
            leaf_rva,
            caller1_rva,
            caller2_rva,
            queue_kind,
            is_copy: true,
            is_top: false,
            raw_flags: 0,
            has_postbuild: false,
            vb_kind: 0,
        };
        detail.sites.push((sk, 1, 0, 1, 1, 1, 0));
        return detail;
    }

    let desc_bytes =
        std::mem::size_of::<D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC>() as u64;
    if num_descs == 0
        || descs_ptr < stack_lo
        || descs_ptr.saturating_add(desc_bytes + 16) > stack_hi
        || (descs_ptr & 7) != 0
    {
        return detail;
    }

    let bd = unsafe { &*(descs_ptr as *const D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC) };
    let num_postbuild_info_descs = unsafe { *((descs_ptr + 0x30) as *const u32) };
    let p_postbuild_info_descs = unsafe {
        *((descs_ptr + 0x38)
            as *const *const D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC)
    };
    let mut first_row: Option<RtasRow> = None;
    for _ in 0..1 {
        if bd.DestAccelerationStructureData == 0 || bd.ScratchAccelerationStructureData == 0 {
            continue;
        }
        let is_top = bd.Inputs.Type == D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL;
        let is_bot = bd.Inputs.Type == D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL;
        if !is_top && !is_bot {
            continue;
        }
        let raw_flags = (bd.Inputs.Flags.0 & 0x3F) as u8;
        let is_update = (raw_flags & 0x20) != 0;
        let has_pb = num_postbuild_info_descs > 0 && !p_postbuild_info_descs.is_null();
        let pb_cnt = if has_pb {
            num_postbuild_info_descs.min(16) as u16
        } else {
            0
        };
        detail.postbuild_cnt = detail.postbuild_cnt.saturating_add(pb_cnt);

        let n_geoms = bd.Inputs.NumDescs;
        let mut tris = 0u64;
        let mut vb_kind = 0u8;
        if is_bot && n_geoms > 0 {
            let max_g = (n_geoms as usize).min(128);
            for gi in 0..max_g {
                let gd_opt: Option<D3D12_RAYTRACING_GEOMETRY_DESC> =
                    if bd.Inputs.DescsLayout == D3D12_ELEMENTS_LAYOUT_ARRAY_OF_POINTERS {
                        let pp = unsafe { bd.Inputs.Anonymous.ppGeometryDescs };
                        if (pp as usize) >= 0x10000 {
                            let gp = unsafe { *pp.add(gi) };
                            if (gp as usize) >= 0x10000 {
                                Some(unsafe { std::ptr::read_unaligned(gp) })
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        let p = unsafe { bd.Inputs.Anonymous.pGeometryDescs };
                        if (p as usize) >= 0x10000 {
                            Some(unsafe { std::ptr::read_unaligned(p.add(gi)) })
                        } else {
                            None
                        }
                    };
                if let Some(gd) = gd_opt {
                    if gd.Type == D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
                        let tri = unsafe { &gd.Anonymous.Triangles };
                        let t_cnt = if tri.IndexFormat.0 != 0 && tri.IndexCount >= 3 {
                            (tri.IndexCount / 3) as u64
                        } else {
                            (tri.VertexCount / 3) as u64
                        };
                        tris = tris.saturating_add(t_cnt);
                        if gi == 0 && tri.VertexBuffer.StartAddress >= 0x10000 {
                            let vva = tri.VertexBuffer.StartAddress;
                            vb_kind = if let Some((true, tag, _, _)) = crate::big0::diag_ia_branch(vva)
                            {
                                let _ = tag;
                                3
                            } else if let Some((true, tag, _, _, _)) =
                                crate::buffer::diag_ia_branch(vva, false)
                            {
                                if tag == "reg_gpu" { 1 } else { 2 }
                            } else {
                                4
                            };
                        }
                    }
                }
            }
        }

        // True dynamic vs static BLAS classification: static world BLASes often carry
        // `PREFER_FAST_BUILD (0x8) | ALLOW_COMPACTION (0x2)` without `ALLOW_UPDATE (0x1)` /
        // `PERFORM_UPDATE (0x20)`.
        let is_dynamic_blas = !is_top && ((raw_flags & 0x21) != 0);
        let row = if is_top {
            if is_update {
                RtasRow::TlasUpdate
            } else {
                RtasRow::TlasFull
            }
        } else if is_dynamic_blas {
            if is_update {
                RtasRow::BlasDynamicUpdate
            } else {
                RtasRow::BlasDynamicFull
            }
        } else if is_update {
            RtasRow::BlasStaticUpdate
        } else {
            RtasRow::BlasStaticFull
        };

        if let Some(prev_r) = first_row {
            if prev_r != row {
                detail.homogeneous = false;
            }
        } else {
            first_row = Some(row);
        }

        let ridx = row as usize;
        detail.row_items[ridx] = detail.row_items[ridx].saturating_add(1);
        let w = if is_top {
            n_geoms.max(1)
        } else {
            (tris as u32).max(n_geoms).max(1)
        };
        detail.row_weight[ridx] = detail.row_weight[ridx].saturating_add(w);

        let sk = RtasSiteKey {
            leaf_rva,
            caller1_rva,
            caller2_rva,
            queue_kind,
            is_copy: false,
            is_top,
            raw_flags,
            has_postbuild: has_pb,
            vb_kind,
        };
        if let Some(existing) = detail.sites.iter_mut().find(|e| e.0 == sk) {
            existing.1 = existing.1.saturating_add(1);
            existing.2 = existing.2.saturating_add(pb_cnt);
            existing.3 = existing.3.saturating_add(n_geoms);
            existing.4 = existing.4.min(n_geoms);
            existing.5 = existing.5.max(n_geoms);
            existing.6 = existing.6.saturating_add(tris);
        } else {
            detail
                .sites
                .push((sk, 1, pb_cnt, n_geoms, n_geoms, n_geoms, tris));
        }
    }
    detail
}

/// Coalesces consecutive barrier-free RTAS builds on the same CL into ONE open `RtasBatch`
/// timestamp span, eliminating ~70-100/f per-BLAS `EndQuery` EOP drains in `PROF=1`.
pub fn pass_ts_before_rtas(cl: &ID3D12GraphicsCommandList, st: &mut ClPassState) {
    let Some(ts) = gpu_ts() else { return };
    st.saw_rtas_on_cl = true;
    let detail = unwind_and_inspect_rtas(st.queue_kind);
    if let Some(ref open) = st.open
        && let PassPayload::RtasBatch { meta_idx } = open.payload
        && open.ring < TS_RING_FRAMES
    {
        let mut b = ts.buckets.lock();
        if let Some(dst) = b[open.ring].rtas_batches.get_mut(meta_idx as usize) {
            let mut prev_row: Option<usize> = None;
            for (r, &c) in dst.row_items.iter().enumerate() {
                if c > 0 {
                    if prev_row.is_some() {
                        dst.homogeneous = false;
                    }
                    prev_row = Some(r);
                }
            }
            for r in 0..RTAS_ROW_COUNT {
                if detail.row_items[r] > 0 {
                    if prev_row.is_some_and(|pr| pr != r) {
                        dst.homogeneous = false;
                    }
                    prev_row = Some(r);
                    dst.row_items[r] = dst.row_items[r].saturating_add(detail.row_items[r]);
                    dst.row_weight[r] = dst.row_weight[r].saturating_add(detail.row_weight[r]);
                }
            }
            dst.postbuild_cnt = dst.postbuild_cnt.saturating_add(detail.postbuild_cnt);
            if !detail.homogeneous {
                dst.homogeneous = false;
            }
            for (sk, cnt, pb, tot_g, min_g, max_g, tris) in detail.sites {
                if let Some(ex) = dst.sites.iter_mut().find(|e| e.0 == sk) {
                    ex.1 = ex.1.saturating_add(cnt);
                    ex.2 = ex.2.saturating_add(pb);
                    ex.3 = ex.3.saturating_add(tot_g);
                    ex.4 = ex.4.min(min_g);
                    ex.5 = ex.5.max(max_g);
                    ex.6 = ex.6.saturating_add(tris);
                } else {
                    dst.sites.push((sk, cnt, pb, tot_g, min_g, max_g, tris));
                }
            }
            return;
        }
    }
    close_open_pass(cl, ts, st);
    let Some((ring, q0)) = alloc_pass_pair(ts, st) else {
        return;
    };
    let meta_idx = {
        let mut b = ts.buckets.lock();
        let bk = &mut b[ring];
        let idx = bk.rtas_batches.len() as u32;
        bk.rtas_batches.push(detail);
        idx
    };
    unsafe {
        cl.EndQuery(&ts.qh, D3D12_QUERY_TYPE_TIMESTAMP, q0);
    }
    st.open = Some(RecordedPassSpan {
        ring,
        q0,
        queue_kind: st.queue_kind,
        payload: PassPayload::RtasBatch { meta_idx },
    });
}

/// Closes an open coalesced `RtasBatch` pass span when a barrier separates e.g. BLAS vs TLAS builds.
#[inline]
pub fn pass_ts_on_barrier_if_rtas(cl: &ID3D12GraphicsCommandList, st: &mut ClPassState) {
    if matches!(
        st.open,
        Some(RecordedPassSpan {
            payload: PassPayload::RtasBatch { .. },
            ..
        })
    ) {
        if let Some(ts) = gpu_ts() {
            close_open_pass(cl, ts, st);
        }
    }
}

fn merge_union_ns(intervals: &mut [(f64, f64)]) -> f64 {
    if intervals.is_empty() {
        return 0.0;
    }
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut total = 0.0f64;
    let (mut cs, mut ce) = intervals[0];
    for &(s, e) in &intervals[1..] {
        if s <= ce {
            if e > ce {
                ce = e;
            }
        } else {
            total += ce - cs;
            cs = s;
            ce = e;
        }
    }
    total + (ce - cs)
}

fn seal_and_harvest_gpu_ts(cur_frame: u64, flush_all: bool) {
    let Some(ts) = gpu_ts() else { return };
    seal_and_harvest_gpu_ts_with(ts, cur_frame, flush_all);
}

fn seal_and_harvest_gpu_ts_with(ts: &'static GpuTsState, cur_frame: u64, flush_all: bool) {
    let seal_upto = if flush_all {
        cur_frame
    } else {
        cur_frame.saturating_sub(1)
    };
    {
        let mut b = ts.buckets.lock();
        for bk in b.iter_mut() {
            if bk.frame > 0
                && bk.frame <= seal_upto
                && !bk.sealed
                && (!bk.spans.is_empty() || !bk.pass_spans.is_empty())
            {
                bk.fvs = safety::capture_all_queue_fvs();
                bk.sealed = true;
            }
        }
    }
    for r in 0..TS_RING_FRAMES {
        let ready_bundle = {
            let mut b = ts.buckets.lock();
            let bk = &mut b[r];
            let age_ok = flush_all || bk.frame + 3 <= cur_frame;
            if bk.sealed && age_ok && safety::all_queues_completed(&bk.fvs) == Some(true) {
                bk.sealed = false;
                let bf = bk.frame;
                let s1 = std::mem::take(&mut bk.spans);
                let s2 = std::mem::take(&mut bk.pass_spans);
                let rb = std::mem::take(&mut bk.rtas_batches);
                Some((bf, s1, s2, rb))
            } else {
                None
            }
        };
        if let Some((bframe, spans, pass_spans, rtas_batches)) = ready_bundle {
            if spans.is_empty() && pass_spans.is_empty() {
                continue;
            }
            let mut tot = ts.totals.lock();
            tot.frames += 1;
            let audit_on = crate::diag_gpu_audit::enabled();
            let mut iv_d = Vec::with_capacity(spans.len().max(16));
            let mut iv_u = Vec::with_capacity(16);
            let mut iv_c = Vec::with_capacity(32);
            let mut iv_all = Vec::with_capacity(spans.len().max(16));
            let mut iv_d_tag = if audit_on { Vec::with_capacity(spans.len().max(16)) } else { Vec::new() };
            let mut iv_c_tag = if audit_on { Vec::with_capacity(32) } else { Vec::new() };
            for s in spans {
                let t0_raw = unsafe { *ts.rb_ptr.add(s.q0 as usize) };
                let t1_raw = unsafe { *ts.rb_ptr.add((s.q0 + 1) as usize) };
                if t0_raw == 0 || t1_raw < t0_raw {
                    continue;
                }
                let freq = match s.queue_kind {
                    1 => ts.freq_upload,
                    2 => ts.freq_compute,
                    _ => ts.freq_direct,
                };
                let t0 = (t0_raw as f64) * 1e9 / freq;
                let t1 = (t1_raw as f64) * 1e9 / freq;
                let dt = t1 - t0;
                if dt > 5e9 {
                    continue;
                }
                let ti = (s.tag as usize).min(GPU_TAG_COUNT - 1);
                tot.tag_ns[ti] += dt;
                tot.tag_cnt[ti] += 1;
                match s.queue_kind {
                    1 => iv_u.push((t0, t1)),
                    2 => {
                        iv_c.push((t0, t1));
                        if audit_on { iv_c_tag.push((t0, t1, s.q0, s.tag)); }
                    }
                    _ => {
                        iv_d.push((t0, t1));
                        if audit_on { iv_d_tag.push((t0, t1, s.q0, s.tag)); }
                    }
                }
                iv_all.push((t0, t1));
            }
            let span_ns = |iv: &[(f64, f64)]| -> f64 {
                if iv.is_empty() {
                    return 0.0;
                }
                let lo = iv.iter().map(|x| x.0).fold(f64::INFINITY, f64::min);
                let hi = iv.iter().map(|x| x.1).fold(f64::NEG_INFINITY, f64::max);
                (hi - lo).max(0.0)
            };
            let d_span = span_ns(&iv_d);
            let c_span = span_ns(&iv_c);
            let g_span = span_ns(&iv_all);
            let d_u = merge_union_ns(&mut iv_d);
            let u_u = merge_union_ns(&mut iv_u);
            let c_u = merge_union_ns(&mut iv_c);
            let g_u = merge_union_ns(&mut iv_all);
            if audit_on {
                crate::diag_gpu_audit::on_frame_harvested(
                    bframe,
                    &iv_d_tag,
                    &iv_c_tag,
                    d_u,
                    c_u,
                    g_u,
                    d_span,
                    g_span,
                );
            }
            tot.direct_union_ns += d_u;
            tot.upload_union_ns += u_u;
            tot.compute_union_ns += c_u;
            tot.global_union_ns += g_u;
            if OSD_GPU_TS_ON.load(Ordering::Relaxed) {
                crate::osd::record_gpu_busy_ms(bframe, g_u / 1e6);
            }

            let mut frame_rtas_ns = 0.0f64;
            let mut frame_gi_ns = 0.0f64;
            let mut f_rtas_row_ns = [0.0f64; RTAS_ROW_COUNT];
            let mut f_special_ns = [0.0f64; 6];
            let mut f_cs_ns: FxHashMap<CsRowKey, f64> = FxHashMap::default();
            let mut f_gfx_ns: FxHashMap<GfxRowKey, f64> = FxHashMap::default();
            let mut gi_in_frame: Vec<(u64, u32, u8, bool, u32, u16, u16, [u8; 16], f64)> =
                Vec::with_capacity(8);

            for ps in pass_spans {
                let t0_raw = unsafe { *ts.rb_ptr.add(ps.q0 as usize) };
                let t1_raw = unsafe { *ts.rb_ptr.add((ps.q0 + 1) as usize) };
                if t0_raw == 0 || t1_raw < t0_raw {
                    continue;
                }
                let freq = match ps.queue_kind {
                    1 => ts.freq_upload,
                    2 => ts.freq_compute,
                    _ => ts.freq_direct,
                };
                let dt = ((t1_raw - t0_raw) as f64) * 1e9 / freq;
                if dt > 5e9 {
                    continue;
                }
                match ps.payload {
                    PassPayload::RtasBatch { meta_idx } => {
                        frame_rtas_ns += dt;
                        if let Some(det) = rtas_batches.get(meta_idx as usize) {
                            if det.homogeneous {
                                tot.rtas_homog_batches += 1;
                            } else {
                                tot.rtas_mixed_batches += 1;
                            }
                            if det.postbuild_cnt > 0 {
                                tot.rtas_row_cnt[RtasRow::PostbuildQuery as usize] +=
                                    det.postbuild_cnt as u64;
                            }
                            let sum_w: u64 =
                                det.row_weight.iter().map(|&w| w as u64).sum::<u64>();
                            if sum_w > 0 {
                                for ridx in 0..RTAS_ROW_COUNT {
                                    let items = det.row_items[ridx] as u64;
                                    if items > 0 {
                                        let share =
                                            dt * (det.row_weight[ridx] as f64) / (sum_w as f64);
                                        tot.rtas_row_ns[ridx] += share;
                                        tot.rtas_row_cnt[ridx] += items;
                                        f_rtas_row_ns[ridx] += share;
                                    }
                                }
                            }
                            let site_w_sum: u64 = det
                                .sites
                                .iter()
                                .map(|s| s.6.max(s.3 as u64).max(1))
                                .sum::<u64>()
                                .max(1);
                            for &(sk, items, pb, s_geoms, min_g, max_g, s_tris) in &det.sites {
                                let sw = s_tris.max(s_geoms as u64).max(1);
                                let share = dt * (sw as f64) / (site_w_sum as f64);
                                let acc = tot.rtas_sites.entry(sk).or_insert_with(|| RtasSiteAcc {
                                    min_geoms: u32::MAX,
                                    ..Default::default()
                                });
                                acc.batches += 1;
                                acc.items += items as u64;
                                acc.postbuild_descs += pb as u64;
                                acc.total_geoms += s_geoms as u64;
                                acc.min_geoms = acc.min_geoms.min(min_g);
                                acc.max_geoms = acc.max_geoms.max(max_g);
                                acc.total_tris += s_tris;
                                acc.gpu_ns += share;
                            }
                        }
                    }
                    PassPayload::RtasSingleRow { row, cnt } => {
                        frame_rtas_ns += dt;
                        tot.rtas_row_ns[row as usize] += dt;
                        f_rtas_row_ns[row as usize] += dt;
                        // For PostbuildQuery readback copies, `cnt` was already counted via `det.postbuild_cnt`
                        // if inline, or if `rtas_row_cnt == 0` fall back to copy count; avoid double-counting queries!
                        if row != RtasRow::PostbuildQuery {
                            tot.rtas_row_cnt[row as usize] += cnt as u64;
                        }
                    }
                    PassPayload::GiDispatch {
                        rec_seq,
                        is_indirect,
                        gx,
                        gy,
                        gz,
                        cs_key,
                    } => {
                        frame_gi_ns += dt;
                        gi_in_frame.push((
                            t0_raw,
                            rec_seq,
                            ps.queue_kind,
                            is_indirect,
                            gx,
                            gy,
                            gz,
                            cs_key,
                            dt,
                        ));
                    }
                    PassPayload::ComputeCs { cs_key, cnt } => {
                        let ck = CsRowKey {
                            queue_kind: ps.queue_kind,
                            cs_key,
                        };
                        let e = tot.cs_rows.entry(ck).or_insert((0.0, 0));
                        e.0 += dt;
                        e.1 += cnt as u64;
                        *f_cs_ns.entry(ck).or_insert(0.0) += dt;
                    }
                    PassPayload::GfxPass {
                        rtv_cnt,
                        has_dsv,
                        vp_w,
                        vp_h,
                        stage,
                        primary_key,
                        draws,
                        mesh_draws,
                        ..
                    } => {
                        let gk = GfxRowKey {
                            rtv_cnt,
                            has_dsv,
                            vp_w,
                            vp_h,
                            stage,
                            primary_key,
                        };
                        let e = tot.gfx_rows.entry(gk).or_insert((0.0, 0, 0));
                        e.0 += dt;
                        e.1 += draws as u64;
                        e.2 += mesh_draws as u64;
                        *f_gfx_ns.entry(gk).or_insert(0.0) += dt;
                    }
                    PassPayload::Special { op, cnt } => {
                        let oi = (op as usize).min(5);
                        tot.special_ns[oi] += dt;
                        tot.special_cnt[oi] += cnt as u64;
                        f_special_ns[oi] += dt;
                    }
                }
            }

            // Sort GI dispatches in this frame by hardware start timestamp (tie-break by recording sequence)
            // so GI #1 .. GI #5 always get deterministic individual rows!
            gi_in_frame.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let mut f_gi_ns: FxHashMap<GiRowKey, f64> = FxHashMap::default();
            for (idx, &(_, _, qk, is_ind, gx, gy, gz, cs_key, dt)) in
                gi_in_frame.iter().enumerate()
            {
                let ord = (idx + 1) as u16;
                let gk = GiRowKey {
                    ordinal: ord,
                    queue_kind: qk,
                    is_indirect: is_ind,
                    gx,
                    gy,
                    gz,
                    cs_key,
                };
                let e = tot.gi_rows.entry(gk).or_insert((0.0, 0));
                e.0 += dt;
                e.1 += 1;
                *f_gi_ns.entry(gk).or_insert(0.0) += dt;
            }
            for ridx in 0..RTAS_ROW_COUNT {
                if f_rtas_row_ns[ridx] > 0.0 {
                    tot.rtas_row_fms[ridx].push((f_rtas_row_ns[ridx] / 1e6) as f32);
                }
            }
            for oi in 0..6 {
                if f_special_ns[oi] > 0.0 {
                    tot.special_fms[oi].push((f_special_ns[oi] / 1e6) as f32);
                }
            }
            for (gk, ns) in f_gi_ns {
                tot.gi_row_fms.entry(gk).or_default().push((ns / 1e6) as f32);
            }
            if !f_cs_ns.is_empty() {
                let mut f_cs_grp: FxHashMap<(u8, String), f64> = FxHashMap::default();
                for (ck, ns) in f_cs_ns {
                    let gname = classify_cs_group(crate::shaders::lookup_name(&ck.cs_key), &ck.cs_key);
                    *f_cs_grp.entry((ck.queue_kind, gname)).or_insert(0.0) += ns;
                }
                for (k, ns) in f_cs_grp {
                    tot.cs_group_fms.entry(k).or_default().push((ns / 1e6) as f32);
                }
            }
            if !f_gfx_ns.is_empty() {
                let mut f_gfx_grp: FxHashMap<String, f64> = FxHashMap::default();
                for (gk, ns) in f_gfx_ns {
                    let gname = classify_gfx_group(&gk, crate::shaders::lookup_name(&gk.primary_key));
                    *f_gfx_grp.entry(gname).or_insert(0.0) += ns;
                }
                for (k, ns) in f_gfx_grp {
                    tot.gfx_group_fms.entry(k).or_default().push((ns / 1e6) as f32);
                }
            }

            tot.per_frame_gpu.insert(
                bframe,
                FrameGpuSnap {
                    harvested: true,
                    global_union_ms: g_u / 1e6,
                    global_span_ms: g_span / 1e6,
                    direct_union_ms: d_u / 1e6,
                    direct_span_ms: d_span / 1e6,
                    compute_union_ms: c_u / 1e6,
                    compute_span_ms: c_span / 1e6,
                    upload_union_ms: u_u / 1e6,
                    rtas_gpu_ms: frame_rtas_ns / 1e6,
                    gi_gpu_ms: frame_gi_ns / 1e6,
                },
            );
        }
    }
}

// =============================================================================
// 3. 500 Hz Lock-Free `RtlVirtualUnwind` CPU Stack Sampler + `dbghelp.dll` PDB
// =============================================================================

#[repr(C, align(16))]
struct Context64 {
    raw: [u8; 1232],
}

impl Context64 {
    fn new_ctrl_int() -> Self {
        let mut c = Self { raw: [0u8; 1232] };
        c.write_u32(0x30, 0x0010_0003); // CONTEXT_AMD64 | CONTEXT_CONTROL | CONTEXT_INTEGER
        c
    }
    #[inline]
    fn read_u64(&self, off: usize) -> u64 {
        u64::from_le_bytes(self.raw[off..off + 8].try_into().unwrap())
    }
    #[inline]
    fn write_u64(&mut self, off: usize, v: u64) {
        self.raw[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }
    #[inline]
    fn write_u32(&mut self, off: usize, v: u32) {
        self.raw[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    #[inline]
    fn rip(&self) -> u64 {
        self.read_u64(0xF8)
    }
    #[inline]
    fn rsp(&self) -> u64 {
        self.read_u64(0x98)
    }
    #[inline]
    fn gpr(&self, reg_idx: u8) -> u64 {
        if reg_idx < 16 {
            self.read_u64(0x78 + (reg_idx as usize) * 8)
        } else {
            0
        }
    }
}

#[inline]
fn committed_stack_bounds(init_rsp: u64) -> Option<(u64, u64)> {
    if init_rsp < 0x10000 || (init_rsp & 7) != 0 { return None; }
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    let got = unsafe { VirtualQuery(init_rsp as *const c_void, &mut mbi, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) };
    if got == 0 || mbi.State != MEM_COMMIT { return None; }
    let (lo, hi) = (mbi.BaseAddress as u64, (mbi.BaseAddress as u64).saturating_add(mbi.RegionSize as u64));
    (init_rsp >= lo && init_rsp + 16 <= hi).then_some((lo, hi))
}

#[inline]
unsafe fn try_step_vzeroupper_epilogue(pc: u64, old_rsp: u64, stack_hi: u64) -> Option<(u64, u64)> {
    let b = unsafe { std::slice::from_raw_parts(pc as *const u8, 32) };
    let (mut i, mut d) = (0usize, 0u64);
    for _ in 0..12 {
        if i + 4 <= 32 && b[i..i + 4] == [0xC5, 0xF8, 0x77, 0xC3] {
            let sp = old_rsp.saturating_add(d);
            return (sp + 8 <= stack_hi).then(|| (unsafe { *(sp as *const u64) }, sp + 8));
        }
        if i + 4 <= 32 && b[i..i + 3] == [0x48, 0x83, 0xC4] { d = d.saturating_add(b[i + 3] as i8 as i64 as u64); i += 4; }
        else if i + 7 <= 32 && b[i..i + 3] == [0x48, 0x81, 0xC4] { d = d.saturating_add(i32::from_le_bytes([b[i + 3], b[i + 4], b[i + 5], b[i + 6]]) as i64 as u64); i += 7; }
        else if i < 32 && (0x58..=0x5F).contains(&b[i]) { d += 8; i += 1; }
        else if i + 2 <= 32 && (b[i] == 0x41 || b[i] == 0x49) && (0x58..=0x5F).contains(&b[i + 1]) { d += 8; i += 2; }
        else { break; }
    }
    None
}

#[inline]
unsafe fn unwind_codes_frame_bytes(codes: *const u16, count: usize) -> u64 {
    let (mut total, mut idx) = (0u64, 0usize);
    while idx < count {
        let raw = unsafe { *codes.add(idx) };
        let (op, info) = (((raw >> 8) & 0x0F) as u8, ((raw >> 12) & 0x0F) as u64);
        match op {
            0 => { total = total.saturating_add(8); idx += 1; }
            1 if info == 0 && idx + 1 < count => { total = total.saturating_add((unsafe { *codes.add(idx + 1) } as u64) * 8); idx += 2; }
            1 if info == 1 && idx + 2 < count => { total = total.saturating_add((unsafe { *codes.add(idx + 1) } as u64) | ((unsafe { *codes.add(idx + 2) } as u64) << 16)); idx += 3; }
            2 => { total = total.saturating_add(info * 8 + 8); idx += 1; }
            4 | 8 => idx += 2,
            5 | 9 => idx += 3,
            10 => { total = total.saturating_add(if info == 0 { 40 } else { 48 }); idx += 1; }
            _ => idx += 1,
        }
    }
    total
}

/// Guards `ntdll!RtlVirtualUnwind` against Clang/LLVM Xbox mid-function epilogues (`[add rsp;]
/// [pop ...]*; vzeroupper; ret`), out-of-stack `UNWIND_INFO` allocations, and stale frame pointers.
#[inline]
unsafe fn precheck_unwind_step(
    ctx: &mut Context64,
    rip: &mut u64,
    img_base: u64,
    f_entry: *const c_void,
    stack_lo: u64,
    stack_hi: u64,
    saw_raw_pop: bool,
) -> Option<bool> {
    let old_rsp = ctx.rsp();
    if old_rsp < stack_lo || old_rsp + 16 > stack_hi || (old_rsp & 7) != 0 {
        return None;
    }
    let pc = *rip;
    if !f_entry.is_null() && pc >= img_base && pc.saturating_sub(img_base) < 0x1000_0000 {
        if let Some((next_rip, next_rsp)) =
            unsafe { try_step_vzeroupper_epilogue(pc, old_rsp, stack_hi) }
        {
            ctx.write_u64(0xF8, next_rip);
            ctx.write_u64(0x98, next_rsp);
            return Some(false);
        }
    }
    if f_entry.is_null() {
        let next_rip = unsafe { *(old_rsp as *const u64) };
        ctx.write_u64(0xF8, next_rip);
        ctx.write_u64(0x98, old_rsp + 8);
        return Some(false);
    }
    // Validate `UNWIND_INFO` (including `UNW_FLAG_CHAININFO = 0x4` chains) against `[stack_lo..stack_hi]`!
    let mut cur_fe = f_entry as *const u32;
    let mut total_alloc = 0u64;
    for _ in 0..4 {
        let begin_rva = unsafe { *cur_fe };
        let unwind_rva = unsafe { *cur_fe.add(2) } & !1;
        if unwind_rva == 0 {
            break;
        }
        let uptr = (img_base + unwind_rva as u64) as *const u8;
        let ver_flags = unsafe { *uptr };
        let prolog_sz = unsafe { *uptr.add(1) } as u64;
        let code_cnt = unsafe { *uptr.add(2) } as usize;
        let frame_byte = unsafe { *uptr.add(3) };
        let frame_reg = frame_byte & 0x0F;
        let pc_off = pc.saturating_sub(img_base + begin_rva as u64);
        if frame_reg != 0 {
            if saw_raw_pop {
                return None;
            }
            if pc_off > 0 || prolog_sz == 0 {
                let fp_val = ctx.gpr(frame_reg);
                let frame_off = ((frame_byte >> 4) as u64) * 16;
                let est_rsp = fp_val.wrapping_sub(frame_off);
                if (fp_val & 7) != 0
                    || fp_val < stack_lo
                    || fp_val > stack_hi
                    || est_rsp < stack_lo
                    || est_rsp + 16 > stack_hi
                {
                    return None;
                }
            }
        } else if pc_off >= prolog_sz {
            total_alloc = total_alloc.saturating_add(unsafe {
                unwind_codes_frame_bytes(uptr.add(4) as *const u16, code_cnt)
            });
            if old_rsp.saturating_add(total_alloc).saturating_add(8) > stack_hi {
                return None;
            }
        }
        if ((ver_flags >> 3) & 0x04) == 0 {
            break;
        }
        let aligned_codes = (code_cnt + 1) & !1;
        cur_fe = unsafe { uptr.add(4 + aligned_codes * 2) as *const u32 };
    }
    let _ = rip;
    Some(true)
}

#[repr(C)]
struct ThreadEntry32 {
    dwSize: u32,
    cntUsage: u32,
    th32ThreadID: u32,
    th32OwnerProcessID: u32,
    tpBasePri: i32,
    tpDeltaPri: i32,
    dwFlags: u32,
}

#[repr(C)]
struct ModuleEntry32W {
    dwSize: u32,
    th32ModuleID: u32,
    th32ProcessID: u32,
    GlblcntUsage: u32,
    ProccntUsage: u32,
    modBaseAddr: *mut u8,
    modBaseSize: u32,
    hModule: *mut c_void,
    szModule: [u16; 256],
    szExePath: [u16; 260],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn RtlCaptureContext(ContextRecord: *mut c_void);
    fn GetThreadContext(hThread: HANDLE, lpContext: *mut c_void) -> i32;
    fn QueryThreadCycleTime(ThreadHandle: HANDLE, CycleTime: *mut u64) -> i32;
    fn RtlLookupFunctionEntry(
        ControlPc: u64,
        ImageBase: *mut u64,
        HistoryTable: *mut c_void,
    ) -> *const c_void;
    fn RtlVirtualUnwind(
        HandlerType: u32,
        ImageBase: u64,
        ControlPc: u64,
        FunctionEntry: *const c_void,
        ContextRecord: *mut c_void,
        HandlerData: *mut *mut c_void,
        EstablisherFrame: *mut u64,
        ContextPointers: *mut c_void,
    ) -> *mut c_void;
    fn CreateToolhelp32Snapshot(dwFlags: u32, th32ProcessID: u32) -> HANDLE;
    fn Thread32First(hSnapshot: HANDLE, lpte: *mut ThreadEntry32) -> i32;
    fn Thread32Next(hSnapshot: HANDLE, lpte: *mut ThreadEntry32) -> i32;
    fn Module32FirstW(hSnapshot: HANDLE, lpme: *mut ModuleEntry32W) -> i32;
    fn Module32NextW(hSnapshot: HANDLE, lpme: *mut ModuleEntry32W) -> i32;
}

const MAX_STACK_DEPTH: usize = 28;

#[derive(Clone)]
struct StackSample {
    frame: u64,
    tid: u32,
    is_present: bool,
    is_main: bool,
    delta_cycles: u64,
    depth: usize,
    frames: [u64; MAX_STACK_DEPTH],
}

static SAMPLES: OnceLock<Mutex<Vec<StackSample>>> = OnceLock::new();
static SAMPLER_STARTED: AtomicBool = AtomicBool::new(false);
static SAMPLER_STOP: AtomicBool = AtomicBool::new(false);

fn samples_store() -> &'static Mutex<Vec<StackSample>> {
    SAMPLES.get_or_init(|| Mutex::new(Vec::with_capacity(65536)))
}

#[inline]
fn thread_cycle_time(h: HANDLE) -> u64 {
    let mut c = 0u64;
    if unsafe { QueryThreadCycleTime(h, &mut c) } != 0 {
        c
    } else {
        0
    }
}

unsafe fn capture_thread_stack(
    h: HANDLE,
    out: &mut [u64; MAX_STACK_DEPTH],
    cached_bounds: &mut (u64, u64),
) -> usize {
    let prev = unsafe { SuspendThread(h) };
    if prev == u32::MAX {
        return 0;
    }
    let mut ctx = Context64::new_ctrl_int();
    let ok = unsafe { GetThreadContext(h, (&mut ctx as *mut Context64).cast()) } != 0;
    let mut depth = 0usize;
    if ok {
        let rsp = ctx.rsp();
        let bounds = if cached_bounds.1 > cached_bounds.0
            && rsp >= cached_bounds.0
            && rsp < cached_bounds.1
        {
            Some(*cached_bounds)
        } else if let Some(b) = committed_stack_bounds(rsp) {
            *cached_bounds = b;
            Some(b)
        } else {
            None
        };
        if let Some((stack_lo, stack_hi)) = bounds {
            let mut saw_raw_pop = false;
            for _ in 0..MAX_STACK_DEPTH {
                let mut rip = ctx.rip();
                if rip < 0x10000 {
                    break;
                }
                out[depth] = rip;
                depth += 1;
                let mut img_base = 0u64;
                let f_entry =
                    unsafe { RtlLookupFunctionEntry(rip, &mut img_base, std::ptr::null_mut()) };
                let old_rsp = ctx.rsp();
                match unsafe {
                    precheck_unwind_step(
                        &mut ctx,
                        &mut rip,
                        img_base,
                        f_entry,
                        stack_lo,
                        stack_hi,
                        saw_raw_pop,
                    )
                } {
                    None => break,
                    Some(false) => {
                        if f_entry.is_null() {
                            saw_raw_pop = true;
                        }
                    }
                    Some(true) => {
                        let mut hdata: *mut c_void = std::ptr::null_mut();
                        let mut est_frame = 0u64;
                        unsafe {
                            RtlVirtualUnwind(
                                0,
                                img_base,
                                rip,
                                f_entry,
                                (&mut ctx as *mut Context64).cast(),
                                &mut hdata,
                                &mut est_frame,
                                std::ptr::null_mut(),
                            );
                        }
                        if ctx.rsp() < old_rsp || ctx.rsp() > stack_hi {
                            break;
                        }
                    }
                }
            }
        }
    }
    unsafe { ResumeThread(h) };
    depth
}

pub fn unwind_current_ia_caller() -> (u64, u64, String) {
    let mut ctx = Context64::new_ctrl_int();
    unsafe { RtlCaptureContext((&mut ctx as *mut Context64).cast()) };
    let exe_lo = big0::exe_base() as u64;
    let exe_hi = exe_lo.saturating_add(0x1000_0000);
    let Some((stack_lo, stack_hi)) = committed_stack_bounds(ctx.rsp()) else {
        return (0, 0, String::new());
    };
    let mut flush_rdi = 0u64;
    let mut top_exe_rva = 0u64;
    let mut chain = Vec::with_capacity(12);
    let mut saw_raw_pop = false;
    for step in 0..16 {
        let mut rip = ctx.rip();
        if rip < 0x10000 {
            break;
        }
        if step >= 1 && rip >= exe_lo && rip < exe_hi {
            let rva = rip - exe_lo;
            if top_exe_rva == 0 && rva != 0x328be && rva != 0x32966 {
                top_exe_rva = rva;
            }
            if flush_rdi == 0 && (rva == 0x328be || rva == 0x32966) {
                flush_rdi = ctx.read_u64(0xB0);
            }
            chain.push(format!("exe+{rva:#x}"));
            if chain.len() >= 10 {
                break;
            }
        }
        let mut img_base = 0u64;
        let f_entry = unsafe { RtlLookupFunctionEntry(rip, &mut img_base, std::ptr::null_mut()) };
        let old_rsp = ctx.rsp();
        match unsafe {
            precheck_unwind_step(
                &mut ctx,
                &mut rip,
                img_base,
                f_entry,
                stack_lo,
                stack_hi,
                saw_raw_pop,
            )
        } {
            None => break,
            Some(false) => {
                if f_entry.is_null() {
                    saw_raw_pop = true;
                }
            }
            Some(true) => {
                let mut hdata: *mut c_void = std::ptr::null_mut();
                let mut est_frame = 0u64;
                unsafe {
                    RtlVirtualUnwind(
                        0,
                        img_base,
                        rip,
                        f_entry,
                        (&mut ctx as *mut Context64).cast(),
                        &mut hdata,
                        &mut est_frame,
                        std::ptr::null_mut(),
                    );
                }
                if ctx.rsp() < old_rsp || ctx.rsp() > stack_hi {
                    break;
                }
            }
        }
    }
    (flush_rdi, top_exe_rva, chain.join(" <- "))
}

fn enumerate_process_tids(my_tid: u32) -> Vec<u32> {
    let pid = unsafe { GetCurrentProcessId() };
    let snap = unsafe { CreateToolhelp32Snapshot(0x0000_0004, 0) };
    if snap.is_null() || snap as isize == -1 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(64);
    let mut te = ThreadEntry32 {
        dwSize: std::mem::size_of::<ThreadEntry32>() as u32,
        cntUsage: 0,
        th32ThreadID: 0,
        th32OwnerProcessID: 0,
        tpBasePri: 0,
        tpDeltaPri: 0,
        dwFlags: 0,
    };
    if unsafe { Thread32First(snap, &mut te) } != 0 {
        loop {
            if te.th32OwnerProcessID == pid && te.th32ThreadID != my_tid {
                out.push(te.th32ThreadID);
            }
            if unsafe { Thread32Next(snap, &mut te) } == 0 {
                break;
            }
        }
    }
    unsafe { CloseHandle(snap) };
    out
}

fn enumerate_loaded_modules() -> Vec<(String, u64, u32)> {
    let pid = unsafe { GetCurrentProcessId() };
    let snap = unsafe { CreateToolhelp32Snapshot(0x0000_0008 | 0x0000_0010, pid) };
    if snap.is_null() || snap as isize == -1 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(64);
    let mut me: ModuleEntry32W = unsafe { std::mem::zeroed() };
    me.dwSize = std::mem::size_of::<ModuleEntry32W>() as u32;
    if unsafe { Module32FirstW(snap, &mut me) } != 0 {
        loop {
            let len = me
                .szModule
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(me.szModule.len());
            let name = String::from_utf16_lossy(&me.szModule[..len]);
            out.push((name, me.modBaseAddr as u64, me.modBaseSize));
            if unsafe { Module32NextW(snap, &mut me) } == 0 {
                break;
            }
        }
    }
    unsafe { CloseHandle(snap) };
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

fn start_cpu_sampler_once() {
    if SAMPLER_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("gta6-prof-sampler".into())
        .spawn(|| {
            ensure_tsc_calibrated();
            type TimePeriodFn = unsafe extern "system" fn(u32) -> u32;
            let winmm_w: Vec<u16> = "winmm.dll\0".encode_utf16().collect();
            let winmm = unsafe { LoadLibraryW(winmm_w.as_ptr()) };
            let time_begin: Option<TimePeriodFn> = if !winmm.is_null() {
                unsafe {
                    GetProcAddress(winmm, b"timeBeginPeriod\0".as_ptr())
                        .map(|f| std::mem::transmute(f))
                }
            } else {
                None
            };
            let time_end: Option<TimePeriodFn> = if !winmm.is_null() {
                unsafe {
                    GetProcAddress(winmm, b"timeEndPeriod\0".as_ptr())
                        .map(|f| std::mem::transmute(f))
                }
            } else {
                None
            };
            if let Some(f) = time_begin {
                unsafe { f(1) };
            }

            let my_tid = unsafe { GetCurrentThreadId() };
            let mut handles: FxHashMap<u32, (HANDLE, u64, (u64, u64))> = FxHashMap::default();
            let mut local_buf: Vec<StackSample> = Vec::with_capacity(65536);
            let mut tick = 0u64;
            let sleep_ms = if lite_mode() { 20u64 } else { 2u64 };
            let cyc_thresh = if lite_mode() { 1_000_000u64 } else { 200_000u64 };
            let enum_mod = if lite_mode() { 40u64 } else { 200u64 };
            safety::log_line(&format!(
                "PROFILE: {} Hz CPU stack sampler STARTED (lite={}) at Frame #{} (present_tid={})",
                1000 / sleep_ms,
                lite_mode(),
                present::current_frame(),
                PRESENT_TID.load(Ordering::Relaxed)
            ));

            while !SAMPLER_STOP.load(Ordering::Acquire) {
                if !LITE_WINDOW.load(Ordering::Acquire) && WINDOW_DONE.load(Ordering::Acquire) {
                    break;
                }
                if tick % enum_mod == 0 {
                    for tid in enumerate_process_tids(my_tid) {
                        handles.entry(tid).or_insert_with(|| {
                            let h = unsafe {
                                OpenThread(
                                    THREAD_SUSPEND_RESUME
                                        | THREAD_GET_CONTEXT
                                        | THREAD_QUERY_INFORMATION,
                                    0,
                                    tid,
                                )
                            };
                            let c0 = if !h.is_null() { thread_cycle_time(h) } else { 0 };
                            (h, c0, (0, 0))
                        });
                    }
                }
                let ptid = PRESENT_TID.load(Ordering::Relaxed);
                let mtid = MAIN_TID.load(Ordering::Relaxed);
                for (&tid, (h, prev_cyc, sbounds)) in handles.iter_mut() {
                    if h.is_null() {
                        continue;
                    }
                    let cur_cyc = thread_cycle_time(*h);
                    let delta = cur_cyc.saturating_sub(*prev_cyc);
                    *prev_cyc = cur_cyc;
                    let is_present = tid == ptid;
                    let is_main = mtid != 0 && tid == mtid;
                    if is_present || is_main || delta > cyc_thresh {
                        let mut frames = [0u64; MAX_STACK_DEPTH];
                        let s_frame = active_building_frame();
                        let depth = unsafe { capture_thread_stack(*h, &mut frames, sbounds) };
                        if depth > 0 {
                            local_buf.push(StackSample {
                                frame: s_frame,
                                tid,
                                is_present,
                                is_main,
                                delta_cycles: delta,
                                depth,
                                frames,
                            });
                        }
                    }
                }
                tick += 1;
                std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
            }

            for (_, (h, _, _)) in handles {
                if !h.is_null() {
                    unsafe { CloseHandle(h) };
                }
            }
            if let Some(f) = time_end {
                unsafe { f(1) };
            }
            let n = local_buf.len();
            samples_store().lock().extend(local_buf);
            safety::log_line(&format!(
                "PROFILE: {} Hz CPU stack sampler STOPPED at Frame #{} (samples={n})",
                1000 / sleep_ms,
                present::current_frame()
            ));
        });
}

// =============================================================================
// 4. PDB Symbol Resolution & 3-Way Category Attribution
// =============================================================================

#[derive(Clone)]
struct ResolvedSym {
    module: String,
    raw_func: String,
    file: String,
    line: u32,
    rva: u64,
    fn_start_rva: u64,
    symbol: String,
    kind: u8, // 0 = game, 1 = d3d12/driver, 2 = gta6_native/platform, 3 = os
}

fn simplify_rust_sym(raw: &str) -> String {
    if let Some(idx) = raw.rfind("::h") {
        if raw.len() - idx == 19 && raw[idx + 3..].chars().all(|c| c.is_ascii_hexdigit()) {
            return raw[..idx].to_string();
        }
    }
    raw.to_string()
}

fn is_bridge_copy_or_translate_sym(sym: &str) -> bool {
    const BRIDGE_HINTS: &[&str] = &[
        "flush_big0",
        "big0_arena_flip",
        "clwb_range",
        "reup",
        "flush_dirty_cooked",
        "on_dstorage_write",
        "stream_to_transient_ring",
        "stream_to_upload",
        "alloc_from_upload",
        "get_or_upload_root_srv",
        "get_or_upload_static_buf",
        "ensure_xmem_uav",
        "resolve_cbv_gpu_va",
        "alloc_bounded_root_srv",
        "set_heap_slot_stride",
        "copy_heap_slot_strides",
        "blit_depth_uav",
        "resolve_va",
        "resolve_res",
        "resolve_res_aligned",
        "va_to_cpu",
        "lookup_alias",
        "lookup_fast_slab_va",
        "lookup_fast_slab_res",
        "resolve_any_native_res",
        "dummy_zero_gpu_va",
        "VirtualQuery",
    ];
    BRIDGE_HINTS.iter().any(|h| sym.contains(h))
}

fn resolve_all_symbols(addrs: &[u64]) -> FxHashMap<u64, ResolvedSym> {
    #[repr(C)]
    struct SymbolInfoW {
        SizeOfStruct: u32,
        TypeIndex: u32,
        Reserved: [u64; 2],
        Index: u32,
        Size: u32,
        ModBase: u64,
        Flags: u32,
        Value: u64,
        Address: u64,
        Register: u32,
        Scope: u32,
        Tag: u32,
        NameLen: u32,
        MaxNameLen: u32,
        Name: [u16; 256],
    }

    #[repr(C)]
    struct ImagehlpLineW64 {
        SizeOfStruct: u32,
        Key: *mut c_void,
        LineNumber: u32,
        FileName: *const u16,
        Address: u64,
    }

    type SymSetOptionsFn = unsafe extern "system" fn(u32) -> u32;
    type SymInitializeWFn = unsafe extern "system" fn(HANDLE, *const u16, i32) -> i32;
    type SymFromAddrWFn =
        unsafe extern "system" fn(HANDLE, u64, *mut u64, *mut SymbolInfoW) -> i32;
    type SymGetLineFromAddrW64Fn =
        unsafe extern "system" fn(HANDLE, u64, *mut u32, *mut ImagehlpLineW64) -> i32;
    type SymCleanupFn = unsafe extern "system" fn(HANDLE) -> i32;

    let dbg_w: Vec<u16> = "dbghelp.dll\0".encode_utf16().collect();
    let dbg = unsafe { LoadLibraryW(dbg_w.as_ptr()) };
    let proc = unsafe { GetCurrentProcess() };
    let mut sym_from_addr: Option<SymFromAddrWFn> = None;
    let mut sym_get_line: Option<SymGetLineFromAddrW64Fn> = None;
    let mut sym_cleanup: Option<SymCleanupFn> = None;
    let mut dbg_inited = false;

    if !dbg.is_null() {
        unsafe {
            let set_opts: Option<SymSetOptionsFn> =
                GetProcAddress(dbg, b"SymSetOptions\0".as_ptr()).map(|f| std::mem::transmute(f));
            let init_w: Option<SymInitializeWFn> =
                GetProcAddress(dbg, b"SymInitializeW\0".as_ptr()).map(|f| std::mem::transmute(f));
            sym_from_addr =
                GetProcAddress(dbg, b"SymFromAddrW\0".as_ptr()).map(|f| std::mem::transmute(f));
            sym_get_line = GetProcAddress(dbg, b"SymGetLineFromAddrW64\0".as_ptr())
                .map(|f| std::mem::transmute(f));
            sym_cleanup =
                GetProcAddress(dbg, b"SymCleanup\0".as_ptr()).map(|f| std::mem::transmute(f));
            if let Some(f) = set_opts {
                f(0x0000_0002 | 0x0000_0004 | 0x0000_0010);
            }
            if let Some(f) = init_w {
                let search_path: Vec<u16> =
                    "target\\release;assets;build\0"
                        .encode_utf16()
                        .collect();
                if f(proc, search_path.as_ptr(), 1) != 0 {
                    dbg_inited = true;
                }
            }
        }
    }

    let mut map = FxHashMap::default();
    for &addr in addrs {
        if map.contains_key(&addr) {
            continue;
        }
        let mut hmod: *mut c_void = std::ptr::null_mut();
        let mut mod_name = String::from("<unknown>");
        let mut rva = addr;
        unsafe {
            if GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                    | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                addr as *const u16,
                &mut hmod,
            ) != 0
                && !hmod.is_null()
            {
                let base = hmod as u64;
                rva = addr.saturating_sub(base);
                let mut buf = [0u16; 260];
                let n = GetModuleFileNameW(hmod, buf.as_mut_ptr(), buf.len() as u32) as usize;
                if n > 0 {
                    let full = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
                    mod_name = full
                        .trim_end_matches('\0')
                        .rsplit(['\\', '/'])
                        .next()
                        .unwrap_or(&full)
                        .trim_end_matches('\0')
                        .to_string();
                }
            }
        }
        let ml = mod_name.to_ascii_lowercase();
        let kind = if ml == "snap.exe" || ml == "gta6pc.exe" || ml == "game_scarlett_master.exe" {
            0
        } else if ml == "snap_native.dll" || ml == "snap_platform.dll" {
            2
        } else if ml.contains("d3d12")
            || ml.contains("dxgi")
            || ml.contains("amdxc")
            || ml.contains("atidxx")
            || ml.contains("nvwgf")
            || ml.contains("nvgpucomp")
            || ml.contains("nvldumdx")
            || ml.contains("igd12")
        {
            1
        } else {
            3
        };
        let mut sym_name = format!("{mod_name}+{rva:#x}");
        let mut raw_func = String::new();
        let mut src_file = String::new();
        let mut src_line = 0u32;
        if dbg_inited {
            if let Some(f) = sym_from_addr {
                let mut si: SymbolInfoW = unsafe { std::mem::zeroed() };
                si.SizeOfStruct = 88;
                si.MaxNameLen = 255;
                let mut disp = 0u64;
                if unsafe { f(proc, addr, &mut disp, &mut si) } != 0 && si.NameLen > 0 {
                    let n = (si.NameLen as usize).min(255);
                    let s = String::from_utf16_lossy(&si.Name[..n]);
                    raw_func = simplify_rust_sym(s.trim_end_matches('\0'));
                    sym_name = format!("{mod_name}!{raw_func}");
                    if kind == 2 {
                        if let Some(gl) = sym_get_line {
                            let mut li: ImagehlpLineW64 = unsafe { std::mem::zeroed() };
                            li.SizeOfStruct = std::mem::size_of::<ImagehlpLineW64>() as u32;
                            let mut ldisp = 0u32;
                            if unsafe { gl(proc, addr, &mut ldisp, &mut li) } != 0
                                && !li.FileName.is_null()
                            {
                                let mut flen = 0usize;
                                while flen < 260 && unsafe { *li.FileName.add(flen) } != 0 {
                                    flen += 1;
                                }
                                let ffull = String::from_utf16_lossy(unsafe {
                                    std::slice::from_raw_parts(li.FileName, flen)
                                });
                                let base_f = ffull.rsplit(['\\', '/']).next().unwrap_or(&ffull);
                                src_file = base_f.to_string();
                                src_line = li.LineNumber;
                                sym_name = format!("{sym_name} ({base_f}:{})", li.LineNumber);
                            }
                        }
                    }
                }
            }
        }
        let fn_start_rva = if kind == 0 {
            let mut img_base = 0u64;
            let fe = unsafe { RtlLookupFunctionEntry(addr, &mut img_base, std::ptr::null_mut()) };
            if !fe.is_null() {
                unsafe { *(fe as *const u32) as u64 }
            } else {
                rva
            }
        } else {
            rva
        };
        map.insert(
            addr,
            ResolvedSym {
                module: mod_name,
                raw_func,
                file: src_file,
                line: src_line,
                rva,
                fn_start_rva,
                symbol: sym_name,
                kind,
            },
        );
    }

    if dbg_inited {
        if let Some(f) = sym_cleanup {
            unsafe { f(proc) };
        }
    }
    map
}

fn is_sync_wrapper(sym: &str) -> bool {
    sym.contains("RawMutex::")
        || sym.contains("Condvar::")
        || sym.contains("parking_lot::")
        || sym.contains("thread::windows::sleep")
        || sym.contains("WaitForSingleObject")
}

/// Classifies a full call stack into `(display_label, category)` where `category` is strictly one of:
/// `"运行时拷贝/翻译"` | `"原生 D3D12 本身"` | `"游戏自身"`.
fn attribute_stack(
    frames: &[u64],
    syms: &FxHashMap<u64, ResolvedSym>,
    cpu_active: bool,
) -> (String, &'static str) {
    let state = if cpu_active { "CPU" } else { "WAIT" };
    let leaf = frames.first().and_then(|a| syms.get(a));
    let leaf_sym = leaf.map_or("<unknown>", |s| s.symbol.as_str());
    let leaf_kind = leaf.map_or(3, |s| s.kind);

    // Check if any frame in our runtime DLLs is a bridge/copy/translation routine!
    let mut first_our: Option<(usize, &ResolvedSym)> = None;
    let mut first_game: Option<(usize, &ResolvedSym)> = None;
    let mut os_bridge: Option<&ResolvedSym> = None;
    for (i, a) in frames.iter().enumerate() {
        if let Some(s) = syms.get(a) {
            if s.kind == 2 && first_our.is_none() && !is_sync_wrapper(&s.symbol) {
                first_our = Some((i, s));
            }
            if s.kind == 0 && first_game.is_none() {
                first_game = Some((i, s));
            }
            if is_bridge_copy_or_translate_sym(&s.symbol) {
                if s.kind == 3 {
                    if os_bridge.is_none() {
                        os_bridge = Some(s);
                    }
                } else {
                    return (
                        format!("[{state}] {} (via {leaf_sym})", s.symbol),
                        "运行时拷贝/翻译",
                    );
                }
            }
        }
    }
    if let Some(os_b) = os_bridge {
        let caller = first_our
            .map(|(_, s)| s.symbol.as_str())
            .or_else(|| first_game.map(|(_, s)| s.symbol.as_str()));
        if let Some(c) = caller {
            return (
                format!("[{state}] {c} -> {} (via {leaf_sym})", os_b.symbol),
                "运行时拷贝/翻译",
            );
        }
        return (
            format!("[{state}] {} (via {leaf_sym})", os_b.symbol),
            "运行时拷贝/翻译",
        );
    }

    match leaf_kind {
        0 => (format!("[{state}] {leaf_sym}"), "游戏自身"),
        1 => {
            if let Some((_, our)) = first_our {
                (
                    format!(
                        "[{state}->D3D12] {} -> {}",
                        our.symbol,
                        leaf.unwrap().module
                    ),
                    "原生 D3D12 本身",
                )
            } else {
                (format!("[{state}->D3D12] {leaf_sym}"), "原生 D3D12 本身")
            }
        }
        2 => {
            let sym_obj = first_our.map_or(leaf.unwrap(), |(_, s)| s);
            let cat = if sym_obj.module.eq_ignore_ascii_case("snap_platform.dll") {
                "游戏自身"
            } else {
                "原生 D3D12 本身"
            };
            (format!("[{state}] {}", sym_obj.symbol), cat)
        }
        _ => {
            let short_leaf = leaf_sym.split('!').nth(1).unwrap_or(leaf_sym);
            if short_leaf.starts_with("NtGdiDdDDI") || short_leaf.starts_with("NtDxgk") {
                if let Some((_, our)) = first_our {
                    return (
                        format!("[{state}->{short_leaf}] {}", our.symbol),
                        "原生 D3D12 本身",
                    );
                }
                return (format!("[{state}] {leaf_sym}"), "原生 D3D12 本身");
            }
            if let Some((_, our)) = first_our {
                let cat = if our.module.eq_ignore_ascii_case("snap_platform.dll") {
                    "游戏自身"
                } else {
                    "原生 D3D12 本身"
                };
                return (format!("[{state}->{short_leaf}] {}", our.symbol), cat);
            }
            if let Some((_, gm)) = first_game {
                return (format!("[{state}->{short_leaf}] {}", gm.symbol), "游戏自身");
            }
            (format!("[{state}] {leaf_sym}"), "游戏自身")
        }
    }
}

// =============================================================================
// 5. Per-Frame Subsystem Telemetry, Lifecycle Hook & Final Report Writer
// =============================================================================

#[derive(Clone, Copy, Default)]
pub struct FrameSubsysSnap {
    pub frame: u64,
    pub wf_cur: u64,
    pub t_anc: f64,
    pub frame_ms: f64,
    pub new_ck_cnt: u64,
    pub new_ck_us: u64,
    pub reup_cnt: u64,
    pub reup_us: u64,
    pub new_img_cnt: u64,
    pub new_img_us: u64,
    pub desc_pop_cnt: u64,
    pub desc_pop_us: u64,
    pub desc_view_cnt: u64,
    pub desc_view_ns: u64,
    pub pso_fresh_cnt: u64,
    pub pso_fresh_us: u64,
    pub pso_disk_cnt: u64,
    pub pso_disk_us: u64,
    pub rt_rd_cnt: u64,
    pub rt_rd_bytes: u64,
    pub rt_rd_us: u64,
    pub rt_dec_cnt: u64,
    pub rt_dec_bytes: u64,
    pub rt_dec_us: u64,
    pub rt_dsw_cnt: u64,
    pub rt_dsw_us: u64,
    pub bg_rd_cnt: u64,
    pub bg_rd_bytes: u64,
    pub bg_rd_us: u64,
    pub bg_dec_cnt: u64,
    pub bg_dec_bytes: u64,
    pub bg_dec_us: u64,
    pub ecl_rt_cnt: u64,
    pub ecl_rt_us: u64,
    pub ecl_oth_cnt: u64,
    pub ecl_oth_us: u64,
    pub pres_waitable_us: u64,
    pub pres_bb_us: u64,
    pub pres_blit_us: u64,
    pub pres_dxgi_us: u64,
    pub pres_tot_us: u64,
    pub fnc_rt_cnt: u64,
    pub fnc_rt_us: u64,
    pub fnc_oth_cnt: u64,
    pub fnc_oth_us: u64,
    pub pace_us: u64,
    pub vmem_cmt_us: u64,
    pub vmem_zero_us: u64,
    pub vmem_pg: u64,
    pub vmem_unmap_us: u64,
    pub dma_bytes: u64,
    pub main_upd_us: u64,
    pub main_sync_us: u64,
    pub rt_rec_us: u64,
    pub rt_idle_us: u64,
    pub sub_wait_us: u64,
    pub sub_to_pres_us: u64,
    pub rt_cyc_us: u64,
    pub main_cyc_us: u64,
    pub pres_post_us: u64,
    pub alloc_new_cnt: u64,
    pub alloc_new_us: u64,
    pub heap_new_cnt: u64,
    pub heap_new_us: u64,
}

#[derive(Clone, Copy)]
struct FrameTelemetryRecord {
    snap: FrameSubsysSnap,
    rtas_builds_1f: u64,
    rtas_copies_1f: u64,
    rt_dispatches_1f: u64,
    draws_1f: u64,
    dispatches_1f: u64,
    mesh_1f: u64,
}

static FRAME_RECORDS: OnceLock<Mutex<Vec<FrameTelemetryRecord>>> = OnceLock::new();
static PREV_RTAS_BUILDS_1F: AtomicU64 = AtomicU64::new(0);
static PREV_RTAS_COPIES_1F: AtomicU64 = AtomicU64::new(0);
static PREV_RT_DISP_1F: AtomicU64 = AtomicU64::new(0);
static PREV_DRAWS_1F: AtomicU64 = AtomicU64::new(0);
static PREV_DISP_1F: AtomicU64 = AtomicU64::new(0);
static PREV_MESH_1F: AtomicU64 = AtomicU64::new(0);

fn frame_records_store() -> &'static Mutex<Vec<FrameTelemetryRecord>> {
    FRAME_RECORDS.get_or_init(|| Mutex::new(Vec::with_capacity(4096)))
}

pub fn on_frame_subsys_snap(snap: FrameSubsysSnap) {
    if !enabled() {
        return;
    }
    let cur_rtas_b = crate::dxr::rtas_build_calls();
    let cur_rtas_c = crate::dxr::rtas_copy_calls();
    let mut cs = cmdlist::NativeCmdListStats::default();
    cmdlist::fill_stats(&mut cs);
    let rtas_builds_1f =
        cur_rtas_b.saturating_sub(PREV_RTAS_BUILDS_1F.swap(cur_rtas_b, Ordering::Relaxed));
    let rtas_copies_1f =
        cur_rtas_c.saturating_sub(PREV_RTAS_COPIES_1F.swap(cur_rtas_c, Ordering::Relaxed));
    let rt_dispatches_1f = cs
        .rt_dispatches
        .saturating_sub(PREV_RT_DISP_1F.swap(cs.rt_dispatches, Ordering::Relaxed));
    let draws_1f = cs
        .draws
        .saturating_sub(PREV_DRAWS_1F.swap(cs.draws, Ordering::Relaxed));
    let dispatches_1f = cs
        .dispatches
        .saturating_sub(PREV_DISP_1F.swap(cs.dispatches, Ordering::Relaxed));
    let mesh_1f = cs
        .mesh_dispatches
        .saturating_sub(PREV_MESH_1F.swap(cs.mesh_dispatches, Ordering::Relaxed));

    if snap.wf_cur > 0 && snap.t_anc >= 0.0 {
        frame_records_store().lock().push(FrameTelemetryRecord {
            snap,
            rtas_builds_1f,
            rtas_copies_1f,
            rt_dispatches_1f,
            draws_1f,
            dispatches_1f,
            mesh_1f,
        });
    }
    ACTIVE_BUILDING_FRAME.store(snap.frame + 1, Ordering::Release);
}

pub fn on_present_frame(frame: u64) {
    let osd_ts = OSD_GPU_TS_ON.load(Ordering::Relaxed);
    if osd_ts {
        osd_gpu_ts_harvest(frame);
    }
    if !enabled() {
        step_ondemand_pass_capture(frame);
        if osd_ts {
            ACTIVE_BUILDING_FRAME.store(frame + 1, Ordering::Release);
        }
        return;
    }
    PRESENT_TID.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
    crate::diag_desc_audit::note_present_tid();
    seal_and_harvest_gpu_ts(frame, false);
    if trace_mode() {
        if present::secs_since_world_anchor().is_some() && !LITE_WINDOW.swap(true, Ordering::AcqRel) {
            ACTIVE_BUILDING_FRAME.store(frame + 1, Ordering::Release);
            safety::log_line(&format!(
                "FRAME_TRACE: Enabled lightweight per-frame CPU/Render/GPU tracer at Frame #{frame}"
            ));
            if diag_lowframe_enabled() {
                start_lowframe_probe_once();
            } else {
                let _ = std::thread::Builder::new()
                    .name("gta6-tsc-cal".into())
                    .spawn(|| {
                        let _ = ensure_tsc_calibrated();
                    });
            }
        }
        return;
    }

    let Some(t_anc) = present::secs_since_world_anchor() else {
        return;
    };
    let Some((s0, s1)) = effective_window_secs() else {
        return;
    };

    if t_anc >= s0 && t_anc < s1 && !WINDOW_DONE.load(Ordering::Relaxed) {
        let mut entered = false;
        if !LITE_WINDOW.swap(true, Ordering::AcqRel) {
            big0::set_prof_active(true);
            crate::sysdep::reset_prof_stats();
            if full_enabled() {
                IN_WINDOW.store(true, Ordering::Release);
            }
            entered = true;
            WIN_START_QPC.store(qpc_now(), Ordering::Release);
            WIN_START_FRAME.store(frame, Ordering::Release);
            ACTIVE_BUILDING_FRAME.store(frame + 1, Ordering::Release);
            safety::log_line(&format!(
                "PROFILE: Entered 3D steady-state window (mode={}) at Frame #{frame} (t_anc={t_anc:.2}s, target={s0:.1}..{s1:.1}s)",
                if lite_mode() { "lite" } else { "full" }
            ));
            start_cpu_sampler_once();
        }
        if full_enabled() || entered || (WIN_FRAMES.load(Ordering::Relaxed) % 30 == 0) {
            sample_win_mem_frame(entered);
        }
        WIN_FRAMES.fetch_add(1, Ordering::Relaxed);
        crate::diag_desc_audit::on_frame_boundary();
    } else if t_anc >= s1 && LITE_WINDOW.swap(false, Ordering::AcqRel) {
        big0::set_prof_active(false);
        IN_WINDOW.store(false, Ordering::Release);
        sample_win_mem_frame(false);
        WIN_END_QPC.store(qpc_now(), Ordering::Release);
        WIN_END_FRAME.store(frame, Ordering::Release);
        WINDOW_DONE.store(true, Ordering::Release);
        SAMPLER_STOP.store(true, Ordering::Release);
        safety::log_line(&format!(
            "PROFILE: Completed 3D steady-state window at Frame #{frame} (t_anc={t_anc:.2}s, frames={})",
            WIN_FRAMES.load(Ordering::Relaxed)
        ));
    }

    if WINDOW_DONE.load(Ordering::Acquire) && !REPORT_WRITTEN.load(Ordering::Acquire) {
        // Wait 5 frames after window end so all final GPU timestamp buckets finish cleanly.
        let end_f = WIN_END_FRAME.load(Ordering::Acquire);
        if frame >= end_f + 5 {
            finalize_and_write_report("completed 3D steady-state window");
        }
    }

    if auto_exit_enabled() && REPORT_WRITTEN.load(Ordering::Acquire) {
        let ready = if let Some(exit_set) = present::settle_exit_sec() {
            present::secs_since_teleport_settled().is_some_and(|ts| ts >= exit_set)
        } else {
            let want_char = std::env::var("GTA6_CHAR_DUMP_SEC")
                .ok()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .unwrap_or(0.0);
            let exit_sec = std::env::var("GTA6_PROF_EXIT_SEC")
                .ok()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .unwrap_or(want_char + 0.5)
                .max(want_char + 0.5);
            t_anc >= exit_sec
        };
        if ready {
            safety::mark_clean_exit();
            if !safety::try_claim_clean_exit() {
                return;
            }
            crate::osd::shutdown();
            flush_report_on_exit("profile auto-exit");
            present::dump_frame_times_tsv_now();
            // DIAG-ONLY (GTA6_DIAG_AR=1, default OFF): one `enabled()` load, then no-op.
            crate::diag_ar::flush_now();
            crate::vram_ledger::flush_now();
            crate::mem_stats::on_clean_exit_mem_stats("PROF_AUTO_EXIT");
            present::drain_outdoor_caps_on_exit();
            safety::log_line(&format!(
                "PROFILE: Auto-exit triggered cleanly at Frame #{frame} (t_anc={t_anc:.2}s)"
            ));
            let _ = crate::pipeline::flush_disk_cache_bounded(std::time::Duration::from_secs(2));
            crate::framegen::shutdown_and_log_summary("PROF_AUTO_EXIT");
            crate::pipeline::log_pso_and_com_exit_summary("PROF_AUTO_EXIT");
            present::log_debug_error_summary("PROF_AUTO_EXIT");
            crate::timer_res::shutdown("PROF_AUTO_EXIT", true);
            unsafe { TerminateProcess(GetCurrentProcess(), 0) };
        }
    }
}

pub fn flush_report_on_exit(reason: &str) {
    if va_stats_enabled() {
        let f = present::current_frame();
        let mut line = format!("VA_STATS_FINAL_1F #{f} (last completed frame before {reason}):");
        for i in 0..VA_STAT_COUNT {
            let key = VA_STAT_META[i].0;
            let c1 = VA_LAST_1F[i].load(Ordering::Relaxed);
            let _ = write!(line, " {key}={c1}");
        }
        safety::log_line(&line);
    }
    if ONDEMAND_PASS_ACTIVE.swap(false, Ordering::AcqRel)
        || ONDEMAND_PASS_DRAINING.swap(false, Ordering::AcqRel)
    {
        if let Some(cap) = ONDEMAND_PASS_STATE.lock().take() {
            finalize_ondemand_pass_capture(cap, reason);
        }
    }
    if enabled() && !REPORT_WRITTEN.load(Ordering::Acquire) {
        finalize_and_write_report(reason);
    }
}

fn hex_short_key(k: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        k[0], k[1], k[2], k[3], k[4], k[5], k[6], k[7]
    )
}

fn hex_full_key(k: &[u8; 16]) -> String {
    let mut s = String::with_capacity(32);
    for &b in k {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn classify_cs_group(name_opt: Option<&str>, key: &[u8; 16]) -> String {
    let Some(name) = name_opt else {
        return format!("CS: <unnamed:{}>", hex_short_key(key));
    };
    if let Some((module, rest)) = name.split_once(':') {
        let base = rest
            .rsplit_once('_')
            .filter(|(_, suf)| *suf == "Wrapped")
            .map_or(rest, |(a, _)| a);
        let base = base
            .rsplit_once('_')
            .filter(|(_, h)| h.len() == 8 && h.chars().all(|c| c.is_ascii_hexdigit()))
            .map_or(base, |(a, _)| a);
        return format!("CS [{module}]: {base}");
    }
    if name.starts_with("TL_CS_") || name.contains("ShadeShaderBins") {
        return "CS [GI ShadeBins]: TL_CS_* Material Shader Binning".to_string();
    }
    if name.contains("ResolveVBuffer") {
        return "CS [GI Resolve]: CS_ResolveVBuffer".to_string();
    }
    if name.contains("ScreenProbes_") {
        let base = name.split('_').take(3).collect::<Vec<_>>().join("_");
        return format!("CS [GI ScreenProbes]: {base}");
    }
    if name.contains("IrradianceCache_") {
        let base = name.split('_').take(3).collect::<Vec<_>>().join("_");
        return format!("CS [GI IrradianceCache]: {base}");
    }
    if name.contains("DeferredFallback") || name.contains("DeferredGather") {
        let base = name.split('_').take(3).collect::<Vec<_>>().join("_");
        return format!("CS [GI Gather/Fallback]: {base}");
    }
    let trimmed = name
        .rsplit_once('_')
        .filter(|(_, suf)| *suf == "Wrapped")
        .map_or(name, |(a, _)| a);
    let trimmed = trimmed
        .rsplit_once('_')
        .filter(|(_, h)| h.len() == 8 && h.chars().all(|c| c.is_ascii_hexdigit()))
        .map_or(trimmed, |(a, _)| a);
    format!("CS: {trimmed}")
}

fn classify_gfx_group(key: &GfxRowKey, name_opt: Option<&str>) -> String {
    let sname = name_opt.unwrap_or("");
    let fam = if sname.contains("CascadeShadows") || sname.contains("_shadow_") {
        "CascadeShadows / ShadowMap"
    } else if key.rtv_cnt == 0 && key.has_dsv {
        "DepthPrepass / Depth-Only"
    } else if sname.contains("MirrorReflection") || sname.contains("MirrorPed") {
        "MirrorReflection"
    } else if sname.contains("Water") {
        "Water Surface / Reflection"
    } else if sname.starts_with("PS_Deferred") || sname.contains("DeferredPed") || key.rtv_cnt >= 3 {
        "GBuffer Deferred Geometry"
    } else if sname.starts_with("TL_PS_") || sname.contains("DeferredLight") {
        "Deferred Lighting / Tiled PBR"
    } else if sname.contains("Sky") || sname.contains("Cloud") || sname.contains("Atmosphere") {
        "Sky / Clouds / Atmosphere"
    } else if sname.starts_with("ptfx_") || sname.contains("Vfx") || sname.contains("Cable") {
        "Particles / Alpha / VFX"
    } else if sname.contains("UI") || sname.starts_with("FTex") || sname.starts_with("VPosition") {
        "UI / PostFX / Overlay"
    } else if !sname.is_empty() {
        let trimmed = sname
            .rsplit_once('_')
            .filter(|(_, suf)| *suf == "Wrapped")
            .map_or(sname, |(a, _)| a);
        let trimmed = trimmed
            .rsplit_once('_')
            .filter(|(_, h)| h.len() == 8 && h.chars().all(|c| c.is_ascii_hexdigit()))
            .map_or(trimmed, |(a, _)| a);
        return format!(
            "GFX: {trimmed} ({}RTV{} {}x{})",
            key.rtv_cnt,
            if key.has_dsv { "+DSV" } else { "" },
            key.vp_w,
            key.vp_h
        );
    } else {
        "Other Raster"
    };
    format!(
        "GFX: {fam} ({}RTV{} {}x{})",
        key.rtv_cnt,
        if key.has_dsv { "+DSV" } else { "" },
        key.vp_w,
        key.vp_h
    )
}

fn format_rtas_flags(f: u8) -> String {
    let mut parts = Vec::with_capacity(6);
    if (f & 0x01) != 0 {
        parts.push("ALLOW_UPD");
    }
    if (f & 0x02) != 0 {
        parts.push("COMPACT");
    }
    if (f & 0x04) != 0 {
        parts.push("FAST_TRACE");
    }
    if (f & 0x08) != 0 {
        parts.push("FAST_BUILD");
    }
    if (f & 0x10) != 0 {
        parts.push("MIN_MEM");
    }
    if (f & 0x20) != 0 {
        parts.push("PERFORM_UPD");
    }
    if parts.is_empty() {
        format!("{f:#04x}(NONE)")
    } else {
        format!("{f:#04x}({})", parts.join("|"))
    }
}

fn describe_wait_site(frames: &[u64], syms: &FxHashMap<u64, ResolvedSym>) -> String {
    let leaf = frames
        .first()
        .and_then(|a| syms.get(a))
        .map_or("<unknown>", |s| {
            s.symbol.split('!').nth(1).unwrap_or(s.symbol.as_str())
        });
    let mut our_fn: Option<&str> = None;
    let mut game_rvas: Vec<String> = Vec::with_capacity(3);
    for a in frames {
        if let Some(s) = syms.get(a) {
            if s.kind == 2 && our_fn.is_none() && !is_sync_wrapper(&s.symbol) {
                our_fn = Some(if !s.raw_func.is_empty() {
                    s.raw_func.as_str()
                } else {
                    s.symbol.as_str()
                });
            } else if s.kind == 0 && game_rvas.len() < 3 {
                game_rvas.push(format!("exe+{:#x}", s.rva));
            }
        }
    }
    let g_chain = if game_rvas.is_empty() {
        "<no-exe-frame>".to_string()
    } else {
        game_rvas.join(" <- ")
    };
    if let Some(our) = our_fn {
        format!("{g_chain} -> {our} -> {leaf}")
    } else {
        format!("{g_chain} -> {leaf}")
    }
}

#[derive(Clone)]
struct LowframeStackHit {
    frame: u64,
    t_settle: f64,
    trigger: &'static str,
    elapsed_ms: f64,
    role: &'static str,
    tid: u32,
    depth: usize,
    frames: [u64; MAX_STACK_DEPTH],
}

#[derive(Default)]
struct LowframeDiagState {
    stack_hits: Vec<LowframeStackHit>,
    slow_events: Vec<String>,
    tex_specs: FxHashMap<(u32, u32, u32, u16, u32, u32, u8, bool), (u64, u64, u64, u64, u64)>,
    buf_dma_hist: FxHashMap<(u64, bool, bool, &'static str), (u64, u64)>,
}

static LF_PROBE_STARTED: AtomicBool = AtomicBool::new(false);
static LF_PROBE_STOP: AtomicBool = AtomicBool::new(false);
static LF_DIAG: OnceLock<Mutex<LowframeDiagState>> = OnceLock::new();

fn lf_diag() -> &'static Mutex<LowframeDiagState> {
    LF_DIAG.get_or_init(|| Mutex::new(LowframeDiagState::default()))
}

pub fn lowframe_note_slow(tag: &'static str, us: u64, extra: u64) {
    if !diag_lowframe_enabled() || us < 250 {
        return;
    }
    let Some(ts) = present::secs_since_teleport_settled() else {
        return;
    };
    if !(2.0..=32.5).contains(&ts) {
        return;
    }
    let tid = unsafe { GetCurrentThreadId() };
    let role = if tid == RT_TID.load(Ordering::Relaxed) {
        "RT"
    } else if tid == MAIN_TID.load(Ordering::Relaxed) {
        "MAIN"
    } else if tid == PRESENT_TID.load(Ordering::Relaxed) {
        "SUB"
    } else {
        "WRK"
    };
    let f = present::current_frame();
    let mut st = lf_diag().lock();
    if st.slow_events.len() < 400 {
        st.slow_events.push(format!(
            "f#{f} t_set={ts:.3}s [{role}:{tid}] {tag} us={us} ({:.2}ms) extra={extra}",
            us as f64 / 1000.0
        ));
    }
}

#[allow(clippy::too_many_arguments)]
pub fn lowframe_note_tex(
    dim: u32,
    w: u32,
    h: u32,
    mips: u16,
    fmt: u32,
    lay: u32,
    placed: bool,
    is_small: bool,
    bytes: u64,
    res_us: u64,
    stg_us: u64,
    sub_us: u64,
    is_rewrite: bool,
) {
    if !diag_lowframe_enabled() {
        return;
    }
    let Some(ts) = present::secs_since_teleport_settled() else {
        return;
    };
    if !(2.0..=32.5).contains(&ts) {
        return;
    }
    let bkind = if !placed {
        2u8
    } else if is_small {
        1u8
    } else {
        0u8
    };
    let tot_us = res_us + stg_us + sub_us;
    let mut st = lf_diag().lock();
    let e = st
        .tex_specs
        .entry((dim, w, h, mips, fmt, lay, bkind, is_rewrite))
        .or_default();
    e.0 += 1;
    e.1 += bytes;
    e.2 += res_us;
    e.3 += stg_us;
    e.4 += sub_us;
    if tot_us >= 500 && st.slow_events.len() < 400 {
        let tid = unsafe { GetCurrentThreadId() };
        let role = if tid == RT_TID.load(Ordering::Relaxed) { "RT" } else { "WRK" };
        let f = present::current_frame();
        st.slow_events.push(format!(
            "f#{f} t_set={ts:.3}s [{role}:{tid}] tex_slow {}x{} m={mips} fmt={fmt} lay={lay:#x} bk={bkind} rw={is_rewrite} bytes={bytes} res={res_us}us stg={stg_us}us sub={sub_us}us",
            w, h
        ));
    }
}

pub fn lowframe_note_buf_dma(bytes: u64, is_ext: bool, is_slab: bool) {
    if !diag_lowframe_enabled() {
        return;
    }
    let Some(ts) = present::secs_since_teleport_settled() else {
        return;
    };
    if !(2.0..=32.5).contains(&ts) {
        return;
    }
    let tid = unsafe { GetCurrentThreadId() };
    let role = if tid == RT_TID.load(Ordering::Relaxed) {
        "RT"
    } else if tid == MAIN_TID.load(Ordering::Relaxed) {
        "MAIN"
    } else if tid == PRESENT_TID.load(Ordering::Relaxed) {
        "SUB"
    } else {
        "WRK"
    };
    // Bucket size to nearest power of two >= 1024
    let bsz = bytes.max(1024).next_power_of_two();
    let mut st = lf_diag().lock();
    let e = st.buf_dma_hist.entry((bsz, is_ext, is_slab, role)).or_default();
    e.0 += 1;
    e.1 += bytes;
}

fn start_lowframe_probe_once() {
    if LF_PROBE_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("gta6-lowframe-probe".into())
        .spawn(|| {
            ensure_tsc_calibrated();
            let qf = qpc_freq();
            let mut handles: FxHashMap<u32, (HANDLE, (u64, u64))> = FxHashMap::default();
            let mut last_cap_qpc = 0u64;
            let mut cap_groups = 0usize;
            safety::log_line("LOWFRAME_PROBE: armed (active RT >=11.5ms / post-fence >=1.5ms in t_settle=2..32.5s; excludes fence_wait_rage)");
            while !LF_PROBE_STOP.load(Ordering::Acquire) {
                std::thread::sleep(std::time::Duration::from_millis(1));
                let Some(ts) = present::secs_since_teleport_settled() else {
                    continue;
                };
                if !(2.0..=32.5).contains(&ts) || cap_groups >= 120 {
                    continue;
                }
                let now = qpc_now();
                if last_cap_qpc > 0 && ((now.saturating_sub(last_cap_qpc)) as f64 * 1000.0 / qf) < 35.0 {
                    continue;
                }
                let rt_s = RT_ACTIVE_START_QPC.load(Ordering::Acquire);
                if rt_s == 0 || RT_FENCE_WAIT_ACTIVE.load(Ordering::Acquire) {
                    continue;
                }
                let pf_s = RT_POST_FENCE_QPC.load(Ordering::Acquire);
                let (trigger, el_val) = if pf_s >= rt_s && now >= pf_s {
                    let pf_ms = (now - pf_s) as f64 * 1000.0 / qf;
                    if pf_ms >= 1.5 {
                        ("rt_post_fence_1.5ms", pf_ms)
                    } else {
                        continue;
                    }
                } else if now >= rt_s {
                    let act_ms = (now - rt_s) as f64 * 1000.0 / qf;
                    if act_ms >= 11.5 {
                        ("rt_active_11.5ms", act_ms)
                    } else {
                        continue;
                    }
                } else {
                    continue;
                };
                last_cap_qpc = now;
                cap_groups += 1;
                let frame = present::current_frame();
                let mut targets: Vec<(&'static str, u32)> = Vec::with_capacity(12);
                let rt_tid = RT_TID.load(Ordering::Relaxed);
                let sub_tid = PRESENT_TID.load(Ordering::Relaxed);
                let main_tid = MAIN_TID.load(Ordering::Relaxed);
                if rt_tid != 0 { targets.push(("RT", rt_tid)); }
                if sub_tid != 0 { targets.push(("SUB", sub_tid)); }
                if main_tid != 0 { targets.push(("MAIN", main_tid)); }
                for slot in &REC_WORKER_TIDS {
                    let wt = slot.load(Ordering::Relaxed);
                    if wt != 0 && wt != rt_tid && wt != sub_tid && wt != main_tid {
                        targets.push(("REC_WRK", wt));
                    }
                }
                let mut batch: Vec<LowframeStackHit> = Vec::with_capacity(targets.len());
                for (role, tid) in targets {
                    let (h, sbounds) = handles.entry(tid).or_insert_with(|| {
                        let h = unsafe {
                            OpenThread(
                                THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION,
                                0,
                                tid,
                            )
                        };
                        (h, (0, 0))
                    });
                    if h.is_null() {
                        continue;
                    }
                    let mut frames = [0u64; MAX_STACK_DEPTH];
                    let depth = unsafe { capture_thread_stack(*h, &mut frames, sbounds) };
                    if depth > 0 {
                        batch.push(LowframeStackHit {
                            frame,
                            t_settle: ts,
                            trigger,
                            elapsed_ms: el_val,
                            role,
                            tid,
                            depth,
                            frames,
                        });
                    }
                }
                if !batch.is_empty() {
                    lf_diag().lock().stack_hits.extend(batch);
                }
            }
            for (_, (h, _)) in handles {
                if !h.is_null() {
                    unsafe { CloseHandle(h) };
                }
            }
        });
}

#[cold]
fn dump_lowframe_forensics_now() {
    if !diag_lowframe_enabled() {
        return;
    }
    LF_PROBE_STOP.store(true, Ordering::Release);
    std::thread::sleep(std::time::Duration::from_millis(10));
    let (hits, slow_ev, tex_specs, buf_hist) = {
        let st = lf_diag().lock();
        (
            st.stack_hits.clone(),
            st.slow_events.clone(),
            st.tex_specs.clone(),
            st.buf_dma_hist.clone(),
        )
    };
    let mut addrs: Vec<u64> = Vec::with_capacity(hits.len() * 8);
    for h in &hits {
        addrs.extend_from_slice(&h.frames[..h.depth]);
    }
    let syms = resolve_all_symbols(&addrs);
    let fmt_chain = |h: &LowframeStackHit| -> String {
        // Walk all captured frames (up to MAX_STACK_DEPTH=28) and run-length collapse
        // consecutive identical module!func labels (e.g. amdxc64/D3D12Core) so native/exe
        // callers beneath driver stacks are never truncated.
        let mut parts: Vec<(String, usize)> = Vec::with_capacity(h.depth);
        for &a in &h.frames[..h.depth] {
            let lbl = if let Some(s) = syms.get(&a) {
                if s.kind == 0 {
                    format!("exe+{:#x}", s.rva)
                } else if !s.raw_func.is_empty() {
                    format!("{}!{}", s.module, s.raw_func)
                } else {
                    s.symbol.clone()
                }
            } else {
                format!("{a:#x}")
            };
            if let Some(last) = parts.last_mut()
                && last.0 == lbl
            {
                last.1 += 1;
            } else {
                parts.push((lbl, 1));
            }
        }
        parts
            .into_iter()
            .take(16)
            .map(|(lbl, n)| if n > 1 { format!("{lbl}(x{n})") } else { lbl })
            .collect::<Vec<_>>()
            .join(" <- ")
    };

    let out_path = safety::build_dir().join("lowframe_forensics.txt");
    let mut out = String::with_capacity(64 * 1024);
    let _ = writeln!(out, "=== LOWFRAME ON-SPIKE FORENSICS (hits={}, slow_events={}) ===", hits.len(), slow_ev.len());

    // Aggregate top stacks per role
    for role in ["RT", "REC_WRK", "SUB", "MAIN"] {
        let mut freq: FxHashMap<String, usize> = FxHashMap::default();
        let mut total = 0usize;
        for h in hits.iter().filter(|x| x.role == role) {
            total += 1;
            let key = fmt_chain(h);
            *freq.entry(key).or_insert(0) += 1;
        }
        let mut rows: Vec<_> = freq.into_iter().collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1));
        let _ = writeln!(out, "\n[Top On-Spike Stacks: {role} (n={total})]");
        for (i, (ch, cnt)) in rows.iter().take(20).enumerate() {
            let _ = writeln!(out, "  #{:2} {:3}x ({:5.1}%) {}", i + 1, cnt, 100.0 * (*cnt as f64) / total.max(1) as f64, ch);
        }
    }

    // Per-spike-event timeline (first 25 spike triggers)
    let _ = writeln!(out, "\n[Individual On-Spike Captures (first 120 rows)]");
    for h in hits.iter().take(120) {
        let _ = writeln!(
            out,
            "  f#{} t_set={:.3}s {}({:.1}ms) [{:7}:{:5}] {}",
            h.frame, h.t_settle, h.trigger, h.elapsed_ms, h.role, h.tid, fmt_chain(h)
        );
    }

    // Texture creation breakdown during steady window
    let mut trows: Vec<_> = tex_specs.into_iter().collect();
    trows.sort_by(|a, b| (b.1.2 + b.1.3 + b.1.4).cmp(&(a.1.2 + a.1.3 + a.1.4)));
    let _ = writeln!(out, "\n[Steady-Window Texture Creations by Spec (Top 40 by total ms)]");
    for ((dim, w, h, mips, fmt, lay, bk, rw), (cnt, bytes, res_u, stg_u, sub_u)) in trows.iter().take(40) {
        let bk_s = match bk { 0 => "placed64k", 1 => "small4k", _ => "committed" };
        let _ = writeln!(
            out,
            "  cnt={cnt:5} bytes={:6.2}MB tot={:6.2}ms (res={:5.2} stg={:5.2} sub={:5.2}) | dim={dim} {w}x{h} m={mips} fmt={fmt} lay={lay:#x} {bk_s} rw={rw}",
            *bytes as f64 / (1024.0 * 1024.0),
            (*res_u + *stg_u + *sub_u) as f64 / 1000.0,
            *res_u as f64 / 1000.0,
            *stg_u as f64 / 1000.0,
            *sub_u as f64 / 1000.0,
        );
    }

    // Buffer DMA histogram
    let mut brows: Vec<_> = buf_hist.into_iter().collect();
    brows.sort_by(|a, b| b.1.1.cmp(&a.1.1));
    let _ = writeln!(out, "\n[Steady-Window Buffer Init DMA Histogram (by size_pow2, is_ext, is_slab, role)]");
    for ((bsz, is_ext, is_slab, role), (cnt, bytes)) in brows.iter().take(30) {
        let _ = writeln!(
            out,
            "  cnt={cnt:6} total={:7.2}MB avg={:6.1}KB | bucket<={:6}KB ext={is_ext} slab={is_slab} role={role}",
            *bytes as f64 / (1024.0 * 1024.0),
            (*bytes as f64 / (*cnt).max(1) as f64) / 1024.0,
            bsz / 1024,
        );
    }

    // Individual slow events
    let _ = writeln!(out, "\n[Individual Slow Events (>=250us heap/alloc or >=500us tex, n={})]", slow_ev.len());
    for s in slow_ev.iter().take(200) {
        let _ = writeln!(out, "  {s}");
    }

    let _ = std::fs::write(&out_path, out.as_bytes());
    safety::log_line(&format!(
        "LOWFRAME_FORENSICS: wrote hits={} slow={} -> {}",
        hits.len(),
        slow_ev.len(),
        out_path.display()
    ));
}

#[cold]
pub fn dump_frame_trace_tsv_now() {
    if !trace_mode() {
        return;
    }
    dump_lowframe_forensics_now();
    LITE_WINDOW.store(false, Ordering::Release);
    seal_and_harvest_gpu_ts(present::current_frame().saturating_add(8), true);
    let recs = frame_records_store().lock().clone();
    if recs.is_empty() {
        return;
    }
    let gpu_map = gpu_ts()
        .map(|ts| ts.totals.lock().per_frame_gpu.clone())
        .unwrap_or_default();
    let settle_anc = present::teleport_settled_anc_sec();
    let out_path = safety::build_dir().join("frame_trace.tsv");
    use std::io::Write;
    if let Ok(f) = std::fs::File::create(&out_path) {
        let mut bw = std::io::BufWriter::with_capacity(64 * 1024, f);
        let _ = writeln!(
            bw,
            "frame\twf_idx\tt_anc\tt_settle\tpresent_ms\tmain_upd_ms\tmain_sync_ms\trt_rec_ms\trt_idle_ms\tsub_wait_ms\tsub_to_pres_ms\tecl_cnt\tecl_ms\tfnc_rt_ms\tfnc_oth_ms\tpres_wobj_ms\tpres_bb_ms\tpres_blit_ms\tpres_dxgi_ms\tgpu_busy_ms\tgpu_span_ms\tgpu_bubble_ms\tgpu_dir_ms\tgpu_comp_ms\tgpu_up_ms\tnew_tex_cnt\tnew_tex_ms\treup_cnt\treup_ms\tdma_kb\tvmem_cmt_ms\tvmem_zero_ms\tvmem_pg\tvmem_unmap_ms\trtas_b\trtas_c\tpso_d_cnt\tpso_d_ms\tbg_rd_kb\tbg_dec_kb\tbg_dec_ms\tdraws\tmesh\tgpu_dir_span_ms\tgpu_dir_bub_ms\trt_cyc_ms\tmain_cyc_ms\tpres_post_ms\talloc_new_cnt\talloc_new_ms\theap_new_cnt\theap_new_ms"
        );
        for r in &recs {
            let s = &r.snap;
            let g = gpu_map.get(&s.frame).copied().unwrap_or_default();
            let t_set = settle_anc.map_or(-1.0, |sa| s.t_anc - sa);
            let bubble = (g.global_span_ms - g.global_union_ms).max(0.0);
            let dir_bub = (g.direct_span_ms - g.direct_union_ms).max(0.0);
            let _ = writeln!(
                bw,
                "{}\t{}\t{:.4}\t{:.4}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{}\t{:.3}\t{}\t{:.3}\t{:.1}\t{:.3}\t{:.3}\t{}\t{:.3}\t{}\t{}\t{}\t{:.3}\t{:.1}\t{:.1}\t{:.3}\t{}\t{}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{}\t{:.3}\t{}\t{:.3}",
                s.frame, s.wf_cur, s.t_anc, t_set, s.frame_ms,
                s.main_upd_us as f64 / 1000.0, s.main_sync_us as f64 / 1000.0,
                s.rt_rec_us as f64 / 1000.0, s.rt_idle_us as f64 / 1000.0,
                s.sub_wait_us as f64 / 1000.0, s.sub_to_pres_us as f64 / 1000.0,
                s.ecl_rt_cnt + s.ecl_oth_cnt, (s.ecl_rt_us + s.ecl_oth_us) as f64 / 1000.0,
                s.fnc_rt_us as f64 / 1000.0, s.fnc_oth_us as f64 / 1000.0,
                s.pres_waitable_us as f64 / 1000.0, s.pres_bb_us as f64 / 1000.0,
                s.pres_blit_us as f64 / 1000.0, s.pres_dxgi_us as f64 / 1000.0,
                g.global_union_ms, g.global_span_ms, bubble,
                g.direct_union_ms, g.compute_union_ms, g.upload_union_ms,
                s.new_ck_cnt + s.new_img_cnt, (s.new_ck_us + s.new_img_us) as f64 / 1000.0,
                s.reup_cnt, s.reup_us as f64 / 1000.0,
                s.dma_bytes as f64 / 1024.0,
                s.vmem_cmt_us as f64 / 1000.0, s.vmem_zero_us as f64 / 1000.0, s.vmem_pg, s.vmem_unmap_us as f64 / 1000.0,
                r.rtas_builds_1f, r.rtas_copies_1f,
                s.pso_disk_cnt, s.pso_disk_us as f64 / 1000.0,
                s.bg_rd_bytes as f64 / 1024.0, s.bg_dec_bytes as f64 / 1024.0, s.bg_dec_us as f64 / 1000.0,
                r.draws_1f, r.mesh_1f,
                g.direct_span_ms, dir_bub,
                s.rt_cyc_us as f64 / 1000.0, s.main_cyc_us as f64 / 1000.0,
                s.pres_post_us as f64 / 1000.0,
                s.alloc_new_cnt, s.alloc_new_us as f64 / 1000.0,
                s.heap_new_cnt, s.heap_new_us as f64 / 1000.0,
            );
        }
        let _ = bw.flush();
        safety::log_line(&format!("FRAME_TRACE: wrote {} rows (gpu_harvested={}) -> {}", recs.len(), gpu_map.len(), out_path.display()));
    }
}

pub fn finalize_and_write_report(reason: &str) {
    if trace_mode() {
        dump_frame_trace_tsv_now();
        return;
    }
    if !enabled() || REPORT_WRITTEN.swap(true, Ordering::SeqCst) {
        return;
    }
    IN_WINDOW.store(false, Ordering::Release);
    LITE_WINDOW.store(false, Ordering::Release);
    big0::set_prof_active(false);
    SAMPLER_STOP.store(true, Ordering::Release);
    std::thread::sleep(std::time::Duration::from_millis(45));
    seal_and_harvest_gpu_ts(present::current_frame().saturating_add(8), true);

    let start_qpc = WIN_START_QPC.load(Ordering::Acquire);
    let end_qpc = {
        let e = WIN_END_QPC.load(Ordering::Acquire);
        if e != 0 { e } else { qpc_now() }
    };
    let win_frames = WIN_FRAMES.load(Ordering::Relaxed).max(1);
    let nf = win_frames as f64;
    let wall_ms = if start_qpc > 0 && end_qpc > start_qpc {
        (end_qpc - start_qpc) as f64 * 1000.0 / qpc_freq()
    } else {
        0.0
    };
    let ms_per_frame = wall_ms / nf;
    let fps = if ms_per_frame > 0.0 {
        1000.0 / ms_per_frame
    } else {
        0.0
    };

    let samples = samples_store().lock().clone();
    let mut uniq_addrs: Vec<u64> = Vec::new();
    for s in &samples {
        for &a in &s.frames[..s.depth] {
            uniq_addrs.push(a);
        }
    }
    uniq_addrs.sort_unstable();
    uniq_addrs.dedup();
    let syms = resolve_all_symbols(&uniq_addrs);
    let modules = enumerate_loaded_modules();

    let (disp_w, disp_h) = present::display_size();
    let anchor_f = present::WORLD_ANCHOR_FRAME.load(Ordering::Acquire);
    let f0 = WIN_START_FRAME.load(Ordering::Acquire);
    let f1 = WIN_END_FRAME.load(Ordering::Acquire).max(present::current_frame());

    // Filter per-frame records strictly to frames inside `(f0 ..= f1]`
    let all_f_recs = frame_records_store().lock().clone();
    let win_f_recs: Vec<FrameTelemetryRecord> = all_f_recs
        .into_iter()
        .filter(|r| r.snap.frame > f0 && r.snap.frame <= f1)
        .collect();

    // Compute exact 1% low, 0.1% low, max_1f over `win_f_recs`
    let (low1_k, low1_ms, low1_fps, low01_ms, max1f_ms) = if !win_f_recs.is_empty() {
        let mut dts: Vec<f64> = win_f_recs.iter().map(|r| r.snap.frame_ms).collect();
        dts.sort_by(|a, b| b.total_cmp(a));
        let n = dts.len();
        let k1 = ((n as f64 * 0.01).ceil() as usize).clamp(1, n);
        let k01 = ((n as f64 * 0.001).ceil() as usize).clamp(1, n);
        let a1 = dts[..k1].iter().sum::<f64>() / (k1 as f64);
        let a01 = dts[..k01].iter().sum::<f64>() / (k01 as f64);
        (k1, a1, 1000.0 / a1.max(1e-6), a01, dts[0])
    } else {
        (0, 0.0, 0.0, 0.0, 0.0)
    };

    // Dump per-frame TSV for the profile run
    {
        use std::io::Write as _;
        let tsv_path = safety::build_dir().join("profile_frame_times_3d.tsv");
        if let Ok(mut f) = std::fs::File::create(&tsv_path) {
            let _ = writeln!(
                f,
                "frame\twf_idx\tt_anc_sec\tframe_ms\trtas_builds_1f\trt_dispatches_1f\tpso_fresh_ms\tnew_tex_ms\trt_io_ms\tfence_wait_rt_ms"
            );
            for r in &win_f_recs {
                let s = &r.snap;
                let pso_f_ms = s.pso_fresh_us as f64 / 1000.0;
                let ntex_ms = (s.new_ck_us + s.new_img_us + s.reup_us) as f64 / 1000.0;
                let rtio_ms = (s.rt_rd_us + s.rt_dsw_us + s.rt_dec_us) as f64 / 1000.0;
                let fw_ms = (s.fnc_rt_us + s.pres_bb_us) as f64 / 1000.0;
                let _ = writeln!(
                    f,
                    "{}\t{}\t{:.4}\t{:.4}\t{}\t{}\t{:.3}\t{:.3}\t{:.3}\t{:.3}",
                    s.frame,
                    s.wf_cur,
                    s.t_anc,
                    s.frame_ms,
                    r.rtas_builds_1f,
                    r.rt_dispatches_1f,
                    pso_f_ms,
                    ntex_ms,
                    rtio_ms,
                    fw_ms
                );
            }
        }
    }

    let mut out = String::with_capacity(131072);
    let _ = writeln!(
        out,
        "================================================================================"
    );
    let _ = writeln!(out, "snap WINDOWS NATIVE PROFILER REPORT ({reason})");
    let upscale_desc = crate::fsr::active_upscaler_summary(disp_w, disp_h);
    let _ = writeln!(
        out,
        "Display: {disp_w}x{disp_h} ({upscale_desc}) | Anchor=Frame #{anchor_f}"
    );
    let (eff_s0, eff_s1) = effective_window_secs().unwrap_or_else(|| (start_sec(), end_sec()));
    let _ = writeln!(
        out,
        "Window : t_anc={eff_s0:.1}s..{eff_s1:.1}s | Frames #{f0}..#{f1} ({win_frames} frames, wall={wall_ms:.1} ms)",
    );
    let _ = writeln!(
        out,
        "Steady-State 3D: {ms_per_frame:.2} ms/frame ({fps:.2} fps) | 1% low(top {low1_k})={low1_ms:.2} ms ({low1_fps:.2} fps) | 0.1% low={low01_ms:.2} ms | max_1f={max1f_ms:.2} ms | TSC={:.2} GHz",
        TSC_HZ.load(Ordering::Acquire) as f64 / 1e9
    );
    let _ = writeln!(
        out,
        "================================================================================\n"
    );

    // --- Section 1: Zero-Target Metrics (Itemized VA Lookups, Never Summed) ---
    let _ = writeln!(out, "=== [1] ZERO-TARGET BRIDGE METRICS (Target: ALL = 0) ===");
    let _ = writeln!(out, "  1. Itemized VA lookups & IA dummy-zero fallbacks (per frame, un-merged):");
    let use_all = WIN_FRAMES.load(Ordering::Relaxed) == 0;
    let va_denom = if use_all {
        present::current_frame().max(1) as f64
    } else {
        nf
    };
    for i in 0..VA_STAT_COUNT {
        let (_, full_name) = VA_STAT_META[i];
        let cnt = if use_all {
            VA_STAT_ALL[i].load(Ordering::Relaxed)
        } else {
            VA_STAT_WIN[i].load(Ordering::Relaxed)
        };
        let _ = writeln!(
            out,
            "     - {full_name:52}: {:10.2}/f (count={cnt})",
            cnt as f64 / va_denom
        );
    }
    let _ = writeln!(
        out,
        "     - {:52}: {:10.2}/f (count=0)",
        "cmdlist::resolve_direct_ia_va [deleted in Step 2]",
        0.0
    );
    let z_cp_b = Z_RUNTIME_COPY_BUF_BYTES.load(Ordering::Relaxed);
    let z_cp_c = Z_RUNTIME_COPY_BUF_CALLS.load(Ordering::Relaxed);
    let z_shd = Z_RUNTIME_SHADER_COMPILES.load(Ordering::Relaxed);
    let z_dc = Z_DYN_CBV_CREATED.load(Ordering::Relaxed);
    let z_br = Z_BOUNDED_RSRV_CREATED.load(Ordering::Relaxed);
    let z_reup = Z_REUP_CALLS.load(Ordering::Relaxed);
    let z_up_b = Z_UPRING_BYTES.load(Ordering::Relaxed);
    let z_up_w = Z_UPRING_WRAPS.load(Ordering::Relaxed);
    let z_db = Z_DEPTH_BLITS.load(Ordering::Relaxed);
    let _ = writeln!(out, "  2. Runtime CopyBufferRegion B/frame: {:10.1} B = {:.3} MiB/f (calls={:.2}/f, total_calls={z_cp_c})", z_cp_b as f64 / nf, z_cp_b as f64 / (1048576.0 * nf), z_cp_c as f64 / nf);
    let _ = writeln!(out, "  4. Runtime shader compiles / frame : {:10.2} (total={z_shd})", z_shd as f64 / nf);
    let _ = writeln!(out, "  5. Dynamic CBV + BoundedSRV / frame: {:10.2} (dyncbv={:.2}/f [tot={z_dc}], bounded_rsrv={:.2}/f [tot={z_br}])", (z_dc + z_br) as f64 / nf, z_dc as f64 / nf, z_br as f64 / nf);
    let _ = writeln!(out, "  6. Texture re-uploads (reup)/frame : {:10.2} (total={z_reup})", z_reup as f64 / nf);
    let _ = writeln!(out, "  7. Transient ring bytes & wraps    : {:10.1} B/f ({:.3} MiB/f), wraps={z_up_w} ({:.3}/f)", z_up_b as f64 / nf, z_up_b as f64 / (1048576.0 * nf), z_up_w as f64 / nf);
    let _ = writeln!(out, "  8. Fixup passes (Depth)            : depth_blit={:.2}/f (tot={z_db})\n", z_db as f64 / nf);

    // --- Section 2: Native D3D12 Call Statistics ---
    let _ = writeln!(out, "=== [2] D3D12 API CALL STATISTICS (PER FRAME IN 3D WINDOW) ===");
    let sum_rtas_b: u64 = win_f_recs.iter().map(|r| r.rtas_builds_1f).sum();
    let sum_rtas_c: u64 = win_f_recs.iter().map(|r| r.rtas_copies_1f).sum();
    let sum_rt_disp: u64 = win_f_recs.iter().map(|r| r.rt_dispatches_1f).sum();
    let _ = writeln!(
        out,
        "  ExecuteCommandLists={:.1}/f | Draws={:.1}/f | Dispatches={:.1}/f | DispatchMesh={:.1}/f | ExecuteIndirect={:.1}/f",
        D3D_EXEC_CL.load(Ordering::Relaxed) as f64 / nf,
        D3D_DRAWS.load(Ordering::Relaxed) as f64 / nf,
        D3D_DISPATCHES.load(Ordering::Relaxed) as f64 / nf,
        D3D_MESH_DISPATCHES.load(Ordering::Relaxed) as f64 / nf,
        D3D_EXEC_INDIRECT.load(Ordering::Relaxed) as f64 / nf,
    );
    let _ = writeln!(
        out,
        "  RTAS Builds={:.2}/f (tot={sum_rtas_b}) | RTAS Copies/Compactions={:.2}/f (tot={sum_rtas_c}) | RT GI Dispatches={:.2}/f (tot={sum_rt_disp})",
        sum_rtas_b as f64 / nf,
        sum_rtas_c as f64 / nf,
        sum_rt_disp as f64 / nf,
    );
    let _ = writeln!(
        out,
        "  Barriers={:.1}/f | CopyDescriptors={:.1}/f | Game CopyBuffer={:.1}/f | Game CopyTexture={:.1}/f | Present=1.0/f\n",
        D3D_BARRIERS.load(Ordering::Relaxed) as f64 / nf,
        D3D_COPY_DESCS.load(Ordering::Relaxed) as f64 / nf,
        D3D_GAME_COPY_BUF.load(Ordering::Relaxed) as f64 / nf,
        D3D_GAME_COPY_TEX.load(Ordering::Relaxed) as f64 / nf,
    );
    let fg_pso_c = FG_PSO_FRESH_COMPILES.load(Ordering::Relaxed);
    let fg_pso_ms = FG_PSO_FRESH_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let fg_gfx_c = FG_PSO_FRESH_GFX_COMPILES.load(Ordering::Relaxed);
    let fg_gfx_ms = FG_PSO_FRESH_GFX_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let fg_mesh_c = FG_PSO_FRESH_MESH_COMPILES.load(Ordering::Relaxed);
    let fg_mesh_ms = FG_PSO_FRESH_MESH_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let fg_comp_c = FG_PSO_FRESH_COMP_COMPILES.load(Ordering::Relaxed);
    let fg_comp_ms = FG_PSO_FRESH_COMP_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let _ = writeln!(
        out,
        "  Foreground fresh PSO compiles in 3D window: {fg_pso_c} ({:.2}/f, total={fg_pso_ms:.2} ms | gfx={fg_gfx_c}/{fg_gfx_ms:.2} ms, mesh={fg_mesh_c}/{fg_mesh_ms:.2} ms, comp={fg_comp_c}/{fg_comp_ms:.2} ms)",
        fg_pso_c as f64 / nf
    );
    let _ = writeln!(
        out,
        "  Process cumulative foreground PSO summary : {}\n",
        crate::pipeline::fg_fresh_pso_summary()
    );

    // --- Section 2B: ExecuteIndirect Per-Call Command-Count Distribution ---
    let ei_tot = D3D_EXEC_INDIRECT.load(Ordering::Relaxed);
    let ei_gfx = EI_GFX_CALLS.load(Ordering::Relaxed);
    let ei_comp = EI_COMPUTE_CALLS.load(Ordering::Relaxed);
    let ei_cbuf = EI_WITH_CNT_BUF.load(Ordering::Relaxed);
    let _ = writeln!(
        out,
        "  [2B] ExecuteIndirect Per-Call Command-Count (`MaxCommandCount`) Distribution:"
    );
    let _ = writeln!(
        out,
        "    Total={:.2}/f (tot={ei_tot}) | Gfx/Mesh={:.2}/f ({ei_gfx}) | Compute={:.2}/f ({ei_comp}) | WithCountBuffer={:.2}/f ({ei_cbuf}) | FixedCount={:.2}/f ({})",
        ei_tot as f64 / nf,
        ei_gfx as f64 / nf,
        ei_comp as f64 / nf,
        ei_cbuf as f64 / nf,
        ei_tot.saturating_sub(ei_cbuf) as f64 / nf,
        ei_tot.saturating_sub(ei_cbuf),
    );
    let bucket_labels = ["1", "2..4", "5..16", "17..64", "65..256", "257..1024", ">1024"];
    let mut b_parts = Vec::with_capacity(7);
    for (bi, bl) in bucket_labels.iter().enumerate() {
        let bc = EI_MAX_BUCKETS[bi].load(Ordering::Relaxed);
        b_parts.push(format!("max={bl}: {:.2}/f ({bc})", bc as f64 / nf));
    }
    let _ = writeln!(out, "    Buckets: {}", b_parts.join(" | "));
    if let Some(mtx) = EI_EXACT_MAP.get() {
        let mut exact: Vec<_> = mtx.lock().iter().map(|(&k, &v)| (k, v)).collect();
        exact.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.0.cmp(&b.0.0)));
        for ((mc, is_c, has_cb), cnt) in exact.iter().take(20) {
            let pct = if ei_tot > 0 {
                100.0 * (*cnt as f64) / (ei_tot as f64)
            } else {
                0.0
            };
            let _ = writeln!(
                out,
                "      - MaxCommandCount={mc:5} | {:7} | {:11} : {:7.2}/f ({pct:5.1}%, tot={cnt})",
                if *is_c { "Compute" } else { "GfxMesh" },
                if *has_cb { "CountBuffer" } else { "FixedCount" },
                *cnt as f64 / nf
            );
        }
    }

    // --- Section 2C: Per-Frame Resource Creation & DirectStorage Disk I/O ---
    let (exe_cbv, exe_b0_srv, exe_b0_uav) = big0::take_exe_desc_counts();
    let dn_srv = DESC_NEW_BY_KIND[DESC_NEW_SRV].load(Ordering::Relaxed);
    let dn_uav = DESC_NEW_BY_KIND[DESC_NEW_UAV].load(Ordering::Relaxed);
    let dn_cbv = DESC_NEW_BY_KIND[DESC_NEW_CBV].load(Ordering::Relaxed) + exe_cbv;
    let dn_rtv = DESC_NEW_BY_KIND[DESC_NEW_RTV].load(Ordering::Relaxed);
    let dn_dsv = DESC_NEW_BY_KIND[DESC_NEW_DSV].load(Ordering::Relaxed);
    let dn_smp = DESC_NEW_BY_KIND[DESC_NEW_SAMPLER].load(Ordering::Relaxed);
    let dn_b0_srv = DESC_NEW_BY_KIND[DESC_NEW_BIG0_SRV].load(Ordering::Relaxed) + exe_b0_srv;
    let dn_b0_uav = DESC_NEW_BY_KIND[DESC_NEW_BIG0_UAV].load(Ordering::Relaxed) + exe_b0_uav;
    let dn_persist = dn_srv + dn_uav + dn_rtv + dn_dsv + dn_smp;
    let dn_big0_trans = dn_cbv + dn_b0_srv + dn_b0_uav;
    let inline_views: u64 = win_f_recs.iter().map(|r| r.snap.desc_view_cnt).sum();
    let sum_desc_pops: u64 = win_f_recs.iter().map(|r| r.snap.desc_pop_cnt).sum();
    let sum_desc_pop_us: u64 = win_f_recs.iter().map(|r| r.snap.desc_pop_us).sum();
    let created = dn_persist + dn_big0_trans + z_dc + z_br;
    let dn_all_created = created;

    let sum_new_ck_cnt: u64 = win_f_recs.iter().map(|r| r.snap.new_ck_cnt).sum();
    let sum_new_ck_us: u64 = win_f_recs.iter().map(|r| r.snap.new_ck_us).sum();
    let sum_reup_cnt: u64 = win_f_recs.iter().map(|r| r.snap.reup_cnt).sum();
    let sum_reup_us: u64 = win_f_recs.iter().map(|r| r.snap.reup_us).sum();
    let sum_new_img_cnt: u64 = win_f_recs.iter().map(|r| r.snap.new_img_cnt).sum();
    let sum_new_img_us: u64 = win_f_recs.iter().map(|r| r.snap.new_img_us).sum();
    let sum_pso_disk_cnt: u64 = win_f_recs.iter().map(|r| r.snap.pso_disk_cnt).sum();
    let sum_pso_disk_us: u64 = win_f_recs.iter().map(|r| r.snap.pso_disk_us).sum();

    let sum_rt_rd_cnt: u64 = win_f_recs.iter().map(|r| r.snap.rt_rd_cnt).sum();
    let sum_rt_rd_b: u64 = win_f_recs.iter().map(|r| r.snap.rt_rd_bytes).sum();
    let sum_rt_rd_us: u64 = win_f_recs.iter().map(|r| r.snap.rt_rd_us).sum();
    let sum_rt_dsw_cnt: u64 = win_f_recs.iter().map(|r| r.snap.rt_dsw_cnt).sum();
    let sum_rt_dsw_us: u64 = win_f_recs.iter().map(|r| r.snap.rt_dsw_us).sum();
    let sum_rt_dec_cnt: u64 = win_f_recs.iter().map(|r| r.snap.rt_dec_cnt).sum();
    let sum_rt_dec_b: u64 = win_f_recs.iter().map(|r| r.snap.rt_dec_bytes).sum();
    let sum_rt_dec_us: u64 = win_f_recs.iter().map(|r| r.snap.rt_dec_us).sum();

    let sum_bg_rd_cnt: u64 = win_f_recs.iter().map(|r| r.snap.bg_rd_cnt).sum();
    let sum_bg_rd_b: u64 = win_f_recs.iter().map(|r| r.snap.bg_rd_bytes).sum();
    let sum_bg_rd_us: u64 = win_f_recs.iter().map(|r| r.snap.bg_rd_us).sum();
    let sum_bg_dec_cnt: u64 = win_f_recs.iter().map(|r| r.snap.bg_dec_cnt).sum();
    let sum_bg_dec_b: u64 = win_f_recs.iter().map(|r| r.snap.bg_dec_bytes).sum();
    let sum_bg_dec_us: u64 = win_f_recs.iter().map(|r| r.snap.bg_dec_us).sum();

    let ds_tot_rd_cnt = sum_rt_rd_cnt + sum_bg_rd_cnt;
    let ds_tot_rd_b = sum_rt_rd_b + sum_bg_rd_b;
    let ds_tot_dec_cnt = sum_rt_dec_cnt + sum_bg_dec_cnt;
    let ds_tot_dec_b = sum_rt_dec_b + sum_bg_dec_b;
    let ds_tot_dec_ms = (sum_rt_dec_us + sum_bg_dec_us) as f64 / 1000.0;

    let _ = writeln!(
        out,
        "\n  [2C] Per-Frame Resource Creation & Disk / DirectStorage I/O Summary (Window={win_frames}f):"
    );
    let _ = writeln!(
        out,
        "    New Descriptors Created (R7 metric): {:.2}/f (tot={dn_all_created}) | persistent={:.2}/f ({dn_persist}: SRV={dn_srv}, UAV={dn_uav}, RTV={dn_rtv}, DSV={dn_dsv}, Sampler={dn_smp}) | big0_transient={:.2}/f ({dn_big0_trans}: CBV={dn_cbv}, SRV={dn_b0_srv}, UAV={dn_b0_uav}) | inline_r0_views={:.2}/f ({inline_views}) | pc_snapshots={:.1}/f ({:.3} ms/f)",
        dn_all_created as f64 / nf,
        dn_persist as f64 / nf,
        dn_big0_trans as f64 / nf,
        inline_views as f64 / nf,
        sum_desc_pops as f64 / nf,
        sum_desc_pop_us as f64 / (1000.0 * nf),
    );
    let _ = writeln!(out, "    View writes: {:.2}/f; TLAS roots: scene={} empty={}", created as f64 / nf,
        SCENE_TLAS.load(Ordering::Relaxed), EMPTY_TLAS.load(Ordering::Relaxed));
    let _ = writeln!(out, "    PC CopyDescriptors: {:.2} calls/f ({:.3} ms/f), inline views {:.3} ms/f",
        TABLE_COPIES.load(Ordering::Relaxed) as f64 / nf,
        TABLE_COPY_NS.load(Ordering::Relaxed) as f64 / (1e6 * nf),
        win_f_recs.iter().map(|r| r.snap.desc_view_ns).sum::<u64>() as f64 / (1e6 * nf));
    let dp = crate::desc_pool::read_prof_stats();
    let _ = writeln!(
        out,
        "    Native Desc Pool  : 1slot_direct=(pool0={:.1}/f, p380_gpu={:.1}/f, p380_pub={:.1}/f) | big0_raw=(lazy={:.1}/f, consec_skip={:.1}/f, p380_hit={:.1}/f, p380_miss={:.1}/f, dyn_ctx_hit={:.1}/f, dyn_ctx_mat={:.1}/f, fb={:.1}/f, rot={})",
        dp.direct_1slot_pool0 as f64 / nf,
        dp.direct_1slot_static_gpu as f64 / nf,
        dp.direct_1slot_static_pub as f64 / nf,
        dp.raw_lazy_writes as f64 / nf,
        dp.raw_consec_skip as f64 / nf,
        dp.raw_static_hit as f64 / nf,
        dp.raw_static_miss as f64 / nf,
        dp.raw_dyn_ctx_hit as f64 / nf,
        dp.raw_dyn_ctx_mat as f64 / nf,
        dp.raw_fallback_direct as f64 / nf,
        dp.raw_bank_rotations,
    );
    let tot_new_tex = sum_new_ck_cnt + sum_new_img_cnt;
    let tot_new_tex_ms = (sum_new_ck_us + sum_new_img_us) as f64 / 1000.0;
    let _ = writeln!(
        out,
        "    New Textures Created    : {:.2}/f (tot={tot_new_tex}, {:.3} ms/f, tot={tot_new_tex_ms:.2} ms) | cooked_tex={:.2}/f ({sum_new_ck_cnt}, {:.3} ms/f) | sga_image={:.2}/f ({sum_new_img_cnt}, {:.3} ms/f) | sparse_mip_stream={:.2}/f ({sum_reup_cnt}, {:.3} ms/f)",
        tot_new_tex as f64 / nf,
        tot_new_tex_ms / nf,
        sum_new_ck_cnt as f64 / nf,
        sum_new_ck_us as f64 / (1000.0 * nf),
        sum_new_img_cnt as f64 / nf,
        sum_new_img_us as f64 / (1000.0 * nf),
        sum_reup_cnt as f64 / nf,
        sum_reup_us as f64 / (1000.0 * nf),
    );
    let _ = writeln!(
        out,
        "    PSO Disk-Cache Loads    : {:.2}/f (tot={sum_pso_disk_cnt}, {:.3} ms/f, tot={:.2} ms)",
        sum_pso_disk_cnt as f64 / nf,
        sum_pso_disk_us as f64 / (1000.0 * nf),
        sum_pso_disk_us as f64 / 1000.0,
    );
    let _ = writeln!(
        out,
        "    DirectStorage Disk Reads: {:.2}/f (tot={ds_tot_rd_cnt}) | Disk Read={:.3} MiB/f (tot={:.2} MiB) | RT/Caller=(reads={sum_rt_rd_cnt}, {:.2} MiB, read={:.2}ms, submit_wait={sum_rt_dsw_cnt}/{:.2}ms) | BG_Workers=(reads={sum_bg_rd_cnt}, {:.2} MiB, read={:.2}ms)",
        ds_tot_rd_cnt as f64 / nf,
        ds_tot_rd_b as f64 / (1048576.0 * nf),
        ds_tot_rd_b as f64 / 1048576.0,
        sum_rt_rd_b as f64 / 1048576.0,
        sum_rt_rd_us as f64 / 1000.0,
        sum_rt_dsw_us as f64 / 1000.0,
        sum_bg_rd_b as f64 / 1048576.0,
        sum_bg_rd_us as f64 / 1000.0,
    );
    let _ = writeln!(
        out,
        "    DirectStorage Zlib Decomp: {:.2}/f (tot={ds_tot_dec_cnt}) | Decompressed={:.3} MiB/f (tot={:.2} MiB) | Decomp CPU={:.3} ms/f (tot={ds_tot_dec_ms:.2} ms | RT={sum_rt_dec_cnt}/{:.2}ms, BG={sum_bg_dec_cnt}/{:.2}ms)",
        ds_tot_dec_cnt as f64 / nf,
        ds_tot_dec_b as f64 / (1048576.0 * nf),
        ds_tot_dec_b as f64 / 1048576.0,
        ds_tot_dec_ms / nf,
        sum_rt_dec_us as f64 / 1000.0,
        sum_bg_dec_us as f64 / 1000.0,
    );

    // --- Section 2D: Window VRAM vs Budget, Commit Memory & Texture Eviction/Reload ---
    let wm = WIN_MEM_TELEM
        .get()
        .map(|m| *m.lock())
        .unwrap_or_default();
    let ev = tex_cooked::prof_read_evict_reload_snap();
    let to_mib = |b: u64| b as f64 / 1048576.0;
    let _ = writeln!(
        out,
        "\n  [2D] Window Memory (VRAM vs Budget, Commit) & Texture Eviction/Reload (sampled_frames={}):",
        wm.sampled_frames
    );
    let _ = writeln!(
        out,
        "    DXGI LOCAL VRAM Usage   : min={:.1} MiB | max={:.1} MiB | end={:.1} MiB (start={:.1} MiB)",
        to_mib(wm.min_local_u),
        to_mib(wm.max_local_u),
        to_mib(wm.end_local_u),
        to_mib(wm.start_local_u),
    );
    let _ = writeln!(
        out,
        "    DXGI LOCAL VRAM Budget  : min={:.1} MiB | max={:.1} MiB | end={:.1} MiB | over_budget={} ({}/{} frames, max_delta={:+.1} MiB, end_delta={:+.1} MiB)",
        to_mib(wm.min_local_b),
        to_mib(wm.max_local_b),
        to_mib(wm.end_local_b),
        wm.over_budget_frames > 0,
        wm.over_budget_frames,
        wm.sampled_frames,
        wm.max_over_budget_bytes as f64 / 1048576.0,
        ((wm.end_local_u as i64) - (wm.end_local_b as i64)) as f64 / 1048576.0,
    );
    let _ = writeln!(
        out,
        "    DXGI NON_LOCAL (Shared) : min={:.1} MiB | max={:.1} MiB | end={:.1} MiB (budget_end={:.1} MiB)",
        to_mib(wm.min_nonlocal_u),
        to_mib(wm.max_nonlocal_u),
        to_mib(wm.end_nonlocal_u),
        to_mib(wm.end_nonlocal_b),
    );
    let _ = writeln!(
        out,
        "    Process Private Commit  : min={:.1} MiB | max={:.1} MiB | end={:.1} MiB (process_peak={:.1} MiB) | WorkingSet: min={:.1} MiB, max={:.1} MiB, end={:.1} MiB",
        to_mib(wm.min_commit),
        to_mib(wm.max_commit),
        to_mib(wm.end_commit),
        to_mib(wm.peak_commit),
        to_mib(wm.min_ws),
        to_mib(wm.max_ws),
        to_mib(wm.end_ws),
    );
    let _ = writeln!(
        out,
        "    Tex Evict & Reload      : unmap_evict_delta={} ({:.2} MiB) | whole_tex_retired_win={} ({:.2} MiB, session={}) -> whole_tex_reloaded_win={} ({:.2} MiB, session={}) | sparse_mips_evicted_win={} ({:.2} MiB, session={}) -> sparse_mips_reloaded_win={} ({:.2} MiB, session={})\n",
        wm.end_unmap_evict_cnt.saturating_sub(wm.start_unmap_evict_cnt),
        to_mib(wm.end_unmap_evict_bytes.saturating_sub(wm.start_unmap_evict_bytes)),
        ev.win_whole_tex_retired,
        to_mib(ev.win_whole_tex_retired_bytes),
        ev.tot_whole_tex_retired,
        ev.win_whole_tex_reloaded,
        to_mib(ev.win_whole_tex_reloaded_bytes),
        ev.tot_whole_tex_reloaded,
        ev.win_sparse_mips_evicted,
        to_mib(ev.win_sparse_mips_evicted_bytes),
        ev.tot_sparse_mips_evicted,
        ev.win_sparse_mips_reloaded,
        to_mib(ev.win_sparse_mips_reloaded_bytes),
        ev.tot_sparse_mips_reloaded,
    );
    tex_cooked::append_prof_evict_reload_detail(&mut out);
    crate::buffer::append_prof_up_uav_report(&mut out, nf);

    // --- Section 3: Per-Queue & Per-Pass Hardware D3D12 GPU Timestamps ---
    let mut per_frame_gpu_copy: FxHashMap<u64, FrameGpuSnap> = FxHashMap::default();
    let _ = writeln!(
        out,
        "=== [3] HARDWARE D3D12 GPU TIMESTAMPS (PER QUEUE & PER PASS) ==="
    );
    if let Some(ts) = gpu_ts() {
        let tot = ts.totals.lock();
        per_frame_gpu_copy = tot.per_frame_gpu.clone();
        let gf = tot.frames.max(1) as f64;
        let global_u_ms = tot.global_union_ns / (1e6 * gf);
        let direct_u_ms = tot.direct_union_ns / (1e6 * gf);
        let compute_u_ms = tot.compute_union_ns / (1e6 * gf);
        let upload_u_ms = tot.upload_union_ns / (1e6 * gf);
        let gpu_idle_ms = (ms_per_frame - global_u_ms).max(0.0);

        let _ = writeln!(
            out,
            "  [3A] Queue Busy Union (Harvested GPU frames={}/{} | dropped_slots={}):",
            tot.frames,
            win_frames,
            tot.dropped_slots
        );
        let _ = writeln!(
            out,
            "    Global GPU Busy Union = {global_u_ms:.3} ms/f ({:.1}% of frame) | GPU Idle = {gpu_idle_ms:.3} ms/f ({:.1}%)",
            100.0 * global_u_ms / ms_per_frame.max(1e-6),
            100.0 * gpu_idle_ms / ms_per_frame.max(1e-6),
        );
        let _ = writeln!(
            out,
            "    Per-Queue Busy Union  : Q_DIRECT_0={direct_u_ms:.3} ms/f | Q_COMPUTE_0..3={compute_u_ms:.3} ms/f | Q_UPLOAD={upload_u_ms:.3} ms/f"
        );
        for t in 0..GPU_TAG_COUNT {
            let ms = tot.tag_ns[t] / (1e6 * gf);
            let cnt = tot.tag_cnt[t] as f64 / gf;
            let (name, cat) = gpu_tag_meta(t as u8);
            let _ = writeln!(out, "      [{cat:8}] {name:46}: {ms:7.3} ms/f ({cnt:5.1} CLs/f)");
        }

        // Compute total pass GPU sum for % of GPU work
        let rtas_sum_ns: f64 = tot.rtas_row_ns.iter().sum();
        let gi_sum_ns: f64 = tot.gi_rows.values().map(|v| v.0).sum();
        let cs_sum_ns: f64 = tot.cs_rows.values().map(|v| v.0).sum();
        let gfx_sum_ns: f64 = tot.gfx_rows.values().map(|v| v.0).sum();
        let spec_sum_ns: f64 = tot.special_ns.iter().sum();
        let all_pass_sum_ms =
            (rtas_sum_ns + gi_sum_ns + cs_sum_ns + gfx_sum_ns + spec_sum_ns) / (1e6 * gf);

        let _ = writeln!(
            out,
            "\n  [3B] Mandatory Individual RTAS & GI Dispatch Rows (homog_batches={} mixed_batches={}):",
            tot.rtas_homog_batches,
            tot.rtas_mixed_batches
        );
        let _ = writeln!(
            out,
            "    {:72} | {:>9} | {:>8} | {:>8} | {:>10}",
            "Pass / Dispatch Row",
            "ms/frame",
            "%Frame",
            "%GPUSum",
            "Count/f"
        );
        let _ = writeln!(out, "    {}", "-".repeat(119));
        let all_rows = [
            RtasRow::BlasStaticFull,
            RtasRow::BlasStaticUpdate,
            RtasRow::BlasDynamicFull,
            RtasRow::BlasDynamicUpdate,
            RtasRow::TlasFull,
            RtasRow::TlasUpdate,
            RtasRow::Compaction,
            RtasRow::PostbuildQuery,
        ];
        for r in all_rows {
            let ms = tot.rtas_row_ns[r as usize] / (1e6 * gf);
            let cnt = tot.rtas_row_cnt[r as usize] as f64 / gf;
            let pf = 100.0 * ms / ms_per_frame.max(1e-6);
            let pg = 100.0 * ms / all_pass_sum_ms.max(1e-6);
            let _ = writeln!(
                out,
                "    {:72} | {:9.3} | {:7.2}% | {:7.2}% | {:10.2}",
                r.label(),
                ms,
                pf,
                pg,
                cnt
            );
        }

        let mut gi_sorted: Vec<_> = tot.gi_rows.iter().collect();
        gi_sorted.sort_by(|a, b| {
            a.0.ordinal
                .cmp(&b.0.ordinal)
                .then_with(|| b.1.0.total_cmp(&a.1.0))
        });
        for (gk, v) in &gi_sorted {
            let (ns, cnt_tot) = **v;
            let ms = ns / (1e6 * gf);
            let cnt = cnt_tot as f64 / gf;
            let pf = 100.0 * ms / ms_per_frame.max(1e-6);
            let pg = 100.0 * ms / all_pass_sum_ms.max(1e-6);
            let qstr = if gk.queue_kind == 2 { "Q_COMP" } else { "Q_DIR" };
            let dstr = if gk.is_indirect {
                format!("ExecInd(max={})", gk.gx)
            } else {
                format!("{}x{}x{}", gk.gx, gk.gy, gk.gz)
            };
            let sname =
                crate::shaders::lookup_name(&gk.cs_key).unwrap_or("<unnamed_gi_cs>");
            let row_name = format!(
                "GI #{}: {} [{} {}, {}]",
                gk.ordinal,
                sname,
                qstr,
                dstr,
                hex_short_key(&gk.cs_key)
            );
            let _ = writeln!(
                out,
                "    {:72} | {:9.3} | {:7.2}% | {:7.2}% | {:10.2}",
                row_name,
                ms,
                pf,
                pg,
                cnt
            );
        }
        let _ = writeln!(
            out,
            "    {:72} | {:9.3} | {:7.2}% | {:7.2}% |",
            "--> SUBTOTAL: RTAS Build/Update/Compact/Postbuild + All GI RayQuery",
            (rtas_sum_ns + gi_sum_ns) / (1e6 * gf),
            100.0 * ((rtas_sum_ns + gi_sum_ns) / (1e6 * gf)) / ms_per_frame.max(1e-6),
            100.0 * ((rtas_sum_ns + gi_sum_ns) / (1e6 * gf)) / all_pass_sum_ms.max(1e-6),
        );

        // Build unified full-frame Pass / Dispatch-Group table sorted largest -> smallest!
        let p95_win = |samples: Option<&Vec<f32>>| -> f64 {
            let Some(v) = samples else { return 0.0 };
            if v.is_empty() || tot.frames == 0 {
                return 0.0;
            }
            let n = tot.frames as usize;
            let zeros = n.saturating_sub(v.len());
            let idx = ((n as f64) * 0.95).floor() as usize;
            let idx = idx.min(n - 1);
            if idx < zeros {
                return 0.0;
            }
            let mut s = v.clone();
            s.sort_by(|a, b| a.total_cmp(b));
            s[(idx - zeros).min(s.len() - 1)] as f64
        };
        struct UnifiedPassRow {
            name: String,
            queue_tag: &'static str,
            ms: f64,
            p95_ms: f64,
            cnt: f64,
        }
        let mut full_rows: Vec<UnifiedPassRow> = Vec::with_capacity(256);

        for r in all_rows {
            let ms = tot.rtas_row_ns[r as usize] / (1e6 * gf);
            let cnt = tot.rtas_row_cnt[r as usize] as f64 / gf;
            if ms > 0.0 || cnt > 0.0 {
                full_rows.push(UnifiedPassRow {
                    name: r.label().to_string(),
                    queue_tag: "RTAS",
                    ms,
                    p95_ms: p95_win(Some(&tot.rtas_row_fms[r as usize])),
                    cnt,
                });
            }
        }
        for (gk, v) in &gi_sorted {
            let (ns, cnt_tot) = **v;
            let ms = ns / (1e6 * gf);
            let cnt = cnt_tot as f64 / gf;
            let qtag = if gk.queue_kind == 2 { "Q_COMP" } else { "Q_DIR" };
            let dstr = if gk.is_indirect {
                format!("ExecInd(max={})", gk.gx)
            } else {
                format!("{}x{}x{}", gk.gx, gk.gy, gk.gz)
            };
            let sname =
                crate::shaders::lookup_name(&gk.cs_key).unwrap_or("<unnamed_gi_cs>");
            full_rows.push(UnifiedPassRow {
                name: format!(
                    "GI #{}: {} [{}, {}]",
                    gk.ordinal,
                    sname,
                    dstr,
                    hex_short_key(&gk.cs_key)
                ),
                queue_tag: qtag,
                ms,
                p95_ms: p95_win(tot.gi_row_fms.get(gk)),
                cnt,
            });
        }

        let mut cs_grouped: FxHashMap<(u8, String), (f64, u64)> = FxHashMap::default();
        for (ck, val) in &tot.cs_rows {
            let (ns, cnt_tot) = *val;
            let gname = classify_cs_group(crate::shaders::lookup_name(&ck.cs_key), &ck.cs_key);
            let e = cs_grouped.entry((ck.queue_kind, gname)).or_insert((0.0, 0));
            e.0 += ns;
            e.1 += cnt_tot;
        }
        for ((qk, gname), (ns, cnt_tot)) in cs_grouped {
            let p95_ms = p95_win(tot.cs_group_fms.get(&(qk, gname.clone())));
            full_rows.push(UnifiedPassRow {
                name: gname,
                queue_tag: if qk == 2 { "Q_COMP" } else { "Q_DIR" },
                ms: ns / (1e6 * gf),
                p95_ms,
                cnt: cnt_tot as f64 / gf,
            });
        }

        let mut gfx_grouped: FxHashMap<String, (f64, u64)> = FxHashMap::default();
        for (gk, &(ns, draws, mesh_d)) in &tot.gfx_rows {
            let gname = classify_gfx_group(gk, crate::shaders::lookup_name(&gk.primary_key));
            let e = gfx_grouped.entry(gname).or_insert((0.0, 0));
            e.0 += ns;
            e.1 += draws + mesh_d;
        }
        for (gname, (ns, cnt_tot)) in gfx_grouped {
            let p95_ms = p95_win(tot.gfx_group_fms.get(&gname));
            full_rows.push(UnifiedPassRow {
                name: gname,
                queue_tag: "Q_DIR",
                ms: ns / (1e6 * gf),
                p95_ms,
                cnt: cnt_tot as f64 / gf,
            });
        }

        for sp_op in [
            SpecialGpuOp::T1MaterialDepthPs,
            SpecialGpuOp::PresentSwapChainBlit,
            SpecialGpuOp::ClearTargets,
            SpecialGpuOp::GameCopy,
            SpecialGpuOp::SrClearRadiance,
            SpecialGpuOp::CpuReadbackCopy,
        ] {
            let ms = tot.special_ns[sp_op as usize] / (1e6 * gf);
            let cnt = tot.special_cnt[sp_op as usize] as f64 / gf;
            if ms > 0.0 || cnt > 0.0 {
                full_rows.push(UnifiedPassRow {
                    name: sp_op.label().to_string(),
                    queue_tag: "Q_DIR/CP",
                    ms,
                    p95_ms: p95_win(Some(&tot.special_fms[sp_op as usize])),
                    cnt,
                });
            }
        }

        full_rows.sort_by(|a, b| b.ms.total_cmp(&a.ms));
        let _ = writeln!(
            out,
            "\n  [3C] Complete Per-Pass / Dispatch-Group GPU Table (ALL {} rows, Sorted by GPU ms/frame, Sum={all_pass_sum_ms:.3} ms/f):",
            full_rows.len()
        );
        let _ = writeln!(
            out,
            "    {:>3} | {:<8} | {:68} | {:>9} | {:>9} | {:>8} | {:>8} | {:>10}",
            "#",
            "Queue",
            "Pass / Dispatch Group",
            "ms/frame",
            "P95(ms)",
            "%Frame",
            "%GPUSum",
            "Draws|Disp/f"
        );
        let _ = writeln!(out, "    {}", "-".repeat(140));
        for (idx, r) in full_rows.iter().enumerate() {
            let pf = 100.0 * r.ms / ms_per_frame.max(1e-6);
            let pg = 100.0 * r.ms / all_pass_sum_ms.max(1e-6);
            let _ = writeln!(
                out,
                "    {:3} | {:<8} | {:68} | {:9.3} | {:9.3} | {:7.2}% | {:7.2}% | {:10.2}",
                idx + 1,
                r.queue_tag,
                r.name,
                r.ms,
                r.p95_ms,
                pf,
                pg,
                r.cnt
            );
        }

        // [3D] Top-35 Individual Non-RT Compute & Graphics Shaders
        let mut indiv_cs: Vec<_> = tot.cs_rows.iter().collect();
        indiv_cs.sort_by(|a, b| b.1.0.total_cmp(&a.1.0));
        let _ = writeln!(
            out,
            "\n  [3D] Top-30 Individual Non-RT Compute Shaders by GPU ms/frame:"
        );
        for (idx, (ck, v)) in indiv_cs.iter().take(30).enumerate() {
            let (ns, cnt_tot) = **v;
            let ms = ns / (1e6 * gf);
            let cnt = cnt_tot as f64 / gf;
            let qtag = if ck.queue_kind == 2 { "Q_COMP" } else { "Q_DIR" };
            let sname = crate::shaders::lookup_name(&ck.cs_key).unwrap_or("<unnamed_cs>");
            let _ = writeln!(
                out,
                "    #{:2} [{qtag:6}] {ms:8.3} ms/f ({:5.2}% frame, {cnt:7.2}/f) {} ({})",
                idx + 1,
                100.0 * ms / ms_per_frame.max(1e-6),
                sname,
                hex_full_key(&ck.cs_key)
            );
        }

        // [3D-GFX] Top-50 Individual Graphics/Mesh ProgHashes by GPU ms/frame (for Other Raster / GBuffer breakdown)
        let mut indiv_gfx: Vec<_> = tot.gfx_rows.iter().collect();
        indiv_gfx.sort_by(|a, b| b.1.0.total_cmp(&a.1.0));
        let _ = writeln!(
            out,
            "\n  [3D-GFX] Top-50 Individual Graphics/Mesh Rows by GPU ms/frame (split_pso={}, total_rows={}):",
            split_gfx_pso_enabled(),
            indiv_gfx.len()
        );
        for (idx, (gk, v)) in indiv_gfx.iter().take(50).enumerate() {
            let (ns, draws, mesh_d) = **v;
            let ms = ns / (1e6 * gf);
            let dr_f = draws as f64 / gf;
            let ms_f = mesh_d as f64 / gf;
            let gname = classify_gfx_group(gk, crate::shaders::lookup_name(&gk.primary_key));
            let ph = u64::from_le_bytes(gk.primary_key[0..8].try_into().unwrap_or([0u8; 8]));
            let sname = crate::shaders::lookup_name(&gk.primary_key).unwrap_or("<gfx_prog>");
            let _ = writeln!(
                out,
                "    #{:2} {ms:8.3} ms/f ({:5.2}% frame, dr={dr_f:7.1}/f mesh={ms_f:6.1}/f) [{}RTV{} {}x{}] prog={ph:016x} {} | {gname}",
                idx + 1,
                100.0 * ms / ms_per_frame.max(1e-6),
                gk.rtv_cnt,
                if gk.has_dsv { "+DSV" } else { "" },
                gk.vp_w,
                gk.vp_h,
                sname,
            );
        }

        // [3F] Per-Site GPU->CPU Readback (`rb_cp`) & `img_map` Upload (`map_up`) Caller Census
        let _ = writeln!(
            out,
            "\n  [3F] GPU->CPU Readback (`rb_cp`) & `img_map` Upload (`map_up`) Census (window frames={}):",
            tot.frames
        );
        if let Some(m) = PROF_READBACK_CENSUS.get() {
            let mut rows: Vec<_> = m.lock().iter().map(|(&k, &v)| (k, v)).collect();
            rows.sort_by(|a, b| b.1.1.cmp(&a.1.1).then_with(|| b.1.0.cmp(&a.1.0)));
            let tot_c: u64 = rows.iter().map(|r| r.1.0).sum();
            let tot_b: u64 = rows.iter().map(|r| r.1.1).sum();
            let _ = writeln!(
                out,
                "    Readbacks (`rb_cp`): total={:.2}/f ({:.3} MiB/f, raw={} calls / {:.2} MiB)",
                tot_c as f64 / gf,
                tot_b as f64 / (1048576.0 * gf),
                tot_c,
                tot_b as f64 / 1048576.0,
            );
            for (k, (cnt, bytes)) in rows.iter().take(40) {
                let _ = writeln!(
                    out,
                    "      - {:22} | {:4}x{:<4} fmt={:3} ({:7} B) | {:6.2}/f | {:6.3} MiB/f (tot={} / {:.2} MiB)",
                    k.site,
                    k.w,
                    k.h,
                    k.fmt,
                    k.bytes,
                    *cnt as f64 / gf,
                    *bytes as f64 / (1048576.0 * gf),
                    cnt,
                    *bytes as f64 / 1048576.0,
                );
            }
        }
        if let Some(m) = PROF_IMG_MAP_CENSUS.get() {
            let mut rows: Vec<_> = m.lock().iter().map(|(k, &v)| (k.clone(), v)).collect();
            rows.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| b.1.1.cmp(&a.1.1)));
            let tot_c: u64 = rows.iter().map(|r| r.1.0).sum();
            let tot_b: u64 = rows.iter().map(|r| r.1.1).sum();
            let _ = writeln!(
                out,
                "    `img_map` Uploads (`map_up`): total={:.2}/f ({:.3} MiB/f, raw={} calls / {:.2} MiB)",
                tot_c as f64 / gf,
                tot_b as f64 / (1048576.0 * gf),
                tot_c,
                tot_b as f64 / 1048576.0,
            );
            for (k, (cnt, bytes)) in rows.iter().take(40) {
                let _ = writeln!(
                    out,
                    "      - {:6.2}/f | {:6.3} MiB/f | {:4}x{:<4} fmt={:3} sub={} ({:7} B) copy_q={} | {}",
                    *cnt as f64 / gf,
                    *bytes as f64 / (1048576.0 * gf),
                    k.w,
                    k.h,
                    k.fmt,
                    k.subres,
                    k.bytes,
                    u8::from(k.copy_compat),
                    k.caller_chain,
                );
            }
        }

        if prof_per_pso_enabled() {
            let gfx_total_ms = (gfx_sum_ns / (1e6 * gf)).max(1e-6);
            // Aggregate per (prog_hash, bucket) and overall per prog_hash
            let mut by_pso: FxHashMap<u64, (f64, u64, u64, String)> = FxHashMap::default();
            let mut by_bucket: FxHashMap<&'static str, FxHashMap<u64, (f64, u64, u64)>> =
                FxHashMap::default();
            for (gk, &(ns, draws, mesh_d)) in &tot.gfx_rows {
                let h = u64::from_le_bytes(gk.primary_key[0..8].try_into().unwrap_or([0; 8]));
                let gname = crate::shaders::lookup_gfx_name(h);
                let grp = classify_gfx_group(gk, gname);
                let bucket: &'static str = if grp.contains("GBuffer") || gk.rtv_cnt >= 5 {
                    "GBuffer 6RTV"
                } else if grp.contains("Deferred Lighting") {
                    "Deferred Lighting"
                } else if grp.contains("CascadeShadows") {
                    "CascadeShadows"
                } else if grp.contains("DepthPrepass") {
                    "DepthPrepass"
                } else if gk.rtv_cnt == 1 && gk.has_dsv {
                    "Forward 1RTV+DSV"
                } else {
                    "Other GFX"
                };
                let e = by_pso.entry(h).or_insert_with(|| (0.0, 0, 0, grp.clone()));
                e.0 += ns;
                e.1 += draws;
                e.2 += mesh_d;
                let be = by_bucket.entry(bucket).or_default().entry(h).or_insert((0.0, 0, 0));
                be.0 += ns;
                be.1 += draws;
                be.2 += mesh_d;
            }
            let mut pso_sorted: Vec<_> = by_pso.into_iter().collect();
            pso_sorted.sort_by(|a, b| b.1.0.total_cmp(&a.1.0));
            let _ = writeln!(
                out,
                "\n  [3G] Per-GFX-PSO Breakdown (GTA6_PROF_PER_PSO=1, unique_psos={}, gfx_sum={gfx_total_ms:.3} ms/f, dropped_slots={}):",
                pso_sorted.len(),
                tot.dropped_slots
            );
            let _ = writeln!(
                out,
                "    Top-60 GFX PSOs Overall:"
            );
            for (idx, (h, (ns, draws, mesh_d, grp))) in pso_sorted.iter().take(60).enumerate() {
                let ms = ns / (1e6 * gf);
                let df = *draws as f64 / gf;
                let mf = *mesh_d as f64 / gf;
                let pname = crate::shaders::lookup_gfx_name(*h).unwrap_or("<unnamed_gfx_pso>");
                let _ = writeln!(
                    out,
                    "    #{:2} {ms:8.3} ms/f ({:5.2}% frame, {:5.2}% gfx, d={df:6.1}/f m={mf:6.1}/f) {h:016x} [{grp}] {pname}",
                    idx + 1,
                    100.0 * ms / ms_per_frame.max(1e-6),
                    100.0 * ms / gfx_total_ms,
                );
            }
            for bucket in [
                "GBuffer 6RTV",
                "Deferred Lighting",
                "CascadeShadows",
                "DepthPrepass",
                "Forward 1RTV+DSV",
                "Other GFX",
            ] {
                let Some(bmap) = by_bucket.get(bucket) else { continue };
                let mut rows: Vec<_> = bmap.iter().collect();
                rows.sort_by(|a, b| b.1.0.total_cmp(&a.1.0));
                let bsum_ms: f64 = rows.iter().map(|(_, v)| v.0).sum::<f64>() / (1e6 * gf);
                let _ = writeln!(
                    out,
                    "\n    [3F.{bucket}] Top-20 GFX PSOs (bucket_sum={bsum_ms:.3} ms/f, unique={}):",
                    rows.len()
                );
                for (idx, &(&h, &(ns, draws, mesh_d))) in rows.iter().take(20).enumerate() {
                    let ms = ns / (1e6 * gf);
                    let df = draws as f64 / gf;
                    let mf = mesh_d as f64 / gf;
                    let pname = crate::shaders::lookup_gfx_name(h).unwrap_or("<unnamed_gfx_pso>");
                    let _ = writeln!(
                        out,
                        "      #{:2} {ms:8.3} ms/f ({:5.2}% bucket, d={df:6.1}/f m={mf:6.1}/f) {h:016x} {pname}",
                        idx + 1,
                        100.0 * ms / bsum_ms.max(1e-6),
                    );
                }
            }
        }

        // [3E] Per-Call-Site RTAS Build / Update / Copy Census (`二.4.b`)
        let mut site_list: Vec<_> = tot.rtas_sites.iter().collect();
        site_list.sort_by(|a, b| b.1.items.cmp(&a.1.items).then_with(|| b.1.gpu_ns.total_cmp(&a.1.gpu_ns)));
        let _ = writeln!(
            out,
            "\n  [3E] Per-Call-Site RTAS Build / Update / Compaction Census (for 二.4.b):"
        );
        for (sk, acc) in &site_list {
            let qtag = if sk.queue_kind == 2 { "Q_COMP" } else { "Q_DIR" };
            let kind_str = if sk.is_copy {
                "COMPACT_COPY"
            } else if sk.is_top {
                if (sk.raw_flags & 0x20) != 0 {
                    "TLAS_UPDATE"
                } else {
                    "TLAS_FULL"
                }
            } else {
                let dyn_b = (sk.raw_flags & 0x29) != 0;
                match (dyn_b, (sk.raw_flags & 0x20) != 0) {
                    (false, false) => "BLAS_STATIC_FULL",
                    (false, true) => "BLAS_STATIC_UPDATE",
                    (true, false) => "BLAS_DYNAMIC_FULL",
                    (true, true) => "BLAS_DYNAMIC_UPDATE",
                }
            };
            let vb_str = match sk.vb_kind {
                1 => "reg_gpu(dedicated/sidecar)",
                2 => "slab_gpu(Default/UploadSlab)",
                3 => "big0_gpu",
                4 => "other_va",
                _ => "n/a",
            };
            let avg_g = (acc.total_geoms as f64) / (acc.items.max(1) as f64);
            let min_g = if acc.min_geoms == u32::MAX { 0 } else { acc.min_geoms };
            let _ = writeln!(
                out,
                "    - [{qtag:6}] site=exe+{:#010x} <- exe+{:#010x} <- exe+{:#010x} | {:19} | flags={} | postbuild={} | vb={vb_str}",
                sk.leaf_rva,
                sk.caller1_rva,
                sk.caller2_rva,
                kind_str,
                format_rtas_flags(sk.raw_flags),
                sk.has_postbuild,
            );
            let _ = writeln!(
                out,
                "        items={:.2}/f (tot={}) | batches={:.2}/f (tot={}) | postbuild_q={:.2}/f | geoms_or_insts/item={min_g}/{avg_g:.1}/{} (tot={:.1}/f) | tris={:.1}/f | GPU={:.3} ms/f",
                acc.items as f64 / gf,
                acc.items,
                acc.batches as f64 / gf,
                acc.batches,
                acc.postbuild_descs as f64 / gf,
                acc.max_geoms,
                acc.total_geoms as f64 / gf,
                acc.total_tris as f64 / gf,
                acc.gpu_ns / (1e6 * gf),
            );
        }
        crate::dxr::append_prof_dyn_blas_report(&mut out, nf);
        crate::diag_gpu_audit::append_report(&mut out, nf);
        crate::diag_desc_audit::append_report(&mut out, nf);
        let _ = writeln!(out);
    }

    // --- Section 4 & 5: CPU Stack Sampler + `dxr.rs` Sub-Function Breakdown + Render Wait Sites ---
    let mut pres_total = 0usize;
    let mut pres_active = 0usize;
    let mut pres_active_cyc: u128 = 0;
    let mut pres_buckets: FxHashMap<(String, &'static str), usize> = FxHashMap::default();
    let mut pres_cat_cnt: FxHashMap<&'static str, usize> = FxHashMap::default();
    let mut pres_wait_sites: FxHashMap<String, usize> = FxHashMap::default();

    let mut main_total = 0usize;
    let mut main_active = 0usize;
    let mut main_active_cyc: u128 = 0;
    let mut main_wait_wall_smp = 0usize;
    let mut main_buckets: FxHashMap<(String, &'static str), usize> = FxHashMap::default();
    let mut main_wait_sites: FxHashMap<String, usize> = FxHashMap::default();
    let mut main_inc_funcs: FxHashMap<String, (usize, usize, u128)> = FxHashMap::default();

    let mut worker_total = 0usize;
    let mut worker_total_cyc: u128 = 0;
    let mut worker_buckets_cyc: FxHashMap<(String, &'static str), u128> = FxHashMap::default();
    let mut worker_cat_cyc: FxHashMap<&'static str, u128> = FxHashMap::default();
    let mut worker_tid_cyc: FxHashMap<u32, u128> = FxHashMap::default();
    let mut worker_tid_smp: FxHashMap<u32, usize> = FxHashMap::default();
    let mut worker_tid_top: FxHashMap<u32, FxHashMap<String, u128>> = FxHashMap::default();
    let mut pres_wait_wall_smp = 0usize;

    let mut unified_cpu_cyc: FxHashMap<(String, &'static str), u128> = FxHashMap::default();

    // `dxr.rs` inclusive & mutually-exclusive sub-function cycle counters (`(render_cyc, worker_cyc, samples)`)
    let mut dxr_any = (0u128, 0u128, 0usize);
    let mut dxr_batched_inc = (0u128, 0u128, 0usize);
    let mut dxr_batched_is_valid = (0u128, 0u128, 0usize);
    let mut dxr_batched_sanitize = (0u128, 0u128, 0usize);
    let mut dxr_batched_drv_prebuild = (0u128, 0u128, 0usize);
    let mut dxr_batched_drv_build = (0u128, 0u128, 0usize);
    let mut dxr_batched_cl4_bar = (0u128, 0u128, 0usize);
    let mut dxr_batched_self = (0u128, 0u128, 0usize);

    let mut dxr_prebuild_inc = (0u128, 0u128, 0usize);
    let mut dxr_prebuild_is_valid = (0u128, 0u128, 0usize);
    let mut dxr_prebuild_sanitize = (0u128, 0u128, 0usize);
    let mut dxr_prebuild_drv = (0u128, 0u128, 0usize);
    let mut dxr_prebuild_self = (0u128, 0u128, 0usize);

    let mut dxr_other_exports: FxHashMap<String, (u128, u128, usize)> = FxHashMap::default();
    let mut all_sanitize_inc = (0u128, 0u128, 0usize);
    let mut all_is_valid_inc = (0u128, 0u128, 0usize);

    let mut cull_3261fd0_inc = (0u128, 0u128, 0usize);
    let mut cull_3261fd0_self = (0u128, 0u128, 0usize);
    let mut cull_3261fd0_rbp = (0u128, 0u128, 0usize);
    let mut cull_3261fd0_bmp_2f0 = (0u128, 0u128, 0usize);
    let mut cull_3261fd0_bmp_2e0 = (0u128, 0u128, 0usize);
    let mut cull_3261fd0_other = (0u128, 0u128, 0usize);
    let mut phase_16ef290_inc = (0u128, 0u128, 0usize);
    let mut writer_4f13a50_self = (0u128, 0u128, 0usize);
    let mut sysdep_jobs: FxHashMap<String, (u128, usize)> = FxHashMap::default();
    let mut sysdep_job_total_cyc = 0u128;

    let add_cyc = |slot: &mut (u128, u128, usize), is_pres: bool, dc: u128| {
        if is_pres {
            slot.0 += dc;
        } else {
            slot.1 += dc;
        }
        slot.2 += 1;
    };

    for s in &samples {
        let cpu_active = s.delta_cycles > 200_000;
        let fslice = &s.frames[..s.depth];
        let (label, cat) = attribute_stack(fslice, &syms, cpu_active);
        let dc = s.delta_cycles as u128;
        if dc > 0 {
            *unified_cpu_cyc.entry((label.clone(), cat)).or_insert(0) += dc;
        }
        if s.is_present {
            pres_total += 1;
            let is_wait_stack = !cpu_active
                || label.contains("NtWait")
                || label.contains("ZwWait")
                || label.contains("WaitForSync");
            if cpu_active {
                pres_active += 1;
                pres_active_cyc += dc;
            }
            if is_wait_stack {
                pres_wait_wall_smp += 1;
                let wdesc = describe_wait_site(fslice, &syms);
                *pres_wait_sites.entry(wdesc).or_insert(0) += 1;
            }
            *pres_buckets.entry((label, cat)).or_insert(0) += 1;
            *pres_cat_cnt.entry(cat).or_insert(0) += 1;
        } else {
            if s.is_main {
                main_total += 1;
                let is_wait_stack = !cpu_active
                    || label.contains("NtWait")
                    || label.contains("ZwWait")
                    || label.contains("WaitForSync");
                if cpu_active {
                    main_active += 1;
                    main_active_cyc += dc;
                }
                if is_wait_stack {
                    main_wait_wall_smp += 1;
                    let wdesc = describe_wait_site(fslice, &syms);
                    *main_wait_sites.entry(wdesc).or_insert(0) += 1;
                }
                *main_buckets.entry((label.clone(), cat)).or_insert(0) += 1;
                let mut seen_fn: Vec<String> = Vec::with_capacity(fslice.len());
                for &addr in fslice {
                    if let Some(rs) = syms.get(&addr) {
                        let fkey = if rs.kind == 0 {
                            format!("{}!fn_{:#x}", rs.module, rs.fn_start_rva)
                        } else if !rs.raw_func.is_empty() {
                            format!("{}!{}", rs.module, rs.raw_func)
                        } else {
                            rs.symbol.clone()
                        };
                        if !seen_fn.iter().any(|x| x == &fkey) {
                            seen_fn.push(fkey.clone());
                            let e = main_inc_funcs.entry(fkey).or_insert((0, 0, 0));
                            e.0 += 1;
                            if cpu_active {
                                e.1 += 1;
                                e.2 += dc;
                            }
                        }
                    }
                }
            }
            if !s.is_main || cpu_active {
                worker_total += 1;
                worker_total_cyc += dc;
                *worker_buckets_cyc.entry((label.clone(), cat)).or_insert(0) += dc;
                *worker_cat_cyc.entry(cat).or_insert(0) += dc;
                *worker_tid_cyc.entry(s.tid).or_insert(0) += dc;
                *worker_tid_smp.entry(s.tid).or_insert(0) += 1;
                *worker_tid_top
                    .entry(s.tid)
                    .or_default()
                    .entry(label)
                    .or_insert(0) += dc;
            }
        }

        // Exact `dxr.rs` + `sanitize_blas_geoms` + `is_valid_gpu_va_range` attribution (handles LTO inlining via PDB file:line!)
        let mut has_dxr = false;
        let mut in_batched = false;
        let mut in_get_prebuild = false;
        let mut in_sanitize = false;
        let mut in_is_valid = false;
        let mut in_cmdlist = false;
        let mut in_d3d_drv = false;
        let mut dxr_line = 0u32;
        let mut other_dxr_fn: Option<String> = None;
        let mut has_3261fd0 = false;
        let mut has_16ef290 = false;

        if let Some(top_rs) = fslice.first().and_then(|a| syms.get(a)) {
            if top_rs.kind == 0 {
                if (0x0326_1fd0..0x0326_605b).contains(&top_rs.rva) {
                    add_cyc(&mut cull_3261fd0_self, s.is_present, dc);
                    if (0x0326_48e1..=0x0326_4970).contains(&top_rs.rva)
                        || (0x0326_4aae..=0x0326_4abb).contains(&top_rs.rva)
                    {
                        add_cyc(&mut cull_3261fd0_rbp, s.is_present, dc);
                    } else if (0x0326_4a5d..=0x0326_4aac).contains(&top_rs.rva) {
                        add_cyc(&mut cull_3261fd0_bmp_2f0, s.is_present, dc);
                    } else if (0x0326_488f..=0x0326_48db).contains(&top_rs.rva) {
                        add_cyc(&mut cull_3261fd0_bmp_2e0, s.is_present, dc);
                    } else {
                        add_cyc(&mut cull_3261fd0_other, s.is_present, dc);
                    }
                } else if (0x04f1_3a50..0x04f1_4826).contains(&top_rs.rva) {
                    add_cyc(&mut writer_4f13a50_self, s.is_present, dc);
                }
            }
        }

        for &addr in fslice {
            let Some(rs) = syms.get(&addr) else { continue };
            if rs.kind == 0 {
                if (0x0326_1fd0..0x0326_605b).contains(&rs.rva) {
                    has_3261fd0 = true;
                }
                if (0x016e_f290..0x016f_2b5e).contains(&rs.rva) {
                    has_16ef290 = true;
                }
            }
            if rs.kind == 1 {
                in_d3d_drv = true;
            }
            if rs.raw_func.contains("is_valid_gpu_va_range")
                || rs.raw_func.contains("lookup_gpu")
                || (rs.file.eq_ignore_ascii_case("buffer.rs") && (198..=232).contains(&rs.line))
            {
                in_is_valid = true;
            }
            if rs.raw_func.contains("sanitize_blas_geoms")
                || rs.raw_func.contains("lookup_swapped_ib")
                || (rs.file.eq_ignore_ascii_case("dxr.rs") && (1280..=1414).contains(&rs.line))
            {
                in_sanitize = true;
                has_dxr = true;
            }
            if rs.file.eq_ignore_ascii_case("cmdlist.rs") || rs.raw_func.contains("with_cl4") {
                in_cmdlist = true;
            }
            if rs.file.eq_ignore_ascii_case("dxr.rs") || rs.raw_func.contains("::dxr::") || rs.raw_func.starts_with("gta6_native_rtas_") || rs.raw_func.starts_with("gta6_native_bvh_") || rs.raw_func.starts_with("gta6_native_tlas_") {
                has_dxr = true;
                if dxr_line == 0 && rs.file.eq_ignore_ascii_case("dxr.rs") && rs.line > 0 {
                    dxr_line = rs.line;
                }
                if rs.raw_func.contains("gta6_native_cl_build_rtas")
                    || (rs.file.eq_ignore_ascii_case("dxr.rs") && (1511..=1696).contains(&rs.line))
                {
                    in_batched = true;
                } else if rs.raw_func.contains("gta6_native_rtas_get_prebuild_info")
                    || (rs.file.eq_ignore_ascii_case("dxr.rs") && (1455..=1510).contains(&rs.line))
                {
                    in_get_prebuild = true;
                } else if other_dxr_fn.is_none() && !rs.raw_func.is_empty() {
                    other_dxr_fn = Some(rs.raw_func.clone());
                }
            }
        }
        // Also catch `buffer.rs` RWLock/lookup called while `in_batched` or `in_get_prebuild`
        if (in_batched || in_get_prebuild) && !in_is_valid {
            for &addr in fslice {
                if let Some(rs) = syms.get(&addr) {
                    if rs.file.eq_ignore_ascii_case("buffer.rs") {
                        in_is_valid = true;
                        break;
                    }
                }
            }
        }

        if in_is_valid {
            add_cyc(&mut all_is_valid_inc, s.is_present, dc);
        }
        if has_3261fd0 {
            add_cyc(&mut cull_3261fd0_inc, s.is_present, dc);
        }
        if has_16ef290 {
            add_cyc(&mut phase_16ef290_inc, s.is_present, dc);
        }
        // [6C] Identify exact RAGE `sysDependency` job callback callee under `0x0221c29c` (`call [rbx]`),
        // unwrapping up to 3 generic RAGE dispatcher trampolines (`0x2570310` fwTask/sysTask parallel-for,
        // `0x4eaa040`/`0x63cd0` RenderPhase task runner, `0x256fa70` task-graph/ECS runner) so the report
        // shows the concrete inner RAGE job functions burning CPU.
        if !s.is_present && !s.is_main && dc > 0 {
            const GENERIC_TRAMPOLINES: &[u64] =
                &[0x0257_0310, 0x04ea_a040, 0x0006_3cd0, 0x0256_fa70];
            for (fi, &addr) in fslice.iter().enumerate() {
                if let Some(rs) = syms.get(&addr) {
                    if rs.kind == 0 && (0x0221_c297..=0x0221_c2a6).contains(&rs.rva) {
                        if fi > 0 {
                            let mut idx = fi - 1;
                            let mut prefix = String::new();
                            let mut depth = 0usize;
                            while idx > 0 && depth < 3 {
                                let Some(cur) = syms.get(&fslice[idx]) else {
                                    break;
                                };
                                if cur.kind == 0 && GENERIC_TRAMPOLINES.contains(&cur.fn_start_rva)
                                {
                                    if !prefix.is_empty() {
                                        prefix.push_str("->");
                                    }
                                    let _ = write!(prefix, "fn_{:#x}", cur.fn_start_rva);
                                    idx -= 1;
                                    depth += 1;
                                } else {
                                    break;
                                }
                            }
                            if let Some(callee) = syms.get(&fslice[idx]) {
                                let leaf = if callee.kind == 0 {
                                    format!("{}!fn_{:#x}", callee.module, callee.fn_start_rva)
                                } else if !callee.raw_func.is_empty() {
                                    format!("{}!{}", callee.module, callee.raw_func)
                                } else {
                                    callee.symbol.clone()
                                };
                                let ckey = if prefix.is_empty() {
                                    leaf
                                } else {
                                    format!("{prefix}->{leaf}")
                                };
                                let e = sysdep_jobs.entry(ckey).or_insert((0, 0));
                                e.0 += dc;
                                e.1 += 1;
                                sysdep_job_total_cyc += dc;
                            }
                        }
                        break;
                    }
                }
            }
        }
        if in_sanitize || (in_is_valid && (in_batched || in_get_prebuild) && (1280..=1414).contains(&dxr_line)) {
            add_cyc(&mut all_sanitize_inc, s.is_present, dc);
        }
        if has_dxr {
            add_cyc(&mut dxr_any, s.is_present, dc);
            if in_batched {
                add_cyc(&mut dxr_batched_inc, s.is_present, dc);
                if in_is_valid {
                    add_cyc(&mut dxr_batched_is_valid, s.is_present, dc);
                } else if in_sanitize {
                    add_cyc(&mut dxr_batched_sanitize, s.is_present, dc);
                } else if in_d3d_drv && (1610..=1620).contains(&dxr_line) {
                    add_cyc(&mut dxr_batched_drv_prebuild, s.is_present, dc);
                } else if in_d3d_drv {
                    add_cyc(&mut dxr_batched_drv_build, s.is_present, dc);
                } else if in_cmdlist {
                    add_cyc(&mut dxr_batched_cl4_bar, s.is_present, dc);
                } else {
                    add_cyc(&mut dxr_batched_self, s.is_present, dc);
                }
            } else if in_get_prebuild {
                add_cyc(&mut dxr_prebuild_inc, s.is_present, dc);
                if in_is_valid {
                    add_cyc(&mut dxr_prebuild_is_valid, s.is_present, dc);
                } else if in_sanitize {
                    add_cyc(&mut dxr_prebuild_sanitize, s.is_present, dc);
                } else if in_d3d_drv {
                    add_cyc(&mut dxr_prebuild_drv, s.is_present, dc);
                } else {
                    add_cyc(&mut dxr_prebuild_self, s.is_present, dc);
                }
            } else {
                let k = other_dxr_fn.unwrap_or_else(|| format!("dxr.rs:{}", dxr_line));
                let slot = dxr_other_exports.entry(k).or_insert((0, 0, 0));
                add_cyc(slot, s.is_present, dc);
            }
        }
    }

    let tsc_hz_f = (TSC_HZ.load(Ordering::Acquire).max(1_000_000_000)) as f64;
    let cyc_to_ms_f = |c: u128| -> f64 { (c as f64) * 1000.0 / (tsc_hz_f * nf) };

    let mut uni_sorted: Vec<_> = unified_cpu_cyc.into_iter().collect();
    uni_sorted.sort_by(|a, b| b.1.cmp(&a.1));
    let _ = writeln!(
        out,
        "=== [4] TOP-30 ALL-THREADS ACTIVE CPU HOTSPOTS (CYCLE-EXACT CPU-ms/frame) ==="
    );
    for (i, ((label, cat), cyc)) in uni_sorted.iter().take(30).enumerate() {
        let _ = writeln!(
            out,
            "  #{:2} {:8.3} CPU-ms/f [{}] {}",
            i + 1,
            cyc_to_ms_f(*cyc),
            cat,
            label
        );
    }

    let fmt_dxr_row = |out: &mut String, title: &str, t: (u128, u128, usize)| {
        let rt_ms = cyc_to_ms_f(t.0);
        let wk_ms = cyc_to_ms_f(t.1);
        let tot_ms = rt_ms + wk_ms;
        let _ = writeln!(
            out,
            "    {:64} : {:7.3} CPU-ms/f (render={:6.3}, workers={:6.3}, samples={})",
            title,
            tot_ms,
            rt_ms,
            wk_ms,
            t.2
        );
    };
    let _ = writeln!(
        out,
        "\n  [4B] `dxr.rs` Build-Path CPU Stack Breakdown (for 二.4.c, Inclusive & Mutually-Exclusive):"
    );
    fmt_dxr_row(&mut out, "TOTAL `dxr.rs` (all DXR functions inclusive)", dxr_any);
    fmt_dxr_row(
        &mut out,
        "1. gta6_native_cl_build_rtas (INCLUSIVE)",
        dxr_batched_inc,
    );
    fmt_dxr_row(
        &mut out,
        "   ├─ buffer::is_valid_gpu_va_range (inside build_batched2x)",
        dxr_batched_is_valid,
    );
    fmt_dxr_row(
        &mut out,
        "   ├─ sanitize_blas_geoms (excl. is_valid_gpu_va_range)",
        dxr_batched_sanitize,
    );
    fmt_dxr_row(
        &mut out,
        "   ├─ D3D12 GetRaytracingAccelerationStructurePrebuildInfo",
        dxr_batched_drv_prebuild,
    );
    fmt_dxr_row(
        &mut out,
        "   ├─ D3D12 BuildRaytracingAccelerationStructure (driver)",
        dxr_batched_drv_build,
    );
    fmt_dxr_row(
        &mut out,
        "   ├─ cmdlist::with_cl4 & global barriers",
        dxr_batched_cl4_bar,
    );
    fmt_dxr_row(
        &mut out,
        "   └─ rtas_pool lock & build_batched2x self",
        dxr_batched_self,
    );
    fmt_dxr_row(
        &mut out,
        "2. gta6_native_rtas_get_prebuild_info (INCLUSIVE)",
        dxr_prebuild_inc,
    );
    fmt_dxr_row(
        &mut out,
        "   ├─ buffer::is_valid_gpu_va_range (inside get_prebuild_info)",
        dxr_prebuild_is_valid,
    );
    fmt_dxr_row(
        &mut out,
        "   ├─ sanitize_blas_geoms (excl. is_valid_gpu_va_range)",
        dxr_prebuild_sanitize,
    );
    fmt_dxr_row(
        &mut out,
        "   ├─ D3D12 GetRaytracingAccelerationStructurePrebuildInfo",
        dxr_prebuild_drv,
    );
    fmt_dxr_row(
        &mut out,
        "   └─ get_prebuild_info self",
        dxr_prebuild_self,
    );
    let mut oth_dxr: Vec<_> = dxr_other_exports.into_iter().collect();
    oth_dxr.sort_by(|a, b| (b.1.0 + b.1.1).cmp(&(a.1.0 + a.1.1)));
    for (k, v) in oth_dxr {
        fmt_dxr_row(&mut out, &format!("3. Other dxr.rs: {k}"), v);
    }
    fmt_dxr_row(
        &mut out,
        "--> CROSS-CUTTING: sanitize_blas_geoms (INCLUSIVE across all)",
        all_sanitize_inc,
    );
    fmt_dxr_row(
        &mut out,
        "--> CROSS-CUTTING: buffer::is_valid_gpu_va_range (INCLUSIVE)",
        all_is_valid_inc,
    );

    let _ = writeln!(
        out,
        "\n  [4C] `0x03261fd0` Culling Loop & `0x04f13a50` Dynamic Writer CPU Breakdown (Exact Measured):"
    );
    fmt_dxr_row(
        &mut out,
        "CRenderPhaseBuildRaytracing::Execute 0x016ef290..0x016f2b5e (INC)",
        phase_16ef290_inc,
    );
    fmt_dxr_row(
        &mut out,
        "0x03261fd0..0x0326605b Culling Function (INCLUSIVE)",
        cull_3261fd0_inc,
    );
    fmt_dxr_row(
        &mut out,
        "0x03261fd0..0x0326605b Culling Function (SELF total)",
        cull_3261fd0_self,
    );
    fmt_dxr_row(
        &mut out,
        "   ├─ [rbp+*] 64B instance reads (0x32648e1..4970, 0x3264aae..4abb)",
        cull_3261fd0_rbp,
    );
    fmt_dxr_row(
        &mut out,
        "   ├─ [rdx+0x2f0] bitmap2 read (0x3264a5d..0x3264aac)",
        cull_3261fd0_bmp_2f0,
    );
    fmt_dxr_row(
        &mut out,
        "   ├─ [rdx+0x2e0] bitmap1 read (0x326488f..0x32648db)",
        cull_3261fd0_bmp_2e0,
    );
    fmt_dxr_row(
        &mut out,
        "   └─ 0x03261fd0 other self instructions",
        cull_3261fd0_other,
    );
    fmt_dxr_row(
        &mut out,
        "0x04f13a50..0x04f14826 Entity Batch Dynamic Writer/RMW (SELF)",
        writer_4f13a50_self,
    );

    let pres_wait_cnt = pres_total.saturating_sub(pres_active);
    let pres_active_wall_ms =
        ms_per_frame * (pres_active as f64) / (pres_total.max(1) as f64);
    let pres_wait_wall_ms =
        ms_per_frame * (pres_wait_cnt as f64) / (pres_total.max(1) as f64);
    let _ = writeln!(
        out,
        "\n=== [5] RENDER/SUBMIT/PRESENT THREAD WALL-CLOCK (100% = {ms_per_frame:.2} ms/f, samples={pres_total}) ==="
    );
    let _ = writeln!(
        out,
        "  Render Thread Active CPU = {pres_active_wall_ms:.2} ms/f ({:.1}%, {pres_active} smp, cycle-exact={:.2} CPU-ms/f) | Render Thread Waiting = {pres_wait_wall_ms:.2} ms/f ({:.1}%, {pres_wait_cnt} smp)",
        100.0 * (pres_active as f64) / (pres_total.max(1) as f64),
        cyc_to_ms_f(pres_active_cyc),
        100.0 * (pres_wait_cnt as f64) / (pres_total.max(1) as f64),
    );
    for cat in ["运行时拷贝/翻译", "原生 D3D12 本身", "游戏自身"] {
        let cnt = *pres_cat_cnt.get(cat).unwrap_or(&0);
        let pct = 100.0 * (cnt as f64) / (pres_total.max(1) as f64);
        let _ = writeln!(
            out,
            "  Category [{cat}]: {:.2} ms/f ({pct:.1}%, {cnt} samples)",
            ms_per_frame * pct / 100.0
        );
    }
    let mut pres_sorted: Vec<_> = pres_buckets.into_iter().collect();
    pres_sorted.sort_by(|a, b| b.1.cmp(&a.1));
    for (i, ((label, cat), cnt)) in pres_sorted.iter().take(20).enumerate() {
        let pct = 100.0 * (*cnt as f64) / (pres_total.max(1) as f64);
        let _ = writeln!(
            out,
            "    #{:2} {:7.2} ms/f ({:5.1}%) [{}] ({cnt} smp) {label}",
            i + 1,
            ms_per_frame * pct / 100.0,
            pct,
            cat
        );
    }

    let mut wait_sorted: Vec<_> = pres_wait_sites.into_iter().collect();
    wait_sorted.sort_by(|a, b| b.1.cmp(&a.1));
    let pres_wait_stack_ms =
        ms_per_frame * (pres_wait_wall_smp as f64) / (pres_total.max(1) as f64);
    let _ = writeln!(
        out,
        "\n  [5B] Render/Present Thread Exact Wait-Site RVA Breakdown (Total Wait = {pres_wait_stack_ms:.2} ms/f, low-cyc={pres_wait_wall_ms:.2} ms/f):"
    );
    for (i, (wsite, cnt)) in wait_sorted.iter().take(15).enumerate() {
        let pct = 100.0 * (*cnt as f64) / (pres_total.max(1) as f64);
        let _ = writeln!(
            out,
            "    Wait #{:2}: {:7.2} ms/f ({:5.1}% of frame, {cnt:4} smp) {wsite}",
            i + 1,
            ms_per_frame * pct / 100.0,
            pct
        );
    }

    if !win_f_recs.is_empty() {
        let stats_ms = |mut vals: Vec<f64>| -> (f64, f64, f64, f64) {
            if vals.is_empty() {
                return (0.0, 0.0, 0.0, 0.0);
            }
            vals.sort_by(|a, b| a.total_cmp(b));
            let n = vals.len();
            let avg = vals.iter().sum::<f64>() / (n as f64);
            let p50 = vals[n / 2];
            let p95 = vals[((n as f64) * 0.95).floor().min((n - 1) as f64) as usize];
            let mx = vals[n - 1];
            (avg, p50, p95, mx)
        };
        let m_upd = stats_ms(win_f_recs.iter().map(|r| r.snap.main_upd_us as f64 / 1000.0).collect());
        let m_syn = stats_ms(win_f_recs.iter().map(|r| r.snap.main_sync_us as f64 / 1000.0).collect());
        let r_rec = stats_ms(win_f_recs.iter().map(|r| r.snap.rt_rec_us as f64 / 1000.0).collect());
        let r_idl = stats_ms(win_f_recs.iter().map(|r| r.snap.rt_idle_us as f64 / 1000.0).collect());
        let _ = writeln!(
            out,
            "\n  [5C] CPU Main Thread vs Render Thread Per-Frame Wall Timing (n={}):",
            win_f_recs.len()
        );
        let _ = writeln!(
            out,
            "    Main Thread Update (upd) : avg={:.2}ms p50={:.2}ms p95={:.2}ms max={:.2}ms | Main Sync Wait (sync): avg={:.2}ms p50={:.2}ms p95={:.2}ms max={:.2}ms",
            m_upd.0, m_upd.1, m_upd.2, m_upd.3, m_syn.0, m_syn.1, m_syn.2, m_syn.3
        );
        let _ = writeln!(
            out,
            "    Render Thread Record(rec): avg={:.2}ms p50={:.2}ms p95={:.2}ms max={:.2}ms | Render Idle Wait(idl): avg={:.2}ms p50={:.2}ms p95={:.2}ms max={:.2}ms",
            r_rec.0, r_rec.1, r_rec.2, r_rec.3, r_idl.0, r_idl.1, r_idl.2, r_idl.3
        );
    }

    if main_total > 0 {
        let main_wait_cnt = main_total.saturating_sub(main_active);
        let main_active_wall_ms =
            ms_per_frame * (main_active as f64) / (main_total as f64);
        let main_wait_wall_ms =
            ms_per_frame * (main_wait_cnt as f64) / (main_total as f64);
        let main_wait_stack_ms =
            ms_per_frame * (main_wait_wall_smp as f64) / (main_total as f64);
        let _ = writeln!(
            out,
            "\n  [5D] MAIN THREAD (UPDATE) WALL-CLOCK & INCLUSIVE CALLER BREAKDOWN (tid={}, 100% = {ms_per_frame:.2} ms/f, samples={main_total}):",
            MAIN_TID.load(Ordering::Relaxed),
        );
        let _ = writeln!(
            out,
            "    Main Thread Active CPU = {main_active_wall_ms:.2} ms/f ({:.1}%, {main_active} smp, cycle-exact={:.2} CPU-ms/f) | Main Thread Waiting = {main_wait_wall_ms:.2} ms/f ({:.1}%, {main_wait_cnt} smp, wait_stack={main_wait_stack_ms:.2} ms/f)",
            100.0 * (main_active as f64) / (main_total as f64),
            cyc_to_ms_f(main_active_cyc),
            100.0 * (main_wait_cnt as f64) / (main_total as f64),
        );
        let mut main_sorted: Vec<_> = main_buckets.into_iter().collect();
        main_sorted.sort_by(|a, b| b.1.cmp(&a.1));
        let _ = writeln!(out, "    [5D-1] Top-25 Main Thread Leaf/Self Buckets:");
        for (i, ((label, cat), cnt)) in main_sorted.iter().take(25).enumerate() {
            let pct = 100.0 * (*cnt as f64) / (main_total as f64);
            let _ = writeln!(
                out,
                "      #{:2} {:7.2} ms/f ({:5.1}%) [{}] ({cnt} smp) {label}",
                i + 1,
                ms_per_frame * pct / 100.0,
                pct,
                cat
            );
        }
        let mut mw_sorted: Vec<_> = main_wait_sites.into_iter().collect();
        mw_sorted.sort_by(|a, b| b.1.cmp(&a.1));
        let _ = writeln!(out, "    [5D-2] Top-15 Main Thread Wait Sites:");
        for (i, (wsite, cnt)) in mw_sorted.iter().take(15).enumerate() {
            let pct = 100.0 * (*cnt as f64) / (main_total as f64);
            let _ = writeln!(
                out,
                "      Wait #{:2}: {:7.2} ms/f ({:5.1}%, {cnt:4} smp) {wsite}",
                i + 1,
                ms_per_frame * pct / 100.0,
                pct
            );
        }
        let mut minc_sorted: Vec<_> = main_inc_funcs.into_iter().collect();
        minc_sorted.sort_by(|a, b| b.1.2.cmp(&a.1.2).then_with(|| b.1.0.cmp(&a.1.0)));
        let _ = writeln!(out, "    [5D-3] Top-40 Main Thread Inclusive Functions (Active CPU-ms/f & Wall-ms/f):");
        for (i, (fkey, (tot_s, act_s, act_cyc))) in minc_sorted.iter().take(40).enumerate() {
            let wall_ms = ms_per_frame * (*tot_s as f64) / (main_total as f64);
            let act_wall_ms = ms_per_frame * (*act_s as f64) / (main_total as f64);
            let _ = writeln!(
                out,
                "      #{:2} act_cpu={:6.2}ms | act_wall={:6.2}ms | tot_wall={:6.2}ms ({:5.1}%, {tot_s:4} smp) {fkey}",
                i + 1,
                cyc_to_ms_f(*act_cyc),
                act_wall_ms,
                wall_ms,
                100.0 * (*tot_s as f64) / (main_total as f64),
            );
        }
    }

    let _ = writeln!(
        out,
        "\n=== [6] WORKER THREADS ACTIVE CPU HOTSPOTS (total={:.2} CPU-ms/f across {} threads, samples={worker_total}) ===",
        cyc_to_ms_f(worker_total_cyc),
        worker_tid_cyc.len()
    );
    for cat in ["运行时拷贝/翻译", "原生 D3D12 本身", "游戏自身"] {
        let cyc = *worker_cat_cyc.get(cat).unwrap_or(&0);
        let pct = 100.0 * (cyc as f64) / (worker_total_cyc.max(1) as f64);
        let _ = writeln!(
            out,
            "  Category [{cat}]: {:.2} CPU-ms/f ({pct:.1}%)",
            cyc_to_ms_f(cyc)
        );
    }
    let mut w_sorted: Vec<_> = worker_buckets_cyc.into_iter().collect();
    w_sorted.sort_by(|a, b| b.1.cmp(&a.1));
    for (i, ((label, cat), cyc)) in w_sorted.iter().take(30).enumerate() {
        let pct = 100.0 * (*cyc as f64) / (worker_total_cyc.max(1) as f64);
        let _ = writeln!(
            out,
            "    #{:2} {:7.2} CPU-ms/f ({:5.1}%) [{}] {label}",
            i + 1,
            cyc_to_ms_f(*cyc),
            pct,
            cat
        );
    }

    let _ = writeln!(
        out,
        "\n  [6B] PER-THREAD ACTIVE CPU BREAKDOWN (Render/Submit + Top-30 Worker Threads):"
    );
    let _ = writeln!(
        out,
        "    Render/Submit (tid={:6}): {:7.2} CPU-ms/f active | {:6.2} wall-ms/f wait ({:5.1}% of frame) | samples={pres_total}",
        PRESENT_TID.load(Ordering::Relaxed),
        cyc_to_ms_f(pres_active_cyc),
        pres_wait_stack_ms,
        100.0 * (pres_wait_wall_smp as f64) / (pres_total.max(1) as f64),
    );
    let mut tid_sorted: Vec<_> = worker_tid_cyc.into_iter().collect();
    tid_sorted.sort_by(|a, b| b.1.cmp(&a.1));
    for (i, (tid, cyc)) in tid_sorted.iter().take(30).enumerate() {
        let smps = *worker_tid_smp.get(tid).unwrap_or(&0);
        let mut tops: Vec<_> = worker_tid_top
            .remove(tid)
            .unwrap_or_default()
            .into_iter()
            .collect();
        tops.sort_by(|a, b| b.1.cmp(&a.1));
        let top1 = tops
            .first()
            .map(|(l, c)| format!("{} ({:.2}ms)", l, cyc_to_ms_f(*c)))
            .unwrap_or_default();
        let top2 = tops
            .get(1)
            .map(|(l, c)| format!(" | {} ({:.2}ms)", l, cyc_to_ms_f(*c)))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "    W#{:2} (tid={:6}): {:7.2} CPU-ms/f ({:4} smp) | {top1}{top2}",
            i + 1,
            tid,
            cyc_to_ms_f(*cyc),
            smps,
        );
    }

    let _ = writeln!(
        out,
        "\n  [6C] sysDependency NATIVE SYNC & TOP-25 JOB CALLBACKS (job_total={:.2} CPU-ms/f):",
        cyc_to_ms_f(sysdep_job_total_cyc),
    );
    let _ = write!(out, "{}", crate::sysdep::format_prof_summary(nf));
    let mut job_sorted: Vec<_> = sysdep_jobs.into_iter().collect();
    job_sorted.sort_by(|a, b| b.1.0.cmp(&a.1.0));
    for (i, (jname, (jcyc, jsmp))) in job_sorted.iter().take(25).enumerate() {
        let _ = writeln!(
            out,
            "    Job#{:2}: {:7.2} CPU-ms/f ({:4} smp, {:5.1}% of jobs) {jname}",
            i + 1,
            cyc_to_ms_f(*jcyc),
            jsmp,
            100.0 * (*jcyc as f64) / (sysdep_job_total_cyc.max(1) as f64),
        );
    }

    // --- Section 7: 1% Low & Top-10 Slowest Frames Forensic Breakdown (`二.4.d`) ---
    let _ = writeln!(
        out,
        "\n=== [7] 1% LOW & TOP-10 SLOWEST FRAMES IN STEADY-STATE WINDOW (for 二.4.d) ==="
    );
    let _ = writeln!(
        out,
        "  Window frames={} | Avg={ms_per_frame:.2} ms/f | 1% low(top {low1_k})={low1_ms:.2} ms ({low1_fps:.2} fps) | 0.1% low={low01_ms:.2} ms | Max={max1f_ms:.2} ms",
        win_f_recs.len()
    );
    let mut slowest = win_f_recs.clone();
    slowest.sort_by(|a, b| b.snap.frame_ms.total_cmp(&a.snap.frame_ms));
    for (rank, rec) in slowest.iter().take(10).enumerate() {
        let s = &rec.snap;
        let gpu_opt = per_frame_gpu_copy.get(&s.frame).copied().unwrap_or_default();
        let new_tex_cnt = s.new_ck_cnt + s.new_img_cnt + s.reup_cnt;
        let new_tex_ms = (s.new_ck_us + s.new_img_us + s.reup_us) as f64 / 1000.0;
        let desc_ms = (s.desc_pop_us as f64 / 1000.0) + (s.desc_view_ns as f64 / 1e6);
        let pso_f_ms = s.pso_fresh_us as f64 / 1000.0;
        let pso_d_ms = s.pso_disk_us as f64 / 1000.0;
        let rt_rd_ms = (s.rt_rd_us + s.rt_dsw_us) as f64 / 1000.0;
        let rt_dec_ms = s.rt_dec_us as f64 / 1000.0;
        let bg_rd_ms = s.bg_rd_us as f64 / 1000.0;
        let bg_dec_ms = s.bg_dec_us as f64 / 1000.0;
        let ecl_rt_ms = s.ecl_rt_us as f64 / 1000.0;
        let ecl_oth_ms = s.ecl_oth_us as f64 / 1000.0;
        let fnc_rt_ms = (s.fnc_rt_us + s.pres_bb_us) as f64 / 1000.0;
        let pres_ms = s.pres_tot_us as f64 / 1000.0;

        let _ = writeln!(
            out,
            "\n  Slowest #{:2}: Frame #{} (wf=#{}, t_anc={:.2}s) -> 1f = {:.2} ms (+{:.2} ms vs avg)",
            rank + 1,
            s.frame,
            s.wf_cur,
            s.t_anc,
            s.frame_ms,
            s.frame_ms - ms_per_frame
        );
        if gpu_opt.harvested {
            let _ = writeln!(
                out,
                "    GPU : global_busy={:.2}ms (Q_DIR={:.2}ms, Q_COMP={:.2}ms) | RTAS_GPU={:.2}ms | GI_5_GPU={:.2}ms",
                gpu_opt.global_union_ms,
                gpu_opt.direct_union_ms,
                gpu_opt.compute_union_ms,
                gpu_opt.rtas_gpu_ms,
                gpu_opt.gi_gpu_ms,
            );
        } else {
            let _ = writeln!(out, "    GPU : <not harvested>");
        }
        let _ = writeln!(
            out,
            "    Cnts: draws={} disp={} mesh={} | rtas_builds={} rtas_copies={} rt_gi_disp={}",
            rec.draws_1f,
            rec.dispatches_1f,
            rec.mesh_1f,
            rec.rtas_builds_1f,
            rec.rtas_copies_1f,
            rec.rt_dispatches_1f,
        );
        let _ = writeln!(
            out,
            "    Sub : pso=(fresh={}/{pso_f_ms:.2}ms, disk={}/{pso_d_ms:.2}ms) | new_tex=({new_tex_cnt}/{new_tex_ms:.2}ms: ck={}/{:.2}ms img={}/{:.2}ms) | desc={desc_ms:.2}ms(pop={} views={})",
            s.pso_fresh_cnt,
            s.pso_disk_cnt,
            s.new_ck_cnt,
            s.new_ck_us as f64 / 1000.0,
            s.new_img_cnt,
            s.new_img_us as f64 / 1000.0,
            s.desc_pop_cnt,
            s.desc_view_cnt,
        );
        let _ = writeln!(
            out,
            "    I/O : rt_io=(read={}({:.2}M)/{rt_rd_ms:.2}ms[dsw={}/{:.2}ms] decomp={}({:.2}M)/{rt_dec_ms:.2}ms) | bg_io=(read={}({:.2}M)/{bg_rd_ms:.2}ms decomp={}({:.2}M)/{bg_dec_ms:.2}ms)",
            s.rt_rd_cnt + s.rt_dsw_cnt,
            s.rt_rd_bytes as f64 / 1048576.0,
            s.rt_dsw_cnt,
            s.rt_dsw_us as f64 / 1000.0,
            s.rt_dec_cnt,
            s.rt_dec_bytes as f64 / 1048576.0,
            s.bg_rd_cnt,
            s.bg_rd_bytes as f64 / 1048576.0,
            s.bg_dec_cnt,
            s.bg_dec_bytes as f64 / 1048576.0,
        );
        let _ = writeln!(
            out,
            "    Sync: fence_wait_rt={fnc_rt_ms:.2}ms(non_pres={}/{:.2}ms, bb_wait={:.2}ms) | ecl=(rt={}/{ecl_rt_ms:.2}ms oth={}/{ecl_oth_ms:.2}ms) | present={pres_ms:.2}ms(waitable={:.2}ms blit={:.2}ms dxgi={:.2}ms)",
            s.fnc_rt_cnt,
            s.fnc_rt_us as f64 / 1000.0,
            s.pres_bb_us as f64 / 1000.0,
            s.ecl_rt_cnt,
            s.ecl_oth_cnt,
            s.pres_waitable_us as f64 / 1000.0,
            s.pres_blit_us as f64 / 1000.0,
            s.pres_dxgi_us as f64 / 1000.0,
        );

        let mut f_pres_stacks: FxHashMap<String, usize> = FxHashMap::default();
        let mut f_work_stacks: FxHashMap<String, u128> = FxHashMap::default();
        let mut f_pres_cnt = 0usize;
        for smp in samples.iter().filter(|x| x.frame == s.frame) {
            let act = smp.delta_cycles > 200_000;
            let fsl = &smp.frames[..smp.depth];
            if smp.is_present {
                f_pres_cnt += 1;
                let key = if act {
                    attribute_stack(fsl, &syms, true).0
                } else {
                    format!("[WAIT] {}", describe_wait_site(fsl, &syms))
                };
                *f_pres_stacks.entry(key).or_insert(0) += 1;
            } else if smp.delta_cycles > 0 {
                let key = attribute_stack(fsl, &syms, act).0;
                *f_work_stacks.entry(key).or_insert(0) += smp.delta_cycles as u128;
            }
        }
        let mut fp_vec: Vec<_> = f_pres_stacks.into_iter().collect();
        fp_vec.sort_by(|a, b| b.1.cmp(&a.1));
        let smp_ms_s7 = if lite_mode() { 20.0 } else { 2.0 };
        let fp_summary: Vec<String> = fp_vec
            .into_iter()
            .take(4)
            .map(|(k, c)| format!("{c}smp(~{:.1}ms): {k}", (c as f64) * smp_ms_s7))
            .collect();
        let _ = writeln!(
            out,
            "    RenderStacks({f_pres_cnt} smp): {}",
            if fp_summary.is_empty() {
                "<none>".to_string()
            } else {
                fp_summary.join(" | ")
            }
        );

        let mut fw_vec: Vec<_> = f_work_stacks.into_iter().collect();
        fw_vec.sort_by(|a, b| b.1.cmp(&a.1));
        let fw_summary: Vec<String> = fw_vec
            .into_iter()
            .take(4)
            .map(|(k, cyc)| {
                let cms = (cyc as f64) * 1000.0 / tsc_hz_f;
                format!("{cms:.1}CPU-ms: {k}")
            })
            .collect();
        let _ = writeln!(
            out,
            "    WorkerStacks: {}",
            if fw_summary.is_empty() {
                "<none>".to_string()
            } else {
                fw_summary.join(" | ")
            }
        );
    }

    // --- Section 7B: Aggregated Slow Frames (> 28.0 ms) Critical Path & Stack Ranking ---
    {
        use std::collections::HashSet;
        let slow28: Vec<&FrameTelemetryRecord> = win_f_recs
            .iter()
            .filter(|r| r.snap.frame_ms > 28.0)
            .collect();
        let slow_n = slow28.len();
        let tot_n = win_f_recs.len().max(1);
        let _ = writeln!(
            out,
            "\n=== [7B] SLOW FRAMES (> 28.0 ms) CRITICAL PATH & STACK RANKING (mode={}, count={}/{}, {:.2}%) ===",
            if lite_mode() { "lite" } else { "full" },
            slow_n,
            tot_n,
            100.0 * slow_n as f64 / tot_n as f64,
        );
        let mut all_g_busy = 0.0f64;
        let mut all_g_span = 0.0f64;
        let mut all_d_busy = 0.0f64;
        let mut all_d_span = 0.0f64;
        let mut all_c_busy = 0.0f64;
        let mut all_c_span = 0.0f64;
        let mut all_gpu_n = 0usize;
        for r in &win_f_recs {
            if let Some(g) = per_frame_gpu_copy.get(&r.snap.frame) {
                if g.harvested {
                    all_g_busy += g.global_union_ms;
                    all_g_span += g.global_span_ms;
                    all_d_busy += g.direct_union_ms;
                    all_d_span += g.direct_span_ms;
                    all_c_busy += g.compute_union_ms;
                    all_c_span += g.compute_span_ms;
                    all_gpu_n += 1;
                }
            }
        }
        if all_gpu_n > 0 {
            let gn = all_gpu_n as f64;
            let _ = writeln!(
                out,
                "  All-Frame GPU Span vs Busy (n={all_gpu_n}): Global busy={:.2}ms span={:.2}ms (intra-frame bubble={:.2}ms) | Q_DIR busy={:.2}ms span={:.2}ms (bubble={:.2}ms) | Q_COMP busy={:.2}ms span={:.2}ms",
                all_g_busy / gn,
                all_g_span / gn,
                (all_g_span - all_g_busy) / gn,
                all_d_busy / gn,
                all_d_span / gn,
                (all_d_span - all_d_busy) / gn,
                all_c_busy / gn,
                all_c_span / gn,
            );
        }
        if slow_n > 0 {
            let avg_slow_ms = slow28.iter().map(|r| r.snap.frame_ms).sum::<f64>() / slow_n as f64;
            let mut sg_busy = 0.0f64;
            let mut sg_span = 0.0f64;
            let mut sd_busy = 0.0f64;
            let mut sc_busy = 0.0f64;
            let mut sg_n = 0usize;
            let mut gpu_bound_n = 0usize;
            let mut cpu_bound_n = 0usize;
            let mut slow_fset: HashSet<u64> = HashSet::with_capacity(slow_n * 2);
            for r in &slow28 {
                slow_fset.insert(r.snap.frame);
                if let Some(g) = per_frame_gpu_copy.get(&r.snap.frame) {
                    if g.harvested {
                        sg_busy += g.global_union_ms;
                        sg_span += g.global_span_ms;
                        sd_busy += g.direct_union_ms;
                        sc_busy += g.compute_union_ms;
                        sg_n += 1;
                        if g.global_union_ms >= r.snap.frame_ms - 3.0 {
                            gpu_bound_n += 1;
                        } else {
                            cpu_bound_n += 1;
                        }
                    }
                }
            }
            if sg_n > 0 {
                let sgn = sg_n as f64;
                let _ = writeln!(
                    out,
                    "  Slow (>28ms) Avg: frame={avg_slow_ms:.2}ms | GPU busy={:.2}ms span={:.2}ms (idle={:.2}ms) | Q_DIR={:.2}ms Q_COMP={:.2}ms | GPU-bound={gpu_bound_n} CPU-bound={cpu_bound_n}",
                    sg_busy / sgn,
                    sg_span / sgn,
                    avg_slow_ms - (sg_busy / sgn),
                    sd_busy / sgn,
                    sc_busy / sgn,
                );
            }
            let smp_ms = if lite_mode() { 20.0f64 } else { 2.0f64 };
            let mut s_pres: FxHashMap<String, (usize, &'static str)> = FxHashMap::default();
            let mut s_work: FxHashMap<String, (u128, usize, &'static str)> = FxHashMap::default();
            let mut s_pres_tot = 0usize;
            for smp in &samples {
                if !slow_fset.contains(&smp.frame) {
                    continue;
                }
                let act = smp.delta_cycles > 200_000;
                let fsl = &smp.frames[..smp.depth];
                if smp.is_present {
                    s_pres_tot += 1;
                    let (key, cat) = if act {
                        let (k, c) = attribute_stack(fsl, &syms, true);
                        (k, c)
                    } else {
                        (format!("[WAIT] {}", describe_wait_site(fsl, &syms)), "游戏自身")
                    };
                    s_pres.entry(key).or_insert((0, cat)).0 += 1;
                } else if smp.delta_cycles > 0 {
                    let (key, cat) = attribute_stack(fsl, &syms, act);
                    let e = s_work.entry(key).or_insert((0, 0, cat));
                    e.0 += smp.delta_cycles as u128;
                    e.1 += 1;
                }
            }
            let _ = writeln!(
                out,
                "  [7B-1] Slow (>28ms) Render/Present Thread Stacks (total_samples={s_pres_tot}, ~{smp_ms:.0}ms/smp):"
            );
            let mut spv: Vec<_> = s_pres.into_iter().collect();
            spv.sort_by(|a, b| b.1.0.cmp(&a.1.0));
            for (i, (k, (cnt, cat))) in spv.into_iter().take(15).enumerate() {
                let pct = if s_pres_tot > 0 { 100.0 * cnt as f64 / s_pres_tot as f64 } else { 0.0 };
                let est_ms = (cnt as f64 * smp_ms) / slow_n as f64;
                let _ = writeln!(
                    out,
                    "    #{:2} {:6.2} ms/slow-f ({:5.1}%, {:4} smp) [{}] {}",
                    i + 1,
                    est_ms,
                    pct,
                    cnt,
                    cat,
                    k
                );
            }
            let _ = writeln!(
                out,
                "  [7B-2] Slow (>28ms) Worker Thread Active CPU Stacks (top 25 by CPU-ms/slow-f):"
            );
            let mut swv: Vec<_> = s_work.into_iter().collect();
            swv.sort_by(|a, b| b.1.0.cmp(&a.1.0));
            for (i, (k, (cyc, cnt, cat))) in swv.into_iter().take(25).enumerate() {
                let cms = (cyc as f64 * 1000.0 / tsc_hz_f) / slow_n as f64;
                let _ = writeln!(
                    out,
                    "    #{:2} {:6.2} CPU-ms/slow-f ({:5} smp) [{}] {}",
                    i + 1,
                    cms,
                    cnt,
                    cat,
                    k
                );
            }
        }
    }

    // --- Section 8: Loaded Modules Audit (Must contain 0 Xbox DLLs) ---
    let xbox_dll_names = [
        "d3d12_xs.dll",
        "xg_xs.dll",
        "xboxbvhbuilder.dll",
        "xboxbvhbuilder_pc.dll",
        "amd_fidelityfx_loader_xbox.dll",
        "xmem.dll",
        "xcrdapi.dll",
        "bink2scarlett.dll",
        "xgameruntime.dll",
    ];
    let mut xbox_loaded = Vec::new();
    for (m, _, _) in &modules {
        let ml = m.to_ascii_lowercase();
        if xbox_dll_names.iter().any(|&x| ml == x) {
            xbox_loaded.push(m.clone());
        }
    }
    let _ = writeln!(
        out,
        "\n=== [8] LOADED MODULES AUDIT ({} modules, Xbox DLLs loaded = {}) ===",
        modules.len(),
        xbox_loaded.len()
    );
    for (m, base, sz) in &modules {
        let _ = writeln!(out, "  {base:#014x} ({:7.2} MiB)  {m}", *sz as f64 / 1048576.0);
    }

    let _ = big0::exe_base();
    let _ = cmdlist::NativeCmdListStats::default();
    let _ = descriptors::NativeDescStats::default();
    let _ = pipeline::NativePsoStats::default();
    let _ = tex_cooked::NativeTexStats::default();

    let path = report_path();
    if let Err(e) = std::fs::write(&path, &out) {
        safety::log_line(&format!("WARN: failed to write {}: {e}", path.display()));
    } else {
        safety::log_line(&format!(
            "PROFILE REPORT WRITTEN -> {} ({} bytes, {:.2} ms/f = {:.2} fps, 1%_low={low1_ms:.2}ms, max_1f={max1f_ms:.2}ms, xbox_dlls={})",
            path.display(),
            out.len(),
            ms_per_frame,
            fps,
            xbox_loaded.len()
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ondemand_pass_burst_activates_pass_ts_without_enabling_cpu_in_window() {
        let prev_in = IN_WINDOW.swap(false, Ordering::AcqRel);
        let prev_od = ONDEMAND_PASS_ACTIVE.swap(false, Ordering::AcqRel);
        assert!(!in_window());
        assert!(!pass_ts_active());

        // Arming an on-demand 3s PASS_TOP_CAPTURE burst (F9 / auto_lowfps) MUST activate
        // `pass_ts_active()` and `lite_in_window()` while keeping heavy CPU `in_window()` false!
        ONDEMAND_PASS_ACTIVE.store(true, Ordering::Release);
        assert!(
            !in_window(),
            "ONDEMAND_PASS_ACTIVE must NOT enable full CPU profiler in_window()"
        );
        assert!(pass_ts_active());
        assert!(lite_in_window());

        ONDEMAND_PASS_ACTIVE.store(prev_od, Ordering::Release);
        IN_WINDOW.store(prev_in, Ordering::Release);
    }
}
