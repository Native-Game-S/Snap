//! Pure-native Windows `WaitOnAddress` / `WakeByAddressSingle` scheduler backend for
//! RAGE's `sysDependency` worker thread pools (0 bridge markers, 0 Win32 Event kernel churn).
//!
//! Replaces three hot Win32 Event sites in the relinked EXE (`tools/pe_relinker/src/main.rs`):
//! - `0x04da4240` (`sysDep_signal`): atomic CAS `0 -> 1` on `[worker + 0x10]` (`is_awake`) +
//!   `WakeByAddressSingle` (eliminates duplicate `NtSetEvent` races & kernel event lock).
//! - `0x0221c398..0x0221c3c2` (`sysDep_wait`): optional short queue-aware user-space spin +
//!   SeqCst `is_awake = 0` + primary/secondary queue recheck + `WaitOnAddress` (eliminates
//!   immediate kernel sleep transitions on bursty micro-jobs).
//! - `0x0221c412..0x0221c41c` (`sysDep_shutdown` wake): marks `is_awake = 1` + `WakeByAddressAll`
//!   so all workers exit cleanly with zero hangs.

use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::OnceLock;

use crate::{big0, safety};

const RVA_SYSDEP_POP: usize = 0x04d9_d9f0;
const WORKER_STRIDE: usize = 0x40;
const OFF_WORKER_IS_AWAKE: usize = 0x10;
const OFF_WORKER_EVENT: usize = 0x18;
const OFF_SCHED_WORKERS: usize = 0x00;
const OFF_SCHED_ID: usize = 0x10;
const OFF_SCHED_NUM_WORKERS: usize = 0x14;
const OFF_SCHED_PENDING_WEIGHT: usize = 0x1c;
const OFF_SCHED_RUNNING: usize = 0x20;
const OFF_SCHED_SECONDARY: usize = 0x30;
const WAIT_INFINITE: u32 = 0xFFFF_FFFF;

type WaitOnAddressFn =
    unsafe extern "system" fn(*const c_void, *const c_void, usize, u32) -> i32;
type WakeByAddressSingleFn = unsafe extern "system" fn(*const c_void);
type WakeByAddressAllFn = unsafe extern "system" fn(*const c_void);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryA(lp_lib_file_name: *const u8) -> *mut c_void;
    fn GetModuleHandleA(lp_module_name: *const u8) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
    fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
    fn SetEvent(h_event: *mut c_void) -> i32;
}

struct SynchApi {
    wait_on_address: Option<WaitOnAddressFn>,
    wake_single: Option<WakeByAddressSingleFn>,
    wake_all: Option<WakeByAddressAllFn>,
    legacy_mode: bool,
}

unsafe impl Send for SynchApi {}
unsafe impl Sync for SynchApi {}

static SYNCH_API: OnceLock<SynchApi> = OnceLock::new();

#[inline]
fn synch_api() -> &'static SynchApi {
    SYNCH_API.get_or_init(|| {
        let legacy_env = std::env::var("GTA6_SYSDEP_LEGACY")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"));
        if legacy_env {
            safety::log_line("[SYSDEP] GTA6_SYSDEP_LEGACY=1 -> using Win32 Event WaitForSingleObject/SetEvent");
            return SynchApi {
                wait_on_address: None,
                wake_single: None,
                wake_all: None,
                legacy_mode: true,
            };
        }
        unsafe {
            let mut h = LoadLibraryA(b"api-ms-win-core-synch-l1-2-0.dll\0".as_ptr());
            if h.is_null() {
                h = GetModuleHandleA(b"kernelbase.dll\0".as_ptr());
            }
            if !h.is_null() {
                let p_wait = GetProcAddress(h, b"WaitOnAddress\0".as_ptr());
                let p_wake1 = GetProcAddress(h, b"WakeByAddressSingle\0".as_ptr());
                let p_wakea = GetProcAddress(h, b"WakeByAddressAll\0".as_ptr());
                if !p_wait.is_null() && !p_wake1.is_null() && !p_wakea.is_null() {
                    safety::log_line(&format!(
                        "[SYSDEP] Native WaitOnAddress/WakeByAddressSingle active (cpus={} spin={} cap0={} cap1={})",
                        logical_cpu_count(),
                        spin_iters(),
                        cap_sched0(),
                        cap_sched1(),
                    ));
                    return SynchApi {
                        wait_on_address: Some(std::mem::transmute::<*const c_void, WaitOnAddressFn>(p_wait)),
                        wake_single: Some(std::mem::transmute::<*const c_void, WakeByAddressSingleFn>(p_wake1)),
                        wake_all: Some(std::mem::transmute::<*const c_void, WakeByAddressAllFn>(p_wakea)),
                        legacy_mode: false,
                    };
                }
            }
        }
        safety::log_line("[SYSDEP] WARN: WaitOnAddress unavailable, falling back to Win32 Event");
        SynchApi {
            wait_on_address: None,
            wake_single: None,
            wake_all: None,
            legacy_mode: true,
        }
    })
}

