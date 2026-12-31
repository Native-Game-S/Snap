//! Phase 0 Overnight Safety Suite:
//! - 32 GiB Windows Job Object memory cap + Kill-on-close
//! - 6 GiB host available physical RAM floor ([NO_CAP_COUNT])
//! - `build/WARP_ONLY` file lock forcing WARP adapter regardless of environment variables
//! - Independent 100 ms GPU Queue Fence Watchdog (default 3,000 ms stall cap on hardware GPU -> 0xDEAD6900 [COUNTS_TOWARD_CAP])
//! - Lock-free Zero-COM Hard Watchdog:
//!     * `inside_present` > 3,000 ms -> 0xDEAD6901 [COUNTS_TOWARD_CAP]
//!     * `gpu_wd_thread_blocked` > 3,000 ms -> 0xDEAD6902 [COUNTS_TOWARD_CAP]
//!     * `no_new_present` while GPU fences healthy/advancing or CPU loading (PSO/disk/decomp) -> 15,000 ms -> 0xDEAD6903 [NO_CAP_COUNT]
//! - Immediate `0x887A0005/6/7` DeviceRemoved circuit breaker (0xDEADD312 [COUNTS_TOWARD_CAP]) + RAM floor + MaxSeconds cap
//! - Default-OFF diagnostic environment toggles (WARP, serialize compute, safe indirect, diag shaders)

use parking_lot::Mutex;
use std::alloc::{GlobalAlloc, Layout, System};
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_FENCE_FLAG_NONE, ID3D12CommandQueue, ID3D12Device, ID3D12Fence,
};
use windows_core::Interface;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOBOBJECT_ASSOCIATE_COMPLETION_PORT,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectAssociateCompletionPortInformation,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetCurrentThreadId, INFINITE, SetThreadPriority,
    TerminateProcess,
};

const JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT: u32 = 9;
const JOB_OBJECT_MSG_JOB_MEMORY_LIMIT: u32 = 10;

unsafe extern "system" {
    fn SetUnhandledExceptionFilter(
        filter: Option<unsafe extern "system" fn(*mut EXCEPTION_POINTERS) -> i32>,
    ) -> *mut c_void;
    fn CreateJobObjectW(attrs: *const c_void, name: *const u16) -> HANDLE;
    fn CreateIoCompletionPort(
        FileHandle: HANDLE,
        ExistingCompletionPort: HANDLE,
        CompletionKey: usize,
        NumberOfConcurrentThreads: u32,
    ) -> HANDLE;
    fn GetQueuedCompletionStatus(
        CompletionPort: HANDLE,
        lpNumberOfBytesTransferred: *mut u32,
        lpCompletionKey: *mut usize,
        lpOverlapped: *mut *mut c_void,
        dwMilliseconds: u32,
    ) -> i32;
    fn K32GetProcessMemoryInfo(
        Process: HANDLE,
        ppsmemCounters: *mut ProcessMemoryCountersEx,
        cb: u32,
    ) -> i32;
    fn WriteFile(
        hFile: HANDLE,
        lpBuffer: *const u8,
        nNumberOfBytesToWrite: u32,
        lpNumberOfBytesWritten: *mut u32,
        lpOverlapped: *mut c_void,
    ) -> i32;
    fn FlushFileBuffers(hFile: HANDLE) -> i32;
}

#[repr(C)]
#[derive(Default)]
struct ProcessMemoryCountersEx {
    cb: u32,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
    private_usage: usize,
}

const JOB_MEMORY_LIMIT_BYTES: usize = 32usize * 1024 * 1024 * 1024;
const TIGHT_PAGEFILE_WARN_BYTES: u64 = 1536u64 * 1024 * 1024;
/// Available physical RAM threshold (2.0 GiB) separating genuine physical+commit starvation from
/// Windows' lazy system-managed pagefile steady state. When `AvailPhys >= 2.0 GiB` (e.g. a 64 GiB
/// Strix Halo APU with 32 GiB carved to VRAM, leaving 8–10 GiB free physical RAM while
/// `AvailPageFile` settles at 288–505 MiB with zero allocation failures), Windows intentionally
/// holds `pagefile.sys` until commit actually presses near zero; only extreme exhaustion
/// (`< 128 MiB` for 4.0s or `< 64 MiB` for 1.5s) indicates an unexpandable fixed/full-disk limit.
const AMPLE_PHYS_FOR_PAGEFILE_BYTES: u64 = 2u64 * 1024 * 1024 * 1024;
const MIN_AVAIL_PAGEFILE_EMERGENCY_BYTES: u64 = 512u64 * 1024 * 1024;
const MIN_AVAIL_PAGEFILE_CRITICAL_BYTES: u64 = 256u64 * 1024 * 1024;
const MIN_AVAIL_PAGEFILE_AMPLE_PHYS_EMERGENCY_BYTES: u64 = 128u64 * 1024 * 1024;
const MIN_AVAIL_PAGEFILE_AMPLE_PHYS_CRITICAL_BYTES: u64 = 64u64 * 1024 * 1024;
/// Commit-limit growth step (+64 MiB) proving Windows just auto-expanded `pagefile.sys`.
const PAGEFILE_GROWTH_RESET_BYTES: u64 = 64u64 * 1024 * 1024;
const COMFORTABLE_PAGEFILE_BYTES: u64 = 4u64 * 1024 * 1024 * 1024;
const LOW_PHYS_EMERGENCY_BYTES: u64 = 256u64 * 1024 * 1024;
const LOW_PHYS_DEEP_EMERGENCY_BYTES: u64 = 128u64 * 1024 * 1024;

/// Evaluates host commit/pagefile exhaustion while distinguishing genuine exhaustion from Windows'
/// lazy system-managed `pagefile.sys` expansion:
/// - If `total_pagefile` just grew by `>= 64 MiB` since the prior tick, Windows actively expanded
///   the pagefile: reset streaks immediately so staged expansion is never interrupted mid-grow.
/// - When physical RAM is genuinely tight (`avail_phys < 2.0 GiB`):
///     * Critical tier (`< 256 MiB` available commit): trips after `1.5 s` (`3` ticks @ 500 ms).
///     * Sustained emergency tier (`< 512 MiB` available commit): trips after `4.0 s` (`8` ticks).
/// - When physical RAM is ample (`avail_phys >= 2.0 GiB`), Windows commonly settles at 256–512 MiB
///   free commit in steady state without expanding `pagefile.sys` and with zero allocation errors:
///     * Critical tier (`< 64 MiB` available commit): trips after `1.5 s` (`3` ticks @ 500 ms).
///     * Sustained emergency tier (`< 128 MiB` available commit): trips after `4.0 s` (`8` ticks),
///       releasing the 128 MiB `OOM_BALLAST` cleanly before OS commit hits 0 on fixed/full-disk PCs.
pub(crate) fn eval_pagefile_emergency(
    avail_phys: u64,
    avail_pagefile: u64,
    total_pagefile: u64,
    prev_total_pagefile: u64,
    prev_low_streak: u32,
    prev_crit_streak: u32,
) -> (u32, u32, bool) {
    if total_pagefile == 0 {
        return (0, 0, false);
    }
    if prev_total_pagefile > 0
        && total_pagefile >= prev_total_pagefile.saturating_add(PAGEFILE_GROWTH_RESET_BYTES)
    {
        return (0, 0, false);
    }
    let (low_floor, crit_floor) = if avail_phys >= AMPLE_PHYS_FOR_PAGEFILE_BYTES {
        (
            MIN_AVAIL_PAGEFILE_AMPLE_PHYS_EMERGENCY_BYTES,
            MIN_AVAIL_PAGEFILE_AMPLE_PHYS_CRITICAL_BYTES,
        )
    } else {
        (
            MIN_AVAIL_PAGEFILE_EMERGENCY_BYTES,
            MIN_AVAIL_PAGEFILE_CRITICAL_BYTES,
        )
    };
    let next_low = if avail_pagefile < low_floor {
        prev_low_streak.saturating_add(1)
    } else {
        0
    };
    let next_crit = if avail_pagefile < crit_floor {
        prev_crit_streak.saturating_add(1)
    } else {
        0
    };
    (next_low, next_crit, next_crit >= 3 || next_low >= 8)
}

/// Evaluates physical RAM emergency floor while taking available pagefile headroom into account:
/// - When pagefile headroom is tight (`< 4 GiB`), keep strict `< 256 MiB` for `2.0 s` (`4` ticks @ 500 ms).
/// - When pagefile headroom is abundant (`>= 4 GiB`, e.g. 32 GB host with 48 GiB free pagefile),
///   allow Windows Memory Manager to page out idle apps during transient dips and only trip on
///   sustained deep physical exhaustion (`< 128 MiB` for `4.0 s` = `8` ticks @ 500 ms).
/// Commit/pagefile exhaustion is evaluated separately by `eval_pagefile_emergency`.
pub(crate) fn eval_phys_ram_emergency(
    avail_phys: u64,
    avail_pagefile: u64,
    prev_streak: u32,
) -> (u32, bool) {
    let (floor, need_streak) = if avail_pagefile >= COMFORTABLE_PAGEFILE_BYTES {
        (LOW_PHYS_DEEP_EMERGENCY_BYTES, 8u32)
    } else {
        (LOW_PHYS_EMERGENCY_BYTES, 4u32)
    };
    if avail_phys < floor {
        let next = prev_streak.saturating_add(1);
        (next, next >= need_streak)
    } else {
        (0, false)
    }
}

fn explicit_min_free_ram_bytes() -> Option<u64> {
    std::env::var("GTA6_MIN_FREE_RAM_MB")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|mb| mb.saturating_mul(1024 * 1024))
}

/// Returns the active Job Object `ProcessMemoryLimit` in bytes (default: 32 GiB, raised from 28 GiB
/// in R41 because removing the lazy `NativePso` wrapper holds ~79.8K real AMD `ID3D12PipelineState`
/// COM objects live at boot, adding ~1.92 GiB UMD private commit; `city_walk` previously peaked at
/// 27.2 GiB / 28 GiB). `GTA6_DIAG_JOB_LIMIT_MB` is only for isolated OOM notification self-tests.
pub fn active_job_memory_limit_bytes() -> usize {
    static LIM: OnceLock<usize> = OnceLock::new();
    *LIM.get_or_init(|| {
        if let Ok(s) = std::env::var("GTA6_DIAG_JOB_LIMIT_MB") {
            if let Ok(mb) = s.trim().parse::<usize>() {
                if mb >= 64 {
                    return mb.saturating_mul(1024 * 1024);
                }
            }
        }
        JOB_MEMORY_LIMIT_BYTES
    })
}

/// Returns `(working_set_bytes, peak_working_set_bytes, private_usage_bytes, peak_commit_bytes)`.
pub fn process_memory_bytes() -> (u64, u64, u64, u64) {
    let mut pmc = ProcessMemoryCountersEx {
        cb: std::mem::size_of::<ProcessMemoryCountersEx>() as u32,
        ..Default::default()
    };
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc,
            std::mem::size_of::<ProcessMemoryCountersEx>() as u32,
        )
    };
    if ok == 0 {
        return (0, 0, 0, 0);
    }
    let priv_b = if pmc.private_usage > 0 {
        pmc.private_usage
    } else {
        pmc.pagefile_usage
    };
    (
        pmc.working_set_size as u64,
        pmc.peak_working_set_size as u64,
        priv_b as u64,
        pmc.peak_pagefile_usage as u64,
    )
}

/// Returns `(working_set_mib, peak_working_set_mib, commit_mib, peak_commit_mib)`.
pub fn process_memory_mib() -> (f64, f64, f64, f64) {
    let (ws, pws, cm, pcm) = process_memory_bytes();
    let to_m = |b: u64| b as f64 / (1024.0 * 1024.0);
    (to_m(ws), to_m(pws), to_m(cm), to_m(pcm))
}
pub const MAX_WATCHED_QUEUES: usize = 16;
pub type AllQueueFvs = [u64; MAX_WATCHED_QUEUES];

static LOG_FILE: OnceLock<Mutex<File>> = OnceLock::new();
static START_TIME: OnceLock<Instant> = OnceLock::new();
static EARLY_INIT_DONE: AtomicBool = AtomicBool::new(false);
static SUBMISSION_FROZEN: AtomicBool = AtomicBool::new(false);
static WATCHDOG_EXITING: AtomicBool = AtomicBool::new(false);
static LAST_PRESENT_FRAME: AtomicU64 = AtomicU64::new(0);
static LAST_PRESENT_MS: AtomicU64 = AtomicU64::new(0);
static LAST_WINDOW_PAUSE_EXIT_MS: AtomicU64 = AtomicU64::new(0);
static IN_PRESENT_SINCE_MS: AtomicU64 = AtomicU64::new(0);
static GPU_WD_HEARTBEAT_MS: AtomicU64 = AtomicU64::new(0);
static LAST_FENCE_ADVANCE_MS: AtomicU64 = AtomicU64::new(0);
static EXEC_CL_SINCE_PRESENT: AtomicU64 = AtomicU64::new(0);
static NEW_TEX_SINCE_PRESENT: AtomicU64 = AtomicU64::new(0);
static BIG0_FLUSHES_SINCE_PRESENT: AtomicU64 = AtomicU64::new(0);
static BIG0_BYTES_SINCE_PRESENT: AtomicU64 = AtomicU64::new(0);
static PSO_FG_CALLS_SINCE_PRESENT: AtomicU64 = AtomicU64::new(0);
static PSO_FG_US_SINCE_PRESENT: AtomicU64 = AtomicU64::new(0);
static LAST_PSO_FG_COMPLETE_MS: AtomicU64 = AtomicU64::new(0);
static BG_PSO_PROGRESS_SINCE_PRESENT: AtomicU64 = AtomicU64::new(0);
static LAST_BG_PSO_COMPLETE_MS: AtomicU64 = AtomicU64::new(0);
static P0_PSO_WAITERS: AtomicU64 = AtomicU64::new(0);
static CPU_DECOMP_ACTIVE: AtomicU32 = AtomicU32::new(0);
static CPU_DECOMP_CALLS_SINCE_PRESENT: AtomicU64 = AtomicU64::new(0);
static DSTORAGE_IO_SINCE_PRESENT: AtomicU64 = AtomicU64::new(0);
static DIAG_INJECT_HANG_MODE: OnceLock<String> = OnceLock::new();
static DIAG_STALL_QUEUE_SLOT: AtomicU32 = AtomicU32::new(u32::MAX);
static OOM_LOG_RAW_HANDLE: AtomicU64 = AtomicU64::new(0);
static JOB_IOCP_TID: AtomicU32 = AtomicU32::new(0);
static OOM_BALLAST_PTR: AtomicU64 = AtomicU64::new(0);
static PREWARM_HEARTBEAT_MS: AtomicU64 = AtomicU64::new(0);

/// Records live progress from `--prewarm-pso` so the dedicated prewarm watchdog distinguishes
/// active shader compilation from an infinite stall (without ever applying the 15 s game-loading
/// `no_new_present_loading` watchdog).
#[inline]
pub fn touch_prewarm_heartbeat() {
    let now_ms = START_TIME
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis()
        .max(1) as u64;
    PREWARM_HEARTBEAT_MS.store(now_ms, Ordering::Release);
}

/// Releases the untouched 128 MiB commit ballast (0 MiB physical RAM) immediately before a fatal
/// crash/OOM minidump so `MiniDumpWriteDump` + `blackbox_exit-*.txt` succeed even at 100% commit.
pub fn release_oom_ballast() {
    let bptr = OOM_BALLAST_PTR.swap(0, Ordering::AcqRel);
    if bptr != 0 {
        unsafe {
            let _ = windows_sys::Win32::System::Memory::VirtualFree(
                bptr as *mut c_void,
                0,
                windows_sys::Win32::System::Memory::MEM_RELEASE,
            );
        }
    }
}

/// Zero-allocation raw log write via pre-opened `OOM_LOG_RAW_HANDLE` (safe on stack overflow / OOM).
pub fn log_oom_raw_zero_alloc(msg: &str) {
    let raw_h = OOM_LOG_RAW_HANDLE.load(Ordering::Acquire);
    if raw_h != 0 {
        let mut written = 0u32;
        let bytes = msg.as_bytes();
        unsafe {
            let _ = WriteFile(
                raw_h as HANDLE,
                bytes.as_ptr(),
                bytes.len() as u32,
                &mut written,
                std::ptr::null_mut(),
            );
            let _ = FlushFileBuffers(raw_h as HANDLE);
        }
    }
}

struct NativeOomTracingAlloc;

#[global_allocator]
static NATIVE_GLOBAL_ALLOC: NativeOomTracingAlloc = NativeOomTracingAlloc;

#[cold]
#[inline(never)]
fn on_native_rust_oom(layout: Layout) {
    let cur_tid = unsafe { GetCurrentThreadId() };
    let iocp_tid = JOB_IOCP_TID.load(Ordering::Acquire);
    if iocp_tid != 0 && cur_tid == iocp_tid {
        // Never self-wait on the Job IOCP thread itself.
        return;
    }
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::SeqCst) {
        use std::fmt::Write as _;
        let raw_h = OOM_LOG_RAW_HANDLE.load(Ordering::Acquire);
        if raw_h != 0 {
            let tid = unsafe { GetCurrentThreadId() };
            let t_sec = START_TIME
                .get()
                .map_or(0.0, |t0| t0.elapsed().as_secs_f64());
            let mut sbuf = crate::mem_stats::StackTextBuf::<512>::new();
            let _ = writeln!(
                &mut sbuf,
                "[{t_sec:8.3}s] [native] FATAL [RUST_ALLOC_OOM] [gta6_native] tid={tid} requested_size={} align={} — releasing commit ballast & capturing BlackBox before abort",
                layout.size(),
                layout.align(),
            );
            let bytes = sbuf.as_bytes();
            let mut written = 0u32;
            unsafe {
                let _ = WriteFile(
                    raw_h as HANDLE,
                    bytes.as_ptr(),
                    bytes.len() as u32,
                    &mut written,
                    std::ptr::null_mut(),
                );
                let _ = FlushFileBuffers(raw_h as HANDLE);
            }
        }
        release_oom_ballast();
        let _ = crate::blackbox::capture_exit_scene(
            "rust_alloc_oom",
            0xC000_0017,
            false,
            std::ptr::null_mut(),
        );
    } else {
        // Secondary threads hitting OOM concurrently wait cleanly for the first thread's
        // fatal BlackBox capture to finish before `handle_alloc_error` executes `__fastfail(7)`.
        let _ = crate::blackbox::capture_exit_scene(
            "rust_alloc_oom_secondary",
            0xC000_0017,
            false,
            std::ptr::null_mut(),
        );
    }
}

unsafe impl GlobalAlloc for NativeOomTracingAlloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if p.is_null() {
            on_native_rust_oom(layout);
        }
        p
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if p.is_null() {
            on_native_rust_oom(layout);
        }
        p
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if p.is_null() {
            if let Ok(nl) = Layout::from_size_align(new_size, layout.align()) {
                on_native_rust_oom(nl);
            }
        }
        p
    }
}

struct SendDevice(ID3D12Device);
unsafe impl Send for SendDevice {}
unsafe impl Sync for SendDevice {}

static REGISTERED_DEVICE: OnceLock<SendDevice> = OnceLock::new();
static PREWARM_REGISTERED_DEVICE: Mutex<Option<SendDevice>> = Mutex::new(None);

struct WatchedQueue {
    name: String,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    submitted: AtomicU64,
    dirty_unflushed: AtomicBool,
    dirty_since_ms: AtomicU64,
    last_completed: AtomicU64,
    stall_start_ms: AtomicU64,
}
unsafe impl Send for WatchedQueue {}
unsafe impl Sync for WatchedQueue {}

struct QueueRegistry {
    slots: Mutex<Vec<Box<WatchedQueue>>>,
}

static QUEUE_REG: OnceLock<QueueRegistry> = OnceLock::new();

fn queue_registry() -> &'static QueueRegistry {
    QUEUE_REG.get_or_init(|| QueueRegistry {
        slots: Mutex::new(Vec::with_capacity(MAX_WATCHED_QUEUES)),
    })
}

pub fn build_dir() -> PathBuf {
    if let Ok(v) = std::env::var("GTA6_BUILD_DIR") {
        return PathBuf::from(v);
    }
    PathBuf::from(r"build")
}

pub fn elapsed_ms() -> u64 {
    START_TIME
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis() as u64
}

#[inline]
pub fn elapsed_us() -> u64 {
    START_TIME
        .get_or_init(Instant::now)
        .elapsed()
        .as_micros() as u64
}

#[inline]
pub fn last_present_frame() -> u64 {
    LAST_PRESENT_FRAME.load(Ordering::Acquire)
}

#[allow(dead_code)]
#[inline]
pub fn minidump_enabled() -> bool {
    minidump::enabled()
}

pub fn format_effective_config() -> String {
    let adapter_label = if warp_forced_by_file() {
        "WARP(forced)"
    } else if adapter_is_warp() {
        "WARP"
    } else {
        "HARDWARE"
    };
    format!(
        "adapter={adapter_label} debug={} gbv={} dred={} diag_hang={} sync_ring={} tdr_wait_ms={} gpu_wd_ms={} present_wd_ms={} loading_wd_ms={} timer_res_ms={} serialize_compute={} diag_shaders={} diag_db={} diag_topo={} diag_com={} mem_stats={} stutter_log={}({:.1}ms) pso_names={} pso_eager={} pso_target_cap={} pso_cold_cap={} blackbox={} minidump={}",
        debug_layer_enabled(),
        gbv_enabled(),
        dred_enabled(),
        crate::diag_hang::enabled(),
        crate::sync_ring::enabled(),
        tdr_wait_ms(),
        gpu_watchdog_ms(),
        present_watchdog_ms(),
        loading_watchdog_ms(),
        crate::timer_res::requested_period_ms(),
        diag_serialize_compute(),
        diag_shaders_enabled(),
        diag_depth_bounds_enabled(),
        diag_topo_audit_enabled(),
        diag_com_audit_enabled(),
        crate::mem_stats::enabled(),
        crate::stutter::enabled(),
        crate::stutter::threshold_ms(),
        crate::pipeline::log_pso_compile_enabled(),
        crate::pipeline::pso_eager_enabled(),
        pso_target_capture_enabled(),
        pso_capture_cold_enabled(),
        crate::blackbox::enabled(),
        minidump::enabled(),
    )
}

