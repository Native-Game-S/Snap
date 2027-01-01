//! Pure Windows platform layer:
//! - Early process safety lock (28 GiB Windows Job Object commit cap in gta6_native)
//! - 250 ms RAM (6 GiB floor [NO_CAP_COUNT]) / DeviceRemoved hardware circuit breaker
//! - Pure Windows CPU RAM `xmem.dll` implementation (zero UMA physical-page mirroring)
//! - Xbox `LoadLibraryW`, `AppNotify`, `libHttpClient.GDK.dll` clean PC implementations

use parking_lot::Mutex;
use std::alloc::{GlobalAlloc, Layout, System};
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HANDLE, HMODULE};
use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, EXCEPTION_POINTERS};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameA, GetModuleHandleA, GetModuleHandleExW, GetModuleHandleW, GetProcAddress,
};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_GUARD,
    PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualQuery,
};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

unsafe extern "system" {
    fn SetUnhandledExceptionFilter(
        filter: Option<unsafe extern "system" fn(*mut EXCEPTION_POINTERS) -> i32>,
    ) -> *mut c_void;
    fn RtlLookupFunctionEntry(
        ControlPc: u64,
        ImageBase: *mut u64,
        HistoryTable: *mut c_void,
    ) -> *mut c_void;
    fn RtlVirtualUnwind(
        HandlerType: u32,
        ImageBase: u64,
        ControlPc: u64,
        FunctionEntry: *mut c_void,
        ContextRecord: *mut c_void,
        HandlerData: *mut *mut c_void,
        EstablisherFrame: *mut u64,
        ContextPointers: *mut c_void,
    ) -> *mut c_void;
    fn GetCurrentThreadId() -> u32;
    fn GetCurrentProcessId() -> u32;
    fn CreateToolhelp32Snapshot(dwFlags: u32, th32ProcessID: u32) -> HANDLE;
    fn Thread32First(hSnapshot: HANDLE, lpte: *mut ThreadEntry32) -> i32;
    fn Thread32Next(hSnapshot: HANDLE, lpte: *mut ThreadEntry32) -> i32;
    fn OpenThread(dwDesiredAccess: u32, bInheritHandle: i32, dwThreadId: u32) -> HANDLE;
    fn SuspendThread(hThread: HANDLE) -> u32;
    fn ResumeThread(hThread: HANDLE) -> u32;
    fn GetThreadContext(hThread: HANDLE, lpContext: *mut CONTEXT) -> i32;
    fn CloseHandle(hObject: HANDLE) -> i32;
}

#[repr(C)]
struct ThreadEntry32 {
    dw_size: u32,
    cnt_usage: u32,
    th32_thread_id: u32,
    th32_owner_process_id: u32,
    tp_base_pri: i32,
    tp_delta_pri: i32,
    dw_flags: u32,
}

/// Soft OOM circuit-breaker floors ([NO_CAP_COUNT]):
/// - Mirrors `snap_native.dll`'s `eval_pagefile_emergency`:
///     * When physical RAM is ample (`>= 2.0 GiB`), Windows system-managed pagefiles routinely
///       settle at 256–512 MiB idle commit headroom with zero allocation failures; only trip on
///       true commit exhaustion (`< 64 MiB` for 1.5s or `< 128 MiB` for 4.0s).
///     * When physical RAM is tight (`< 2.0 GiB`), keep strict `< 256 MiB` for 1.5s or
///       `< 512 MiB` for 4.0s.
///     * If `total_pagefile` just expanded by `>= 64 MiB`, reset commit exhaustion streaks.
/// - Sustained severe physical starvation (pagefile-aware: `< 128 MiB` when `AvailPageFile >= 4 GiB`,
///   else `< 256 MiB`), or an explicit `GTA6_MIN_FREE_RAM_MB` floor.
/// - Always yields a +1.5s head start to `snap_native.dll`'s `host_ram_breaker` so GPU submissions
///   freeze and OOM ballast is released before `MiniDumpWriteDump`.
const AMPLE_PHYS_FOR_PAGEFILE_BYTES: u64 = 2u64 * 1024 * 1024 * 1024;
const MIN_AVAIL_PAGEFILE_EMERGENCY_BYTES: u64 = 512u64 * 1024 * 1024;
const MIN_AVAIL_PAGEFILE_CRITICAL_BYTES: u64 = 256u64 * 1024 * 1024;
const MIN_AVAIL_PAGEFILE_AMPLE_PHYS_EMERGENCY_BYTES: u64 = 128u64 * 1024 * 1024;
const MIN_AVAIL_PAGEFILE_AMPLE_PHYS_CRITICAL_BYTES: u64 = 64u64 * 1024 * 1024;
const PAGEFILE_GROWTH_RESET_BYTES: u64 = 64u64 * 1024 * 1024;
const COMFORTABLE_PAGEFILE_BYTES: u64 = 4u64 * 1024 * 1024 * 1024;
const LOW_PHYS_EMERGENCY_BYTES: u64 = 256u64 * 1024 * 1024;
const LOW_PHYS_DEEP_EMERGENCY_BYTES: u64 = 128u64 * 1024 * 1024;

/// Pure backup OOM evaluator (250 ms tick cadence). Gives `snap_native.dll`'s
/// `host_ram_breaker` a +1.5 s (+6 tick) head start on BOTH commit and physical floors.
#[allow(clippy::too_many_arguments)]
fn eval_platform_ram_breaker(
    avail_phys: u64,
    avail_pagefile: u64,
    total_pagefile: u64,
    prev_total_pagefile: &mut u64,
    native_handles_ram: bool,
    low_phys_streak: &mut u32,
    low_pf_streak: &mut u32,
    crit_pf_streak: &mut u32,
) -> bool {
    let (phys_floor, need_phys) = if avail_pagefile >= COMFORTABLE_PAGEFILE_BYTES {
        (LOW_PHYS_DEEP_EMERGENCY_BYTES, if native_handles_ram { 22u32 } else { 16u32 })
    } else {
        (LOW_PHYS_EMERGENCY_BYTES, if native_handles_ram { 14u32 } else { 8u32 })
    };
    if avail_phys < phys_floor {
        *low_phys_streak = low_phys_streak.saturating_add(1);
    } else {
        *low_phys_streak = 0;
    }

    let (need_pf_low, need_pf_crit) = if native_handles_ram {
        (22u32, 12u32)
    } else {
        (16u32, 6u32)
    };
    let pf_grew = *prev_total_pagefile > 0
        && total_pagefile >= prev_total_pagefile.saturating_add(PAGEFILE_GROWTH_RESET_BYTES);
    if total_pagefile > 0 {
        *prev_total_pagefile = total_pagefile;
    }
    if total_pagefile == 0 || pf_grew {
        *low_pf_streak = 0;
        *crit_pf_streak = 0;
    } else {
        let (pf_low_floor, pf_crit_floor) = if avail_phys >= AMPLE_PHYS_FOR_PAGEFILE_BYTES {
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
        if avail_pagefile < pf_low_floor {
            *low_pf_streak = low_pf_streak.saturating_add(1);
        } else {
            *low_pf_streak = 0;
        }
        if avail_pagefile < pf_crit_floor {
            *crit_pf_streak = crit_pf_streak.saturating_add(1);
        } else {
            *crit_pf_streak = 0;
        }
    }

    *low_phys_streak >= need_phys
        || *low_pf_streak >= need_pf_low
        || *crit_pf_streak >= need_pf_crit
}

fn explicit_min_free_ram_bytes() -> Option<u64> {
    std::env::var("GTA6_MIN_FREE_RAM_MB")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|mb| mb.saturating_mul(1024 * 1024))
}

static LOG_FILE: OnceLock<Mutex<File>> = OnceLock::new();
static START_TIME: OnceLock<Instant> = OnceLock::new();
static EARLY_INIT_DONE: AtomicBool = AtomicBool::new(false);

fn normalize_abs_dir(p: PathBuf) -> PathBuf {
    let abs = if p.is_absolute() {
        p
    } else {
        std::env::current_dir().map_or(p.clone(), |cwd| cwd.join(&p))
    };
    let s = abs.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        abs
    }
}