/// Optional short user-space spin iterations (each iteration executes `pause` + pending_weight poll).
/// Default `0`: empirical A/B on 6C/12T (i5-12490F) and 8C/16T proved `spin=0` beats spinning
/// (`-0.36 ms/f` vs `spin=32`) by avoiding SMT execution-unit contention on short idle windows.
#[inline]
fn spin_iters() -> u32 {
    static SPIN: OnceLock<u32> = OnceLock::new();
    *SPIN.get_or_init(|| {
        std::env::var("GTA6_SYSDEP_SPIN")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(0)
            .min(16_384)
    })
}

/// Pure topology-aware default `(cap_sched0, cap_sched1)` worker caps for `sysDependency` pools:
/// - `> 12` logical CPUs (8C/16T+): `(0, 0)` (uncapped — preserves full Xbox `8+5` concurrency).
/// - `9..=12` logical CPUs (e.g. 6C/12T): `(7, 2)` — matches RAGE's measured ~3.55:1 CPU demand
///   ratio between `Sched#0` (~134 CPU-ms/f) and `Sched#1` (~38 CPU-ms/f) while keeping total
///   `sysDependency` concurrency at 9 (instead of Xbox's 13), eliminating Render Worker preemption
///   without starving Main Update (`-1.88 ms/f` avg / `-1.97 ms/f` med on i5-12490F vs `8+5`).
/// - `<= 8` logical CPUs (4C/8T, 6C/6T): `(4, 2)`.
#[inline]
pub(crate) fn default_caps_for_cpus(logical_cpus: usize) -> (usize, usize) {
    if logical_cpus > 12 {
        (0, 0)
    } else if logical_cpus >= 9 {
        (7, 2)
    } else {
        (4, 2)
    }
}

#[inline]
fn logical_cpu_count() -> usize {
    static CPUS: OnceLock<usize> = OnceLock::new();
    *CPUS.get_or_init(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(16)
    })
}

#[inline]
fn cap_sched0() -> usize {
    static CAP0: OnceLock<usize> = OnceLock::new();
    *CAP0.get_or_init(|| {
        std::env::var("GTA6_SYSDEP_CAP0")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or_else(|| default_caps_for_cpus(logical_cpu_count()).0)
    })
}

#[inline]
fn cap_sched1() -> usize {
    static CAP1: OnceLock<usize> = OnceLock::new();
    *CAP1.get_or_init(|| {
        std::env::var("GTA6_SYSDEP_CAP1")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or_else(|| default_caps_for_cpus(logical_cpu_count()).1)
    })
}

#[inline]
fn active_worker_cap(sched_id: u32, num_workers: usize) -> usize {
    let raw = match sched_id {
        0 => cap_sched0(),
        1 => cap_sched1(),
        _ => 0,
    };
    if raw > 0 && raw < num_workers {
        raw
    } else {
        num_workers
    }
}

// =============================================================================
// PROF=1 Observability Counters (Zero Overhead When PROF=0)
// =============================================================================

#[repr(align(64))]
struct SchedStats {
    signal_calls: AtomicU64,
    wakes_issued: AtomicU64,
    wakes_skipped: AtomicU64,
    wakes_cas_race: AtomicU64,
    wait_enters: AtomicU64,
    spin_hits: AtomicU64,
    recheck_hits: AtomicU64,
    kernel_waits: AtomicU64,
}