#[inline]
fn native_log_file_name() -> &'static str {
    if crate::blackbox::is_selfcheck_mode() {
        "snap_native_selfcheck.log"
    } else if crate::blackbox::is_prewarm_mode() {
        "snap_native_prewarm.log"
    } else {
        "snap_native.log"
    }
}

pub fn log_line(msg: &str) {
    let t = START_TIME
        .get_or_init(Instant::now)
        .elapsed()
        .as_secs_f64();
    let line = format!("[{t:8.3}s] [native] {msg}\n");
    if let Some(m) = LOG_FILE.get() {
        let mut f = m.lock();
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
    } else {
        eprint!("{line}");
    }
}

/// Non-blocking fatal log helper used by the hard watchdog thread so a mutex held by a wedged
/// thread can NEVER prevent `TerminateProcess` from firing on time.
fn log_fatal_nonblocking(msg: &str) {
    let t = START_TIME
        .get_or_init(Instant::now)
        .elapsed()
        .as_secs_f64();
    let line = format!("[{t:8.3}s] [native] {msg}\n");
    if let Some(m) = LOG_FILE.get() {
        if let Some(mut f) = m.try_lock_for(Duration::from_millis(100)) {
            let _ = f.write_all(line.as_bytes());
            let _ = f.flush();
            return;
        }
    }
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(build_dir().join(native_log_file_name()))
    {
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
    } else {
        eprint!("{line}");
    }
}

#[macro_export]
macro_rules! native_log {
    ($($arg:tt)*) => {
        $crate::safety::log_line(&format!($($arg)*))
    };
}

/// True when `build/WARP_ONLY` exists on disk — forces WARP adapter unconditionally,
/// ignoring all environment variables.
pub fn warp_forced_by_file() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| build_dir().join("WARP_ONLY").exists())
}

/// `build/WARP_ONLY` (unconditional lock), `GTA6_ADAPTER=warp` (primary, default OFF), or legacy `GTA6_WARP=1`.
pub fn adapter_is_warp() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        if warp_forced_by_file() {
            return true;
        }
        std::env::var("GTA6_ADAPTER")
            .is_ok_and(|v| v.trim().eq_ignore_ascii_case("warp"))
            || std::env::var("GTA6_WARP").is_ok_and(|v| v.trim() == "1")
    })
}

/// `GTA6_D3D12_DEBUG=1` or `GTA6_GBV=1` (default OFF on hardware GPUs; default ON on WARP
/// because `d3d10warp.dll`'s non-debug async PSO optimizer crashes at `d3d10warp.dll+0xa843b`
/// unless `ID3D12Debug::EnableDebugLayer` is attached).
pub fn debug_layer_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        if adapter_is_warp() {
            return !std::env::var("GTA6_WARP_NO_DEBUG").is_ok_and(|v| v.trim() == "1");
        }
        std::env::var("GTA6_D3D12_DEBUG").is_ok_and(|v| v.trim() == "1")
            || std::env::var("GTA6_GBV").is_ok_and(|v| v.trim() == "1")
    })
}

/// `GTA6_GBV=1` (default OFF).
pub fn gbv_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("GTA6_GBV").is_ok_and(|v| v.trim() == "1"))
}

/// `GTA6_DIAG_SERIALIZE_COMPUTE=1` (default OFF): serializes async compute onto Direct queue.
pub fn diag_serialize_compute() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("GTA6_DIAG_SERIALIZE_COMPUTE").is_ok_and(|v| v.trim() == "1"))
}

/// `GTA6_DIAG_SHADERS=1` (default OFF): loads offline `shaders_diag.dxil.pak` when present.
pub fn diag_shaders_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("GTA6_DIAG_SHADERS").is_ok_and(|v| v.trim() == "1"))
}

/// `GTA6_DIAG_DEPTH_BOUNDS=1` (default OFF): records 3D draw-time `DepthBoundsTestEnable` PSO
/// binding, `OMSetDepthBounds` `(DepthMin, DepthMax)`, draw counts, and `ExecuteCommandLists`
/// submission counts. Zero per-draw work when OFF.
#[inline]
pub fn diag_depth_bounds_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("GTA6_DIAG_DEPTH_BOUNDS").is_ok_and(|v| v.trim() == "1"))
}

/// `GTA6_DIAG_TOPO_AUDIT=1` (default OFF): read-only draw-time primitive topology and GS/non-GS PSO
/// binding audit. Records bound/desired IA topology histograms, illegal topology hits (`6`/`17`/`19`),
/// PSO-vs-IA compatibility, and GS/non-GS PSO draw distributions with zero work when OFF.
#[inline]
pub fn diag_topo_audit_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("GTA6_DIAG_TOPO_AUDIT").is_ok_and(|v| v.trim() == "1"))
}

/// `GTA6_DIAG_COM_AUDIT=1` (default OFF): tracks `ID3D12RootSignature` / `ID3D12PipelineState`
/// COM pointer releases in `retire.rs`, performs read-only inspection of RAGE's compute RS cache
/// (`[0x075ddb90]+0x278`), and logs post-native-release `ReportLiveDeviceObjects` on Debug runs.
#[inline]
pub fn diag_com_audit_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("GTA6_DIAG_COM_AUDIT").is_ok_and(|v| v.trim() == "1"))
}

/// `GTA6_PSO_CAPTURE_KEYS=<path_or_csv>` (default OFF): bounded, deduplicated target-key full
/// PC PSO state capture (captures on RAM hit, disk cache hit, and cold miss without per-draw
/// scanning or synchronization).
#[inline]
pub fn pso_target_capture_keys_spec() -> Option<&'static str> {
    static V: OnceLock<Option<String>> = OnceLock::new();
    V.get_or_init(|| {
        std::env::var("GTA6_PSO_CAPTURE_KEYS")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    })
    .as_deref()
}

/// `GTA6_PSO_CAPTURE_COLD=1` (default OFF): also capture full PC PSO state (`G6TC` v1)
/// for any non-target Graphics/Mesh PSO compiled on the `ColdMiss` (`CreatePipelineState`)
/// path during the session, subject to the same deduplication and record/byte caps.
#[inline]
pub fn pso_capture_cold_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_PSO_CAPTURE_COLD").is_ok_and(|v| v.trim() == "1")
    })
}

#[inline]
pub fn pso_target_capture_enabled() -> bool {
    pso_target_capture_keys_spec().is_some() || pso_capture_cold_enabled()
}

/// Optional explicit output file for `GTA6_PSO_CAPTURE_KEYS` (`GTA6_PSO_CAPTURE_OUT`).
pub fn pso_target_capture_out_path(wave: u32) -> PathBuf {
    if let Ok(s) = std::env::var("GTA6_PSO_CAPTURE_OUT") {
        let t = s.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    build_dir().join(format!("pso_target_capture_w{wave}.g6tc"))
}

/// Bounded max record count for `GTA6_PSO_CAPTURE_KEYS` / `GTA6_PSO_CAPTURE_COLD`
/// (`GTA6_PSO_CAPTURE_MAX_RECORDS`, default `64`, clamped `1..=16384`).
pub fn pso_target_capture_max_records() -> usize {
    static V: OnceLock<usize> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_PSO_CAPTURE_MAX_RECORDS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .map_or(64, |n| n.clamp(1, 16384))
    })
}

/// Bounded max payload bytes for `GTA6_PSO_CAPTURE_KEYS` / `GTA6_PSO_CAPTURE_COLD`
/// (`GTA6_PSO_CAPTURE_MAX_BYTES`, default `32 MiB`, clamped `64 KiB..=256 MiB`).
pub fn pso_target_capture_max_bytes() -> usize {
    static V: OnceLock<usize> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_PSO_CAPTURE_MAX_BYTES")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .map_or(32 * 1024 * 1024, |n| n.clamp(64 * 1024, 256 * 1024 * 1024))
    })
}

/// GPU fence stall watchdog timeout in ms.
/// Default: `3000` ms on hardware GPU, `0` (disabled) on WARP unless explicitly set.
pub fn gpu_watchdog_ms() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| {
        if let Ok(s) = std::env::var("GTA6_GPU_WATCHDOG_MS") {
            if let Ok(ms) = s.trim().parse::<u64>() {
                return ms;
            }
        }
        if adapter_is_warp() { 0 } else { 3_000 }
    })
}

/// Inside-Present / GPU-watchdog-thread stall timeout in ms (catches DXGI/driver Present hangs).
/// Default: `3000` ms on hardware GPU, `15000` ms on WARP unless `GTA6_PRESENT_WATCHDOG_MS` is set.
pub fn present_watchdog_ms() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| {
        if let Ok(s) = std::env::var("GTA6_PRESENT_WATCHDOG_MS") {
            if let Ok(ms) = s.trim().parse::<u64>() {
                return ms;
            }
        }
        if adapter_is_warp() { 15_000 } else { 3_000 }
    })
}

/// Slow loading / between-Present timeout in ms when NOT stuck inside `Present` and NO GPU queue
/// fence is stalled (GPU fences healthy/advancing or CPU busy with PSO compile / disk / decomp).
/// Default: `15000` ms unless `GTA6_LOADING_WATCHDOG_MS` is set; trips exit `0xDEAD6903` [NO_CAP_COUNT].
pub fn loading_watchdog_ms() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| {
        if let Ok(s) = std::env::var("GTA6_LOADING_WATCHDOG_MS") {
            if let Ok(ms) = s.trim().parse::<u64>() {
                return ms;
            }
        }
        15_000
    })
}

/// Overall upper cap (ms) for active shader/PSO compilation between Presents when GPU fences are
/// healthy and `PSO_FG_CALLS_SINCE_PRESENT` is actively advancing (`GTA6_LOADING_PSO_MAX_MS`,
/// default `180000` ms = 180 s). Never weakens 3 s GPU fence, 3 s Present, or DeviceRemoved rules.
pub fn loading_pso_max_ms() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| {
        if let Ok(s) = std::env::var("GTA6_LOADING_PSO_MAX_MS") {
            if let Ok(ms) = s.trim().parse::<u64>() {
                return ms;
            }
        }
        180_000
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoadingWatchdogDecision {
    Ok,
    WindowPaused {
        reason: &'static str,
        elapsed_ms: u64,
    },
    CompilingShaders {
        elapsed_ms: u64,
        since_last_pso_ms: u64,
        pso_calls: u64,
    },
    Trip {
        reason: &'static str,
        stalled_ms: u64,
        limit_ms: u64,
    },
}

/// Pure decision function for between-Present loading stall checks (`in_present == false`).
/// - Pauses the 15s between-Present loading timer when the window is legitimately in a Win32
///   modal menu loop, interactive drag/resize (`WM_ENTERSIZEMOVE`), or minimized state AND all
///   GPU queues are healthy (`gpu_fences_all_ok == true`). Never relaxes GPU fence (>3s),
///   `inside_present` (>3s), or `DeviceRemoved` circuit breakers.
/// - After exiting such a pause, measures stall time from `max(last_present_ms, last_window_pause_exit_ms)`
///   so resuming from a >15s pause never false-trips before the next frame presents, while a real
///   post-resume hang still trips at `load_lim_ms`.
/// - Resets the loading timer to `last_pso_complete_ms` ONLY when GPU fences are healthy and
///   foreground PSO compilation is actively making progress, bounded by `pso_max_ms` (default 180s).
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_loading_watchdog(
    now_ms: u64,
    last_present_ms: u64,
    load_lim_ms: u64,
    pso_max_ms: u64,
    pso_busy: u64,
    pso_fg_calls: u64,
    last_pso_complete_ms: u64,
    gpu_fences_all_ok: bool,
    window_pause_reason: Option<&'static str>,
    last_window_pause_exit_ms: u64,
) -> LoadingWatchdogDecision {
    let since_present = now_ms.saturating_sub(last_present_ms);
    if gpu_fences_all_ok {
        if let Some(reason) = window_pause_reason {
            return LoadingWatchdogDecision::WindowPaused {
                reason,
                elapsed_ms: since_present,
            };
        }
    }
    let effective_last_ms = last_present_ms.max(last_window_pause_exit_ms);
    let since_effective = now_ms.saturating_sub(effective_last_ms);
    if since_effective < load_lim_ms {
        return LoadingWatchdogDecision::Ok;
    }
    let has_recent_pso = last_pso_complete_ms >= last_present_ms && last_pso_complete_ms > 0;
    let since_last_pso = if has_recent_pso {
        now_ms.saturating_sub(last_pso_complete_ms)
    } else {
        since_effective
    };
    let actively_compiling = gpu_fences_all_ok
        && pso_fg_calls > 0
        && has_recent_pso
        && (pso_busy > 0 || since_last_pso <= 1_000);
    if actively_compiling {
        if pso_max_ms > 0 && since_effective >= pso_max_ms {
            return LoadingWatchdogDecision::Trip {
                reason: "no_new_present_loading_pso_cap",
                stalled_ms: since_effective,
                limit_ms: pso_max_ms,
            };
        }
        if since_last_pso < load_lim_ms {
            return LoadingWatchdogDecision::CompilingShaders {
                elapsed_ms: since_effective,
                since_last_pso_ms: since_last_pso,
                pso_calls: pso_fg_calls,
            };
        }
        return LoadingWatchdogDecision::Trip {
            reason: "no_new_present_loading",
            stalled_ms: since_last_pso,
            limit_ms: load_lim_ms,
        };
    }
    LoadingWatchdogDecision::Trip {
        reason: "no_new_present_loading",
        stalled_ms: since_effective,
        limit_ms: load_lim_ms,
    }
}

/// Default-OFF diagnostic hang injection (ms) on `GTA6_DIAG_INJECT_HANG_FRAME` (default 1)
/// used ONLY to verify all 3 watchdog paths cleanly on WARP.
pub fn diag_inject_hang_ms() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_DIAG_INJECT_HANG_MS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0)
    })
}

pub fn diag_inject_hang_frame() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_DIAG_INJECT_HANG_FRAME")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(1)
    })
}

/// Default-OFF diagnostic fault-injection switches for verifying every BlackBox capture path.
pub fn diag_inject_device_removed_frame() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_DIAG_INJECT_DEVICE_REMOVED_FRAME")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0)
    })
}

pub fn diag_test_panic_frame() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_DIAG_TEST_PANIC_FRAME")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0)
    })
}

pub fn diag_test_seh_frame() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_DIAG_TEST_SEH_FRAME")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0)
    })
}

pub fn diag_test_oom_frame() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_DIAG_TEST_OOM_FRAME")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0)
    })
}

pub fn diag_test_oom_mb() -> usize {
    static V: OnceLock<usize> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_DIAG_TEST_OOM_MB")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(0)
    })
}

/// Diagnostic hang injection mode (default OFF unless `GTA6_DIAG_INJECT_HANG_MS > 0`):
/// - `"inside_present"` (default): sleeps inside `Present` critical section -> killed at 3s (`0xDEAD6901`)
/// - `"loading"` (or `"between_present"`): sleeps before `Present` with CPU loading active -> survives >3s, killed at 15s (`0xDEAD6903`)
/// - `"fence"`: injects an uncompleted pending fence on `Q_DIRECT_0` -> killed at 3s (`0xDEAD6900`)
pub fn diag_inject_hang_mode() -> &'static str {
    DIAG_INJECT_HANG_MODE
        .get_or_init(|| {
            std::env::var("GTA6_DIAG_INJECT_HANG_MODE")
                .unwrap_or_else(|_| "inside_present".to_string())
                .trim()
                .to_ascii_lowercase()
        })
        .as_str()
}

/// Diagnostic-only helper for WARP fence-hang verification: freezes future watchdog fence signals
/// on `slot_id` and bumps `submitted` by +1 so `gta6-gpu-watchdog` observes `done < submitted` stuck.
pub fn diag_inject_fence_stall(slot_id: u32) {
    DIAG_STALL_QUEUE_SLOT.store(slot_id, Ordering::Release);
    let slots = queue_registry().slots.lock();
    if let Some(q) = slots.get(slot_id as usize) {
        let next = q.submitted.fetch_add(1, Ordering::AcqRel) + 1;
        log_line(&format!(
            "DIAG: Injected artificial GPU fence stall on queue[{slot_id}] '{}' (phantom submitted={next}, fence will not advance) to verify 3s GPU hang watchdog",
            q.name
        ));
    }
}