pub fn assets_dir() -> PathBuf {
    if let Ok(v) = std::env::var("GTA6_ASSETS_DIR") {
        if !v.trim().is_empty() {
            return normalize_abs_dir(PathBuf::from(v.trim()));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return normalize_abs_dir(dir.to_path_buf());
        }
    }
    normalize_abs_dir(PathBuf::from(r"assets"))
}

pub fn build_dir() -> PathBuf {
    if let Ok(v) = std::env::var("GTA6_BUILD_DIR") {
        if !v.trim().is_empty() {
            return normalize_abs_dir(PathBuf::from(v.trim()));
        }
    }
    let ad = assets_dir();
    if let Some(parent) = ad.parent() {
        return normalize_abs_dir(parent.join("build"));
    }
    normalize_abs_dir(PathBuf::from(r"build"))
}

/// Initializes RAGE's built-in root/temp path globals directly to native PC paths before CRT
/// startup (eliminates Xbox `G:`/`T:` drive letters, `subst`, and runtime path translation).
unsafe fn init_exe_root_paths(temp_path_w: *mut u16) {
    const RVA_G_ROOT_PATH: usize = 0x0745_30b0; // 128B UTF-8 ("<assets>/")
    const RVA_G_TEMP_PATH: usize = 0x06cb_4ba0; // 256B UTF-8 ("<build>\\temp\\")

    let base = unsafe { GetModuleHandleA(std::ptr::null()) } as *mut u8;
    if base.is_null() {
        return;
    }

    let mut root = assets_dir().to_string_lossy().replace('\\', "/");
    if !root.ends_with('/') {
        root.push('/');
    }
    assert!(
        root.len() < 128,
        "PC assets path UTF-8 length ({}) exceeds RAGE g_RootPath limit (127B): {root}",
        root.len()
    );
    unsafe {
        let dst = base.add(RVA_G_ROOT_PATH);
        std::ptr::write_bytes(dst, 0, 128);
        std::ptr::copy_nonoverlapping(root.as_ptr(), dst, root.len());
    }

    let temp_dir = build_dir().join("temp");
    let _ = std::fs::create_dir_all(&temp_dir);
    let mut temp = temp_dir.to_string_lossy().replace('/', "\\");
    if !temp.ends_with('\\') {
        temp.push('\\');
    }
    assert!(
        temp.len() < 256,
        "PC temp path UTF-8 length ({}) exceeds RAGE g_TempPath limit (255B): {temp}",
        temp.len()
    );
    unsafe {
        let dst = base.add(RVA_G_TEMP_PATH);
        std::ptr::write_bytes(dst, 0, 256);
        std::ptr::copy_nonoverlapping(temp.as_ptr(), dst, temp.len());
    }

    if !temp_path_w.is_null() {
        let wide: Vec<u16> = temp.encode_utf16().collect();
        assert!(
            wide.len() < 256,
            "PC temp path UTF-16 length ({}) exceeds g_TempPathW limit (255): {temp}",
            wide.len()
        );
        unsafe {
            std::ptr::write_bytes(temp_path_w, 0, 256);
            std::ptr::copy_nonoverlapping(wide.as_ptr(), temp_path_w, wide.len());
        }
    }
    log_line(&format!(
        "Native PC roots initialized: g_RootPath='{root}' g_TempPath='{temp}'"
    ));
}

pub fn log_line(msg: &str) {
    let t = START_TIME
        .get_or_init(Instant::now)
        .elapsed()
        .as_secs_f64();
    let line = format!("[{t:8.3}s] {msg}\n");
    if let Some(m) = LOG_FILE.get() {
        let mut f = m.lock();
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
    }
}

fn log_panic_and_sync_both(msg: &str) {
    let t = START_TIME
        .get_or_init(Instant::now)
        .elapsed()
        .as_secs_f64();
    let plat_line = format!("[{t:8.3}s] {msg}\n");
    if let Some(m) = LOG_FILE.get() {
        if let Some(mut f) = m.try_lock_for(Duration::from_millis(200)) {
            let _ = f.write_all(plat_line.as_bytes());
            let _ = f.flush();
            let _ = f.sync_data();
        }
    }
    if let Ok(mut nf) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(build_dir().join("snap_native.log"))
    {
        let nat_line = format!("[{t:8.3}s] [platform] {msg}\n");
        let _ = nf.write_all(nat_line.as_bytes());
        let _ = nf.flush();
        let _ = nf.sync_data();
    }
}

fn install_platform_panic_hook() {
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
        log_panic_and_sync_both(&format!(
            "FATAL [RUST_PANIC] [gta6_platform] tid={tid} thread=\"{tname}\" location={loc} payload=\"{payload}\""
        ));
        if !native_blackbox_capture(2, 0xE000_0002, std::ptr::null_mut()) {
            unsafe { minidump::capture_panic_fallback(crash_log_both) };
        }
        prev(info);
    }));
}

struct PlatformOomTracingAlloc;

#[global_allocator]
static PLATFORM_GLOBAL_ALLOC: PlatformOomTracingAlloc = PlatformOomTracingAlloc;

#[cold]
#[inline(never)]
fn on_platform_rust_oom(layout: Layout) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::SeqCst) {
        unsafe extern "system" {
            fn WriteFile(
                hFile: HANDLE,
                lpBuffer: *const u8,
                nNumberOfBytesToWrite: u32,
                lpNumberOfBytesWritten: *mut u32,
                lpOverlapped: *mut c_void,
            ) -> i32;
            fn FlushFileBuffers(hFile: HANDLE) -> i32;
        }
        use std::fmt::Write as _;
        use std::os::windows::io::AsRawHandle;
        struct StackBuf([u8; 512], usize);
        impl std::fmt::Write for StackBuf {
            fn write_str(&mut self, s: &str) -> std::fmt::Result {
                let n = s.len().min(512usize.saturating_sub(self.1));
                self.0[self.1..self.1 + n].copy_from_slice(&s.as_bytes()[..n]);
                self.1 += n;
                Ok(())
            }
        }
        let tid = unsafe { GetCurrentThreadId() };
        let t = START_TIME
            .get()
            .map_or(0.0, |t0| t0.elapsed().as_secs_f64());
        let mut sb = StackBuf([0u8; 512], 0);
        let _ = writeln!(
            &mut sb,
            "[{t:8.3}s] [platform] FATAL [RUST_ALLOC_OOM] [gta6_platform] tid={tid} requested_size={} align={} — yielding 40ms for Job IOCP memory breakdown flush before abort",
            layout.size(),
            layout.align(),
        );
        if let Some(m) = LOG_FILE.get() {
            if let Some(f) = m.try_lock_for(Duration::from_millis(100)) {
                let mut w = 0u32;
                unsafe {
                    let h = f.as_raw_handle();
                    let _ = WriteFile(h, sb.0.as_ptr(), sb.1 as u32, &mut w, std::ptr::null_mut());
                    let _ = FlushFileBuffers(h);
                }
            }
        }
    }
    // Capture fatal BlackBox forensics directly (releases OOM commit ballast in `gta6_native.dll`
    // if present) before `std::alloc::handle_alloc_error` aborts via `__fastfail(7)`.
    if !native_blackbox_capture(4, 0xC000_0017, std::ptr::null_mut()) {
        unsafe { minidump::capture(std::ptr::null_mut(), crash_log_both) };
    }
}

unsafe impl GlobalAlloc for PlatformOomTracingAlloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if p.is_null() {
            on_platform_rust_oom(layout);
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
            on_platform_rust_oom(layout);
        }
        p
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if p.is_null() {
            if let Ok(nl) = Layout::from_size_align(new_size, layout.align()) {
                on_platform_rust_oom(nl);
            }
        }
        p
    }
}

fn mem_stats_enabled() -> bool {
    static EN: OnceLock<bool> = OnceLock::new();
    *EN.get_or_init(|| std::env::var("GTA6_MEM_STATS").is_ok_and(|v| v.trim() == "1"))
}