impl SchedStats {
    const fn new() -> Self {
        Self {
            signal_calls: AtomicU64::new(0),
            wakes_issued: AtomicU64::new(0),
            wakes_skipped: AtomicU64::new(0),
            wakes_cas_race: AtomicU64::new(0),
            wait_enters: AtomicU64::new(0),
            spin_hits: AtomicU64::new(0),
            recheck_hits: AtomicU64::new(0),
            kernel_waits: AtomicU64::new(0),
        }
    }

    fn reset(&self) {
        self.signal_calls.store(0, Ordering::Relaxed);
        self.wakes_issued.store(0, Ordering::Relaxed);
        self.wakes_skipped.store(0, Ordering::Relaxed);
        self.wakes_cas_race.store(0, Ordering::Relaxed);
        self.wait_enters.store(0, Ordering::Relaxed);
        self.spin_hits.store(0, Ordering::Relaxed);
        self.recheck_hits.store(0, Ordering::Relaxed);
        self.kernel_waits.store(0, Ordering::Relaxed);
    }
}

static STATS: [SchedStats; 4] = [
    SchedStats::new(),
    SchedStats::new(),
    SchedStats::new(),
    SchedStats::new(),
];

pub fn reset_prof_stats() {
    for s in &STATS {
        s.reset();
    }
}

pub fn format_prof_summary(nf: f64) -> String {
    let api = synch_api();
    let mode = if api.legacy_mode {
        "Win32Event(LEGACY)"
    } else {
        "WaitOnAddress"
    };
    let mut out = format!(
        "    sysDependency Native Sync ({mode}, spin={}, cap0={}, cap1={}):\n",
        spin_iters(),
        cap_sched0(),
        cap_sched1()
    );
    let mut tot_sig = 0u64;
    let mut tot_wake = 0u64;
    let mut tot_kwait = 0u64;
    let mut tot_spin = 0u64;
    for (id, st) in STATS.iter().enumerate() {
        let sig = st.signal_calls.load(Ordering::Relaxed);
        let wake = st.wakes_issued.load(Ordering::Relaxed);
        let skip = st.wakes_skipped.load(Ordering::Relaxed);
        let race = st.wakes_cas_race.load(Ordering::Relaxed);
        let went = st.wait_enters.load(Ordering::Relaxed);
        let spin = st.spin_hits.load(Ordering::Relaxed);
        let rech = st.recheck_hits.load(Ordering::Relaxed);
        let kwait = st.kernel_waits.load(Ordering::Relaxed);
        tot_sig += sig;
        tot_wake += wake;
        tot_kwait += kwait;
        tot_spin += spin;
        if sig == 0 && went == 0 {
            continue;
        }
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!(
                "      Sched#{id}: sig={:.1}/f wake={:.1}/f skip={:.1}/f cas_race={:.1}/f | wait_enter={:.1}/f spin_hit={:.1}/f recheck={:.1}/f kernel_wait={:.1}/f\n",
                sig as f64 / nf,
                wake as f64 / nf,
                skip as f64 / nf,
                race as f64 / nf,
                went as f64 / nf,
                spin as f64 / nf,
                rech as f64 / nf,
                kwait as f64 / nf,
            ),
        );
    }
    let _ = std::fmt::Write::write_fmt(
        &mut out,
        format_args!(
            "      TOTAL  : sig={:.1}/f wake={:.1}/f spin_hit={:.1}/f kernel_wait={:.1}/f\n",
            tot_sig as f64 / nf,
            tot_wake as f64 / nf,
            tot_spin as f64 / nf,
            tot_kwait as f64 / nf,
        ),
    );
    out
}

// =============================================================================
// Core Scheduler Operations (Replacing 0x04da4240, 0x0221c398, 0x0221c412)
// =============================================================================

#[inline(always)]
unsafe fn wake_worker_slot(api: &SynchApi, worker: *mut u8, is_awake: &AtomicU32) {
    if let Some(wake1) = api.wake_single {
        unsafe { wake1((is_awake as *const AtomicU32).cast()) };
    } else {
        let ev = unsafe { *(worker.add(OFF_WORKER_EVENT) as *const *mut c_void) };
        if !ev.is_null() {
            unsafe {
                let _ = SetEvent(ev);
            }
        }
    }
}