/// RAII guard marking active CPU decompression / loading work for watchdog diagnostics.
pub struct CpuDecompGuard {
    _bb: crate::blackbox::ScopedThreadOp,
}
impl CpuDecompGuard {
    #[inline]
    pub fn enter() -> Self {
        let conc = CPU_DECOMP_ACTIVE.fetch_add(1, Ordering::AcqRel) + 1;
        CPU_DECOMP_CALLS_SINCE_PRESENT.fetch_add(1, Ordering::Relaxed);
        Self {
            _bb: crate::blackbox::ScopedThreadOp::enter(
                crate::blackbox::OP_DECOMP,
                "cpu_decomp",
                conc,
            ),
        }
    }
}
impl Drop for CpuDecompGuard {
    #[inline]
    fn drop(&mut self) {
        CPU_DECOMP_ACTIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

#[inline]
pub fn note_dstorage_io() {
    DSTORAGE_IO_SINCE_PRESENT.fetch_add(1, Ordering::Relaxed);
}

/// Marks entry into `SwapChain::Present` so a Frame #1 (or any frame) Present hang is caught within
/// `present_watchdog_ms()` (3s) even when `Q_DIRECT_0` has no pending GPU fence work.
pub fn on_present_begin() {
    IN_PRESENT_SINCE_MS.store(elapsed_ms().max(1), Ordering::Release);
}

/// Marks completion of `Present` for `frame`, resetting the Present & loading stall watchdogs.
pub fn on_present_complete(frame: u64) {
    let now = elapsed_ms().max(1);
    IN_PRESENT_SINCE_MS.store(0, Ordering::Release);
    LAST_PRESENT_MS.store(now, Ordering::Release);
    LAST_WINDOW_PAUSE_EXIT_MS.store(0, Ordering::Release);
    LAST_PRESENT_FRAME.store(frame, Ordering::Release);
    EXEC_CL_SINCE_PRESENT.store(0, Ordering::Relaxed);
    NEW_TEX_SINCE_PRESENT.store(0, Ordering::Relaxed);
    BIG0_FLUSHES_SINCE_PRESENT.store(0, Ordering::Relaxed);
    BIG0_BYTES_SINCE_PRESENT.store(0, Ordering::Relaxed);
    PSO_FG_CALLS_SINCE_PRESENT.store(0, Ordering::Relaxed);
    PSO_FG_US_SINCE_PRESENT.store(0, Ordering::Relaxed);
    LAST_PSO_FG_COMPLETE_MS.store(0, Ordering::Release);
    BG_PSO_PROGRESS_SINCE_PRESENT.store(0, Ordering::Relaxed);
    LAST_BG_PSO_COMPLETE_MS.store(0, Ordering::Release);
    CPU_DECOMP_CALLS_SINCE_PRESENT.store(0, Ordering::Relaxed);
    DSTORAGE_IO_SINCE_PRESENT.store(0, Ordering::Relaxed);
    crate::present::set_loading_title(None);
    record_present_queue_fvs(frame);
}

/// Called when the engine window enters a Win32 modal menu loop, interactive drag/resize
/// (`WM_ENTERSIZEMOVE`), or minimized state (`SIZE_MINIMIZED`).
#[inline]
pub fn on_window_pause_enter(_reason: &'static str) {}

/// Called when the engine window exits a modal menu loop, drag/resize, or minimized state.
/// Refreshes the loading-watchdog baseline so exiting a >15s pause does not trip
/// `no_new_present_loading` before the next rendered frame completes `Present`.
#[inline]
pub fn on_window_pause_exit(_reason: &'static str) {
    LAST_WINDOW_PAUSE_EXIT_MS.store(elapsed_ms().max(1), Ordering::Release);
}

/// Marks a user-initiated clean window shutdown (`WM_CLOSE` / `WM_DESTROY`) so shutdown disk
/// flushes cannot race with the 15s between-Present loading watchdog (`0xDEAD6903`).
#[inline]
pub fn mark_clean_exit() {
    WATCHDOG_EXITING.store(true, Ordering::SeqCst);
}

#[inline]
pub fn note_pso_fg_compile(elapsed_us: u64) {
    PSO_FG_CALLS_SINCE_PRESENT.fetch_add(1, Ordering::Relaxed);
    PSO_FG_US_SINCE_PRESENT.fetch_add(elapsed_us, Ordering::Relaxed);
    LAST_PSO_FG_COMPLETE_MS.store(elapsed_ms().max(1), Ordering::Release);
}

/// Orthogonal `D3` watchdog progress hook for `GTA6_PSO_EAGER=1` background/urgent workers.
/// Keeps `PSO_FG_CALLS_SINCE_PRESENT` / `rt_pso_compile` untouched (`== 0` on render thread)
/// while letting `eval_loading_watchdog` extend the 15 s loading cap to `loading_pso_max_ms()`.
#[inline]
pub fn note_pso_wait_start() {
    P0_PSO_WAITERS.fetch_add(1, Ordering::AcqRel);
}

#[inline]
pub fn note_pso_wait_end() {
    P0_PSO_WAITERS.fetch_sub(1, Ordering::AcqRel);
}

#[inline]
pub fn note_bg_pso_compile_progress() {
    BG_PSO_PROGRESS_SINCE_PRESENT.fetch_add(1, Ordering::Relaxed);
    LAST_BG_PSO_COMPLETE_MS.store(elapsed_ms().max(1), Ordering::Release);
}

/// Lock-free snapshot of `(calls_since_present, us_since_present)` for foreground PSO
/// compilation and disk-library loading (safe to call from BlackBox exit dumper).
#[inline]
pub fn pso_fg_since_present_snapshot() -> (u64, u64) {
    (
        PSO_FG_CALLS_SINCE_PRESENT.load(Ordering::Relaxed),
        PSO_FG_US_SINCE_PRESENT.load(Ordering::Relaxed),
    )
}

#[inline]
pub fn note_exec_cl() {
    EXEC_CL_SINCE_PRESENT.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn note_new_tex() {
    NEW_TEX_SINCE_PRESENT.fetch_add(1, Ordering::Relaxed);
}

pub const CLEAN_EXIT_NONE: u8 = 0;
pub const CLEAN_EXIT_WATCHDOG_MAX_SECONDS: u8 = 1;
pub const CLEAN_EXIT_WINDOW_CLOSED: u8 = 2;

static CLEAN_EXIT_REQUEST: AtomicU8 = AtomicU8::new(CLEAN_EXIT_NONE);
static CLEAN_EXIT_CLAIMED: AtomicBool = AtomicBool::new(false);
static MAX_SECONDS_LIMIT: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn request_frame_boundary_clean_exit(kind: u8) {
    let _ = CLEAN_EXIT_REQUEST.compare_exchange(
        CLEAN_EXIT_NONE,
        kind,
        Ordering::SeqCst,
        Ordering::Acquire,
    );
}

#[inline]
pub fn pending_frame_boundary_clean_exit() -> u8 {
    CLEAN_EXIT_REQUEST.load(Ordering::Relaxed)
}

#[inline]
pub fn try_claim_clean_exit() -> bool {
    !CLEAN_EXIT_CLAIMED.swap(true, Ordering::SeqCst)
}

#[inline]
pub fn is_clean_exit_claimed() -> bool {
    CLEAN_EXIT_CLAIMED.load(Ordering::Acquire)
}

#[inline]
pub fn max_seconds_limit() -> Option<u64> {
    let v = MAX_SECONDS_LIMIT.load(Ordering::Acquire);
    (v > 0).then_some(v)
}

/// Parks a RAGE render/submission/worker thread once shutdown has frozen GPU submissions,
/// preventing premature fence-wait returns from overwriting or freeing GPU-in-flight buffers
/// while clean exit drains hardware queues and terminates the process.
#[inline]
pub fn park_if_submission_frozen() {
    if is_submission_frozen() {
        while is_submission_frozen() {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Signals a final fence on every registered D3D12 command queue (under each queue's own lock,
/// bounded) and waits up to `max_wait` total wall-clock time for all submitted GPU work to
/// complete on hardware. Returns `true` ONLY when every registered queue drained cleanly on a
/// healthy device (`GetDeviceRemovedReason() == S_OK`).
///
/// Must be called AFTER `freeze_submissions_for_clean_exit()` so no new work enters the queues.
pub fn drain_all_registered_queues_bounded(reason: &str, max_wait: Duration) -> bool {
    let t0 = Instant::now();
    let Some(g) = crate::device::try_gpu() else {
        return true;
    };
    if let Err(e) = unsafe { g.device.GetDeviceRemovedReason() } {
        log_fatal_nonblocking(&format!(
            "GPU_EXIT_DRAIN[{reason}]: idle=false dev_removed={:#010x} elapsed_ms={:.1}",
            e.code().0 as u32,
            t0.elapsed().as_secs_f64() * 1000.0
        ));
        return false;
    }

    let snapshot: Vec<(usize, String, ID3D12CommandQueue, ID3D12Fence)> = {
        let Some(slots) = queue_registry().slots.try_lock_for(Duration::from_millis(250)) else {
            log_fatal_nonblocking(&format!(
                "GPU_EXIT_DRAIN[{reason}]: idle=false registry_lock_timeout=1 elapsed_ms={:.1}",
                t0.elapsed().as_secs_f64() * 1000.0
            ));
            return false;
        };
        slots
            .iter()
            .enumerate()
            .map(|(i, q)| (i, q.name.clone(), q.queue.clone(), q.fence.clone()))
            .collect()
    };
    let total = snapshot.len();
    if total == 0 {
        return true;
    }

    let mut targets: Vec<(String, ID3D12Fence, u64)> = Vec::with_capacity(total);
    let mut lock_miss = 0usize;
    let mut sig_err = 0usize;
    for (slot_idx, name, queue, fence) in snapshot {
        let Some(_ql) = g.try_lock_queue_for(&queue, Duration::from_millis(250)) else {
            lock_miss += 1;
            continue;
        };
        let next_fv = {
            let Some(slots) = queue_registry().slots.try_lock_for(Duration::from_millis(100))
            else {
                lock_miss += 1;
                continue;
            };
            let Some(q) = slots.get(slot_idx) else {
                continue;
            };
            q.dirty_unflushed.store(false, Ordering::Release);
            q.dirty_since_ms.store(0, Ordering::Release);
            q.submitted.fetch_add(1, Ordering::AcqRel) + 1
        };
        if unsafe { queue.Signal(&fence, next_fv) }.is_err() {
            sig_err += 1;
            continue;
        }
        targets.push((name, fence, next_fv));
    }

    let ev = unsafe {
        windows_sys::Win32::System::Threading::CreateEventW(
            std::ptr::null(),
            0,
            0,
            std::ptr::null(),
        )
    };
    let deadline = t0 + max_wait;
    let mut drained = 0usize;
    let mut dev_removed = false;
    let mut stalled_names: Vec<String> = Vec::new();
    for (name, fence, want) in targets {
        let cur0 = unsafe { fence.GetCompletedValue() };
        if cur0 == u64::MAX {
            dev_removed = true;
            stalled_names.push(format!("{name}(dev_rem)"));
            continue;
        }
        if cur0 >= want {
            drained += 1;
            continue;
        }
        let now = Instant::now();
        if now >= deadline {
            stalled_names.push(format!("{name}({cur0}/{want})"));
            continue;
        }
        let rem_ms = (deadline - now).as_millis().clamp(1, u32::MAX as u128) as u32;
        if !ev.is_null() {
            unsafe {
                let _ = windows_sys::Win32::System::Threading::ResetEvent(ev);
                if fence
                    .SetEventOnCompletion(want, windows::Win32::Foundation::HANDLE(ev))
                    .is_ok()
                {
                    let _ = windows_sys::Win32::System::Threading::WaitForSingleObject(ev, rem_ms);
                }
            }
        } else {
            while Instant::now() < deadline {
                let c = unsafe { fence.GetCompletedValue() };
                if c == u64::MAX || c >= want {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let cur1 = unsafe { fence.GetCompletedValue() };
        if cur1 == u64::MAX {
            dev_removed = true;
            stalled_names.push(format!("{name}(dev_rem)"));
        } else if cur1 >= want {
            drained += 1;
        } else {
            stalled_names.push(format!("{name}({cur1}/{want})"));
        }
    }
    if !ev.is_null() {
        unsafe {
            let _ = windows_sys::Win32::Foundation::CloseHandle(ev);
        }
    }

    let all_idle =
        !dev_removed && lock_miss == 0 && sig_err == 0 && drained == total && stalled_names.is_empty();
    let stalled_str = if stalled_names.is_empty() {
        String::new()
    } else {
        format!(" stalled=[{}]", stalled_names.join(","))
    };
    log_fatal_nonblocking(&format!(
        "GPU_EXIT_DRAIN[{reason}]: idle={all_idle} drained={drained}/{total} elapsed_ms={:.1} (lock_miss={lock_miss} sig_err={sig_err} dev_removed={dev_removed}){stalled_str}",
        t0.elapsed().as_secs_f64() * 1000.0
    ));
    all_idle
}

/// Executes the unified `WATCHDOG_MAX_SECONDS` clean termination sequence, preferably handed off
/// to the Present thread at an exact frame boundary (`on_present_thread = true`) so cross-queue
/// `Wait`/`Signal` pairs are never split mid-frame and all GPU queues drain cleanly to idle.
pub fn run_watchdog_max_seconds_clean_exit(lim: u64, on_present_thread: bool) -> ! {
    WATCHDOG_EXITING.store(true, Ordering::SeqCst);
    crate::osd::shutdown();
    crate::present::drain_video_rec_on_exit();
    freeze_submissions_for_clean_exit();
    crate::stutter::flush_on_exit("WATCHDOG_MAX_SECONDS");
    crate::user_mark::flush_on_exit("WATCHDOG_MAX_SECONDS");
    crate::mem_stats::on_clean_exit_mem_stats("WATCHDOG_MAX_SECONDS");
    crate::present::flush_platform_input_on_exit(4);
    crate::present::dump_timing_frames_tsv_now();
    let _ = crate::pipeline::flush_disk_cache_bounded(Duration::from_secs(2));
    crate::pipeline::log_pso_and_com_exit_summary("WATCHDOG_MAX_SECONDS");
    crate::profile::flush_report_on_exit("reached GTA6_MAX_SECONDS");
    let (ws, pws, cm, pcm) = process_memory_mib();
    let fg_tot = crate::pipeline::fg_fresh_pso_summary();
    if crate::diag_hang::enabled() {
        log_fatal_nonblocking(&format!(
            "DIAG_HANG_FINAL_STATS (GTA6_MAX_SECONDS): {}",
            crate::diag_hang::format_summary()
        ));
    }
    log_fatal_nonblocking(&format!(
        "WATCHDOG: reached GTA6_MAX_SECONDS={lim}s — clean termination (frame_boundary={on_present_thread}) | {fg_tot} | mem=(ws={ws:.1}M peak_ws={pws:.1}M commit={cm:.1}M peak_commit={pcm:.1}M)"
    ));
    crate::present::log_debug_error_summary("WATCHDOG_MAX_SECONDS");
    crate::timer_res::shutdown("WATCHDOG_MAX_SECONDS", true);
    unsafe { TerminateProcess(GetCurrentProcess(), 0) };
    #[allow(unreachable_code)]
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

pub fn is_submission_frozen() -> bool {
    SUBMISSION_FROZEN.load(Ordering::Acquire)
}

pub fn freeze_submissions_for_clean_exit() {
    SUBMISSION_FROZEN.store(true, Ordering::SeqCst);
    crate::pipeline::create_bg_shutdown_notify();
}

#[cfg(test)]
pub(crate) fn set_submission_frozen_for_test(v: bool) -> bool {
    SUBMISSION_FROZEN.swap(v, Ordering::SeqCst)
}

pub(crate) fn log_fatal_for_diag(msg: &str) {
    log_fatal_nonblocking(msg);
}

pub fn dred_enabled() -> bool {
    std::env::var_os("GTA6_DRED").is_some_and(|v| v == "1") && !gbv_enabled() && !debug_layer_enabled()
}

/// Extra milliseconds the GPU hang watchdog waits (with submissions frozen) after a 3s queue stall
/// when `dev_removed == 0`, so Windows WDDM TDR can land `DeviceRemoved` and DRED can be exported.
/// Default: `6000` ms when `GTA6_DRED=1` or `GTA6_DIAG_HANG=1`, else `0` unless `GTA6_TDR_WAIT_MS` is set.
pub fn tdr_wait_ms() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| {
        if let Ok(s) = std::env::var("GTA6_TDR_WAIT_MS") {
            if let Ok(ms) = s.trim().parse::<u64>() {
                return ms.min(15_000);
            }
        }
        if !adapter_is_warp() && (dred_enabled() || crate::diag_hang::enabled()) {
            6_000
        } else {
            0
        }
    })
}

fn decode_pwstr_opt(p: windows_core::PCWSTR) -> String {
    if p.is_null() {
        return String::from("<unnamed>");
    }
    unsafe {
        let mut len = 0usize;
        while len < 256 && *p.0.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p.0, len))
    }
}

fn decode_pcstr_opt(p: *const u8) -> String {
    if p.is_null() {
        return String::from("<unnamed>");
    }
    unsafe {
        let mut len = 0usize;
        while len < 256 && *p.add(len) != 0 {
            len += 1;
        }
        String::from_utf8_lossy(std::slice::from_raw_parts(p, len)).into_owned()
    }
}

fn dred_op_name(op: i32) -> &'static str {
    match op {
        0 => "SetMarker",
        1 => "BeginEvent",
        2 => "EndEvent",
        3 => "DrawInstanced",
        4 => "DrawIndexedInstanced",
        5 => "ExecuteIndirect",
        6 => "Dispatch",
        7 => "CopyBufferRegion",
        8 => "CopyTextureRegion",
        9 => "CopyResource",
        10 => "CopyTiles",
        11 => "ResolveSubresource",
        12 => "ClearRenderTargetView",
        13 => "ClearUnorderedAccessView",
        14 => "ClearDepthStencilView",
        15 => "ResourceBarrier",
        16 => "ExecuteBundle",
        17 => "Present",
        18 => "ResolveQueryData",
        19 => "BeginSubmission",
        20 => "EndSubmission",
        21 => "DecodeFrame",
        22 => "ProcessFrames",
        23 => "AtomicCopyBufferUint",
        24 => "AtomicCopyBufferUint64",
        25 => "ResolveSubresourceRegion",
        26 => "WriteBufferImmediate",
        27 => "DecodeFrame1",
        28 => "SetProtectedResourceSession",
        29 => "DecodeFrame2",
        30 => "ProcessFrames1",
        31 => "BuildRaytracingAccelerationStructure",
        32 => "EmitRaytracingAccelerationStructurePostbuildInfo",
        33 => "CopyRaytracingAccelerationStructure",
        34 => "DispatchRays",
        35 => "InitializeMetaCommand",
        36 => "ExecuteMetaCommand",
        37 => "EstimateMotion",
        38 => "ResolveMotionVectorHeap",
        39 => "SetPipelineState1",
        40 => "InitializeExtensionCommand",
        41 => "ExecuteExtensionCommand",
        42 => "DispatchMesh",
        43 => "EncodeFrame",
        44 => "ResolveEncoderOutputMetadata",
        45 => "Barrier",
        46 => "BeginCommandList",
        47 => "DispatchGraph",
        48 => "SetProgram",
        _ => "UnknownOp",
    }
}

fn dump_dred_full(dev: &ID3D12Device) {
    if !dred_enabled() {
        return;
    }
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_AUTO_BREADCRUMB_NODE1, ID3D12DeviceRemovedExtendedData,
        ID3D12DeviceRemovedExtendedData1,
    };
    log_fatal_nonblocking("=== DRED DUMP BEGIN ===");
    unsafe {
        if let Ok(d1) = dev.cast::<ID3D12DeviceRemovedExtendedData1>() {
            match d1.GetPageFaultAllocationOutput1() {
                Ok(pf) => {
                    log_fatal_nonblocking(&format!("DRED PageFaultVA: {:#018x}", pf.PageFaultVA));
                    let mut n = pf.pHeadExistingAllocationNode;
                    let mut cnt = 0u32;
                    while let Some(node) = n.as_ref() {
                        let name = if !node.ObjectNameW.is_null() {
                            decode_pwstr_opt(node.ObjectNameW)
                        } else {
                            decode_pcstr_opt(node.ObjectNameA)
                        };
                        log_fatal_nonblocking(&format!(
                            "  DRED_PF_EXISTING[{cnt}]: type={} obj={:?} name=\"{name}\"",
                            node.AllocationType.0, node.pObject
                        ));
                        cnt += 1;
                        if cnt >= 16 {
                            break;
                        }
                        n = node.pNext;
                    }
                    let mut fn_node = pf.pHeadRecentFreedAllocationNode;
                    let mut fcnt = 0u32;
                    while let Some(node) = fn_node.as_ref() {
                        let name = if !node.ObjectNameW.is_null() {
                            decode_pwstr_opt(node.ObjectNameW)
                        } else {
                            decode_pcstr_opt(node.ObjectNameA)
                        };
                        log_fatal_nonblocking(&format!(
                            "  DRED_PF_FREED[{fcnt}]: type={} obj={:?} name=\"{name}\"",
                            node.AllocationType.0, node.pObject
                        ));
                        fcnt += 1;
                        if fcnt >= 16 {
                            break;
                        }
                        fn_node = node.pNext;
                    }
                    if cnt == 0 && fcnt == 0 {
                        log_fatal_nonblocking("  DRED_PF: no existing/freed allocation nodes reported");
                    }
                }
                Err(e) => log_fatal_nonblocking(&format!("DRED GetPageFaultAllocationOutput1: {e}")),
            }
            match d1.GetAutoBreadcrumbsOutput1() {
                Ok(o) => {
                    // Walk all DRED nodes first and prioritize partially-executed (`0 < done < count`,
                    // the real hung CL) and Q_DIRECT nodes ahead of blocked/completed compute/copy CLs
                    // so high node counts never truncate the faulting queue.
                    let mut all_nodes: Vec<(u8, bool, u32, *const D3D12_AUTO_BREADCRUMB_NODE1)> =
                        Vec::new();
                    let mut n_partial = 0u32;
                    let mut n_unstarted = 0u32;
                    let mut n_completed = 0u32;
                    let mut cur = o.pHeadAutoBreadcrumbNode;
                    while let Some(n) = cur.as_ref() {
                        let done = n.pLastBreadcrumbValue.as_ref().copied();
                        let qname = if !n.pCommandQueueDebugNameW.is_null() {
                            decode_pwstr_opt(n.pCommandQueueDebugNameW)
                        } else {
                            decode_pcstr_opt(n.pCommandQueueDebugNameA)
                        };
                        let tier = match done {
                            Some(d) if d > 0 && d < n.BreadcrumbCount => {
                                n_partial += 1;
                                0u8
                            }
                            Some(0) if n.BreadcrumbCount > 0 => {
                                n_unstarted += 1;
                                1u8
                            }
                            None if n.BreadcrumbCount > 0 => {
                                n_unstarted += 1;
                                1u8
                            }
                            _ => {
                                n_completed += 1;
                                2u8
                            }
                        };
                        let is_direct = qname.starts_with("Q_DIRECT");
                        all_nodes.push((tier, !is_direct, all_nodes.len() as u32, cur));
                        if all_nodes.len() >= 512 {
                            break;
                        }
                        cur = n.pNext;
                    }
                    let total_nodes = all_nodes.len();
                    if total_nodes == 0 {
                        log_fatal_nonblocking("DRED_BC: 0 AutoBreadcrumb nodes returned");
                    } else {
                        log_fatal_nonblocking(&format!(
                            "DRED_BC_SUMMARY: total={total_nodes} partial_hung={n_partial} not_started={n_unstarted} completed={n_completed}"
                        ));
                        all_nodes.sort_unstable_by_key(|&(tier, non_dir, orig_idx, _)| {
                            (tier, non_dir, orig_idx)
                        });
                        let mut printed = 0usize;
                        for &(tier, _, orig_idx, ptr) in &all_nodes {
                            // Always print every partially-executed hung node; cap total at 48.
                            if tier > 0 && printed >= 48 {
                                break;
                            }
                            let n = &*ptr;
                            let done = n.pLastBreadcrumbValue.as_ref().copied();
                            let qname = if !n.pCommandQueueDebugNameW.is_null() {
                                decode_pwstr_opt(n.pCommandQueueDebugNameW)
                            } else {
                                decode_pcstr_opt(n.pCommandQueueDebugNameA)
                            };
                            let lname = if !n.pCommandListDebugNameW.is_null() {
                                decode_pwstr_opt(n.pCommandListDebugNameW)
                            } else {
                                decode_pcstr_opt(n.pCommandListDebugNameA)
                            };
                            let hung_tag = match tier {
                                0 => " <<< IN_FLIGHT_HUNG (PARTIAL)",
                                1 => " <<< NOT_STARTED",
                                _ => "",
                            };
                            let win: u32 = if tier == 0 { 8 } else { 6 };
                            let mut ops = Vec::new();
                            if let Some(i) = done && !n.pCommandHistory.is_null() {
                                let lo = i
                                    .saturating_sub(win)
                                    .max(n.BreadcrumbCount.saturating_sub(65536));
                                for j in lo..i.saturating_add(win).min(n.BreadcrumbCount) {
                                    let code = (*n.pCommandHistory.add((j % 65536) as usize)).0;
                                    let mark = if j == i { "*" } else { "" };
                                    ops.push(format!("{mark}{j}:{}({code})", dred_op_name(code)));
                                }
                            }
                            log_fatal_nonblocking(&format!(
                                "DRED_BC[{orig_idx}] queue=\"{qname}\"({:?}) list=\"{lname}\"({:?}) completed={done:?}/{}{hung_tag} ops=[{}]",
                                n.pCommandQueue,
                                n.pCommandList,
                                n.BreadcrumbCount,
                                ops.join(", "),
                            ));
                            if n.BreadcrumbContextsCount > 0 && !n.pBreadcrumbContexts.is_null() {
                                let mut ctx_logged = 0u32;
                                for ci in 0..n.BreadcrumbContextsCount {
                                    let ctx = &*n.pBreadcrumbContexts.add(ci as usize);
                                    let near =
                                        done.is_none_or(|d| ctx.BreadcrumbIndex.abs_diff(d) <= 16);
                                    if near && !ctx.pContextString.is_null() {
                                        log_fatal_nonblocking(&format!(
                                            "  DRED_CTX idx={}: \"{}\"",
                                            ctx.BreadcrumbIndex,
                                            decode_pwstr_opt(ctx.pContextString),
                                        ));
                                        ctx_logged += 1;
                                        if ctx_logged >= 12 {
                                            break;
                                        }
                                    }
                                }
                            }
                            printed += 1;
                        }
                    }
                }
                Err(e) => log_fatal_nonblocking(&format!("DRED GetAutoBreadcrumbsOutput1: {e}")),
            }
            log_fatal_nonblocking("=== DRED DUMP END ===");
            return;
        }
        match dev.cast::<ID3D12DeviceRemovedExtendedData>() {
            Ok(d) => {
                log_fatal_nonblocking(&format!(
                    "DRED page fault VA: {:#x?}",
                    d.GetPageFaultAllocationOutput().map(|o| o.PageFaultVA)
                ));
                match d.GetAutoBreadcrumbsOutput() {
                    Ok(o) => {
                        let mut node = o.pHeadAutoBreadcrumbNode;
                        while let Some(n) = node.as_ref() {
                            let done = n.pLastBreadcrumbValue.as_ref().copied();
                            let mut ops = Vec::new();
                            if let Some(i) = done && !n.pCommandHistory.is_null() {
                                let lo = i.saturating_sub(6).max(n.BreadcrumbCount.saturating_sub(65536));
                                for j in lo..i.saturating_add(6).min(n.BreadcrumbCount) {
                                    let code = (*n.pCommandHistory.add((j % 65536) as usize)).0;
                                    ops.push(format!("{j}:{}({code})", dred_op_name(code)));
                                }
                            }
                            log_fatal_nonblocking(&format!(
                                "DRED queue={:?} list={:?} completed={done:?}/{} ops=[{}]",
                                n.pCommandQueue,
                                n.pCommandList,
                                n.BreadcrumbCount,
                                ops.join(", "),
                            ));
                            node = n.pNext;
                        }
                    }
                    Err(e) => log_fatal_nonblocking(&format!("DRED breadcrumbs: {e}")),
                }
            }
            Err(e) => log_fatal_nonblocking(&format!("DRED query failed: {e}")),
        }
    }
    log_fatal_nonblocking("=== DRED DUMP END ===");
}

#[path = "../../minidump.rs"]
mod minidump;

pub fn local_timestamp_tag() -> String {
    minidump::local_timestamp_tag()
}

pub unsafe fn capture_minidump_to_path(
    path: &std::path::Path,
    target_tid: u32,
    exc_ptrs: *mut c_void,
) -> Option<(PathBuf, u64)> {
    unsafe { minidump::capture_to_path(path, target_tid, exc_ptrs, log_fatal_nonblocking) }
}

pub fn format_queues_for_blackbox(allow_com: bool) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let Some(reg) = QUEUE_REG.get() else {
        out.push_str("  <queue registry not initialized>\n");
        return out;
    };
    let Some(slots) = reg.slots.try_lock() else {
        out.push_str("  <queue registry lock contended; skipped>\n");
        return out;
    };
    let now = elapsed_ms();
    if slots.is_empty() {
        out.push_str("  <no queues registered>\n");
        return out;
    }
    for (idx, q) in slots.iter().enumerate() {
        let sub = q.submitted.load(Ordering::Acquire);
        let dirty = q.dirty_unflushed.load(Ordering::Acquire);
        let last = q.last_completed.load(Ordering::Relaxed);
        let cur = if allow_com {
            unsafe { q.fence.GetCompletedValue() }
        } else {
            last
        };
        let stall = q.stall_start_ms.load(Ordering::Relaxed);
        let stall_ms = if queue_has_pending_work(cur, sub, dirty) && stall > 0 {
            now.saturating_sub(stall)
        } else {
            0
        };
        let _ = writeln!(
            out,
            "  q[{idx:2}] {:<12} submitted={sub}{} done={cur:#x} last={last} stall={stall_ms}ms",
            q.name,
            if dirty { "+dirty" } else { "" },
        );
    }
    out
}

pub fn format_dred_for_blackbox() -> String {
    use std::fmt::Write as _;
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_AUTO_BREADCRUMB_NODE1, ID3D12DeviceRemovedExtendedData1,
    };
    let Some(dev) = REGISTERED_DEVICE.get() else {
        return "  <device not registered>\n".to_string();
    };
    let mut out = String::new();
    unsafe {
        if let Ok(d1) = dev.0.cast::<ID3D12DeviceRemovedExtendedData1>() {
            match d1.GetPageFaultAllocationOutput1() {
                Ok(pf) => {
                    let _ = writeln!(out, "  PageFaultVA={:#018x}", pf.PageFaultVA);
                }
                Err(e) => {
                    let _ = writeln!(out, "  PageFaultOutput1 Err: {e}");
                }
            }
            match d1.GetAutoBreadcrumbsOutput1() {
                Ok(o) => {
                    let mut all_nodes: Vec<(u8, bool, u32, *const D3D12_AUTO_BREADCRUMB_NODE1)> =
                        Vec::new();
                    let mut n_partial = 0u32;
                    let mut n_unstarted = 0u32;
                    let mut n_completed = 0u32;
                    let mut cur = o.pHeadAutoBreadcrumbNode;
                    while let Some(n) = cur.as_ref() {
                        let done = n.pLastBreadcrumbValue.as_ref().copied();
                        let qname = if !n.pCommandQueueDebugNameW.is_null() {
                            decode_pwstr_opt(n.pCommandQueueDebugNameW)
                        } else {
                            decode_pcstr_opt(n.pCommandQueueDebugNameA)
                        };
                        let tier = match done {
                            Some(d) if d > 0 && d < n.BreadcrumbCount => {
                                n_partial += 1;
                                0u8
                            }
                            Some(0) if n.BreadcrumbCount > 0 => {
                                n_unstarted += 1;
                                1u8
                            }
                            None if n.BreadcrumbCount > 0 => {
                                n_unstarted += 1;
                                1u8
                            }
                            _ => {
                                n_completed += 1;
                                2u8
                            }
                        };
                        let is_direct = qname.starts_with("Q_DIRECT");
                        all_nodes.push((tier, !is_direct, all_nodes.len() as u32, cur));
                        if all_nodes.len() >= 512 {
                            break;
                        }
                        cur = n.pNext;
                    }
                    if all_nodes.is_empty() {
                        out.push_str("  BC: 0 nodes\n");
                    } else {
                        let _ = writeln!(
                            out,
                            "  BC_SUMMARY: total={} partial_hung={n_partial} not_started={n_unstarted} completed={n_completed}",
                            all_nodes.len()
                        );
                        all_nodes.sort_unstable_by_key(|&(tier, non_dir, orig_idx, _)| {
                            (tier, non_dir, orig_idx)
                        });
                        let mut printed = 0usize;
                        for &(tier, _, orig_idx, ptr) in &all_nodes {
                            if tier > 0 && printed >= 24 {
                                break;
                            }
                            let n = &*ptr;
                            let done = n.pLastBreadcrumbValue.as_ref().copied();
                            let qname = if !n.pCommandQueueDebugNameW.is_null() {
                                decode_pwstr_opt(n.pCommandQueueDebugNameW)
                            } else {
                                decode_pcstr_opt(n.pCommandQueueDebugNameA)
                            };
                            let lname = if !n.pCommandListDebugNameW.is_null() {
                                decode_pwstr_opt(n.pCommandListDebugNameW)
                            } else {
                                decode_pcstr_opt(n.pCommandListDebugNameA)
                            };
                            let hung = match tier {
                                0 => " <<< IN_FLIGHT_HUNG (PARTIAL)",
                                1 => " <<< NOT_STARTED",
                                _ => "",
                            };
                            let _ = writeln!(
                                out,
                                "  BC[{orig_idx}] queue=\"{qname}\" list=\"{lname}\" completed={done:?}/{}{hung}",
                                n.BreadcrumbCount
                            );
                            printed += 1;
                        }
                    }
                }
                Err(e) => {
                    let _ = writeln!(out, "  AutoBreadcrumbsOutput1 Err: {e}");
                }
            }
        } else {
            out.push_str("  <ID3D12DeviceRemovedExtendedData1 unavailable>\n");
        }
    }
    out
}

pub fn trip_device_removed(reason_hr: i32, source: &str) {
    if !SUBMISSION_FROZEN.swap(true, Ordering::SeqCst) {
        crate::pipeline::create_bg_shutdown_notify();
        crate::present::poll_debug_messages(true);
        crate::present::log_debug_error_summary("DEVICE_REMOVED");
        let actual_hr = REGISTERED_DEVICE
            .get()
            .and_then(|d| unsafe { d.0.GetDeviceRemovedReason() }.err())
            .map_or(0, |e| e.code().0);
        let mut q_dump = String::new();
        let mut q_snaps: Vec<(usize, String, u64, u64, u64, usize)> = Vec::new();
        if let Some(reg) = QUEUE_REG.get() {
            if let Some(slots) = reg.slots.try_lock() {
                let now = elapsed_ms();
                for (idx, q) in slots.iter().enumerate() {
                    let sub = q.submitted.load(Ordering::Relaxed);
                    let dirty = q.dirty_unflushed.load(Ordering::Acquire);
                    let last = q.last_completed.load(Ordering::Relaxed);
                    let cur = unsafe { q.fence.GetCompletedValue() };
                    let stall = q.stall_start_ms.load(Ordering::Relaxed);
                    let stall_ms = if stall > 0 { now.saturating_sub(stall) } else { 0 };
                    let sub_eff = if dirty { sub.saturating_add(1) } else { sub };
                    q_snaps.push((idx, q.name.clone(), cur, last, sub_eff, q.fence.as_raw() as usize));
                    if !q_dump.is_empty() {
                        q_dump.push_str(", ");
                    }
                    q_dump.push_str(&format!(
                        "q[{idx}:{} sub={sub}{} done={cur:#x} last={last} stall={stall_ms}ms]",
                        q.name,
                        if dirty { "+dirty" } else { "" }
                    ));
                }
            }
        }
        let (ws_m, peak_ws_m, cm_m, peak_cm_m) = process_memory_mib();
        log_fatal_nonblocking(&format!(
            "FATAL CIRCUIT BREAKER [COUNTS_TOWARD_CAP] ({source}): DeviceRemoved hr={reason_hr:#010x} actual_reason={actual_hr:#010x} mem=({ws_m:.1}M_ws/{peak_ws_m:.1}M_peak_ws, {cm_m:.1}M_cm/{peak_cm_m:.1}M_peak_cm) queues=[{q_dump}] — stopping submissions & terminating process"
        ));
        if let Some(dev) = REGISTERED_DEVICE.get() {
            dump_dred_full(&dev.0);
        }
        crate::sync_ring::dump_on_watchdog(source, &q_snaps, true);
        crate::diag_hang::dump_on_device_removed();
        crate::blackbox::capture_exit_scene(
            &format!("device_removed:{source} hr={reason_hr:#010x} actual={actual_hr:#010x}"),
            0xDEAD_D312,
            true,
            std::ptr::null_mut(),
        );
        crate::timer_res::shutdown("device_removed", false);
        unsafe { TerminateProcess(GetCurrentProcess(), 0xDEAD_D312) };
    }
}

fn log_fatal_and_sync(msg: &str) {
    let t = START_TIME
        .get_or_init(Instant::now)
        .elapsed()
        .as_secs_f64();
    let line = format!("[{t:8.3}s] [native] {msg}\n");
    if let Some(m) = LOG_FILE.get() {
        if let Some(mut f) = m.try_lock_for(Duration::from_millis(200)) {
            let _ = f.write_all(line.as_bytes());
            let _ = f.flush();
            let _ = f.sync_data();
            return;
        }
    }
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(build_dir().join(native_log_file_name()))
    {
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
        let _ = f.sync_data();
    } else {
        eprint!("{line}");
    }
}

fn install_native_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let tid = unsafe { GetCurrentThreadId() };
        let cur_th = std::thread::current();
        let tname = cur_th.name().unwrap_or("<unnamed>");
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let payload = if let Some(&s) = info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".to_string()
        };
        log_fatal_and_sync(&format!(
            "FATAL [RUST_PANIC] [gta6_native] tid={tid} thread=\"{tname}\" location={loc} payload=\"{payload}\""
        ));
        // Panic hook fires even for `std::panic::catch_unwind` panics: capture a non-fatal
        // snapshot WITHOUT claiming the one-shot fatal `EXIT_CAPTURED` flag so any later real
        // crash still captures full exit forensics + minidump.
        let _ = crate::blackbox::capture_nonfatal_snapshot(
            "blackbox_panic",
            &format!("rust_panic_gta6_native:{loc}"),
            0xE000_0001,
            true,
        );
        prev(info);
    }));
}