#[inline(always)]
pub fn stutter_log_enabled() -> bool {
    static ST: AtomicU8 = AtomicU8::new(0);
    match ST.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let on = std::env::var("GTA6_STUTTER_LOG")
                .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"))
                || std::env::var("GTA6_PROFILE")
                    .is_ok_and(|v| matches!(v.trim(), "1" | "lite" | "LITE" | "2"));
            ST.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
    }
}

#[macro_export]
macro_rules! pc_log {
    ($($arg:tt)*) => {
        $crate::pc_platform::log_line(&format!($($arg)*))
    };
}

// Minimal platform-to-native bindings into `gta6_native.dll` (all graphics bridge glue deleted in Phase 3.2).
struct NativeApi {
    chk_dr: Option<extern "C" fn()>, poll_dbg: Option<extern "C" fn(u32)>,
    bb_cap: Option<extern "C" fn(u32, u32, *mut c_void) -> u32>,
    up_tex2d: Option<extern "C" fn(*mut c_void, *const u8, u32, u32, u32) -> u32>, note_ds: Option<extern "C" fn()>,
    note_io: Option<extern "C" fn(u32, u64, u64)>,
    vm_rlk: Option<extern "C" fn()>, vm_rulk: Option<extern "C" fn()>,
    va_unmap: Option<extern "C" fn(u64, u64)>,
}
static NATIVE_API: OnceLock<NativeApi> = OnceLock::new();
fn native_api() -> &'static NativeApi {
    NATIVE_API.get_or_init(|| unsafe {
        let hm = GetModuleHandleA(b"snap_native.dll\0".as_ptr());
        macro_rules! sym { ($n:literal, $t:ty) => { if hm.is_null() { None } else { GetProcAddress(hm, $n.as_ptr()).map(|p| std::mem::transmute::<_, $t>(p)) } }; }
        NativeApi {
            chk_dr: sym!(b"gta6_native_check_device_removed_fast\0", extern "C" fn()), poll_dbg: sym!(b"gta6_native_poll_debug_messages\0", extern "C" fn(u32)),
            bb_cap: sym!(b"gta6_native_blackbox_capture\0", extern "C" fn(u32, u32, *mut c_void) -> u32),
            up_tex2d: sym!(b"gta6_native_upload_tex2d_plane\0", extern "C" fn(*mut c_void, *const u8, u32, u32, u32) -> u32), note_ds: sym!(b"gta6_native_note_dstorage_io\0", extern "C" fn()),
            note_io: sym!(b"gta6_native_note_platform_io\0", extern "C" fn(u32, u64, u64)),
            vm_rlk: sym!(b"gta6_native_vmem_read_lock\0", extern "C" fn()), vm_rulk: sym!(b"gta6_native_vmem_read_unlock\0", extern "C" fn()),
            va_unmap: sym!(b"gta6_native_on_va_unmap\0", extern "C" fn(u64, u64)),
        }
    })
}
pub fn native_check_device_removed_fast() { if let Some(f) = native_api().chk_dr { f(); } }
pub fn native_poll_debug_messages(force: bool) { if let Some(f) = native_api().poll_dbg { f(u32::from(force)); } }
pub fn native_blackbox_capture(kind: u32, exit_code: u32, exc_ptrs: *mut c_void) -> bool {
    native_api()
        .bb_cap
        .is_some_and(|f| f(kind, exit_code, exc_ptrs) != 0)
}
/// Returns `1` on upload success, `2` if skipped cleanly during process shutdown, `0` on failure.
pub fn native_upload_tex2d_plane(res: *mut c_void, src: *const u8, stride: u32, w: u32, h: u32) -> u32 { native_api().up_tex2d.map_or(0, |f| f(res, src, stride, w, h)) }
pub fn native_note_dstorage_io() { if let Some(f) = native_api().note_ds { f(); } }
pub fn native_note_platform_io(kind: u32, bytes: u64, us: u64) { if let Some(f) = native_api().note_io { f(kind, bytes, us); } }
pub fn native_on_va_unmap(addr: u64, bytes: u64) { if let Some(f) = native_api().va_unmap { f(addr, bytes); } }