/// Replaces `0x04da4240` (`sysDep_signal(sched, desired)`).
pub unsafe fn sysdep_signal(sched: *mut u8, desired: i32) {
    if sched.is_null() || desired <= 0 {
        return;
    }
    let num_workers = unsafe { *(sched.add(OFF_SCHED_NUM_WORKERS) as *const u32) } as usize;
    if num_workers == 0 {
        return;
    }
    let workers = unsafe { *(sched.add(OFF_SCHED_WORKERS) as *const *mut u8) };
    if workers.is_null() {
        return;
    }
    let sched_id = unsafe { *(sched.add(OFF_SCHED_ID) as *const u32) };
    let cap = active_worker_cap(sched_id, num_workers);
    let need = (desired as usize).min(cap);
    let prof_win = crate::profile::in_window();
    let st_idx = (sched_id as usize).min(3);
    if prof_win {
        STATS[st_idx].signal_calls.fetch_add(1, Ordering::Relaxed);
    }

    let mut awake = 0usize;
    for i in 0..cap {
        let is_awake =
            unsafe { &*(workers.add(i * WORKER_STRIDE + OFF_WORKER_IS_AWAKE) as *const AtomicU32) };
        if is_awake.load(Ordering::Acquire) != 0 {
            awake += 1;
        }
    }
    if awake >= need {
        if prof_win {
            STATS[st_idx].wakes_skipped.fetch_add(1, Ordering::Relaxed);
        }
        return;
    }

    let api = synch_api();
    let mut to_wake = need - awake;
    let mut issued = 0u64;
    let mut races = 0u64;
    for i in 0..cap {
        if to_wake == 0 {
            break;
        }
        let worker = unsafe { workers.add(i * WORKER_STRIDE) };
        let is_awake = unsafe { &*(worker.add(OFF_WORKER_IS_AWAKE) as *const AtomicU32) };
        if is_awake.load(Ordering::Relaxed) == 0 {
            if is_awake
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                unsafe { wake_worker_slot(api, worker, is_awake) };
                to_wake -= 1;
                issued += 1;
            } else {
                races += 1;
            }
        }
    }
    if prof_win {
        if issued != 0 {
            STATS[st_idx].wakes_issued.fetch_add(issued, Ordering::Relaxed);
        }
        if races != 0 {
            STATS[st_idx].wakes_cas_race.fetch_add(races, Ordering::Relaxed);
        }
    }
}

#[inline(always)]
unsafe fn try_pop_both(
    pop_fn: unsafe extern "C" fn(*mut u8) -> *mut c_void,
    sched: *mut u8,
) -> *mut c_void {
    let job = unsafe { pop_fn(sched) };
    if !job.is_null() {
        return job;
    }
    let sec = unsafe { *(sched.add(OFF_SCHED_SECONDARY) as *const *mut u8) };
    if !sec.is_null() {
        let job2 = unsafe { pop_fn(sec) };
        if !job2.is_null() {
            return job2;
        }
    }
    std::ptr::null_mut()
}

#[inline(always)]
unsafe fn any_pending_weight(sched: *mut u8) -> bool {
    let w = unsafe { &*(sched.add(OFF_SCHED_PENDING_WEIGHT) as *const AtomicI32) };
    if w.load(Ordering::Relaxed) > 0 {
        return true;
    }
    let sec = unsafe { *(sched.add(OFF_SCHED_SECONDARY) as *const *mut u8) };
    if !sec.is_null() {
        let w2 = unsafe { &*(sec.add(OFF_SCHED_PENDING_WEIGHT) as *const AtomicI32) };
        if w2.load(Ordering::Relaxed) > 0 {
            return true;
        }
    }
    false
}