fn attach_job_object() {
    use std::fmt::Write as _;
    use std::os::windows::io::IntoRawHandle;

    let limit_bytes = active_job_memory_limit_bytes();
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            log_line("WARN: CreateJobObjectW failed");
            return;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        info.ProcessMemoryLimit = limit_bytes;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok == 0 {
            log_line("WARN: SetInformationJobObject(ExtendedLimit) failed");
            return;
        }

        // Attach zero-overhead I/O Completion Port to capture JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT (9)
        // before Rust's OOM handler (`std/src/alloc.rs:429` -> `__fastfail(7)`) terminates the process.
        const INVALID_HANDLE: HANDLE = (-1isize) as HANDLE;
        let iocp = CreateIoCompletionPort(INVALID_HANDLE, std::ptr::null_mut(), 0, 1);
        let mut iocp_attached = false;
        if !iocp.is_null() {
            let assoc = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
                CompletionKey: job,
                CompletionPort: iocp,
            };
            let ok_port = SetInformationJobObject(
                job,
                JobObjectAssociateCompletionPortInformation,
                (&assoc as *const JOBOBJECT_ASSOCIATE_COMPLETION_PORT).cast(),
                std::mem::size_of::<JOBOBJECT_ASSOCIATE_COMPLETION_PORT>() as u32,
            );
            if ok_port != 0 {
                if let Ok(oom_file) = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(build_dir().join(native_log_file_name()))
                {
                    let raw_log_handle = oom_file.into_raw_handle() as usize;
                    OOM_LOG_RAW_HANDLE.store(raw_log_handle as u64, Ordering::Release);
                    let iocp_addr = iocp as usize;
                    let lim_u64 = limit_bytes as u64;
                    // Reserve+commit an untouched 128 MiB commit ballast (0 MiB physical WorkingSet
                    // because pages are never touched). Released immediately on Job OOM so
                    // `MiniDumpWriteDump` + `blackbox_exit.txt` always have commit headroom even at
                    // 100.0% Job exhaustion (and even inside nested Jobs where raising limits fails).
                    let ballast = windows_sys::Win32::System::Memory::VirtualAlloc(
                        std::ptr::null(),
                        128 * 1024 * 1024,
                        windows_sys::Win32::System::Memory::MEM_RESERVE
                            | windows_sys::Win32::System::Memory::MEM_COMMIT,
                        windows_sys::Win32::System::Memory::PAGE_READWRITE,
                    );
                    if !ballast.is_null() {
                        OOM_BALLAST_PTR.store(ballast as u64, Ordering::Release);
                    }
                    if std::thread::Builder::new()
                        .name("gta6-job-iocp".into())
                        .spawn(move || {
                            // THREAD_PRIORITY_TIME_CRITICAL (15): wakes ahead of normal threads when
                            // kernel posts JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT during failing syscall.
                            JOB_IOCP_TID.store(GetCurrentThreadId(), Ordering::Release);
                            let _ = SetThreadPriority(GetCurrentThread(), 15);
                            let port = iocp_addr as HANDLE;
                            let log_h = raw_log_handle as HANDLE;
                            let mut logged_count: u32 = 0;
                            loop {
                                let mut msg_id: u32 = 0;
                                let mut comp_key: usize = 0;
                                let mut ov: *mut c_void = std::ptr::null_mut();
                                let dq = GetQueuedCompletionStatus(
                                    port,
                                    &mut msg_id,
                                    &mut comp_key,
                                    &mut ov,
                                    INFINITE,
                                );
                                if dq == 0 && ov.is_null() && msg_id == 0 {
                                    break;
                                }
                                if (msg_id == JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT
                                    || msg_id == JOB_OBJECT_MSG_JOB_MEMORY_LIMIT)
                                    && logged_count < 4
                                {
                                    logged_count += 1;
                                    // Record-only: do NOT freeze submissions, do NOT kill the
                                    // process, and do NOT burn the one-shot fatal `EXIT_CAPTURED`
                                    // slot. If the failed allocation causes a real crash (SEH or
                                    // Rust alloc OOM), that fatal path will release the untouched
                                    // 128 MiB commit ballast and capture full exit forensics.
                                    let pid = ov as usize;
                                    let t_sec = START_TIME
                                        .get()
                                        .map_or(0.0, |t0| t0.elapsed().as_secs_f64());
                                    let (ws_b, _pws_b, cm_b, pcm_b) = process_memory_bytes();
                                    // Stage 1 (< 10 us): write & flush fast header BEFORE VirtualQuery walk!
                                    let mut hbuf = crate::mem_stats::StackTextBuf::<512>::new();
                                    let _ = writeln!(
                                        &mut hbuf,
                                        "[{t_sec:8.3}s] [native] WARN [JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT]: msg={msg_id} pid={pid} hit Job ProcessMemoryLimit ({:.1} MiB) — logging snapshot only (not terminating)! PrivateUsage={:.1} MiB PeakCommit={:.1} MiB WorkingSet={:.1} MiB",
                                        lim_u64 as f64 / (1024.0 * 1024.0),
                                        cm_b as f64 / (1024.0 * 1024.0),
                                        pcm_b as f64 / (1024.0 * 1024.0),
                                        ws_b as f64 / (1024.0 * 1024.0),
                                    );
                                    let mut written: u32 = 0;
                                    let hb = hbuf.as_bytes();
                                    let _ = WriteFile(
                                        log_h,
                                        hb.as_ptr(),
                                        hb.len() as u32,
                                        &mut written,
                                        std::ptr::null_mut(),
                                    );
                                    let _ = FlushFileBuffers(log_h);

                                    // Stage 2 (~1.5 ms): zero-alloc full VirtualQuery & atomic breakdown
                                    let frame = LAST_PRESENT_FRAME.load(Ordering::Relaxed);
                                    let t_anc = crate::present::secs_since_world_anchor()
                                        .unwrap_or(-1.0);
                                    let snap = crate::mem_stats::collect_snapshot(true);
                                    let mut sbuf = crate::mem_stats::StackTextBuf::<4096>::new();
                                    crate::mem_stats::format_snapshot_zero_alloc(
                                        &mut sbuf,
                                        "JOB_MEMORY_LIMIT_HIT",
                                        frame,
                                        t_anc,
                                        &snap,
                                    );
                                    let bytes = sbuf.as_bytes();
                                    let _ = WriteFile(
                                        log_h,
                                        bytes.as_ptr(),
                                        bytes.len() as u32,
                                        &mut written,
                                        std::ptr::null_mut(),
                                    );
                                    let _ = FlushFileBuffers(log_h);

                                    // Stage 3: write a non-fatal BlackBox snapshot (`blackbox_oom-*`)
                                    // WITHOUT consuming `EXIT_CAPTURED` and WITHOUT terminating.
                                    // Keep the untouched 128 MiB commit ballast armed for any
                                    // subsequent fatal OOM/SEH minidump.
                                    let _ = crate::blackbox::capture_nonfatal_snapshot(
                                        "blackbox_oom",
                                        "job_object_memory_limit_notify",
                                        0xC000_0017,
                                        false,
                                    );
                                }
                            }
                        })
                        .is_ok()
                    {
                        iocp_attached = true;
                    }
                }
            }
        }

        let assigned = AssignProcessToJobObject(job, GetCurrentProcess());
        if assigned != 0 {
            if limit_bytes == JOB_MEMORY_LIMIT_BYTES {
                log_line(&format!(
                    "Safety Job Object attached: ProcessMemoryLimit = 32 GiB (iocp_limit_notify={iocp_attached})"
                ));
            } else {
                log_line(&format!(
                    "DIAG Safety Job Object attached: GTA6_DIAG_JOB_LIMIT_MB override = {:.1} MiB (iocp_limit_notify={iocp_attached})",
                    limit_bytes as f64 / (1024.0 * 1024.0)
                ));
            }
        } else {
            log_line("INFO: Process already assigned to a parent Job Object");
        }
    }
}

pub fn register_device(dev: ID3D12Device) {
    let _ = REGISTERED_DEVICE.set(SendDevice(dev));
    log_line("Registered native ID3D12Device with GPU Watchdog");
}

/// Registers a scoped `ID3D12Device` for `--prewarm-pso` / `--prewarm-selfcheck` without touching
/// the immortal gameplay `REGISTERED_DEVICE` `OnceLock`, so prewarm teardown can release the
/// device COM refcount all the way to 0 and cleanly drain `D3D Background Thread`s & driver cache.
pub fn register_prewarm_device(dev: ID3D12Device) {
    *PREWARM_REGISTERED_DEVICE.lock() = Some(SendDevice(dev));
}

pub fn unregister_prewarm_device() {
    *PREWARM_REGISTERED_DEVICE.lock() = None;
}

pub fn stop_prewarm_watchdog() {
    WATCHDOG_EXITING.store(true, Ordering::SeqCst);
    unregister_prewarm_device();
}

/// Cross-DLL BlackBox capture handler invoked from `gta6_native_blackbox_capture`.
/// Ensures `platform_ram_breaker` (`kind=3`) and `rust_alloc_oom_gta6_platform` (`kind=4`) freeze
/// GPU submissions and release the 128 MiB commit ballast BEFORE `MiniDumpWriteDump`, preventing
/// concurrent OOM `__fastfail(0xC0000409)` and 0-byte `.dmp` files.
pub fn handle_platform_blackbox_capture(kind: u32, exit_code: u32, exc_ptrs: *mut c_void) -> u32 {
    let ok = match kind {
        1 => {
            // An unhandled SEH crash is already terminating the process and running
            // `MiniDumpWriteDump` (which suspends threads including the GPU watchdog loop).
            // Mark exiting + freeze submissions so the external timer uses the 8s exit backstop
            // instead of tripping a false 3s `gpu_wd_thread_blocked` (0xDEAD6902) circuit breaker.
            WATCHDOG_EXITING.store(true, Ordering::SeqCst);
            freeze_submissions_for_clean_exit();
            crate::blackbox::capture_exit_scene("unhandled_seh_exception", exit_code, false, exc_ptrs)
        }
        2 => crate::blackbox::capture_nonfatal_snapshot(
            "blackbox_panic",
            "rust_panic_gta6_platform",
            exit_code,
            true,
        ),
        3 => {
            freeze_submissions_for_clean_exit();
            release_oom_ballast();
            let _ = crate::pipeline::flush_disk_cache_bounded_ram_safe(Duration::from_millis(250));
            crate::blackbox::capture_exit_scene("platform_ram_breaker", exit_code, false, exc_ptrs)
        }
        4 => {
            freeze_submissions_for_clean_exit();
            release_oom_ballast();
            crate::blackbox::capture_exit_scene("rust_alloc_oom_gta6_platform", exit_code, false, exc_ptrs)
        }
        _ => crate::blackbox::capture_exit_scene("platform_abnormal_exit", exit_code, false, exc_ptrs),
    };
    u32::from(ok)
}