fn spawn_circuit_breaker() {
    let max_secs: Option<u64> = std::env::var("GTA6_MAX_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok());
    std::thread::Builder::new()
        .name("gta6-circuit-breaker".into())
        .spawn(move || {
            let t0 = Instant::now();
            let mut low_phys_streak: u32 = 0;
            let mut low_pf_streak: u32 = 0;
            let mut crit_pf_streak: u32 = 0;
            let mut prev_total_pf: u64 = 0;
            loop {
                std::thread::sleep(Duration::from_millis(250));
                let elapsed = t0.elapsed().as_secs();
                native_check_device_removed_fast();
                if let Some(limit) = max_secs {
                    // Leave a +5s grace window so `gta6_native.dll`'s `gta6-hard-watchdog` fires
                    // first at `limit` seconds and completes disk-cache flush, `PSO_EXIT_SUMMARY`,
                    // `COM_REFCOUNT_AUDIT`, and `D3D12_DEBUG_SUMMARY` before `TerminateProcess(0)`.
                    if elapsed >= limit.saturating_add(5) {
                        pc_log!("CIRCUIT BREAKER: reached GTA6_MAX_SECONDS={limit}s (+5s backup) — clean exit");
                        unsafe { TerminateProcess(GetCurrentProcess(), 0) };
                    }
                }
                let mut ms: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
                ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
                if unsafe { GlobalMemoryStatusEx(&mut ms) } != 0 {
                    let explicit_trip = explicit_min_free_ram_bytes()
                        .is_some_and(|floor| ms.ullAvailPhys < floor);
                    let native_handles_ram = native_api().bb_cap.is_some();
                    let ram_trip = eval_platform_ram_breaker(
                        ms.ullAvailPhys,
                        ms.ullAvailPageFile,
                        ms.ullTotalPageFile,
                        &mut prev_total_pf,
                        native_handles_ram,
                        &mut low_phys_streak,
                        &mut low_pf_streak,
                        &mut crit_pf_streak,
                    );
                    if explicit_trip || ram_trip {
                        pc_log!(
                            "CIRCUIT BREAKER TRIPPED [NO_CAP_COUNT]: AvailPhys={:.2} GiB AvailPageFile={:.2}/{:.2} GiB phys_streak={low_phys_streak} pf_streak=({low_pf_streak}/{crit_pf_streak}) — killing process to protect Windows!",
                            ms.ullAvailPhys as f64 / (1024.0 * 1024.0 * 1024.0),
                            ms.ullAvailPageFile as f64 / (1024.0 * 1024.0 * 1024.0),
                            ms.ullTotalPageFile as f64 / (1024.0 * 1024.0 * 1024.0),
                        );
                        if !native_blackbox_capture(3, 0xDEAD_0001, std::ptr::null_mut()) {
                            unsafe { minidump::capture(std::ptr::null_mut(), crash_log_both) };
                        }
                        unsafe { TerminateProcess(GetCurrentProcess(), 0xDEAD_0001) };
                    }
                }
            }
        })
        .ok();
}

#[repr(C, align(16))]
struct AlignedContext(CONTEXT);

unsafe fn ctx_gpr(c: &CONTEXT, reg_idx: u8) -> u64 {
    match reg_idx {
        0 => c.Rax,
        1 => c.Rcx,
        2 => c.Rdx,
        3 => c.Rbx,
        4 => c.Rsp,
        5 => c.Rbp,
        6 => c.Rsi,
        7 => c.Rdi,
        8 => c.R8,
        9 => c.R9,
        10 => c.R10,
        11 => c.R11,
        12 => c.R12,
        13 => c.R13,
        14 => c.R14,
        15 => c.R15,
        _ => 0,
    }
}

#[inline]
fn is_readable_vq(addr: u64, len: usize) -> bool {
    if addr < 0x10000 || len == 0 {
        return false;
    }
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    let got = unsafe {
        VirtualQuery(
            addr as *const c_void,
            &mut mbi,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if got == 0 || mbi.State != MEM_COMMIT || (mbi.Protect & (PAGE_NOACCESS | PAGE_GUARD)) != 0 {
        return false;
    }
    let end = (mbi.BaseAddress as u64).saturating_add(mbi.RegionSize as u64);
    addr.saturating_add(len as u64) <= end
}

/// Stack-only raw PC unwinder (ZERO heap alloc, ZERO loader-lock calls — safe while a sibling
/// thread is suspended!).
unsafe fn unwind_ctx_raw(orig: &CONTEXT, out_pcs: &mut [u64]) -> usize {
    let mut uctx = AlignedContext(unsafe { std::ptr::read(orig) });
    let init_rsp = uctx.0.Rsp;
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    let got = unsafe {
        VirtualQuery(
            init_rsp as *const c_void,
            &mut mbi,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if got == 0 || mbi.State != MEM_COMMIT {
        if uctx.0.Rip >= 0x10000 && !out_pcs.is_empty() {
            out_pcs[0] = uctx.0.Rip;
            return 1;
        }
        return 0;
    }
    let stack_lo = mbi.BaseAddress as u64;
    let stack_hi = stack_lo.saturating_add(mbi.RegionSize as u64);
    let mut count = 0usize;
    let mut saw_raw_pop = false;
    for depth in 0..out_pcs.len() {
        let pc = uctx.0.Rip;
        if pc < 0x10000 {
            break;
        }
        out_pcs[count] = pc;
        count += 1;
        let mut img_base = 0u64;
        let f_entry = unsafe { RtlLookupFunctionEntry(pc, &mut img_base, std::ptr::null_mut()) };
        let old_rsp = uctx.0.Rsp;
        if old_rsp < stack_lo
            || old_rsp + 16 > stack_hi
            || (old_rsp & 7) != 0
            || !is_readable_vq(old_rsp, 16)
        {
            break;
        }
        if is_readable_vq(pc, 32) {
            let b = unsafe { std::slice::from_raw_parts(pc as *const u8, 32) };
            let (mut i, mut d, mut stepped) = (0usize, 0u64, false);
            for _ in 0..12 {
                if i + 4 <= 32 && b[i..i + 4] == [0xC5, 0xF8, 0x77, 0xC3] {
                    let sp = old_rsp.saturating_add(d);
                    if sp + 8 <= stack_hi { uctx.0.Rip = unsafe { *(sp as *const u64) }; uctx.0.Rsp = sp + 8; stepped = true; }
                    break;
                }
                if i + 4 <= 32 && b[i..i + 3] == [0x48, 0x83, 0xC4] { d = d.saturating_add(b[i + 3] as i8 as i64 as u64); i += 4; }
                else if i + 7 <= 32 && b[i..i + 3] == [0x48, 0x81, 0xC4] { d = d.saturating_add(i32::from_le_bytes([b[i + 3], b[i + 4], b[i + 5], b[i + 6]]) as i64 as u64); i += 7; }
                else if i < 32 && (0x58..=0x5F).contains(&b[i]) { d += 8; i += 1; }
                else if i + 2 <= 32 && (b[i] == 0x41 || b[i] == 0x49) && (0x58..=0x5F).contains(&b[i + 1]) { d += 8; i += 2; }
                else { break; }
            }
            if stepped { continue; }
        }
        if f_entry.is_null() {
            uctx.0.Rip = unsafe { *(old_rsp as *const u64) };
            uctx.0.Rsp = old_rsp + 8;
            saw_raw_pop = true;
        } else {
            let begin_rva = unsafe { *(f_entry as *const u32) };
            let unwind_rva = unsafe { *((f_entry as *const u32).add(2)) } & !1;
            if unwind_rva != 0 && is_readable_vq(img_base + unwind_rva as u64, 4) {
                let uptr = (img_base + unwind_rva as u64) as *const u8;
                let prolog_sz = unsafe { *uptr.add(1) } as u64;
                let code_cnt = unsafe { *uptr.add(2) } as usize;
                let frame_byte = unsafe { *uptr.add(3) };
                let frame_reg = frame_byte & 0x0F;
                if frame_reg != 0 {
                    if saw_raw_pop {
                        break;
                    }
                    let fp_val = unsafe { ctx_gpr(&uctx.0, frame_reg) };
                    let frame_off = ((frame_byte >> 4) as u64) * 16;
                    let est_rsp = fp_val.wrapping_sub(frame_off);
                    if (fp_val & 7) != 0
                        || fp_val < stack_lo
                        || fp_val > stack_hi
                        || est_rsp < stack_lo
                        || est_rsp + 16 > stack_hi
                    {
                        break;
                    }
                } else if pc.saturating_sub(img_base + begin_rva as u64) >= prolog_sz
                    && is_readable_vq(uptr as u64 + 4, code_cnt * 2)
                {
                    let codes = unsafe { uptr.add(4) as *const u16 };
                    let mut total = 0u64;
                    let mut idx = 0usize;
                    while idx < code_cnt {
                        let raw = unsafe { *codes.add(idx) };
                        let op = ((raw >> 8) & 0x0F) as u8;
                        let info = ((raw >> 12) & 0x0F) as u64;
                        match op {
                            0 => { total = total.saturating_add(8); idx += 1; }
                            1 if info == 0 && idx + 1 < code_cnt => { total = total.saturating_add((unsafe { *codes.add(idx + 1) } as u64) * 8); idx += 2; }
                            1 if info == 1 && idx + 2 < code_cnt => { total = total.saturating_add((unsafe { *codes.add(idx + 1) } as u64) | ((unsafe { *codes.add(idx + 2) } as u64) << 16)); idx += 3; }
                            2 => { total = total.saturating_add(info * 8 + 8); idx += 1; }
                            4 | 8 => idx += 2,
                            5 | 9 => idx += 3,
                            10 => { total = total.saturating_add(if info == 0 { 40 } else { 48 }); idx += 1; }
                            _ => idx += 1,
                        }
                    }
                    if old_rsp.saturating_add(total).saturating_add(8) > stack_hi {
                        break;
                    }
                }
            }
            let mut hdata: *mut c_void = std::ptr::null_mut();
            let mut est_frame = 0u64;
            unsafe {
                RtlVirtualUnwind(
                    0,
                    img_base,
                    pc,
                    f_entry,
                    (&mut uctx.0 as *mut CONTEXT).cast(),
                    &mut hdata,
                    &mut est_frame,
                    std::ptr::null_mut(),
                );
            }
            if uctx.0.Rsp <= old_rsp && depth > 0 {
                break;
            }
            if uctx.0.Rsp > stack_hi {
                break;
            }
        }
    }
    count
}

unsafe fn unwind_ctx_chain(orig: &CONTEXT, max_depth: usize) -> Vec<String> {
    let cap = max_depth.min(32);
    let mut pcs = [0u64; 32];
    let n = unsafe { unwind_ctx_raw(orig, &mut pcs[..cap]) };
    let mut frames = Vec::with_capacity(n);
    for (depth, &pc) in pcs[..n].iter().enumerate() {
        let sym = unsafe { format_module_addr(pc) }
            .map(|(s, _)| s)
            .unwrap_or_else(|| format!("{pc:#x}"));
        frames.push(format!("#{depth}:{sym}"));
    }
    frames
}

unsafe fn dump_all_threads_at_crash(crash_tid: u32) {
    static DUMPED: AtomicBool = AtomicBool::new(false);
    if DUMPED.swap(true, Ordering::SeqCst) {
        return;
    }
    let pid = unsafe { GetCurrentProcessId() };
    let snap = unsafe { CreateToolhelp32Snapshot(0x0000_0004, 0) };
    if snap.is_null() || snap as isize == -1 {
        return;
    }
    let mut tids = Vec::with_capacity(96);
    let mut te = ThreadEntry32 {
        dw_size: std::mem::size_of::<ThreadEntry32>() as u32,
        cnt_usage: 0,
        th32_thread_id: 0,
        th32_owner_process_id: 0,
        tp_base_pri: 0,
        tp_delta_pri: 0,
        dw_flags: 0,
    };
    if unsafe { Thread32First(snap, &mut te) } != 0 {
        loop {
            if te.th32_owner_process_id == pid && te.th32_thread_id != crash_tid {
                tids.push(te.th32_thread_id);
            }
            if unsafe { Thread32Next(snap, &mut te) } == 0 {
                break;
            }
        }
    }
    unsafe { CloseHandle(snap) };
    crash_log_both(&format!(
        "  === ALL-THREADS SNAPSHOT AT CRASH ({} sibling threads) ===",
        tids.len()
    ));
    for tid in tids {
        let h = unsafe { OpenThread(0x004A, 0, tid) };
        if h.is_null() {
            continue;
        }
        let mut pcs = [0u64; 20];
        let mut n = 0usize;
        if unsafe { SuspendThread(h) } != u32::MAX {
            let mut tctx: AlignedContext = unsafe { std::mem::zeroed() };
            tctx.0.ContextFlags = 0x0010_0003;
            if unsafe { GetThreadContext(h, &mut tctx.0) } != 0 {
                // Zero heap alloc & zero loader-lock calls while sibling thread is suspended!
                n = unsafe { unwind_ctx_raw(&tctx.0, &mut pcs) };
            }
            unsafe { ResumeThread(h) };
        }
        unsafe { CloseHandle(h) };
        if n > 0 {
            let mut chain = Vec::with_capacity(n);
            for (depth, &pc) in pcs[..n].iter().enumerate() {
                let sym = unsafe { format_module_addr(pc) }
                    .map(|(s, _)| s)
                    .unwrap_or_else(|| format!("{pc:#x}"));
                chain.push(format!("#{depth}:{sym}"));
            }
            crash_log_both(&format!("    [tid={tid:5}] {}", chain.join(" <- ")));
        }
    }
}

unsafe fn format_module_addr(addr: u64) -> Option<(String, u64)> {
    if addr < 0x10000 {
        return None;
    }
    let mut hm: HMODULE = std::ptr::null_mut();
    let got = unsafe { GetModuleHandleExW(6, addr as *const u16, &mut hm) } != 0 && !hm.is_null();
    if !got {
        return None;
    }
    let mut name_buf = [0u8; 260];
    let n = unsafe { GetModuleFileNameA(hm, name_buf.as_mut_ptr(), name_buf.len() as u32) } as usize;
    let full = std::str::from_utf8(&name_buf[..n]).unwrap_or("?");
    let base_name = full.rsplit('\\').next().unwrap_or(full);
    let rva = addr.saturating_sub(hm as u64);
    Some((format!("{base_name}+{rva:#x}"), hm as u64))
}

fn crash_log_both(msg: &str) {
    log_line(msg);
    let t = START_TIME
        .get_or_init(Instant::now)
        .elapsed()
        .as_secs_f64();
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(build_dir().join("snap_native.log"))
    {
        let _ = writeln!(f, "[{t:8.3}s] [CRASH_DIAG] {msg}");
        let _ = f.flush();
    }
}

#[path = "../../minidump.rs"]
mod minidump;

unsafe extern "system" fn diagnostic_crash_handler(info: *mut EXCEPTION_POINTERS) -> i32 {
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
        // Ignore benign C++ / debugger / RPC / thread-name / WinRT / OutputDebugString exceptions
        // BEFORE capturing a minidump so a benign exception never burns the one-shot dump flag.
        if matches!(
            code,
            0xE06D_7363
                | 0x406D_1388
                | 0x0000_06BA
                | 0x4001_0006
                | 0x4001_000A
                | 0x4008_0201
                | 0x4008_0202
        ) {
            return 0;
        }
        if !native_blackbox_capture(1, code, info.cast()) {
            minidump::capture(info.cast(), crash_log_both);
        }
        static CRASH_LOG_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = CRASH_LOG_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        if seq > 32 {
            return 0;
        }
        let tid = GetCurrentThreadId();
        let rip = (*ctx).Rip;
        let main_base = GetModuleHandleW(std::ptr::null()) as u64;
        let loc = format_module_addr(rip)
            .map(|(s, _)| s)
            .unwrap_or_else(|| format!("{rip:#x}"));
        let access_info = if code == 0xC000_0005 && (*rec).NumberParameters >= 2 {
            let rw = if (*rec).ExceptionInformation[0] == 0 {
                "READ"
            } else if (*rec).ExceptionInformation[0] == 1 {
                "WRITE"
            } else {
                "EXEC"
            };
            format!(" ({rw} addr={:#x})", (*rec).ExceptionInformation[1])
        } else {
            String::new()
        };
        crash_log_both(&format!(
            "CRASH EXCEPTION [#{seq}] tid={tid} code={code:#010x} at {loc}{access_info} | RIP={:#x} RSP={:#x} RBP={:#x} RAX={:#x} RBX={:#x} RCX={:#x} RDX={:#x} RSI={:#x} RDI={:#x} R8={:#x} R9={:#x} R10={:#x} R11={:#x} R12={:#x} R13={:#x} R14={:#x} R15={:#x}",
            (*ctx).Rip,
            (*ctx).Rsp,
            (*ctx).Rbp,
            (*ctx).Rax,
            (*ctx).Rbx,
            (*ctx).Rcx,
            (*ctx).Rdx,
            (*ctx).Rsi,
            (*ctx).Rdi,
            (*ctx).R8,
            (*ctx).R9,
            (*ctx).R10,
            (*ctx).R11,
            (*ctx).R12,
            (*ctx).R13,
            (*ctx).R14,
            (*ctx).R15,
        ));
        if rip >= 0x10000 && is_committed_range(rip, 16) {
            let mut ib = [0u8; 16];
            std::ptr::copy_nonoverlapping(rip as *const u8, ib.as_mut_ptr(), 16);
            crash_log_both(&format!("  [RIP bytes]: {:02x?}", ib));
        }
        if code == 0xC000_0005 {
            let rcx = (*ctx).Rcx;
            if rcx >= 0x10000 && is_committed_range(rcx, 64) {
                let mut qs = [0u64; 8];
                std::ptr::copy_nonoverlapping(rcx as *const u64, qs.as_mut_ptr(), 8);
                crash_log_both(&format!("  [RCX+0..64]: {:016x?}", qs));
            }
            let rdi = (*ctx).Rdi;
            if rdi >= 0x10000 && is_committed_range(rdi, 0x80) {
                let mut qs = [0u64; 16];
                std::ptr::copy_nonoverlapping(rdi as *const u64, qs.as_mut_ptr(), 16);
                crash_log_both(&format!("  [RDI+0..0x80]: {:016x?}", qs));
            }
            if is_committed_range(main_base + 0x9e1dac0, 24)
                && is_committed_range(main_base + 0x71bfb08, 8)
            {
                let h1 = *((main_base + 0x9e1dac0) as *const u64);
                let hsz = *((main_base + 0x9e1dac8) as *const u64);
                let pt = *((main_base + 0x71bfb08) as *const u64);
                if rcx >= h1 && rcx < h1.saturating_add(hsz) && pt >= 0x10000 {
                    let p64 = (rcx - h1) >> 16;
                    if is_committed_range(pt + p64 * 8, 8) {
                        let e = *((pt + p64 * 8) as *const u64);
                        crash_log_both(&format!(
                            "  PAGE_TABLE[p64={p64:#x}] = {e:#018x} (bits0_1={} mask={:#06x} flags18_19={:#x})",
                            e & 3,
                            (e >> 2) & 0xffff,
                            (e >> 18) & 3
                        ));
                    }
                }
            }
        }
        if code == 0x0000_087D || code == 0xC000_0005 || code == 0x8000_0003 {
            native_poll_debug_messages(true);
        }
        // Full x64 call-stack unwind via RtlLookupFunctionEntry + RtlVirtualUnwind
        let mut blame_pcs = [0u64; 8];
        let n_blame_pcs = unwind_ctx_raw(&*ctx, &mut blame_pcs);
        if let Some(blame_msg) = crate::pc_mods::attribute_unhandled_crash_lockfree(
            code,
            rip,
            &blame_pcs[..n_blame_pcs],
        ) {
            crash_log_both(&blame_msg);
        }
        let frames = unwind_ctx_chain(&*ctx, 32);
        if !frames.is_empty() {
            crash_log_both(&format!("  Call stack (unwind): {}", frames.join(" <- ")));
        }
        // Raw RSP scan across all loaded modules as backup for leaf/no-pdata frames
        let rsp = (*ctx).Rsp;
        let mut trace = String::new();
        let mut seen_cnt = 0usize;
        for i in 0..96usize {
            let slot = rsp.saturating_add((i * 8) as u64);
            if !is_committed_range(slot, 8) {
                break;
            }
            let v = *(slot as *const u64);
            if let Some((sym, _)) = format_module_addr(v) {
                trace.push_str(&format!(" {sym}"));
                seen_cnt += 1;
                if seen_cnt >= 24 {
                    break;
                }
            }
        }
        if !trace.is_empty() {
            crash_log_both(&format!("  Stack scan:{trace}"));
        }
        // Dump sibling threads for all fatal unhandled exceptions (including 0xC000001D / 0xC0000005 / 0x80000003).
        if seq == 1 {
            dump_all_threads_at_crash(tid);
        }
    }
    0 // EXCEPTION_CONTINUE_SEARCH (log-only diagnostic — zero interception, zero recovery!)
}

/// Exported entry called by `gta6pc.exe` `.gta6pc` entry trampoline BEFORE CRT startup!
#[unsafe(no_mangle)]
pub extern "C" fn gta6_pc_early_init(temp_path_w: *mut u16) {
    if EARLY_INIT_DONE.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = START_TIME.set(Instant::now());
    let log_dir = build_dir();
    let _ = std::fs::create_dir_all(&log_dir);
    if let Ok(f) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(log_dir.join("snap.log"))
    {
        let _ = LOG_FILE.set(Mutex::new(f));
    }
    install_platform_panic_hook();
    // Default ON unless explicitly disabled with `GTA6_CRASH_LOG=0` so unhandled crashes always
    // record minidump + faulting RIP/RVA + all thread stacks + worker ops.
    let crash_log_on = !std::env::var("GTA6_CRASH_LOG").is_ok_and(|v| v.trim() == "0");
    if crash_log_on {
        unsafe { SetUnhandledExceptionFilter(Some(diagnostic_crash_handler)) };
    }
    pc_log!(
        "=== snap Native Windows Platform Services (snap_platform.dll) | panic_hook=ON | crash_log={} ===",
        if crash_log_on { "ON (unhandled-only)" } else { "OFF" }
    );
    pc_log!("Assets root: {}", assets_dir().display());
    unsafe { init_exe_root_paths(temp_path_w) };
    crate::pc_ro_reuse::early_init();
    crate::pc_addon_packs::early_init();
    crate::diag_f9_replay::early_init();
    if std::env::var("GTA6_DIAG_TEST_PANIC").is_ok_and(|v| v.trim() == "platform") {
        let _ = std::panic::catch_unwind(|| {
            panic!("GTA6_DIAG_TEST_PANIC triggered in gta6_platform");
        });
    }
    spawn_circuit_breaker();
    crate::pc_mods::early_init();
    crate::pc_phone_probe::init();
}

// =============================================================================
// Pre-CRT Startup-Once Unpacker for In-Image Compressed Embedded PC Shaders
// =============================================================================

const EMB_SH_PACK_MAGIC: u32 = 0x3148_5345; // "ESH1"

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EmbShChunk {
    pub rva: u32,
    pub len: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EmbShPackDesc {
    pub magic: u32,
    pub sh0_unpacked_len: u32,
    pub sh0_chunk_count: u32,
    pub sh0_chunks_rva: u32,
    pub sh0_out_ptr_rva: u32,
    pub sh1_unpacked_len: u32,
    pub sh1_chunk_count: u32,
    pub sh1_chunks_rva: u32,
    pub sh1_out_ptr_rva: u32,
}

static EMB_SH0_UNPACKED: OnceLock<Vec<u8>> = OnceLock::new();
static EMB_SH1_UNPACKED: OnceLock<Vec<u8>> = OnceLock::new();

pub(crate) fn lz77_decompress_exact(src: &[u8], expected_len: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(expected_len);
    let mut i = 0usize;
    while i < src.len() {
        let tag = src[i];
        i += 1;
        if tag < 128 {
            let lit_len = (tag as usize) + 1;
            if i.saturating_add(lit_len) > src.len() {
                return None;
            }
            out.extend_from_slice(&src[i..i + lit_len]);
            i += lit_len;
        } else {
            let match_len = ((tag & 0x7F) as usize) + 3;
            if i.saturating_add(2) > src.len() {
                return None;
            }
            let dist = u16::from_le_bytes([src[i], src[i + 1]]) as usize;
            i += 2;
            if dist == 0 || dist > out.len() {
                return None;
            }
            for _ in 0..match_len {
                let b = out[out.len() - dist];
                out.push(b);
            }
        }
    }
    if out.len() == expected_len {
        Some(out)
    } else {
        None
    }
}

unsafe fn unpack_one_emb_shader(
    base: usize,
    chunks_rva: u32,
    chunk_count: u32,
    unpacked_len: u32,
    out_ptr_rva: u32,
    slot: &'static OnceLock<Vec<u8>>,
    label: &str,
) {
    let buf = slot.get_or_init(|| {
        let chunks = unsafe {
            std::slice::from_raw_parts(
                (base + chunks_rva as usize) as *const EmbShChunk,
                chunk_count as usize,
            )
        };
        let total_packed: usize = chunks.iter().map(|c| c.len as usize).sum();
        let mut packed = Vec::with_capacity(total_packed);
        for c in chunks {
            let part = unsafe {
                std::slice::from_raw_parts((base + c.rva as usize) as *const u8, c.len as usize)
            };
            packed.extend_from_slice(part);
        }
        lz77_decompress_exact(&packed, unpacked_len as usize).unwrap_or_else(|| {
            panic!(
                "gta6_pc_unpack_emb_shaders: {label} LZ77 decode failed (packed={total_packed}B, expected={unpacked_len}B, chunks={chunk_count})"
            )
        })
    });
    unsafe {
        *((base + out_ptr_rva as usize) as *mut usize) = buf.as_ptr() as usize;
    }
}

/// Startup-once export invoked from `snap.exe` EntryPoint before CRT startup.
/// Decompresses the two cooked PC embedded shaders stored in W^X in-image RO caves
/// and publishes their static buffer addresses into `.xbld` BSS pointer slots.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_unpack_emb_shaders(desc_ptr: *const EmbShPackDesc) {
    if desc_ptr.is_null() {
        return;
    }
    let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
    if base == 0 {
        return;
    }
    let desc = unsafe { *desc_ptr };
    assert_eq!(
        desc.magic, EMB_SH_PACK_MAGIC,
        "gta6_pc_unpack_emb_shaders: bad magic {:#x}",
        desc.magic
    );
    unsafe {
        unpack_one_emb_shader(
            base,
            desc.sh0_chunks_rva,
            desc.sh0_chunk_count,
            desc.sh0_unpacked_len,
            desc.sh0_out_ptr_rva,
            &EMB_SH0_UNPACKED,
            "Sh#1",
        );
        unpack_one_emb_shader(
            base,
            desc.sh1_chunks_rva,
            desc.sh1_chunk_count,
            desc.sh1_unpacked_len,
            desc.sh1_out_ptr_rva,
            &EMB_SH1_UNPACKED,
            "Sh#2",
        );
    }
    pc_log!(
        "Unpacked in-image cooked PC embedded shaders: Sh#1={}B ({} chunks) Sh#2={}B ({} chunks)",
        desc.sh0_unpacked_len,
        desc.sh0_chunk_count,
        desc.sh1_unpacked_len,
        desc.sh1_chunk_count
    );
}

// =============================================================================
// Native Streaming Pool Read-Side Guard (`Pool1` DStorage synchronization)
// =============================================================================

pub struct VmemReadGuard(Option<extern "C" fn()>);
impl Drop for VmemReadGuard {
    #[inline]
    fn drop(&mut self) {
        if let Some(f) = self.0 {
            f();
        }
    }
}

#[inline]
pub fn vmem_read_guard() -> VmemReadGuard {
    let api = native_api();
    if let (Some(lk), Some(ulk)) = (api.vm_rlk, api.vm_rulk) {
        lk();
        VmemReadGuard(Some(ulk))
    } else {
        VmemReadGuard(None)
    }
}

// =============================================================================
// Pure Windows CPU RAM allocators (`xmem.dll` dropped completely via `pe_relinker`;
// ZERO Xbox `dwAllocAttributes`, ZERO Xbox `MEM_GRAPHICS`/`PartitionId` flags!)
// =============================================================================

const HEAP_PC6_MAGIC: usize = 0x4845_4150_5F50_4336; // "HEAP_PC6"
const E_OUTOFMEMORY: i32 = 0x8007_000E_u32 as i32;

static PLATFORM_HEAP_SMALL_LIVE_BYTES: AtomicU64 = AtomicU64::new(0);
static PLATFORM_HEAP_SMALL_COUNT: AtomicU64 = AtomicU64::new(0);
static PLATFORM_HEAP_LARGE_LIVE_BYTES: AtomicU64 = AtomicU64::new(0);
static PLATFORM_HEAP_LARGE_COUNT: AtomicU64 = AtomicU64::new(0);
static PLATFORM_VALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
static PLATFORM_VALLOC_HIGH_LIVE_BYTES: AtomicU64 = AtomicU64::new(0);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PlatformMemStats {
    pub heap_small_live_bytes: u64,
    pub heap_small_count: u64,
    pub heap_large_live_bytes: u64,
    pub heap_large_count: u64,
    pub valloc_calls: u64,
    pub valloc_high_live_bytes: u64,
    pub bink_open_total: u64,
    pub bink_close_total: u64,
    pub bink_live_handles: u64,
    pub bink_live_mf_tracks: u64,
    pub bink_live_iyuv_1f_bytes: u64,
    pub bink_frames_decoded: u64,
    pub ds_open_files: u64,
    pub ds_live_queues: u64,
    pub ds_inflight_reqs: u64,
    pub ds_inflight_buf_bytes: u64,
    pub ds_peak_inflight_buf_bytes: u64,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_fill_platform_mem_stats(out: *mut PlatformMemStats) {
    if out.is_null() {
        return;
    }
    unsafe {
        *out = PlatformMemStats {
            heap_small_live_bytes: PLATFORM_HEAP_SMALL_LIVE_BYTES.load(Ordering::Relaxed),
            heap_small_count: PLATFORM_HEAP_SMALL_COUNT.load(Ordering::Relaxed),
            heap_large_live_bytes: PLATFORM_HEAP_LARGE_LIVE_BYTES.load(Ordering::Relaxed),
            heap_large_count: PLATFORM_HEAP_LARGE_COUNT.load(Ordering::Relaxed),
            valloc_calls: PLATFORM_VALLOC_CALLS.load(Ordering::Relaxed),
            valloc_high_live_bytes: PLATFORM_VALLOC_HIGH_LIVE_BYTES.load(Ordering::Relaxed),
            bink_open_total: crate::pc_bink::BINK_OPEN_COUNT.load(Ordering::Relaxed),
            bink_close_total: crate::pc_bink::BINK_CLOSE_COUNT.load(Ordering::Relaxed),
            bink_live_handles: crate::pc_bink::BINK_LIVE_HANDLES.load(Ordering::Relaxed),
            bink_live_mf_tracks: crate::pc_bink::BINK_LIVE_MF_TRACKS.load(Ordering::Relaxed),
            bink_live_iyuv_1f_bytes: crate::pc_bink::BINK_LIVE_IYUV_FRAME_BYTES.load(Ordering::Relaxed),
            bink_frames_decoded: crate::pc_bink::BINK_FRAMES_DECODED.load(Ordering::Relaxed),
            ds_open_files: crate::pc_storage::DS_OPEN_FILES.load(Ordering::Relaxed),
            ds_live_queues: crate::pc_storage::DS_LIVE_QUEUES.load(Ordering::Relaxed),
            ds_inflight_reqs: crate::pc_storage::DS_INFLIGHT_REQS.load(Ordering::Relaxed),
            ds_inflight_buf_bytes: crate::pc_storage::DS_INFLIGHT_BUF_BYTES.load(Ordering::Relaxed),
            ds_peak_inflight_buf_bytes: crate::pc_storage::DS_PEAK_INFLIGHT_BUF_BYTES
                .load(Ordering::Relaxed),
        };
    }
}

#[inline]
unsafe fn query_valloc_region_bytes(ptr: *const c_void) -> u64 {
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    let got = unsafe {
        VirtualQuery(
            ptr,
            &mut mbi,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if got != 0 && mbi.BaseAddress == ptr as *mut c_void {
        mbi.RegionSize as u64
    } else {
        0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_heap_alloc(dw_size: usize) -> *mut c_void {
    let sz = dw_size.max(16);
    if sz >= 65536 {
        let p = unsafe { VirtualAlloc(std::ptr::null(), sz, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        if !p.is_null() {
            let reg_sz = unsafe { query_valloc_region_bytes(p) }.max(((sz + 4095) & !4095) as u64);
            PLATFORM_HEAP_LARGE_LIVE_BYTES.fetch_add(reg_sz, Ordering::Relaxed);
            PLATFORM_HEAP_LARGE_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        return p;
    }
    // 64-byte aligned allocation with (size, magic) stored immediately preceding payload (`ptr - 16..ptr`).
    let layout = std::alloc::Layout::from_size_align(sz + 64, 64).unwrap();
    let raw = unsafe { std::alloc::alloc_zeroed(layout) };
    if raw.is_null() {
        return std::ptr::null_mut();
    }
    PLATFORM_HEAP_SMALL_LIVE_BYTES.fetch_add((sz + 64) as u64, Ordering::Relaxed);
    PLATFORM_HEAP_SMALL_COUNT.fetch_add(1, Ordering::Relaxed);
    unsafe {
        *(raw.add(48) as *mut usize) = sz;
        *(raw.add(56) as *mut usize) = HEAP_PC6_MAGIC;
        raw.add(64).cast()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_aligned_alloc_out(
    out_ptr: *mut *mut c_void,
    size: u32,
) -> i32 {
    if out_ptr.is_null() || size == 0 {
        return 0x8007_0057_u32 as i32;
    }
    let p = unsafe { gta6_pc_heap_alloc(size as usize) };
    unsafe { *out_ptr = p };
    if p.is_null() { E_OUTOFMEMORY } else { 0 }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_heap_free(p_address: *mut c_void) -> i32 {
    if p_address.is_null() {
        return 0;
    }
    let addr = p_address as usize;
    if (addr & 0xFFFF) == 0 {
        let reg_sz = unsafe { query_valloc_region_bytes(p_address) };
        if unsafe { VirtualFree(p_address, 0, MEM_RELEASE) } != 0 && reg_sz > 0 {
            let _ = PLATFORM_HEAP_LARGE_LIVE_BYTES.fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |c| Some(c.saturating_sub(reg_sz)),
            );
            let _ = PLATFORM_HEAP_LARGE_COUNT.fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |c| Some(c.saturating_sub(1)),
            );
        }
        return 0;
    }
    unsafe {
        let p = p_address as *mut u8;
        let magic = *(p.sub(8) as *const usize);
        if magic == HEAP_PC6_MAGIC {
            let sz = *(p.sub(16) as *const usize);
            let layout = std::alloc::Layout::from_size_align(sz + 64, 64).unwrap();
            std::alloc::dealloc(p.sub(64), layout);
            let _ = PLATFORM_HEAP_SMALL_LIVE_BYTES.fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |c| Some(c.saturating_sub((sz + 64) as u64)),
            );
            let _ = PLATFORM_HEAP_SMALL_COUNT.fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |c| Some(c.saturating_sub(1)),
            );
        } else {
            let reg_sz = query_valloc_region_bytes(p_address);
            if VirtualFree(p_address, 0, MEM_RELEASE) != 0 && reg_sz > 0 {
                let _ = PLATFORM_HEAP_LARGE_LIVE_BYTES.fetch_update(
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                    |c| Some(c.saturating_sub(reg_sz)),
                );
            }
        }
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_virtual_alloc(
    lp_address: *mut c_void,
    dw_size: usize,
    win_allocation_type: u32,
) -> *mut c_void {
    let mut win_type = win_allocation_type & (MEM_COMMIT | MEM_RESERVE);
    if win_type == 0 || (lp_address.is_null() && win_type == MEM_COMMIT) {
        win_type = MEM_RESERVE | MEM_COMMIT;
    }
    let is_commit = (win_type & MEM_COMMIT) != 0;
    let out = unsafe { VirtualAlloc(lp_address, dw_size, win_type, PAGE_READWRITE) };
    PLATFORM_VALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
    if out.is_null() {
        pc_log!(
            "WARN: gta6_pc_virtual_alloc(addr={lp_address:?}, sz={dw_size:#x}, type={win_allocation_type:#x}) failed"
        );
    } else {
        if mem_stats_enabled() && dw_size >= 16 * 1024 * 1024 {
            pc_log!(
                "[MEM_STATS] gta6_pc_virtual_alloc(lp={lp_address:?}, sz={:.2} MiB, raw_type={win_allocation_type:#x}, win_type={win_type:#x}) -> {out:?}",
                dw_size as f64 / (1024.0 * 1024.0)
            );
        }
        if is_commit {
            PLATFORM_VALLOC_HIGH_LIVE_BYTES.fetch_add(dw_size as u64, Ordering::Relaxed);
        }
    }
    out
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_virtual_free(
    lp_address: *mut c_void,
    dw_size: usize,
    dw_free_type: u32,
) -> i32 {
    if !lp_address.is_null() {
        let addr = lp_address as u64;
        if dw_free_type == MEM_RELEASE && dw_size == 0 {
            native_on_va_unmap(addr, 0);
        } else if dw_free_type == MEM_DECOMMIT {
            native_on_va_unmap(addr, dw_size as u64);
        }
        let sub_b = if dw_free_type == MEM_RELEASE && dw_size == 0 {
            unsafe { query_valloc_region_bytes(lp_address) }
        } else {
            dw_size as u64
        };
        if sub_b > 0 {
            let _ = PLATFORM_VALLOC_HIGH_LIVE_BYTES.fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |c| Some(c.saturating_sub(sub_b)),
            );
        }
    }
    unsafe { VirtualFree(lp_address, dw_size, dw_free_type) }
}

pub fn is_committed_range(addr: u64, len: usize) -> bool {
    if addr < 0x10000 || len == 0 || addr >= 0x0000_7fff_ffff_0000 {
        return false;
    }
    let mut cur = addr as usize;
    let mut total = 0usize;
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    while total < len {
        let r = unsafe {
            VirtualQuery(
                cur as *const c_void,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if r == 0 || mbi.State != MEM_COMMIT {
            return false;
        }
        if (mbi.Protect & (PAGE_NOACCESS | PAGE_GUARD)) != 0 {
            return false;
        }
        let reg_end = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
        if reg_end <= cur {
            return false;
        }
        total = total.saturating_add(reg_end - cur);
        cur = reg_end;
    }
    true
}

#[cfg(test)]
mod emb_sh_tests {
    use super::*;

    #[test]
    fn test_lz77_decompress_exact_literals_and_backref() {
        // Literal "ABCD" (tag=3), then back-ref match len=6 (tag=0x80|3), dist=2 ("CDCDCD")
        let packed = [3u8, b'A', b'B', b'C', b'D', 0x83, 2, 0];
        let out = lz77_decompress_exact(&packed, 10).expect("decode");
        assert_eq!(out, b"ABCDCDCDCD");
        // Truncated / length mismatch must fail cleanly (None)
        assert!(lz77_decompress_exact(&packed, 9).is_none());
        assert!(lz77_decompress_exact(&[0x80, 0, 0], 3).is_none());
    }

    #[test]
    fn test_platform_ram_breaker_pagefile_headstart_and_no_false_trip() {
        const MIB: u64 = 1024 * 1024;
        const GIB: u64 = 1024 * MIB;
        let (mut ps, mut pfl, mut pfc, mut prev_pf) = (0u32, 0u32, 0u32, 0u64);

        // 1. Strix Halo 64 GiB APU steady state (8-10 GiB free RAM & 288-505 MiB AvailPageFile):
        //    MUST NEVER trip even across 100 ticks!
        for _ in 0..100 {
            assert!(!eval_platform_ram_breaker(
                9 * GIB,
                343 * MIB,
                42 * GIB,
                &mut prev_pf,
                true,
                &mut ps,
                &mut pfl,
                &mut pfc,
            ));
        }
        assert_eq!((ps, pfl, pfc), (0, 0, 0));

        // 2. 16 GB PC with 5.22 GiB free RAM & 1.40 GiB AvailPageFile before Windows auto-grow: never trips.
        prev_pf = 0;
        for _ in 0..40 {
            assert!(!eval_platform_ram_breaker(
                5345 * MIB,
                1433 * MIB,
                24 * GIB,
                &mut prev_pf,
                true,
                &mut ps,
                &mut pfl,
                &mut pfc,
            ));
        }
        assert_eq!((ps, pfl, pfc), (0, 0, 0));

        // 3. Ample physical RAM (9 GiB) + genuine fixed-pagefile / full-disk exhaustion:
        //    - < 64 MiB critical: 12 ticks (3.0s) with native, 6 ticks (1.5s) without.
        (ps, pfl, pfc, prev_pf) = (0, 0, 0, 42 * GIB);
        for tick in 1..=12 {
            let tripped = eval_platform_ram_breaker(
                9 * GIB,
                48 * MIB,
                42 * GIB,
                &mut prev_pf,
                true,
                &mut ps,
                &mut pfl,
                &mut pfc,
            );
            assert_eq!(tripped, tick == 12);
        }
        (ps, pfl, pfc, prev_pf) = (0, 0, 0, 42 * GIB);
        for tick in 1..=22 {
            let tripped = eval_platform_ram_breaker(
                9 * GIB,
                100 * MIB,
                42 * GIB,
                &mut prev_pf,
                true,
                &mut ps,
                &mut pfl,
                &mut pfc,
            );
            assert_eq!(tripped, tick == 22);
        }

        // 4. Tight physical RAM (< 2.0 GiB) keeps strict 256 / 512 MiB floors + native head start:
        //    - Critical commit (< 256 MiB): with native present, waits 12 ticks (3.0s = +1.5s head start).
        (ps, pfl, pfc, prev_pf) = (0, 0, 0, 24 * GIB);
        for tick in 1..=12 {
            let tripped = eval_platform_ram_breaker(
                1500 * MIB,
                200 * MIB,
                24 * GIB,
                &mut prev_pf,
                true,
                &mut ps,
                &mut pfl,
                &mut pfc,
            );
            assert_eq!(tripped, tick == 12);
        }
        //    - Without native, trips at 6 ticks (1.5s).
        (ps, pfl, pfc, prev_pf) = (0, 0, 0, 24 * GIB);
        for tick in 1..=6 {
            let tripped = eval_platform_ram_breaker(
                1500 * MIB,
                200 * MIB,
                24 * GIB,
                &mut prev_pf,
                false,
                &mut ps,
                &mut pfl,
                &mut pfc,
            );
            assert_eq!(tripped, tick == 6);
        }
        //    - Sustained emergency (< 512 MiB): with native present, trips at 22 ticks (5.5s).
        (ps, pfl, pfc, prev_pf) = (0, 0, 0, 24 * GIB);
        for tick in 1..=22 {
            let tripped = eval_platform_ram_breaker(
                1500 * MIB,
                400 * MIB,
                24 * GIB,
                &mut prev_pf,
                true,
                &mut ps,
                &mut pfl,
                &mut pfc,
            );
            assert_eq!(tripped, tick == 22);
        }

        // 5. Active Windows pagefile expansion (+1 GiB) resets commit streaks mid-flight.
        (ps, pfl, pfc, prev_pf) = (0, 20, 10, 40 * GIB);
        assert!(!eval_platform_ram_breaker(
            1500 * MIB,
            200 * MIB,
            41 * GIB,
            &mut prev_pf,
            true,
            &mut ps,
            &mut pfl,
            &mut pfc,
        ));
        assert_eq!((pfl, pfc, prev_pf), (0, 0, 41 * GIB));
    }
}