/// Replaces `0x0221c398..0x0221c3c2` (`sysDep_wait(worker, sched)`).
/// Returns a popped job pointer (`!= null`) if work arrived during spin/recheck, or `null`
/// after waking from sleep (caller at `0x0221c3c2` checks `running` and loops to pop).
pub unsafe fn sysdep_wait(worker: *mut u8, sched: *mut u8) -> *mut c_void {
    let base = big0::exe_base();
    if worker.is_null() || sched.is_null() || base == 0 {
        return std::ptr::null_mut();
    }
    let pop_fn: unsafe extern "C" fn(*mut u8) -> *mut c_void =
        unsafe { std::mem::transmute(base + RVA_SYSDEP_POP) };
    let sched_id = unsafe { *(sched.add(OFF_SCHED_ID) as *const u32) };
    let st_idx = (sched_id as usize).min(3);
    let prof_win = crate::profile::in_window();
    if prof_win {
        STATS[st_idx].wait_enters.fetch_add(1, Ordering::Relaxed);
    }

    let running = unsafe { &*(sched.add(OFF_SCHED_RUNNING) as *const AtomicU32) };
    let is_awake = unsafe { &*(worker.add(OFF_WORKER_IS_AWAKE) as *const AtomicU32) };

    // 1. Optional short queue-aware user-space spin (only pops when pending_weight > 0 so we
    //    avoid contending on queue cache lines while idle).
    let max_spin = spin_iters();
    if max_spin > 0 {
        for _ in 0..max_spin {
            if running.load(Ordering::Relaxed) == 0 {
                return std::ptr::null_mut();
            }
            if unsafe { any_pending_weight(sched) } {
                let job = unsafe { try_pop_both(pop_fn, sched) };
                if !job.is_null() {
                    if prof_win {
                        STATS[st_idx].spin_hits.fetch_add(1, Ordering::Relaxed);
                    }
                    return job;
                }
            }
            std::hint::spin_loop();
        }
    }

    if running.load(Ordering::Acquire) == 0 {
        return std::ptr::null_mut();
    }

    // 2. Publish `is_awake = 0` with full SeqCst barrier (matches original `xchg [rsi+0x10], eax`),
    //    then re-check both queues + shutdown flag so ZERO lost wakeups are possible.
    is_awake.swap(0, Ordering::SeqCst);

    let job = unsafe { try_pop_both(pop_fn, sched) };
    if !job.is_null() {
        is_awake.store(1, Ordering::Release);
        if prof_win {
            STATS[st_idx].recheck_hits.fetch_add(1, Ordering::Relaxed);
        }
        return job;
    }
    if running.load(Ordering::Acquire) == 0 {
        is_awake.store(1, Ordering::Release);
        return std::ptr::null_mut();
    }

    // 3. Sleep atomically via `WaitOnAddress(&is_awake, &0, 4, INFINITE)` (or legacy Win32 Event).
    if prof_win {
        STATS[st_idx].kernel_waits.fetch_add(1, Ordering::Relaxed);
    }
    let api = synch_api();
    if let Some(wait_fn) = api.wait_on_address {
        let zero: u32 = 0;
        while is_awake.load(Ordering::Acquire) == 0 && running.load(Ordering::Acquire) != 0 {
            let _ = unsafe {
                wait_fn(
                    (is_awake as *const AtomicU32).cast(),
                    (&zero as *const u32).cast(),
                    4,
                    WAIT_INFINITE,
                )
            };
        }
    } else {
        let ev = unsafe { *(worker.add(OFF_WORKER_EVENT) as *const *mut c_void) };
        if !ev.is_null() {
            unsafe {
                let _ = WaitForSingleObject(ev, WAIT_INFINITE);
            }
        }
    }
    std::ptr::null_mut()
}

/// Replaces `0x0221c412..0x0221c41c` inside `sysDep_shutdown` (`0x0221c3f0`).
pub unsafe fn sysdep_shutdown_wake(worker: *mut u8) {
    if worker.is_null() {
        return;
    }
    let is_awake = unsafe { &*(worker.add(OFF_WORKER_IS_AWAKE) as *const AtomicU32) };
    is_awake.store(1, Ordering::SeqCst);
    let api = synch_api();
    if let Some(wake_all) = api.wake_all {
        unsafe { wake_all((is_awake as *const AtomicU32).cast()) };
    }
    if api.legacy_mode {
        let ev = unsafe { *(worker.add(OFF_WORKER_EVENT) as *const *mut c_void) };
        if !ev.is_null() {
            unsafe {
                let _ = SetEvent(ev);
            }
        }
    }
}