pub fn register_queue(name: &str, queue: ID3D12CommandQueue) -> u32 {
    let Some(dev) = REGISTERED_DEVICE.get() else {
        log_line(&format!(
            "WARN: register_queue({name}) called before register_device"
        ));
        return u32::MAX;
    };
    let fence: ID3D12Fence = match unsafe { dev.0.CreateFence(0, D3D12_FENCE_FLAG_NONE) } {
        Ok(f) => f,
        Err(e) => {
            log_line(&format!(
                "WARN: register_queue({name}) CreateFence failed: {e:?}"
            ));
            return u32::MAX;
        }
    };
    register_queue_with_fence(name, queue, fence)
}

/// Registers a command queue with the GPU Watchdog sharing an existing monotonic `ID3D12Fence`
/// (avoids emitting a second duplicate `ID3D12CommandQueue::Signal` on every `ExecuteCommandLists`).
pub fn register_queue_with_fence(
    name: &str,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
) -> u32 {
    let mut slots = queue_registry().slots.lock();
    let raw_q = queue.as_raw();
    if let Some((idx, _)) = slots.iter().enumerate().find(|(_, q)| q.queue.as_raw() == raw_q) {
        return idx as u32;
    }
    if slots.len() >= MAX_WATCHED_QUEUES {
        log_line(&format!("WARN: GPU Watchdog queue table full ({MAX_WATCHED_QUEUES})"));
        return u32::MAX;
    }
    let idx = slots.len() as u32;
    crate::sync_ring::register_queue_fence_name(name, fence.as_raw());
    slots.push(Box::new(WatchedQueue {
        name: name.to_string(),
        queue,
        fence,
        submitted: AtomicU64::new(0),
        dirty_unflushed: AtomicBool::new(false),
        dirty_since_ms: AtomicU64::new(0),
        last_completed: AtomicU64::new(0),
        stall_start_ms: AtomicU64::new(0),
    }));
    log_line(&format!("GPU Watchdog registered queue[{idx}] = {name}"));
    idx
}

/// Pure helper deciding whether a queue currently has pending GPU work for watchdog/retire checks.
#[inline]
fn queue_has_pending_work(done: u64, submitted: u64, dirty_unflushed: bool) -> bool {
    dirty_unflushed || (submitted > 0 && done < submitted)
}

/// Records that a queue batch was executed on `slot_id` without issuing an immediate per-batch
/// `ID3D12CommandQueue::Signal` on the watchdog fence. Returns `submitted + 1` (the fence value
/// that the next `on_queue_execute(slot_id)` — e.g. at `Present`, on-demand in `wait_queue_slot`,
/// or the watchdog's deferred-dirty flush — will signal), eliminating redundant mid-frame WDDM
/// `Signal` packets on `Q_DIRECT_0`.
pub fn note_deferred_queue_execute(slot_id: u32) -> u64 {
    if is_submission_frozen() || slot_id == u32::MAX {
        return 0;
    }
    let now_ms = START_TIME
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis() as u64;
    let slots = queue_registry().slots.lock();
    let Some(slot) = slots.get(slot_id as usize) else {
        return 0;
    };
    let _ = slot.dirty_since_ms.compare_exchange(
        0,
        now_ms.max(1),
        Ordering::AcqRel,
        Ordering::Relaxed,
    );
    slot.dirty_unflushed.store(true, Ordering::Release);
    slot.submitted.load(Ordering::Acquire).saturating_add(1)
}

/// Signals `slot_id` only if `dirty_unflushed` is still set (called by the GPU watchdog under the
/// queue's own submission lock so a deferred-Signal batch with no active waiter still gets a real
/// GPU fence observation and trips within `watchdog_ms` if hung).
fn flush_deferred_queue_execute_if_dirty(slot_id: u32) -> u64 {
    let still_dirty = {
        let slots = queue_registry().slots.lock();
        slots
            .get(slot_id as usize)
            .is_some_and(|s| s.dirty_unflushed.load(Ordering::Acquire))
    };
    if still_dirty {
        on_queue_execute(slot_id)
    } else {
        0
    }
}

/// Signals the watchdog's monotonic per-queue fence on `slot_id` and returns the signaled value.
/// Must be called while the caller holds that queue's submission lock right after `ExecuteCommandLists`.
pub fn on_queue_execute(slot_id: u32) -> u64 {
    if is_submission_frozen() || slot_id == u32::MAX {
        return 0;
    }
    // Look up queue+fence pointer without holding registry lock across COM call.
    let pair = {
        let slots = queue_registry().slots.lock();
        let Some(slot) = slots.get(slot_id as usize) else {
            return 0;
        };
        slot.dirty_unflushed.store(false, Ordering::Release);
        slot.dirty_since_ms.store(0, Ordering::Release);
        let next = slot.submitted.fetch_add(1, Ordering::AcqRel) + 1;
        if DIAG_STALL_QUEUE_SLOT.load(Ordering::Relaxed) == slot_id {
            // Diagnostic WARP fence-hang injection active: deliberately omit Signal so fence stays stuck.
            return next;
        }
        (slot.queue.clone(), slot.fence.clone(), next)
    };
    if let Err(e) = unsafe { pair.0.Signal(&pair.1, pair.2) } {
        let hr = e.code().0;
        if hr == 0x887A_0005u32 as i32
            || hr == 0x887A_0006u32 as i32
            || hr == 0x887A_0007u32 as i32
        {
            trip_device_removed(hr, "watchdog_signal");
        }
        return 0;
    }
    crate::sync_ring::record(
        slot_id as usize,
        crate::sync_ring::OP_SIGNAL,
        crate::sync_ring::TAG_WD_SIGNAL,
        pair.1.as_raw(),
        pair.2,
        0,
    );
    pair.2
}

/// Captures the latest submitted fence value on EVERY registered queue (`Q_DIRECT_0`, `Q_UPLOAD`,
/// `Q_COMPUTE_0/1/2/3`, `Q_COPY_0`, ...).
pub fn capture_all_queue_fvs() -> AllQueueFvs {
    let mut snap = [0u64; MAX_WATCHED_QUEUES];
    let slots = queue_registry().slots.lock();
    for (i, q) in slots.iter().enumerate().take(MAX_WATCHED_QUEUES) {
        let sub = q.submitted.load(Ordering::Acquire);
        snap[i] = if q.dirty_unflushed.load(Ordering::Acquire) {
            sub.saturating_add(1)
        } else {
            sub
        };
    }
    snap
}

const PRESENT_FVS_RING_LEN: usize = 16;

#[derive(Clone, Copy)]
struct PresentFvsSlot {
    seq: u64,
    fvs: AllQueueFvs,
}

struct PresentFvsRing {
    last_seq: u64,
    slots: [PresentFvsSlot; PRESENT_FVS_RING_LEN],
}

impl PresentFvsRing {
    const fn new() -> Self {
        Self {
            last_seq: 0,
            slots: [PresentFvsSlot {
                seq: 0,
                fvs: [0u64; MAX_WATCHED_QUEUES],
            }; PRESENT_FVS_RING_LEN],
        }
    }

    fn record(&mut self, seq: u64, fvs: AllQueueFvs) {
        if seq == 0 {
            return;
        }
        let idx = (seq as usize) & (PRESENT_FVS_RING_LEN - 1);
        self.slots[idx] = PresentFvsSlot { seq, fvs };
        if seq > self.last_seq {
            self.last_seq = seq;
        }
    }

    /// Returns the recorded `AllQueueFvs` for `target_seq`, or if `target_seq` has aged out of
    /// the 16-frame ring (`last_seq >= target_seq + 16`), returns the oldest entry still in the
    /// ring (which is monotonically `>= FVS[target_seq]` and still 15 frames older than `last_seq`).
    /// Returns `None` if `target_seq == 0` or `target_seq > last_seq`.
    fn lookup_at_or_newer(&self, target_seq: u64) -> Option<AllQueueFvs> {
        if target_seq == 0 || target_seq > self.last_seq {
            return None;
        }
        let idx = (target_seq as usize) & (PRESENT_FVS_RING_LEN - 1);
        let ent = self.slots[idx];
        if ent.seq == target_seq {
            return Some(ent.fvs);
        }
        let oldest_seq = self
            .last_seq
            .saturating_sub((PRESENT_FVS_RING_LEN - 1) as u64)
            .max(1);
        let oldest_idx = (oldest_seq as usize) & (PRESENT_FVS_RING_LEN - 1);
        let oldest = self.slots[oldest_idx];
        if oldest.seq >= target_seq {
            Some(oldest.fvs)
        } else {
            None
        }
    }
}

static PRESENT_FVS_RING: Mutex<PresentFvsRing> = Mutex::new(PresentFvsRing::new());
static COMPLETED_PRESENT_SEQ: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn completed_present_seq() -> u64 {
    COMPLETED_PRESENT_SEQ.load(Ordering::Acquire)
}

fn record_present_queue_fvs(frame: u64) {
    if frame == 0 {
        return;
    }
    let mut snap = [0u64; MAX_WATCHED_QUEUES];
    {
        let slots = queue_registry().slots.lock();
        for (i, q) in slots.iter().enumerate().take(MAX_WATCHED_QUEUES) {
            snap[i] = q.submitted.load(Ordering::Acquire);
        }
    }
    PRESENT_FVS_RING.lock().record(frame, snap);
    COMPLETED_PRESENT_SEQ.fetch_max(frame, Ordering::Release);
}

#[inline]
pub fn present_queue_fvs_at_or_newer(target_seq: u64) -> Option<AllQueueFvs> {
    PRESENT_FVS_RING.lock().lookup_at_or_newer(target_seq)
}

/// Collects `(ID3D12Fence, target_fv, src_slot)` pairs that still require a GPU-side `Wait`
/// before another queue (e.g. `Q_COPY_0`) safely overwrites a shared `DEFAULT` buffer.
/// - Skips any queue slot whose bit is set in `skip_mask` (e.g. `Q_COPY_0`, `Q_UPLOAD`,
///   `Q_TEX_COPY` — only shader reader queues `Q_DIRECT_0` & `Q_COMPUTE_0..3` are waited on).
/// - Clamps `target_fv <= q.submitted` so a GPU `Wait` can never target an unsignaled value.
/// - Elides already-completed waits when `!debug_layer` (0 WDDM Wait overhead on steady path;
///   kept explicit under Debug Layer + GBV so validation tracks every cross-queue edge).
pub fn collect_pending_queue_waits(
    need_fvs: &AllQueueFvs,
    skip_mask: u32,
    debug_layer: bool,
) -> Vec<(ID3D12Fence, u64, u16)> {
    let mut out = Vec::new();
    if is_submission_frozen() {
        return out;
    }
    let slots = queue_registry().slots.lock();
    for (i, q) in slots.iter().enumerate().take(MAX_WATCHED_QUEUES) {
        if (skip_mask & (1u32 << i)) != 0 {
            continue;
        }
        let raw_need = need_fvs[i];
        if raw_need == 0 {
            continue;
        }
        let submitted = q.submitted.load(Ordering::Acquire);
        let eff_need = raw_need.min(submitted);
        if eff_need == 0 {
            continue;
        }
        let done = unsafe { q.fence.GetCompletedValue() };
        if done == u64::MAX {
            drop(slots);
            trip_device_removed(0x887A_0005u32 as i32, "buf_upload_reader_fence");
            return Vec::new();
        }
        if !debug_layer && done >= eff_need {
            continue;
        }
        out.push((q.fence.clone(), eff_need, i as u16));
    }
    out
}

/// Checks whether EVERY queue in `snap` has completed its recorded fence value.
/// Returns `None` if any fence reports `u64::MAX` (`DeviceRemoved`).
pub fn all_queues_completed(snap: &AllQueueFvs) -> Option<bool> {
    let slots = queue_registry().slots.lock();
    for (i, q) in slots.iter().enumerate().take(MAX_WATCHED_QUEUES) {
        let need = snap[i];
        if need == 0 {
            continue;
        }
        let done = unsafe { q.fence.GetCompletedValue() };
        if done == u64::MAX {
            return None;
        }
        if done < need {
            return Some(false);
        }
    }
    Some(true)
}

/// Non-blocking snapshot of every registered queue's completed fence value (`GetCompletedValue`).
/// Does NOT flush `dirty_unflushed` (an unflushed batch is stamped with `submitted + 1`, so
/// `done[slot] < need` naturally reports it as still in flight).
/// Returns `None` if any fence reports `u64::MAX` (`DeviceRemoved`).
pub fn capture_completed_queue_fvs() -> Option<AllQueueFvs> {
    if is_submission_frozen() {
        return Some([u64::MAX - 1; MAX_WATCHED_QUEUES]);
    }
    let mut done = [0u64; MAX_WATCHED_QUEUES];
    let slots = queue_registry().slots.lock();
    for (i, q) in slots.iter().enumerate().take(MAX_WATCHED_QUEUES) {
        let v = unsafe { q.fence.GetCompletedValue() };
        if v == u64::MAX {
            return None;
        }
        done[i] = v;
    }
    Some(done)
}

/// Waits on the dedicated per-queue fence of `slot_id` until `target_fv` completes
/// (indefinite native wait; returns `false` only on `DeviceRemoved`, `is_submission_frozen()`,
/// or unknown slot — callers must not reset command allocators when `false` is returned).
#[must_use]
pub fn wait_queue_slot(slot_id: usize, target_fv: u64) -> bool {
    if target_fv == 0 {
        return true;
    }
    if is_submission_frozen() {
        return false;
    }
    let (fence, queue_for_flush) = {
        let slots = queue_registry().slots.lock();
        let Some(q) = slots.get(slot_id) else {
            return false;
        };
        let need_flush = target_fv > q.submitted.load(Ordering::Acquire)
            && q.dirty_unflushed.load(Ordering::Acquire);
        (q.fence.clone(), need_flush.then(|| q.queue.clone()))
    };
    if let Some(nq) = queue_for_flush {
        if let Some(g) = crate::device::gpu() {
            let _ql = g.lock_queue(&nq);
            let _ = on_queue_execute(slot_id as u32);
        }
    }
    let done = unsafe { fence.GetCompletedValue() };
    if done == u64::MAX {
        trip_device_removed(0x887A_0005u32 as i32, "wait_queue_slot");
        return false;
    }
    if done >= target_fv {
        return true;
    }
    crate::stutter::deep_event(
        crate::stutter::DEV_WAIT_QSLOT_IN,
        ((slot_id as u64) << 32) | (done & 0xffff_ffff),
        target_fv,
    );
    let _thr_st = crate::sync_ring::ScopedThreadState::enter(
        crate::sync_ring::THR_CPU_WAIT_QUEUE_SLOT,
        fence.as_raw(),
        target_fv,
        slot_id as u64,
    );
    let _bb_wait = crate::blackbox::ScopedThreadOp::enter_fmt(
        crate::blackbox::OP_WAIT_QUEUE,
        1,
        |sb| {
            use std::fmt::Write as _;
            let _ = write!(sb, "slot={slot_id} done={done} target={target_fv}");
        },
    );
    let t_wait = crate::stutter::io_tex_enabled().then(Instant::now);
    let ok = crate::device::wait_fence_until_complete(
        &fence,
        target_fv,
        std::ptr::null_mut(),
        "wait_queue_slot",
    );
    if let Some(t0) = t_wait {
        let wus = t0.elapsed().as_micros() as u64;
        crate::stutter::deep_event(crate::stutter::DEV_WAIT_QSLOT_OUT, slot_id as u64, wus);
        crate::stutter::note_cpu_fence_wait_tagged(crate::stutter::FENCE_SRC_QUEUE, wus);
    }
    ok
}

/// Pure gate for Thread 2 (`gta6-gpu-watchdog`): once an unhandled SEH crash,
/// circuit breaker, or clean teardown sets `WATCHDOG_EXITING`, Thread 2 must stop
/// polling/tripping `0xDEAD6900` on frozen queues (while continuing to refresh
/// `GPU_WD_HEARTBEAT_MS` so Thread 1 does not fire a false `gpu_wd_thread_blocked`).
#[inline]
fn gpu_watchdog_should_poll_fences(watchdog_ms: u64, watchdog_exiting: bool) -> bool {
    watchdog_ms > 0 && !watchdog_exiting
}

fn spawn_watchdog_thread() {
    let watchdog_ms = gpu_watchdog_ms();
    let present_wd_ms = present_watchdog_ms();
    let loading_wd_ms = loading_watchdog_ms();
    let max_secs: Option<u64> = std::env::var("GTA6_MAX_SECONDS")
        .ok()
        .and_then(|s| s.trim().parse().ok());
    if let Some(lim) = max_secs {
        MAX_SECONDS_LIMIT.store(lim, Ordering::Release);
    }

    // Thread 1: Lock-free, ZERO-COM hard watchdog (`GTA6_MAX_SECONDS`, `inside_present` 3s,
    // `gpu_wd_thread_blocked` 3s, `no_new_present_loading` 15s, RAM floor).
    // Because it NEVER calls into D3D12/DXGI or acquires blocking mutexes, even a driver/DebugLayer
    // deadlock inside `Present` or `GetDeviceRemovedReason` cannot stop `TerminateProcess`.
    let _ = std::thread::Builder::new()
        .name("gta6-hard-watchdog".into())
        .spawn(move || {
            let start = *START_TIME.get_or_init(Instant::now);
            let tick = AtomicU32::new(0);
            let low_phys_streak = AtomicU32::new(0);
            let low_pf_streak = AtomicU32::new(0);
            let crit_pf_streak = AtomicU32::new(0);
            let mut prev_total_pf: u64 = 0;
            let mut last_pf_warn_ms: u64 = 0;
            let mut last_slow_log_frame: u64 = 0;
            let mut last_slow_log_ms: u64 = 0;
            loop {
                std::thread::sleep(Duration::from_millis(100));
                let now_ms = start.elapsed().as_millis() as u64;

                // 1. Hard duration cap: prefer handing off to the Present thread at a clean frame
                //    boundary (so cross-queue Wait/Signal pairs are never cut mid-frame), falling
                //    back to bounded direct teardown if Present is idle/loading/stalled > 1.5s.
                if let Some(lim) = max_secs {
                    if now_ms >= lim * 1000 {
                        WATCHDOG_EXITING.store(true, Ordering::SeqCst);
                        crate::osd::shutdown();
                        let pres_active = LAST_PRESENT_FRAME.load(Ordering::Acquire) > 0
                            && IN_PRESENT_SINCE_MS.load(Ordering::Acquire) == 0;
                        if pres_active {
                            request_frame_boundary_clean_exit(CLEAN_EXIT_WATCHDOG_MAX_SECONDS);
                            let handoff_deadline = Instant::now() + Duration::from_millis(1500);
                            while !is_clean_exit_claimed() && Instant::now() < handoff_deadline {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                        }
                        if try_claim_clean_exit() {
                            run_watchdog_max_seconds_clean_exit(lim, false);
                        } else {
                            // Claimed by Present thread (or WM_DESTROY / PROF_AUTO_EXIT); allow
                            // clean drain + flush to finish, with a hard 8s backstop.
                            std::thread::sleep(Duration::from_secs(8));
                            crate::timer_res::shutdown("WATCHDOG_MAX_SECONDS_BACKSTOP", false);
                            unsafe { TerminateProcess(GetCurrentProcess(), 0) };
                        }
                    }
                }

                // 2. Present & Loading progress watchdog:
                //    - Inside `Present` (including Frame #1): stalled >= present_wd_ms (3s) -> 0xDEAD6901 [COUNTS_TOWARD_CAP]
                //    - GPU watchdog thread blocked in driver: >= present_wd_ms (3s) -> 0xDEAD6902 [COUNTS_TOWARD_CAP]
                //    - Between Presents (`in_pres_ms == 0`, GPU fences healthy/advancing or CPU loading
                //      PSO/disk/decomp): relaxed to loading_wd_ms (15s) -> 0xDEAD6903 [NO_CAP_COUNT]
                //      (actual GPU fence stalls are killed at 3s by Thread 2 with 0xDEAD6900 [COUNTS_TOWARD_CAP])
                //    - Before Frame #1 starts: boot grace = max(loading_wd_ms, 15000ms) -> 0xDEAD6903 [NO_CAP_COUNT]
                if present_wd_ms > 0 || loading_wd_ms > 0 {
                    let last_f = LAST_PRESENT_FRAME.load(Ordering::Acquire);
                    let last_ms = LAST_PRESENT_MS.load(Ordering::Acquire);
                    let in_pres_ms = IN_PRESENT_SINCE_MS.load(Ordering::Acquire);
                    let gpu_hb = GPU_WD_HEARTBEAT_MS.load(Ordering::Acquire);
                    let fence_adv_ms = LAST_FENCE_ADVANCE_MS.load(Ordering::Acquire);

                    let hard_lim = present_wd_ms;
                    let load_lim = if loading_wd_ms > 0 { loading_wd_ms } else { present_wd_ms };
                    let pso_max_lim = loading_pso_max_ms();
                    let pso_busy_now = crate::pipeline::pso_compiling_count()
                        .saturating_add(crate::pipeline::fg_loading_plib_count())
                        .saturating_add(crate::pipeline::bg_pso_active_count())
                        .saturating_add(P0_PSO_WAITERS.load(Ordering::Acquire));
                    let pso_fg_n_now = PSO_FG_CALLS_SINCE_PRESENT.load(Ordering::Relaxed);
                    let pso_bg_n_now = BG_PSO_PROGRESS_SINCE_PRESENT.load(Ordering::Relaxed);
                    let pso_progress_n_now = pso_fg_n_now.saturating_add(pso_bg_n_now);
                    let last_pso_ms_now = LAST_PSO_FG_COMPLETE_MS
                        .load(Ordering::Acquire)
                        .max(LAST_BG_PSO_COMPLETE_MS.load(Ordering::Acquire));
                    let gpu_fences_all_ok = queue_registry()
                        .slots
                        .try_lock()
                        .map_or(true, |slots| {
                            slots.iter().all(|qq| {
                                let ds = qq.last_completed.load(Ordering::Relaxed);
                                let sb = qq.submitted.load(Ordering::Acquire);
                                let dty = qq.dirty_unflushed.load(Ordering::Acquire);
                                let qs0 = qq.stall_start_ms.load(Ordering::Relaxed);
                                !(queue_has_pending_work(ds, sb, dty)
                                    && qs0 > 0
                                    && now_ms.saturating_sub(qs0) >= 1_000)
                            })
                        });
                    let window_pause_reason =
                        crate::present::window_pause_reason().map(|r| r.as_str());
                    let last_pause_exit_ms = LAST_WINDOW_PAUSE_EXIT_MS.load(Ordering::Acquire);
                    let load_decision = if load_lim > 0 && last_f > 0 {
                        eval_loading_watchdog(
                            now_ms,
                            last_ms,
                            load_lim,
                            pso_max_lim,
                            pso_busy_now,
                            pso_progress_n_now,
                            last_pso_ms_now,
                            gpu_fences_all_ok,
                            window_pause_reason,
                            last_pause_exit_ms,
                        )
                    } else {
                        LoadingWatchdogDecision::Ok
                    };

                    // Periodic non-blocking slow-loading / active PSO compilation / window-paused notice
                    if in_pres_ms == 0
                        && last_f > 0
                        && hard_lim > 0
                        && load_lim > hard_lim
                    {
                        if let LoadingWatchdogDecision::WindowPaused {
                            reason: pause_reason,
                            elapsed_ms: pause_elapsed,
                        } = load_decision
                        {
                            if pause_elapsed >= hard_lim {
                                let need_log = last_slow_log_frame != last_f
                                    || now_ms.saturating_sub(last_slow_log_ms) >= 10_000;
                                if need_log {
                                    last_slow_log_frame = last_f;
                                    last_slow_log_ms = now_ms;
                                    log_fatal_nonblocking(&format!(
                                        "INFO [WATCHDOG-WINDOW-PAUSED]: frame #{last_f} loading watchdog paused ({pause_reason}, elapsed={pause_elapsed}ms, in_present=false, gpu_fences_ok=true)"
                                    ));
                                }
                            }
                        } else {
                            let effective_since =
                                now_ms.saturating_sub(last_ms.max(last_pause_exit_ms));
                            let is_pso_compiling_notice = matches!(
                                load_decision,
                                LoadingWatchdogDecision::CompilingShaders { .. }
                            ) || (effective_since >= hard_lim
                                && pso_busy_now > 0
                                && pso_progress_n_now > 0);
                            if effective_since >= hard_lim
                                && (effective_since < load_lim || is_pso_compiling_notice)
                            {
                                let need_log = last_slow_log_frame != last_f
                                    || now_ms.saturating_sub(last_slow_log_ms) >= 3_000;
                                if need_log {
                                    last_slow_log_frame = last_f;
                                    last_slow_log_ms = now_ms;
                                    let pso_busy = crate::pipeline::pso_compiling_count();
                                    let decomp_busy = CPU_DECOMP_ACTIVE.load(Ordering::Relaxed);
                                    let decomp_n = CPU_DECOMP_CALLS_SINCE_PRESENT.load(Ordering::Relaxed);
                                    let ds_n = DSTORAGE_IO_SINCE_PRESENT.load(Ordering::Relaxed);
                                    let ecl_n = EXEC_CL_SINCE_PRESENT.load(Ordering::Relaxed);
                                    let newt_n = NEW_TEX_SINCE_PRESENT.load(Ordering::Relaxed);
                                    let pso_fg_ms = PSO_FG_US_SINCE_PRESENT.load(Ordering::Relaxed) as f64 / 1000.0;
                                    let (hot_done, hot_queued) = crate::pipeline::create_bg_progress();
                                    let fadv_age = if fence_adv_ms > 0 {
                                        now_ms.saturating_sub(fence_adv_ms)
                                    } else {
                                        0
                                    };
                                    if is_pso_compiling_notice {
                                        let shown_n = pso_progress_n_now.saturating_add(hot_done);
                                        let title = if crate::overlay_is_zh_hans() {
                                            format!("Snap — 正在编译着色器 ({shown_n} 条)")
                                        } else {
                                            format!("Snap - Compiling shaders ({shown_n})")
                                        };
                                        crate::present::set_loading_title(Some(&title));
                                        let since_last_pso = if last_pso_ms_now > 0 {
                                            now_ms.saturating_sub(last_pso_ms_now)
                                        } else {
                                            effective_since
                                        };
                                        log_fatal_nonblocking(&format!(
                                            "INFO [WATCHDOG-PSO-COMPILE]: 正在编译着色器 ({shown_n} 条, frame #{last_f}, elapsed={effective_since}ms / pso_cap={pso_max_lim}ms, since_last_pso={since_last_pso}ms / {load_lim}ms, gpu_fences_ok={gpu_fences_all_ok}, pso_busy={pso_busy}, bg_pso_busy={}, pso_fg={pso_fg_n_now}/{pso_fg_ms:.0}ms, pso_bg={pso_bg_n_now}, hot_prewarm={hot_done}/{hot_queued})",
                                            crate::pipeline::bg_pso_active_count(),
                                        ));
                                    } else {
                                        log_fatal_nonblocking(&format!(
                                            "INFO [WATCHDOG-SLOW-LOAD]: frame #{last_f} slow loading {effective_since}ms / {load_lim}ms (in_present=false, gpu_fences_ok, fence_adv_age={fadv_age}ms, pso_busy={pso_busy}, bg_pso_busy={}, decomp_busy={decomp_busy}, since_pres=(ecl={ecl_n} new_tex={newt_n} decomp={decomp_n} dstorage={ds_n} pso_fg={pso_fg_n_now}/{pso_fg_ms:.0}ms pso_bg={pso_bg_n_now}))",
                                            crate::pipeline::bg_pso_active_count(),
                                        ));
                                    }
                                }
                            }
                        }
                    }

                    // Tuple: (reason, stalled_ms, limit_ms, exit_code, counts_toward_cap)
                    let gpu_wd_exiting = WATCHDOG_EXITING.load(Ordering::Acquire);
                    let gpu_hb_lim = if gpu_wd_exiting {
                        tdr_wait_ms().saturating_add(8_000)
                    } else {
                        hard_lim
                    };
                    let trip: Option<(&str, u64, u64, u32, bool)> = if hard_lim > 0
                        && !gpu_wd_exiting
                        && in_pres_ms > 0
                        && now_ms.saturating_sub(in_pres_ms) >= hard_lim
                    {
                        Some((
                            "inside_present",
                            now_ms.saturating_sub(in_pres_ms),
                            hard_lim,
                            0xDEAD_6901,
                            true,
                        ))
                    } else if hard_lim > 0
                        && gpu_hb > 0
                        && now_ms.saturating_sub(gpu_hb) >= gpu_hb_lim
                    {
                        Some((
                            "gpu_wd_thread_blocked",
                            now_ms.saturating_sub(gpu_hb),
                            gpu_hb_lim,
                            0xDEAD_6902,
                            true,
                        ))
                    } else if !gpu_wd_exiting
                        && matches!(load_decision, LoadingWatchdogDecision::Trip { .. })
                    {
                        if let LoadingWatchdogDecision::Trip {
                            reason,
                            stalled_ms,
                            limit_ms,
                        } = load_decision
                        {
                            Some((reason, stalled_ms, limit_ms, 0xDEAD_6903, false))
                        } else {
                            None
                        }
                    } else if load_lim > 0
                        && !gpu_wd_exiting
                        && last_f == 0
                        && in_pres_ms == 0
                        && !(gpu_fences_all_ok && window_pause_reason.is_some())
                        && now_ms.saturating_sub(last_pause_exit_ms) >= load_lim.max(15_000)
                    {
                        Some((
                            "boot_before_frame1",
                            now_ms.saturating_sub(last_pause_exit_ms),
                            load_lim.max(15_000),
                            0xDEAD_6903,
                            false,
                        ))
                    } else {
                        None
                    };

                    if let Some((reason, stalled, lim_ms, exit_code, counts_cap)) = trip {
                        freeze_submissions_for_clean_exit();
                        // Read ONLY cached atomics (ZERO COM calls!) so driver locks cannot stall termination.
                        let mut summary = String::new();
                        let mut q_snaps: Vec<(usize, String, u64, u64, u64, usize)> = Vec::new();
                        if let Some(slots) = queue_registry().slots.try_lock() {
                            for (j, qq) in slots.iter().enumerate() {
                                let ds = qq.last_completed.load(Ordering::Relaxed);
                                let sb = qq.submitted.load(Ordering::Acquire);
                                let dty = qq.dirty_unflushed.load(Ordering::Acquire);
                                let qs0 = qq.stall_start_ms.load(Ordering::Relaxed);
                                let qst = if queue_has_pending_work(ds, sb, dty) && qs0 > 0 {
                                    now_ms.saturating_sub(qs0)
                                } else {
                                    0
                                };
                                let sb_eff = if dty { sb.saturating_add(1) } else { sb };
                                q_snaps.push((j, qq.name.clone(), ds, ds, sb_eff, qq.fence.as_raw() as usize));
                                summary.push_str(&format!(
                                    " q[{j}]={}({ds}/{sb}{},{qst}ms)",
                                    qq.name,
                                    if dty { "+dirty" } else { "" }
                                ));
                            }
                        }
                        let wv_w = crate::cmdlist::WV_FENCE_WAITS.load(Ordering::Relaxed);
                        let wv_s = crate::cmdlist::WV_FENCE_SIGNALS.load(Ordering::Relaxed);
                        let pso_busy = crate::pipeline::pso_compiling_count();
                        let decomp_busy = CPU_DECOMP_ACTIVE.load(Ordering::Relaxed);
                        let decomp_n = CPU_DECOMP_CALLS_SINCE_PRESENT.load(Ordering::Relaxed);
                        let ds_n = DSTORAGE_IO_SINCE_PRESENT.load(Ordering::Relaxed);
                        let ecl_n = EXEC_CL_SINCE_PRESENT.load(Ordering::Relaxed);
                        let newt_n = NEW_TEX_SINCE_PRESENT.load(Ordering::Relaxed);
                        let b0_fl = BIG0_FLUSHES_SINCE_PRESENT.load(Ordering::Relaxed);
                        let b0_mb = BIG0_BYTES_SINCE_PRESENT.load(Ordering::Relaxed) as f64
                            / (1024.0 * 1024.0);
                        let pso_fg_n = PSO_FG_CALLS_SINCE_PRESENT.load(Ordering::Relaxed);
                        let pso_fg_ms = PSO_FG_US_SINCE_PRESENT.load(Ordering::Relaxed) as f64 / 1000.0;
                        let cap_tag = if counts_cap {
                            "COUNTS_TOWARD_CAP"
                        } else {
                            "NO_CAP_COUNT"
                        };
                        let kind_hdr = if reason == "inside_present" {
                            "FATAL INSIDE-PRESENT WATCHDOG"
                        } else if reason == "gpu_wd_thread_blocked" {
                            "FATAL GPU WATCHDOG THREAD BLOCKED"
                        } else {
                            "FATAL LOADING/NO-PRESENT WATCHDOG"
                        };
                        let fg_tot = crate::pipeline::fg_fresh_pso_summary();
                        log_fatal_nonblocking(&format!(
                            "{kind_hdr} [{cap_tag}] ({reason}): stalled for {stalled}ms >= {lim_ms}ms (exit={exit_code:#010x}, last_frame={last_f}, in_present_since={in_pres_ms}ms, gpu_hb_age={}ms, fence_adv_age={}ms, pso_busy={pso_busy}, decomp_busy={decomp_busy}, wv=({wv_w}w/{wv_s}s), since_pres=(ecl={ecl_n} new_tex={newt_n} decomp={decomp_n} dstorage={ds_n} big0={b0_fl}fl/{b0_mb:.1}M pso_fg={pso_fg_n}/{pso_fg_ms:.0}ms), {fg_tot}) | queues:{summary} — freezing submissions & terminating process!",
                            if gpu_hb > 0 { now_ms.saturating_sub(gpu_hb) } else { 0 },
                            if fence_adv_ms > 0 { now_ms.saturating_sub(fence_adv_ms) } else { 0 },
                        ));
                        crate::pipeline::log_pso_cache_audit(reason);
                        if counts_cap {
                            crate::sync_ring::dump_on_watchdog(reason, &q_snaps, false);
                            crate::diag_hang::dump_on_device_removed();
                        }
                        if !counts_cap {
                            let reason_static: &'static str = reason;
                            let (tx_p, rx_p) = std::sync::mpsc::channel();
                            let _ = std::thread::Builder::new()
                                .name("gta6-wd-prof-flush".into())
                                .spawn(move || {
                                    crate::profile::flush_report_on_exit(reason_static);
                                    let _ = tx_p.send(());
                                });
                            let prof_flushed = rx_p.recv_timeout(Duration::from_millis(1500)).is_ok();
                            let flushed =
                                crate::pipeline::flush_disk_cache_bounded(Duration::from_secs(2));
                            log_fatal_nonblocking(&format!(
                                "WATCHDOG [NO_CAP_COUNT]: pre-exit flushes profile={prof_flushed} pso_disk={flushed}"
                            ));
                        }
                        crate::diag_hair_tick::flush_on_watchdog_abort(&format!(
                            "hard_watchdog:{reason} stalled={stalled}ms exit={exit_code:#010x}"
                        ));
                        crate::blackbox::capture_exit_scene(
                            &format!("hard_watchdog:{reason} stalled={stalled}ms"),
                            exit_code,
                            false,
                            std::ptr::null_mut(),
                        );
                        crate::timer_res::shutdown("hard_watchdog", false);
                        unsafe { TerminateProcess(GetCurrentProcess(), exit_code) };
                        return;
                    }
                }

                // 3. Host OOM & 90% Job-limit check (every 500 ms)
                if tick.fetch_add(1, Ordering::Relaxed) % 5 == 0 {
                    let (_ws_b, _pws_b, cm_b, _pcm_b) = process_memory_bytes();
                    let cur_f = LAST_PRESENT_FRAME.load(Ordering::Relaxed);
                    let t_anc = crate::present::secs_since_world_anchor().unwrap_or(-1.0);
                    crate::mem_stats::check_limit_90pct(cm_b, cur_f, t_anc);

                    let mut ms: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
                    ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
                    if unsafe { GlobalMemoryStatusEx(&mut ms) } != 0 {
                        let explicit_trip = explicit_min_free_ram_bytes()
                            .is_some_and(|floor| ms.ullAvailPhys < floor);
                        let (next_pf_low, next_pf_crit, pf_trip) = eval_pagefile_emergency(
                            ms.ullAvailPhys,
                            ms.ullAvailPageFile,
                            ms.ullTotalPageFile,
                            prev_total_pf,
                            low_pf_streak.load(Ordering::Relaxed),
                            crit_pf_streak.load(Ordering::Relaxed),
                        );
                        if ms.ullTotalPageFile > 0 {
                            prev_total_pf = ms.ullTotalPageFile;
                        }
                        low_pf_streak.store(next_pf_low, Ordering::Relaxed);
                        crit_pf_streak.store(next_pf_crit, Ordering::Relaxed);
                        if ms.ullTotalPageFile > 0
                            && ms.ullAvailPageFile < TIGHT_PAGEFILE_WARN_BYTES
                            && (last_pf_warn_ms == 0
                                || now_ms.saturating_sub(last_pf_warn_ms) >= 10_000)
                        {
                            last_pf_warn_ms = now_ms.max(1);
                            let floor_desc = if ms.ullAvailPhys >= AMPLE_PHYS_FOR_PAGEFILE_BYTES {
                                "<128 MiB x 4.0s or <64 MiB x 1.5s (ample phys)"
                            } else {
                                "<512 MiB x 4.0s or <256 MiB x 1.5s (tight phys)"
                            };
                            log_line(&format!(
                                "WARN: host commit headroom tight: AvailPageFile={:.2}/{:.2} GiB AvailPhys={:.2} GiB pf_streak=({next_pf_low}/{next_pf_crit}) — waiting for Windows pagefile expansion / native trim (hard floor: {floor_desc})",
                                ms.ullAvailPageFile as f64 / (1024.0 * 1024.0 * 1024.0),
                                ms.ullTotalPageFile as f64 / (1024.0 * 1024.0 * 1024.0),
                                ms.ullAvailPhys as f64 / (1024.0 * 1024.0 * 1024.0),
                            ));
                        }
                        let prev_streak = low_phys_streak.load(Ordering::Relaxed);
                        let (next_streak, phys_trip) = eval_phys_ram_emergency(
                            ms.ullAvailPhys,
                            ms.ullAvailPageFile,
                            prev_streak,
                        );
                        low_phys_streak.store(next_streak, Ordering::Relaxed);
                        if explicit_trip || pf_trip || phys_trip {
                            freeze_submissions_for_clean_exit();
                            release_oom_ballast();
                            let _ = crate::pipeline::flush_disk_cache_bounded_ram_safe(Duration::from_millis(250));
                            let (ws, pws, cm, pcm) = process_memory_mib();
                            log_fatal_nonblocking(&format!(
                                "FATAL RAM BREAKER [NO_CAP_COUNT]: AvailPhys={:.2} GiB AvailPageFile={:.2}/{:.2} GiB phys_streak={next_streak} pf_streak=({next_pf_low}/{next_pf_crit}) (ws={ws:.1}M peak_ws={pws:.1}M commit={cm:.1}M peak_commit={pcm:.1}M) — terminating",
                                ms.ullAvailPhys as f64 / (1024.0 * 1024.0 * 1024.0),
                                ms.ullAvailPageFile as f64 / (1024.0 * 1024.0 * 1024.0),
                                ms.ullTotalPageFile as f64 / (1024.0 * 1024.0 * 1024.0),
                            ));
                            crate::diag_hair_tick::flush_on_watchdog_abort("host_ram_breaker exit=0xdead0001");
                            crate::blackbox::capture_exit_scene(
                                "host_ram_breaker",
                                0xDEAD_0001,
                                false,
                                std::ptr::null_mut(),
                            );
                            crate::timer_res::shutdown("host_ram_breaker", false);
                            unsafe { TerminateProcess(GetCurrentProcess(), 0xDEAD_0001) };
                        }
                    }
                }
            }
        });

    // Thread 2: D3D12 GPU fence & DeviceRemoved watchdog (monitored by Thread 1 via GPU_WD_HEARTBEAT_MS).
    let _ = std::thread::Builder::new()
        .name("gta6-gpu-watchdog".into())
        .spawn(move || {
            let start = *START_TIME.get_or_init(Instant::now);
            loop {
                std::thread::sleep(Duration::from_millis(100));
                let now_ms = start.elapsed().as_millis() as u64;
                GPU_WD_HEARTBEAT_MS.store(now_ms.max(1), Ordering::Release);

                let exiting = WATCHDOG_EXITING.load(Ordering::Acquire);
                if exiting {
                    // Process is already exiting (unhandled SEH teardown, clean exit, or another
                    // breaker has frozen submissions): keep heartbeat fresh and never overwrite
                    // the real exit code with a secondary `0xDEAD6900` GPU fence breaker.
                    continue;
                }

                // 1. DeviceRemoved fast poll (every 100 ms) + RetireRing fence drain
                // Only run once `REGISTERED_DEVICE` is published by `init_native_gpu` so the
                // watchdog thread NEVER initiates `D3D12CreateDevice` on early RPF9 mount logs!
                if let Some(dev) = REGISTERED_DEVICE.get() {
                    if let Err(e) = unsafe { dev.0.GetDeviceRemovedReason() } {
                        trip_device_removed(e.code().0, "GetDeviceRemovedReason");
                    }
                    crate::retire::drain();
                }

                // 2. Per-queue GPU Fence progress watchdog (includes deferred `dirty_unflushed` batches
                //    so a hang on `Q_DIRECT_0` with no active waiter still trips within `watchdog_ms`).
                if gpu_watchdog_should_poll_fences(watchdog_ms, exiting) {
                    let mut flush_candidates: Vec<(u32, ID3D12CommandQueue)> = Vec::new();
                    let slots = queue_registry().slots.lock();
                    for (idx, q) in slots.iter().enumerate() {
                        let sub = q.submitted.load(Ordering::Acquire);
                        let dirty = q.dirty_unflushed.load(Ordering::Acquire);
                        if sub == 0 && !dirty {
                            continue;
                        }
                        let done = unsafe { q.fence.GetCompletedValue() };
                        if done == u64::MAX {
                            drop(slots);
                            trip_device_removed(0x887A_0006u32 as i32, "Fence::GetCompletedValue==MAX");
                            return;
                        }
                        let prev = q.last_completed.load(Ordering::Relaxed);
                        if done > prev {
                            LAST_FENCE_ADVANCE_MS.store(now_ms.max(1), Ordering::Release);
                        }
                        let eff_sub = if dirty { sub.saturating_add(1) } else { sub };
                        if !queue_has_pending_work(done, sub, dirty) {
                            q.last_completed.store(done, Ordering::Relaxed);
                            q.stall_start_ms.store(0, Ordering::Relaxed);
                        } else if done > prev {
                            q.last_completed.store(done, Ordering::Relaxed);
                            q.stall_start_ms.store(now_ms, Ordering::Relaxed);
                        } else {
                            let s0 = q.stall_start_ms.load(Ordering::Relaxed);
                            let s0 = if s0 == 0 {
                                let d0 = if dirty {
                                    q.dirty_since_ms.load(Ordering::Acquire)
                                } else {
                                    0
                                };
                                let init_s0 = if d0 > 0 { d0 } else { now_ms.max(1) };
                                q.stall_start_ms.store(init_s0, Ordering::Relaxed);
                                init_s0
                            } else {
                                s0
                            };
                            let stalled = now_ms.saturating_sub(s0);
                            // If deferred work has gone >= 500 ms without a Present Signal, try to
                            // non-blockingly queue a real Signal so GPU progress can be observed.
                            if dirty && stalled >= 500 && stalled < watchdog_ms {
                                flush_candidates.push((idx as u32, q.queue.clone()));
                            }
                            if stalled >= watchdog_ms {
                                freeze_submissions_for_clean_exit();
                                WATCHDOG_EXITING.store(true, Ordering::SeqCst);
                                let mut summary = String::new();
                                let mut q_snaps: Vec<(usize, String, u64, u64, u64, usize)> = Vec::new();
                                for (j, qq) in slots.iter().enumerate() {
                                    let ds = unsafe { qq.fence.GetCompletedValue() };
                                    let last_ds = qq.last_completed.load(Ordering::Relaxed);
                                    let sb = qq.submitted.load(Ordering::Acquire);
                                    let dty = qq.dirty_unflushed.load(Ordering::Acquire);
                                    let qs0 = qq.stall_start_ms.load(Ordering::Relaxed);
                                    let qst = if queue_has_pending_work(ds, sb, dty) && qs0 > 0 {
                                        now_ms.saturating_sub(qs0)
                                    } else {
                                        0
                                    };
                                    let sb_eff = if dty { sb.saturating_add(1) } else { sb };
                                    q_snaps.push((j, qq.name.clone(), ds, last_ds, sb_eff, qq.fence.as_raw() as usize));
                                    summary.push_str(&format!(
                                        " q[{j}]={}({ds}/{sb}{},{qst}ms)",
                                        qq.name,
                                        if dty { "+dirty" } else { "" }
                                    ));
                                }
                                let wv_w = crate::cmdlist::WV_FENCE_WAITS.load(Ordering::Relaxed);
                                let wv_s = crate::cmdlist::WV_FENCE_SIGNALS.load(Ordering::Relaxed);
                                let (ep_done, ep_cur) = crate::cmdlist::diag_upload_epoch_state();
                                let pso_busy = crate::pipeline::pso_compiling_count();
                                let mut rem_hr = REGISTERED_DEVICE
                                    .get()
                                    .and_then(|d| unsafe { d.0.GetDeviceRemovedReason() }.err())
                                    .map_or(0, |e| e.code().0);
                                let q_name = q.name.clone();
                                let stalled_fence = q.fence.clone();
                                drop(slots);
                                log_fatal_nonblocking(&format!(
                                    "FATAL GPU HANG WATCHDOG [COUNTS_TOWARD_CAP]: queue[{idx}] '{q_name}' fence stalled for {stalled}ms >= {watchdog_ms}ms (exit=0xdead6900, done={done}, submitted={eff_sub}, dirty={dirty}, dev_removed={rem_hr:#010x}, pso_busy={pso_busy}, wv=({wv_w}w/{wv_s}s), up_ep=({ep_done}/{ep_cur})) | queues:{summary} — freezing submissions & collecting diagnostics!"
                                ));
                                crate::sync_ring::dump_on_watchdog("gpu_fence_stall", &q_snaps, true);
                                crate::diag_hang::dump_on_device_removed();
                                crate::diag_hair_tick::flush_on_watchdog_abort(&format!(
                                    "gpu_fence_stall:{q_name} stalled={stalled}ms exit=0xdead6900"
                                ));

                                // Poll GetDeviceRemovedReason briefly (submissions remain frozen) so Windows
                                // WDDM TDR can land DeviceRemoved and we can export DRED breadcrumbs & page fault.
                                let wait_lim = tdr_wait_ms();
                                if rem_hr == 0 && wait_lim > 0 {
                                    if let Some(dev) = REGISTERED_DEVICE.get() {
                                        log_fatal_nonblocking(&format!(
                                            "WATCHDOG_TDR_WAIT: dev_removed=0 at stall trigger; polling GetDeviceRemovedReason() for up to {wait_lim}ms (submissions frozen)..."
                                        ));
                                        let t_poll = Instant::now();
                                        let mut advanced_after_freeze = false;
                                        while t_poll.elapsed().as_millis() < wait_lim as u128 {
                                            std::thread::sleep(Duration::from_millis(100));
                                            GPU_WD_HEARTBEAT_MS.store(
                                                start.elapsed().as_millis().max(1) as u64,
                                                Ordering::Release,
                                            );
                                            if let Err(e) = unsafe { dev.0.GetDeviceRemovedReason() } {
                                                rem_hr = e.code().0;
                                                log_fatal_nonblocking(&format!(
                                                    "WATCHDOG_TDR_LANDED: DeviceRemoved hr={rem_hr:#010x} after +{}ms",
                                                    t_poll.elapsed().as_millis()
                                                ));
                                                break;
                                            }
                                            let cur_done = unsafe { stalled_fence.GetCompletedValue() };
                                            if cur_done == u64::MAX {
                                                rem_hr = 0x887A_0006u32 as i32;
                                                log_fatal_nonblocking(&format!(
                                                    "WATCHDOG_TDR_LANDED: Fence==MAX (hr={rem_hr:#010x}) after +{}ms",
                                                    t_poll.elapsed().as_millis()
                                                ));
                                                break;
                                            }
                                            if cur_done > done {
                                                advanced_after_freeze = true;
                                                log_fatal_nonblocking(&format!(
                                                    "WATCHDOG_TDR_WAIT: stalled queue '{q_name}' fence advanced ({done} -> {cur_done}/{sub}) after +{}ms while frozen (slow GPU work, not infinite hang)",
                                                    t_poll.elapsed().as_millis()
                                                ));
                                                if cur_done >= sub {
                                                    break;
                                                }
                                            }
                                        }
                                        if rem_hr == 0 && !advanced_after_freeze {
                                            log_fatal_nonblocking(&format!(
                                                "WATCHDOG_TDR_WAIT: dev_removed still 0x0 after {wait_lim}ms (no WDDM TDR observed — GPU may be waiting on fence/external event or TdrDelay > {:.1}s)",
                                                (watchdog_ms + wait_lim) as f64 / 1000.0
                                            ));
                                        }
                                    }
                                }

                                if rem_hr != 0 {
                                    if let Some(dev) = REGISTERED_DEVICE.get() {
                                        dump_dred_full(&dev.0);
                                    }
                                    // Re-read WBI buffer after TDR landed in case final markers flushed before reset.
                                    crate::diag_hang::dump_on_device_removed();
                                }

                                GPU_WD_HEARTBEAT_MS.store(
                                    start.elapsed().as_millis().max(1) as u64,
                                    Ordering::Release,
                                );
                                crate::blackbox::capture_exit_scene(
                                    &format!("gpu_fence_stall:{q_name} stalled={stalled}ms"),
                                    0xDEAD_6900,
                                    true,
                                    std::ptr::null_mut(),
                                );
                                GPU_WD_HEARTBEAT_MS.store(
                                    start.elapsed().as_millis().max(1) as u64,
                                    Ordering::Release,
                                );
                                crate::timer_res::shutdown("gpu_fence_stall", false);
                                unsafe { TerminateProcess(GetCurrentProcess(), 0xDEAD_6900) };
                                return;
                            }
                        }
                    }
                    drop(slots);
                    if !flush_candidates.is_empty() {
                        if let Some(g) = crate::device::gpu() {
                            for (slot_id, nq) in flush_candidates {
                                if let Some(_ql) = g.try_lock_queue(&nq) {
                                    let _ = flush_deferred_queue_execute_if_dirty(slot_id);
                                }
                            }
                        }
                    }
                }
            }
        });
}

fn prewarm_stall_timeout_ms() -> u64 {
    std::env::var("GTA6_PREWARM_STALL_SEC")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|s| s.saturating_mul(1000))
        .unwrap_or(300_000) // 5 minutes without a single PSO/phase completing
}