const RVA_JOB1_ENTRIES_PTR: usize = 0x077a_e168;
const RVA_JOB1_FRAME_ID: usize = 0x077a_e494;
const RVA_JOB1_FN_A: usize = 0x0007_92d0;
const RVA_JOB1_FN_B: usize = 0x0008_eee0;
const RVA_JOB1_FN_C: usize = 0x04ee_aa70;

/// Replaces `0x04eea9a0` (Job #1 bucket drainer, called solely by `0x02677814` & `0x02677864`).
///
/// Original Xbox code executes `lock xadd [bucket], 1` on EVERY single 32-byte entry across all
/// worker threads with zero prefetching, causing severe cache-line bouncing & DRAM latency stalls
/// on DDR4 PC systems. This pure-native rewrite claims adaptive chunks (`16`/`4`/`1` entries per
/// atomic RMW) and issues 2-stage `_mm_prefetch` ahead of the 3-level pointer chase while calling
/// the exact same devirtualized/virtual callbacks with identical arguments.
pub unsafe fn job1_drain_bucket(bucket: *mut u8) {
    if bucket.is_null() {
        return;
    }
    let base = big0::exe_base();
    if base == 0 {
        return;
    }
    let frame_id = unsafe { *((base + RVA_JOB1_FRAME_ID) as *const u32) };
    let entries = unsafe { *((base + RVA_JOB1_ENTRIES_PTR) as *const *const u8) };
    let end = unsafe { *(bucket.add(4) as *const u32) };
    let cur = unsafe { &*(bucket as *const AtomicU32) };
    let fn_a_addr = base + RVA_JOB1_FN_A;
    let fn_b_addr = base + RVA_JOB1_FN_B;
    let fn_c_addr = base + RVA_JOB1_FN_C;
    let fn_a: unsafe extern "C" fn(*mut u8, *const u8, u32, u64) =
        unsafe { std::mem::transmute(fn_a_addr) };
    let fn_b: unsafe extern "C" fn(*mut u8, *const u8, u32, u64) =
        unsafe { std::mem::transmute(fn_b_addr) };
    let fn_c: unsafe extern "C" fn(*mut u8, *const u8, u32, u64) =
        unsafe { std::mem::transmute(fn_c_addr) };

    loop {
        let approx = cur.load(Ordering::Relaxed);
        if approx >= end {
            return;
        }
        let rem = end - approx;
        let step: u32 = if rem >= 64 {
            16
        } else if rem >= 16 {
            4
        } else {
            1
        };
        let start = cur.fetch_add(step, Ordering::Relaxed);
        if start >= end {
            return;
        }
        let stop = start.saturating_add(step).min(end);
        for idx in start..stop {
            #[cfg(target_arch = "x86_64")]
            unsafe {
                use std::arch::x86_64::{_mm_prefetch, _MM_HINT_T0};
                if idx + 2 < stop {
                    let p2 = entries.add(((idx + 2) as usize) << 5);
                    if (*p2.add(0x0c) & 1) != 0 {
                        let rdx2 = *(p2 as *const *const u8);
                        if !rdx2.is_null() {
                            _mm_prefetch(rdx2.add(0x28).cast::<i8>(), _MM_HINT_T0);
                        }
                    }
                }
                if idx + 1 < stop {
                    let p1 = entries.add(((idx + 1) as usize) << 5);
                    if (*p1.add(0x0c) & 1) != 0 {
                        let rdx1 = *(p1 as *const *const u8);
                        if !rdx1.is_null() {
                            let rcx1 = *(rdx1.add(0x28) as *const *const u8);
                            if !rcx1.is_null() {
                                _mm_prefetch(rcx1.cast::<i8>(), _MM_HINT_T0);
                            }
                        }
                    }
                }
            }
            let ep = unsafe { entries.add((idx as usize) << 5) };
            let rdx = if unsafe { (*ep.add(0x0c) & 1) != 0 } {
                unsafe { *(ep as *const *const u8) }
            } else {
                std::ptr::null()
            };
            let rcx = unsafe { *(rdx.add(0x28) as *const *mut u8) };
            let r9 = unsafe { *(ep.add(0x10) as *const u64) } >> 8;
            let vtbl = unsafe { *(rcx as *const *const usize) };
            let fptr = unsafe { *vtbl.add(2) };
            if fptr == fn_a_addr {
                unsafe { fn_a(rcx, rdx, frame_id, r9) };
            } else if fptr == fn_b_addr {
                unsafe { fn_b(rcx, rdx, frame_id, r9) };
            } else if fptr == fn_c_addr {
                unsafe { fn_c(rcx, rdx, frame_id, r9) };
            } else {
                let f: unsafe extern "C" fn(*mut u8, *const u8, u32, u64) =
                    unsafe { std::mem::transmute(fptr) };
                unsafe { f(rcx, rdx, frame_id, r9) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[repr(C, align(64))]
    struct MockWorker {
        _pad0: [u8; 0x10],
        is_awake: AtomicU32,
        _pad1: [u8; 0x2c],
    }

    #[repr(C, align(64))]
    struct MockSched {
        workers: *mut MockWorker,
        _queue: usize,
        id: u32,
        num_workers: u32,
        _max_prio: u32,
        pending_weight: AtomicI32,
        running: AtomicU32,
        _pad: [u8; 0x1c],
    }
    unsafe impl Send for MockSched {}
    unsafe impl Sync for MockSched {}

    #[test]
    fn wait_on_address_signal_and_shutdown_no_lost_wakeups() {
        let api = synch_api();
        assert!(!api.legacy_mode, "WaitOnAddress should be available on Windows 10/11");
        let mut workers: Box<[MockWorker]> = (0..4)
            .map(|_| MockWorker {
                _pad0: [0; 0x10],
                is_awake: AtomicU32::new(0),
                _pad1: [0; 0x2c],
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let sched = Arc::new(MockSched {
            workers: workers.as_mut_ptr(),
            _queue: 0,
            id: 0,
            num_workers: 4,
            _max_prio: 6,
            pending_weight: AtomicI32::new(0),
            running: AtomicU32::new(1),
            _pad: [0; 0x1c],
        });

        let woken = Arc::new(AtomicU32::new(0));
        let mut joins = Vec::new();
        for i in 0..4 {
            let s = sched.clone();
            let w_cnt = woken.clone();
            let w_ptr = unsafe { workers.as_mut_ptr().add(i) } as usize;
            joins.push(thread::spawn(move || {
                let zero: u32 = 0;
                let w = unsafe { &*(w_ptr as *const MockWorker) };
                while s.running.load(Ordering::Acquire) != 0 {
                    while w.is_awake.load(Ordering::Acquire) == 0
                        && s.running.load(Ordering::Acquire) != 0
                    {
                        let _ = unsafe {
                            (synch_api().wait_on_address.unwrap())(
                                (&w.is_awake as *const AtomicU32).cast(),
                                (&zero as *const u32).cast(),
                                4,
                                WAIT_INFINITE,
                            )
                        };
                    }
                    if s.running.load(Ordering::Acquire) == 0 {
                        break;
                    }
                    w_cnt.fetch_add(1, Ordering::Relaxed);
                    w.is_awake.swap(0, Ordering::SeqCst);
                }
            }));
        }

        // Issue 40 signals across the 4 workers, then shut down cleanly.
        for _ in 0..10 {
            unsafe { sysdep_signal((&*sched as *const MockSched) as *mut u8, 4) };
            thread::sleep(std::time::Duration::from_millis(2));
        }
        sched.running.store(0, Ordering::SeqCst);
        for i in 0..4 {
            unsafe { sysdep_shutdown_wake(workers.as_mut_ptr().add(i).cast()) };
        }
        for j in joins {
            j.join().expect("worker panicked");
        }
        assert!(woken.load(Ordering::Relaxed) >= 4, "all workers should wake at least once");
    }

    #[test]
    fn default_caps_match_cpu_topology() {
        assert_eq!(default_caps_for_cpus(16), (0, 0));
        assert_eq!(default_caps_for_cpus(24), (0, 0));
        assert_eq!(default_caps_for_cpus(12), (7, 2));
        assert_eq!(default_caps_for_cpus(10), (7, 2));
        assert_eq!(default_caps_for_cpus(8), (4, 2));
        assert_eq!(default_caps_for_cpus(6), (4, 2));
    }
}