fn prewarm_wall_timeout_ms() -> u64 {
    std::env::var("GTA6_PREWARM_TIMEOUT_SEC")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|s| s.saturating_mul(1000))
        .unwrap_or(7_200_000) // 2 hours overall wall cap
}

fn spawn_prewarm_watchdog() {
    let stall_lim = prewarm_stall_timeout_ms();
    let wall_lim = prewarm_wall_timeout_ms();
    let explicit_floor = explicit_min_free_ram_bytes();
    touch_prewarm_heartbeat();
    let _ = std::thread::Builder::new()
        .name("gta6-prewarm-watchdog".into())
        .spawn(move || {
            let start = *START_TIME.get_or_init(Instant::now);
            let mut low_phys_streak = 0u32;
            let mut low_pf_streak = 0u32;
            let mut crit_pf_streak = 0u32;
            let mut prev_total_pf = 0u64;
            loop {
                std::thread::sleep(Duration::from_millis(500));
                if WATCHDOG_EXITING.load(Ordering::Acquire) {
                    return;
                }
                let now_ms = start.elapsed().as_millis() as u64;

                // 1. DeviceRemoved check once prewarm device is registered (scoped mutex so prewarm
                //    teardown releases the last ID3D12Device reference cleanly).
                if let Some(dev_clone) = PREWARM_REGISTERED_DEVICE.lock().as_ref().map(|d| d.0.clone()) {
                    if let Err(e) = unsafe { dev_clone.GetDeviceRemovedReason() } {
                        trip_device_removed(e.code().0, "PrewarmGetDeviceRemovedReason");
                    }
                }

                // 2. Host commit / emergency RAM floor check (pagefile-aware emergency threshold).
                let mut ms: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
                ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
                if unsafe { GlobalMemoryStatusEx(&mut ms) } != 0 {
                    let (next_pf_low, next_pf_crit, pf_trip) = eval_pagefile_emergency(
                        ms.ullAvailPhys,
                        ms.ullAvailPageFile,
                        ms.ullTotalPageFile,
                        prev_total_pf,
                        low_pf_streak,
                        crit_pf_streak,
                    );
                    if ms.ullTotalPageFile > 0 {
                        prev_total_pf = ms.ullTotalPageFile;
                    }
                    low_pf_streak = next_pf_low;
                    crit_pf_streak = next_pf_crit;
                    let explicit_trip = explicit_floor.is_some_and(|f| ms.ullAvailPhys < f);
                    let (next_streak, phys_trip) = eval_phys_ram_emergency(
                        ms.ullAvailPhys,
                        ms.ullAvailPageFile,
                        low_phys_streak,
                    );
                    low_phys_streak = next_streak;
                    if pf_trip || explicit_trip || phys_trip {
                        WATCHDOG_EXITING.store(true, Ordering::SeqCst);
                        release_oom_ballast();
                        let (ws, pws, cm, pcm) = process_memory_mib();
                        log_fatal_nonblocking(&format!(
                            "FATAL PREWARM RAM BREAKER [NO_CAP_COUNT]: AvailPhys={:.2} GiB AvailPageFile={:.2}/{:.2} GiB phys_streak={low_phys_streak} pf_streak=({low_pf_streak}/{crit_pf_streak}) (ws={ws:.1}M peak_ws={pws:.1}M commit={cm:.1}M peak_commit={pcm:.1}M) — terminating prewarm",
                            ms.ullAvailPhys as f64 / (1024.0 * 1024.0 * 1024.0),
                            ms.ullAvailPageFile as f64 / (1024.0 * 1024.0 * 1024.0),
                            ms.ullTotalPageFile as f64 / (1024.0 * 1024.0 * 1024.0),
                        ));
                        crate::blackbox::capture_exit_scene(
                            "prewarm_ram_breaker",
                            0xDEAD_0001,
                            false,
                            std::ptr::null_mut(),
                        );
                        crate::timer_res::shutdown("prewarm_ram_breaker", false);
                        unsafe { TerminateProcess(GetCurrentProcess(), 0xDEAD_0001) };
                        return;
                    }
                }

                // 3. Dedicated prewarm progress-stall & overall wall timeout (never 15 s loading WD).
                let last_hb = PREWARM_HEARTBEAT_MS.load(Ordering::Acquire);
                let stalled = now_ms.saturating_sub(last_hb);
                if stall_lim > 0 && stalled >= stall_lim {
                    WATCHDOG_EXITING.store(true, Ordering::SeqCst);
                    log_fatal_nonblocking(&format!(
                        "FATAL PREWARM WATCHDOG [STALL]: no prewarm progress for {stalled}ms >= {stall_lim}ms (exit=0xdead6910)"
                    ));
                    crate::blackbox::capture_exit_scene(
                        &format!("prewarm_stall stalled={stalled}ms"),
                        0xDEAD_6910,
                        false,
                        std::ptr::null_mut(),
                    );
                    crate::timer_res::shutdown("prewarm_stall", false);
                    unsafe { TerminateProcess(GetCurrentProcess(), 0xDEAD_6910) };
                    return;
                }
                if wall_lim > 0 && now_ms >= wall_lim {
                    WATCHDOG_EXITING.store(true, Ordering::SeqCst);
                    log_fatal_nonblocking(&format!(
                        "FATAL PREWARM WATCHDOG [TIMEOUT]: prewarm exceeded wall limit {wall_lim}ms (exit=0xdead6911)"
                    ));
                    crate::blackbox::capture_exit_scene(
                        &format!("prewarm_timeout elapsed={now_ms}ms"),
                        0xDEAD_6911,
                        false,
                        std::ptr::null_mut(),
                    );
                    crate::timer_res::shutdown("prewarm_timeout", false);
                    unsafe { TerminateProcess(GetCurrentProcess(), 0xDEAD_6911) };
                    return;
                }
            }
        });
}

/// Benign C++ / debugger / RPC / thread-name / OutputDebugString / WinRT exceptions
/// that must be ignored before consuming the one-shot fatal BlackBox/minidump slot
/// (mirrors `runtime/platform/src/pc_platform.rs::diagnostic_crash_handler`).
#[inline]
pub(crate) fn is_benign_seh_code(code: u32) -> bool {
    matches!(
        code,
        0xE06D_7363
            | 0x406D_1388
            | 0x0000_06BA
            | 0x4001_0006
            | 0x4001_000A
            | 0x4008_0201
            | 0x4008_0202
    )
}

/// Unhandled SEH filter registered exclusively by `early_init_prewarm()` (`--prewarm-pso` /
/// `--prewarm-selfcheck`), where `gta6_pc_early_init()` in `snap_platform.dll` is intentionally
/// bypassed. Routes fatal driver/compiler crashes (e.g. `0xC0000005` inside `amdxc64.dll`) into
/// `handle_platform_blackbox_capture(1, ...)` so `blackbox_exit-*.txt` (with active shader
/// `ScopedThreadOp` + faulting module+RVA + all thread stacks) and `crash-*.dmp` are always
/// written before process exit. Log/forensics-only: always returns `0` (`EXCEPTION_CONTINUE_SEARCH`).
unsafe extern "system" fn prewarm_unhandled_exception_filter(
    info: *mut EXCEPTION_POINTERS,
) -> i32 {
    if info.is_null() {
        return 0;
    }
    unsafe {
        let rec = (*info).ExceptionRecord;
        let ctx = (*info).ContextRecord;
        if rec.is_null() || ctx.is_null() {
            return 0;
        }
        let code = (*rec).ExceptionCode as u32;
        if is_benign_seh_code(code) {
            return 0;
        }
        let captured = handle_platform_blackbox_capture(1, code, info.cast()) != 0;
        if !captured {
            minidump::capture(info.cast(), log_fatal_nonblocking);
        }
        let tid = GetCurrentThreadId();
        let rip = (*ctx).Rip;
        let access_info = if code == 0xC000_0005 && (*rec).NumberParameters >= 2 {
            let rw = match (*rec).ExceptionInformation[0] {
                0 => "READ",
                1 => "WRITE",
                8 => "EXEC",
                _ => "ACCESS",
            };
            format!(" ({rw} addr={:#x})", (*rec).ExceptionInformation[1])
        } else {
            String::new()
        };
        log_fatal_nonblocking(&format!(
            "PREWARM CRASH EXCEPTION tid={tid} code={code:#010x} RIP={rip:#018x}{access_info} blackbox={captured}"
        ));
    }
    0 // EXCEPTION_CONTINUE_SEARCH (diagnostic-only — zero interception, zero recovery)
}

/// Clean early initialization exclusively for `snap.exe --prewarm-pso`:
/// - Writes native backend logs to `build/snap_native_prewarm.log` (never overwrites gameplay `snap_native.log`).
/// - Installs panic hook, BlackBox dumper thread, unhandled SEH BlackBox/minidump filter, Job Object cap, and dedicated prewarm watchdog.
/// - Does NOT spawn the 15 s game-loading `no_new_present_loading` or 3 s Present watchdogs.
pub fn early_init_prewarm() {
    if EARLY_INIT_DONE.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = START_TIME.set(Instant::now());
    let bdir = build_dir();
    let _ = std::fs::create_dir_all(&bdir);
    let log_name = native_log_file_name();
    if let Ok(f) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(bdir.join(log_name))
    {
        let _ = LOG_FILE.set(Mutex::new(f));
    }
    install_native_panic_hook();
    crate::blackbox::init_dumper_thread();
    // Default ON unless explicitly disabled with `GTA6_CRASH_LOG=0`, matching `gta6_pc_early_init`.
    let crash_log_on = !std::env::var("GTA6_CRASH_LOG").is_ok_and(|v| v.trim() == "0");
    if crash_log_on {
        unsafe { SetUnhandledExceptionFilter(Some(prewarm_unhandled_exception_filter)) };
    }
    let adapter_label = if warp_forced_by_file() {
        "WARP(forced)"
    } else if adapter_is_warp() {
        "WARP"
    } else {
        "HARDWARE"
    };
    let mode_tag = if crate::blackbox::is_selfcheck_mode() {
        "SELFCHECK_MODE"
    } else {
        "PREWARM_MODE"
    };
    log_line(&format!(
        "=== snap Native Windows D3D12 Backend (snap_native.dll) [{mode_tag}] | adapter={adapter_label} | panic_hook=ON | crash_log={} ===",
        if crash_log_on { "ON (unhandled-only)" } else { "OFF" }
    ));
    log_line(&format!(
        "PrewarmConfig: adapter={adapter_label} debug={} gbv={} stall_s={} wall_s={} timer_res_ms={} blackbox={} minidump={} seh_blackbox={}",
        debug_layer_enabled(),
        gbv_enabled(),
        prewarm_stall_timeout_ms() / 1000,
        prewarm_wall_timeout_ms() / 1000,
        crate::timer_res::requested_period_ms(),
        crate::blackbox::enabled(),
        minidump_enabled(),
        crash_log_on,
    ));
    crate::timer_res::init("prewarm");
    attach_job_object();
    spawn_prewarm_watchdog();
}

pub fn early_init() {
    if EARLY_INIT_DONE.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = START_TIME.set(Instant::now());
    let bdir = build_dir();
    let _ = std::fs::create_dir_all(&bdir);
    if let Ok(f) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(bdir.join("snap_native.log"))
    {
        let _ = LOG_FILE.set(Mutex::new(f));
    }
    install_native_panic_hook();
    crate::blackbox::init_dumper_thread();
    let adapter_label = if warp_forced_by_file() {
        "WARP(forced)"
    } else if adapter_is_warp() {
        "WARP"
    } else {
        "HARDWARE"
    };
    log_line(&format!(
        "=== snap Native Windows D3D12 Backend (snap_native.dll) | adapter={adapter_label} | panic_hook=ON ==="
    ));
    log_line(&format!("Config: {}", format_effective_config()));
    crate::timer_res::init("game");
    attach_job_object();
    if std::env::var("GTA6_DIAG_TEST_PANIC").is_ok_and(|v| v.trim() == "native") {
        let _ = std::panic::catch_unwind(|| {
            panic!("GTA6_DIAG_TEST_PANIC triggered in gta6_native");
        });
    }
    if diag_test_oom_frame() == 0 {
        let oom_mb = diag_test_oom_mb();
        if oom_mb > 0 {
            log_line(&format!(
                "DIAG: GTA6_DIAG_TEST_OOM_MB={oom_mb} -> sleeping 25ms for IOCP readiness, then allocating {oom_mb} MiB Vec to test JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT"
            ));
            std::thread::sleep(Duration::from_millis(25));
            let v: Vec<u8> = Vec::with_capacity(oom_mb.saturating_mul(1024 * 1024));
            std::hint::black_box(v);
        }
    }
    spawn_watchdog_thread();
}

#[cfg(test)]
mod tests {
    use super::{
        LoadingWatchdogDecision, eval_loading_watchdog, eval_pagefile_emergency,
        eval_phys_ram_emergency,
        note_pso_fg_compile, pso_fg_since_present_snapshot, queue_has_pending_work,
    };

    #[test]
    fn deferred_dirty_queue_counts_as_pending_work() {
        assert!(!queue_has_pending_work(0, 0, false));
        assert!(queue_has_pending_work(0, 0, true));
        assert!(!queue_has_pending_work(42, 42, false));
        assert!(queue_has_pending_work(42, 42, true));
        assert!(queue_has_pending_work(41, 42, false));
        assert!(queue_has_pending_work(41, 42, true));
    }

    #[test]
    fn note_pso_fg_compile_updates_since_present_snapshot() {
        let (c0, u0) = pso_fg_since_present_snapshot();
        note_pso_fg_compile(12_345);
        let (c1, u1) = pso_fg_since_present_snapshot();
        assert!(c1 >= c0 + 1);
        assert!(u1 >= u0 + 12_345);
    }

    #[test]
    fn loading_watchdog_extends_only_with_active_pso_progress_and_respects_cap() {
        // 1. Under 15s -> Ok regardless of PSO state.
        assert_eq!(
            eval_loading_watchdog(20_000, 10_000, 15_000, 180_000, 0, 0, 0, true, None, 0),
            LoadingWatchdogDecision::Ok
        );
        // 2. Over 15s with NO PSO progress -> trips standard 15s loading watchdog.
        assert_eq!(
            eval_loading_watchdog(25_000, 10_000, 15_000, 180_000, 0, 0, 0, true, None, 0),
            LoadingWatchdogDecision::Trip {
                reason: "no_new_present_loading",
                stalled_ms: 15_000,
                limit_ms: 15_000,
            }
        );
        // 3. Over 15s with active advancing PSOs (last finished 500ms ago) and healthy GPU fences -> CompilingShaders.
        assert_eq!(
            eval_loading_watchdog(55_000, 10_000, 15_000, 180_000, 1, 200, 54_500, true, None, 0),
            LoadingWatchdogDecision::CompilingShaders {
                elapsed_ms: 45_000,
                since_last_pso_ms: 500,
                pso_calls: 200,
            }
        );
        // 4. Over 15s with tiny inter-PSO gap (pso_busy==0 momentarily, last finished 200ms ago) -> CompilingShaders.
        assert_eq!(
            eval_loading_watchdog(55_000, 10_000, 15_000, 180_000, 0, 200, 54_800, true, None, 0),
            LoadingWatchdogDecision::CompilingShaders {
                elapsed_ms: 45_000,
                since_last_pso_ms: 200,
                pso_calls: 200,
            }
        );
        // 5. Over 15s with PSO stuck inside a single compile for >= 15s without finishing -> trips.
        assert_eq!(
            eval_loading_watchdog(70_000, 10_000, 15_000, 180_000, 1, 200, 55_000, true, None, 0),
            LoadingWatchdogDecision::Trip {
                reason: "no_new_present_loading",
                stalled_ms: 15_000,
                limit_ms: 15_000,
            }
        );
        // 6. Over 15s with active PSOs but GPU fence NOT healthy -> never extends, trips immediately.
        assert_eq!(
            eval_loading_watchdog(30_000, 10_000, 15_000, 180_000, 1, 50, 29_900, false, None, 0),
            LoadingWatchdogDecision::Trip {
                reason: "no_new_present_loading",
                stalled_ms: 20_000,
                limit_ms: 15_000,
            }
        );
        // 7. Continuous PSO progress exceeding overall 180s cap -> trips pso_cap.
        assert_eq!(
            eval_loading_watchdog(190_000, 10_000, 15_000, 180_000, 1, 1500, 189_900, true, None, 0),
            LoadingWatchdogDecision::Trip {
                reason: "no_new_present_loading_pso_cap",
                stalled_ms: 180_000,
                limit_ms: 180_000,
            }
        );
    }

    #[test]
    fn loading_watchdog_pauses_only_for_modal_or_minimized_with_healthy_gpu_and_resumes_cleanly() {
        // 1. Menu loop / size-move / minimized >20s with healthy GPU fences -> WindowPaused (no kill).
        for reason in ["menu_loop", "size_move", "minimized"] {
            assert_eq!(
                eval_loading_watchdog(
                    35_000,
                    10_000,
                    15_000,
                    180_000,
                    0,
                    0,
                    0,
                    true,
                    Some(reason),
                    0
                ),
                LoadingWatchdogDecision::WindowPaused {
                    reason,
                    elapsed_ms: 25_000,
                }
            );
        }
        // 2. Real GPU fence stall while minimized/menu_loop -> NEVER exempted, trips immediately.
        assert_eq!(
            eval_loading_watchdog(
                35_000,
                10_000,
                15_000,
                180_000,
                0,
                0,
                0,
                false,
                Some("menu_loop"),
                0
            ),
            LoadingWatchdogDecision::Trip {
                reason: "no_new_present_loading",
                stalled_ms: 25_000,
                limit_ms: 15_000,
            }
        );
        // 3. Immediately after exiting a 25s modal/minimized pause (before next Present completes) -> Ok.
        assert_eq!(
            eval_loading_watchdog(35_200, 10_000, 15_000, 180_000, 0, 0, 0, true, None, 35_100),
            LoadingWatchdogDecision::Ok
        );
        // 4. Genuine hang AFTER exiting modal/minimized pause (15s with no Present) -> trips cleanly.
        assert_eq!(
            eval_loading_watchdog(50_100, 10_000, 15_000, 180_000, 0, 0, 0, true, None, 35_100),
            LoadingWatchdogDecision::Trip {
                reason: "no_new_present_loading",
                stalled_ms: 15_000,
                limit_ms: 15_000,
            }
        );
    }

    #[test]
    fn phys_ram_emergency_is_pagefile_aware() {
        let gib = 1024u64 * 1024 * 1024;
        let mib = 1024u64 * 1024;
        // Tight pagefile (< 4 GiB): trips on 200 MiB at streak 4 (2.0s).
        let (s, trip) = eval_phys_ram_emergency(200 * mib, 3 * gib, 3);
        assert_eq!((s, trip), (4, true));
        // Abundant pagefile (>= 4 GiB): 200 MiB does not trip (lets OS page out standby).
        assert_eq!(eval_phys_ram_emergency(200 * mib, 48 * gib, 5), (0, false));
        // Abundant pagefile (>= 4 GiB): < 128 MiB trips at streak 8 (4.0s).
        assert_eq!(eval_phys_ram_emergency(100 * mib, 48 * gib, 6), (7, false));
        assert_eq!(eval_phys_ram_emergency(100 * mib, 48 * gib, 7), (8, true));
    }

    #[test]
    fn pagefile_emergency_allows_windows_autogrow_and_trips_on_real_exhaustion() {
        let gib = 1024u64 * 1024 * 1024;
        let mib = 1024u64 * 1024;
        let total_pf_16g = 24 * gib;
        let total_pf_apu = 42 * gib;
        let ample_phys = 9 * gib;
        let tight_phys = 1500 * mib; // < 2.0 GiB

        // 1. Exact Strix Halo 64 GiB APU player crash reproduction (8.2-9.8 GiB free phys RAM,
        //    Windows system-managed pagefile settling at 288-505 MiB free commit in steady state):
        //    MUST NEVER trip even across 100 ticks!
        let (mut low, mut crit) = (0u32, 0u32);
        for avail_pf in [505 * mib, 484 * mib, 460 * mib, 390 * mib, 343 * mib, 288 * mib, 140 * mib] {
            for _ in 0..20 {
                let (nl, nc, trip) = eval_pagefile_emergency(
                    ample_phys,
                    avail_pf,
                    total_pf_apu,
                    total_pf_apu,
                    low,
                    crit,
                );
                assert!(!trip, "must not false-trip at avail_pf={} MiB with 9 GiB free phys", avail_pf / mib);
                assert_eq!((nl, nc), (0, 0));
                low = nl;
                crit = nc;
            }
        }

        // 2. Exact 16 GB RAM startup reproduction (5.23 GiB free phys, 1.39 GiB free commit):
        //    MUST NOT trip even across 100 ticks.
        (low, crit) = (0, 0);
        for _ in 0..100 {
            let (nl, nc, trip) = eval_pagefile_emergency(
                5355 * mib,
                1423 * mib,
                total_pf_16g,
                total_pf_16g,
                low,
                crit,
            );
            assert!(!trip);
            assert_eq!((nl, nc), (0, 0));
            low = nl;
            crit = nc;
        }

        // 3. Genuine fixed-pagefile / full-disk exhaustion WITH ample physical RAM (9 GiB free):
        //    - < 128 MiB sustained for 4.0s (8 ticks) MUST trip.
        (low, crit) = (0, 0);
        for tick in 1..=8 {
            let (nl, nc, trip) = eval_pagefile_emergency(
                ample_phys,
                100 * mib,
                total_pf_apu,
                total_pf_apu,
                low,
                crit,
            );
            assert_eq!((nl, nc, trip), (tick, 0, tick == 8));
            low = nl;
            crit = nc;
        }
        //    - < 64 MiB critical (including literal 0 B remaining) trips fast in 1.5s (3 ticks).
        (low, crit) = (0, 0);
        for tick in 1..=3 {
            let (nl, nc, trip) = eval_pagefile_emergency(
                ample_phys,
                if tick == 3 { 0 } else { 48 * mib },
                total_pf_apu,
                total_pf_apu,
                low,
                crit,
            );
            assert_eq!((nl, nc, trip), (tick, tick, tick == 3));
            low = nl;
            crit = nc;
        }

        // 4. Active Windows staged pagefile expansion (+1 GiB commit limit) MUST reset streaks!
        assert_eq!(
            eval_pagefile_emergency(tight_phys, 200 * mib, 41 * gib, 40 * gib, 7, 2),
            (0, 0, false)
        );

        // 5. Genuine tight physical RAM (< 2.0 GiB) + tight pagefile keeps strict 512 / 256 MiB:
        //    - Transient dip to 384 MiB during expansion (5 ticks = 2.5s), then recovery.
        (low, crit) = (0, 0);
        for expected in 1..=5 {
            let (nl, nc, trip) = eval_pagefile_emergency(
                tight_phys,
                384 * mib,
                total_pf_16g,
                total_pf_16g,
                low,
                crit,
            );
            assert_eq!((nl, nc, trip), (expected, 0, false));
            low = nl;
            crit = nc;
        }
        assert_eq!(
            eval_pagefile_emergency(tight_phys, 2 * gib, 32 * gib, total_pf_16g, low, crit),
            (0, 0, false)
        );
        //    - Sustained < 512 MiB for 4.0s (8 ticks) MUST trip.
        (low, crit) = (0, 0);
        for tick in 1..=8 {
            let (nl, nc, trip) = eval_pagefile_emergency(
                tight_phys,
                400 * mib,
                total_pf_16g,
                total_pf_16g,
                low,
                crit,
            );
            assert_eq!((nl, nc, trip), (tick, 0, tick == 8));
            low = nl;
            crit = nc;
        }
        //    - Critical < 256 MiB for 1.5s (3 ticks) MUST trip fast while surviving 1.0s spike.
        assert_eq!(
            eval_pagefile_emergency(tight_phys, 200 * mib, total_pf_16g, total_pf_16g, 0, 0),
            (1, 1, false)
        );
        assert_eq!(
            eval_pagefile_emergency(tight_phys, 200 * mib, total_pf_16g, total_pf_16g, 1, 1),
            (2, 2, false)
        );
        assert_eq!(
            eval_pagefile_emergency(tight_phys, 200 * mib, total_pf_16g, total_pf_16g, 2, 2),
            (3, 3, true)
        );
        // 6. Zero total_pagefile (failed/unpopulated struct) must not spuriously trip.
        assert_eq!(eval_pagefile_emergency(0, 0, 0, 0, 7, 2), (0, 0, false));
    }

    #[test]
    fn prewarm_seh_filter_ignores_benign_and_captures_blackbox_with_shader_op() {
        use super::{
            SUBMISSION_FROZEN, WATCHDOG_EXITING, build_dir, is_benign_seh_code,
            prewarm_unhandled_exception_filter,
        };
        use std::sync::atomic::Ordering;
        use windows_sys::Win32::System::Diagnostics::Debug::{
            CONTEXT, EXCEPTION_POINTERS, EXCEPTION_RECORD,
        };

        for benign in [
            0xE06D_7363u32,
            0x406D_1388,
            0x0000_06BA,
            0x4001_0006,
            0x4001_000A,
            0x4008_0201,
            0x4008_0202,
        ] {
            assert!(is_benign_seh_code(benign), "expected benign: {benign:#x}");
        }
        for fatal in [0xC000_0005u32, 0xC000_001D, 0x8000_0003, 0xC000_00FD] {
            assert!(!is_benign_seh_code(fatal), "expected fatal: {fatal:#x}");
        }

        // Verify null input is safely ignored with EXCEPTION_CONTINUE_SEARCH (0).
        assert_eq!(unsafe { prewarm_unhandled_exception_filter(std::ptr::null_mut()) }, 0);

        // Run the live fatal BlackBox/minidump capture in an isolated child test process so
        // process-global `SUBMISSION_FROZEN` / `WATCHDOG_EXITING` / `PREWARM_MODE` / `EXIT_CAPTURED`
        // flags cannot race concurrent unit tests (e.g. `tex_cooked::freeze_safety_tests`).
        if std::env::var_os("GTA6_TEST_PREWARM_SEH_CHILD").is_none() {
            let exe = std::env::current_exe().expect("current test exe");
            let out = std::process::Command::new(exe)
                .arg("--exact")
                .arg("safety::tests::prewarm_seh_filter_ignores_benign_and_captures_blackbox_with_shader_op")
                .arg("--nocapture")
                .env("GTA6_TEST_PREWARM_SEH_CHILD", "1")
                .output()
                .expect("spawn isolated prewarm SEH child test");
            assert!(
                out.status.success(),
                "isolated prewarm SEH child failed ({:?}):\nstdout:\n{}\nstderr:\n{}",
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            return;
        }

        // End-to-end synthetic SEH capture test with an active prewarm CS compile op.
        crate::blackbox::set_prewarm_mode(true);
        crate::blackbox::init_dumper_thread();
        let _op = crate::blackbox::ScopedThreadOp::enter(
            crate::blackbox::OP_CREATE_CS,
            "billboard_nobump:CS_PrewarmSEH_UnitTest",
            1,
        );

        let mut rec: EXCEPTION_RECORD = unsafe { std::mem::zeroed() };
        rec.ExceptionCode = 0xC000_0005_u32 as i32;
        rec.NumberParameters = 2;
        rec.ExceptionInformation[0] = 1; // WRITE
        rec.ExceptionInformation[1] = 0x2000_000C;

        #[repr(C, align(16))]
        struct AlignedCtx(CONTEXT);
        let mut ctx = AlignedCtx(unsafe { std::mem::zeroed() });
        ctx.0.Rip = prewarm_unhandled_exception_filter as *const () as u64;
        ctx.0.Rdi = 0xFFFF_FFFF;
        ctx.0.R14 = 0xFFFF_FFFF;

        let mut ep = EXCEPTION_POINTERS {
            ExceptionRecord: &raw mut rec,
            ContextRecord: &raw mut ctx.0,
        };
        let ret = unsafe { prewarm_unhandled_exception_filter(&raw mut ep) };
        assert_eq!(ret, 0, "filter must return EXCEPTION_CONTINUE_SEARCH");
        assert!(WATCHDOG_EXITING.load(Ordering::SeqCst));
        assert!(SUBMISSION_FROZEN.load(Ordering::SeqCst));

        // Locate and verify this PID's blackbox_exit-*.txt and crash-*.dmp, then clean up.
        let pid_suffix = format!("-{}.txt", std::process::id());
        let dmp_suffix = format!("-{}.dmp", std::process::id());
        let bdir = build_dir();
        let mut bb_path = None;
        let mut dmp_path = None;
        if let Ok(entries) = std::fs::read_dir(&bdir) {
            for ent in entries.flatten() {
                let name = ent.file_name().to_string_lossy().into_owned();
                if name.starts_with("blackbox_exit-") && name.ends_with(&pid_suffix) {
                    bb_path = Some(ent.path());
                } else if name.starts_with("crash-") && name.ends_with(&dmp_suffix) {
                    dmp_path = Some(ent.path());
                }
            }
        }
        let bb = bb_path.expect("blackbox_exit-*.txt must be written by prewarm SEH filter");
        let dmp = dmp_path.expect("crash-*.dmp must be written by prewarm SEH filter");
        let txt = std::fs::read_to_string(&bb).expect("read blackbox_exit report");
        let dmp_len = std::fs::metadata(&dmp).map(|m| m.len()).unwrap_or(0);
        let _ = std::fs::remove_file(&bb);
        let _ = std::fs::remove_file(&dmp);

        assert!(txt.contains("unhandled_seh_exception"), "missing reason in:\n{txt}");
        assert!(txt.contains("0xc0000005"), "missing exception code in:\n{txt}");
        assert!(
            txt.contains("WRITE target=0x000000002000000c"),
            "missing WRITE target fault address in:\n{txt}"
        );
        assert!(
            txt.contains("billboard_nobump:CS_PrewarmSEH_UnitTest"),
            "missing active prewarm shader name in:\n{txt}"
        );
        assert!(
            txt.contains("CreateComputePipelineState"),
            "missing OP_CREATE_CS tag in:\n{txt}"
        );
        assert!(txt.contains("COMPLETE"), "missing COMPLETE stage-2 marker in:\n{txt}");
        assert!(dmp_len > 0, "minidump must be non-empty, got {dmp_len} bytes");
    }

    /// `D3` orthogonal watchdog heartbeat test:
    /// Off-RT `note_bg_pso_compile_progress()` advances `BG_PSO_PROGRESS_SINCE_PRESENT` &
    /// `LAST_BG_PSO_COMPLETE_MS` so cold-cache loading extends up to `180 s` without false 15 s
    /// `0xDEAD6903` kills, while strictly leaving RT `PSO_FG_CALLS_SINCE_PRESENT` untouched (`0`).
    #[test]
    fn d3_bg_pso_compile_progress_extends_loading_watchdog_without_touching_rt_fg_calls() {
        use super::{
            BG_PSO_PROGRESS_SINCE_PRESENT, LAST_BG_PSO_COMPLETE_MS, P0_PSO_WAITERS,
            PSO_FG_CALLS_SINCE_PRESENT, note_bg_pso_compile_progress, note_pso_wait_end,
            note_pso_wait_start,
        };
        use std::sync::atomic::Ordering;

        let fg_before = PSO_FG_CALLS_SINCE_PRESENT.load(Ordering::Acquire);
        let bg_before = BG_PSO_PROGRESS_SINCE_PRESENT.load(Ordering::Acquire);
        note_pso_wait_start();
        assert!(P0_PSO_WAITERS.load(Ordering::Acquire) >= 1);
        note_bg_pso_compile_progress();
        note_pso_wait_end();

        let fg_after = PSO_FG_CALLS_SINCE_PRESENT.load(Ordering::Acquire);
        let bg_after = BG_PSO_PROGRESS_SINCE_PRESENT.load(Ordering::Acquire);
        let last_bg_ms = LAST_BG_PSO_COMPLETE_MS.load(Ordering::Acquire);

        assert_eq!(
            fg_after, fg_before,
            "D3: off-RT progress MUST NOT pollute RT PSO_FG_CALLS_SINCE_PRESENT"
        );
        assert!(bg_after > bg_before, "D3: BG_PSO_PROGRESS_SINCE_PRESENT must advance");
        assert!(last_bg_ms > 0, "D3: LAST_BG_PSO_COMPLETE_MS must be stamped");

        // Feed combined counters into `eval_loading_watchdog` simulating cold-cache at 45s (>15s).
        let sim_last_pso_ms = last_bg_ms.max(60_000);
        let now_ms = sim_last_pso_ms.saturating_add(250);
        let start_ms = now_ms.saturating_sub(45_000);
        assert_eq!(
            eval_loading_watchdog(
                now_ms,
                start_ms,
                15_000,
                180_000,
                1,
                bg_after,
                sim_last_pso_ms,
                true,
                None,
                0,
            ),
            LoadingWatchdogDecision::CompilingShaders {
                elapsed_ms: 45_000,
                since_last_pso_ms: 250,
                pso_calls: bg_after,
            }
        );
    }

    #[test]
    fn gpu_watchdog_disarms_once_watchdog_exiting_is_set() {
        use super::gpu_watchdog_should_poll_fences;
        assert!(gpu_watchdog_should_poll_fences(3_000, false));
        assert!(
            !gpu_watchdog_should_poll_fences(3_000, true),
            "Thread 2 must not fire secondary 0xDEAD6900 after unhandled SEH / clean exit sets WATCHDOG_EXITING"
        );
        assert!(!gpu_watchdog_should_poll_fences(0, false));
        assert!(!gpu_watchdog_should_poll_fences(0, true));
    }

    #[test]
    fn present_fvs_ring_tracks_exact_and_aged_out_epochs() {
        use super::{MAX_WATCHED_QUEUES, PresentFvsRing};
        let mut ring = PresentFvsRing::new();
        assert_eq!(ring.lookup_at_or_newer(0), None);
        assert_eq!(ring.lookup_at_or_newer(1), None);
        for seq in 1u64..=20 {
            let mut fvs = [0u64; MAX_WATCHED_QUEUES];
            fvs[0] = seq * 10;
            fvs[3] = seq * 100;
            ring.record(seq, fvs);
        }
        // Exact hits for recent frames (5..=20)
        let f18 = ring.lookup_at_or_newer(18).expect("seq 18 in ring");
        assert_eq!(f18[0], 180);
        assert_eq!(f18[3], 1800);
        let f5 = ring.lookup_at_or_newer(5).expect("oldest seq 5 in ring");
        assert_eq!(f5[0], 50);
        assert_eq!(f5[3], 500);
        // Aged-out epoch (seq 2 < oldest 5): monotonically upgrades to oldest valid slot (seq 5)
        let f2 = ring.lookup_at_or_newer(2).expect("aged-out seq 2 upgrades to oldest");
        assert_eq!(f2[0], 50);
        assert_eq!(f2[3], 500);
        // Future epoch not yet presented returns None
        assert_eq!(ring.lookup_at_or_newer(21), None);
    }

    #[test]
    fn clean_exit_handoff_and_single_claim_semantics() {
        use std::sync::atomic::Ordering;
        use super::{
            CLEAN_EXIT_CLAIMED, CLEAN_EXIT_NONE, CLEAN_EXIT_REQUEST,
            CLEAN_EXIT_WATCHDOG_MAX_SECONDS, CLEAN_EXIT_WINDOW_CLOSED, is_clean_exit_claimed,
            pending_frame_boundary_clean_exit, request_frame_boundary_clean_exit,
            try_claim_clean_exit,
        };
        let prev_req = CLEAN_EXIT_REQUEST.swap(CLEAN_EXIT_NONE, Ordering::SeqCst);
        let prev_clm = CLEAN_EXIT_CLAIMED.swap(false, Ordering::SeqCst);
        struct Restore(u8, bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                CLEAN_EXIT_REQUEST.store(self.0, Ordering::SeqCst);
                CLEAN_EXIT_CLAIMED.store(self.1, Ordering::SeqCst);
            }
        }
        let _r = Restore(prev_req, prev_clm);

        assert_eq!(pending_frame_boundary_clean_exit(), CLEAN_EXIT_NONE);
        assert!(!is_clean_exit_claimed());

        // First clean-exit request wins and is never overwritten by a later secondary request.
        request_frame_boundary_clean_exit(CLEAN_EXIT_WATCHDOG_MAX_SECONDS);
        request_frame_boundary_clean_exit(CLEAN_EXIT_WINDOW_CLOSED);
        assert_eq!(
            pending_frame_boundary_clean_exit(),
            CLEAN_EXIT_WATCHDOG_MAX_SECONDS
        );

        // Exactly one thread can claim clean-exit execution.
        assert!(try_claim_clean_exit());
        assert!(is_clean_exit_claimed());
        assert!(!try_claim_clean_exit());
    }

    #[test]
    fn drain_all_registered_queues_without_device_is_idle() {
        // Before NativeGpu initializes, draining returns true immediately without blocking.
        if crate::device::try_gpu().is_none() {
            assert!(super::drain_all_registered_queues_bounded(
                "UNIT_TEST",
                std::time::Duration::from_millis(50)
            ));
        }
    }
}
