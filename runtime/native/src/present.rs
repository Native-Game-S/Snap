//! Phase 3.2: Native Windows Win32 Window, Flip-Model `IDXGISwapChain4`,
//! `Present`, Debug Layer InfoQueue Polling & Optional Pixel Readback Diagnostics.
//!
//! Replaces `runtime/gta6_win/src/pc_vram.rs`'s SwapChain / Present / Readback /
//! Frame telemetry paths directly inside `gta6_native.dll`.

#![allow(non_snake_case)]

use parking_lot::Mutex;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows_core::{Interface, PCWSTR};

use windows_sys::Win32::Foundation::{HINSTANCE, LRESULT, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    ClientToScreen, DEVMODEW, DISPLAY_DEVICEW, ENUM_CURRENT_SETTINGS, EnumDisplayDevicesW,
    EnumDisplaySettingsW, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromWindow,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows_sys::Win32::System::Threading::{
    ExitProcess, GetCurrentThreadId, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRect, CURSOR_SHOWING, CURSORINFO, ClipCursor, CreateWindowExA, DefWindowProcA,
    DestroyWindow, GWL_STYLE, GetClientRect, GetClipCursor, GetCursorInfo, GetWindowLongPtrW,
    GetWindowRect, HMENU, HTCLIENT, HWND_NOTOPMOST, HWND_TOP, IDC_ARROW, LoadCursorW,
    PostMessageW, PostQuitMessage, SIZE_MINIMIZED, SW_SHOW, SWP_FRAMECHANGED, SWP_NOOWNERZORDER,
    SWP_SHOWWINDOW, SetCursor, SetWindowLongPtrW, SetWindowPos, ShowCursor, ShowWindow,
    WA_INACTIVE, WM_ACTIVATE, WM_ACTIVATEAPP, WM_APP, WM_CLOSE, WM_DESTROY, WM_ENTERMENULOOP,
    WM_ENTERSIZEMOVE, WM_ERASEBKGND, WM_EXITMENULOOP, WM_EXITSIZEMOVE, WM_KEYDOWN, WM_KEYUP,
    WM_KILLFOCUS, WM_MOUSEMOVE, WM_MOVE, WM_SETCURSOR, WM_SETFOCUS, WM_SIZE, WM_SYSCOMMAND,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WS_MINIMIZEBOX, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_SYSMENU,
    WS_VISIBLE,
};

use crate::{cmdlist, descriptors, device, mem_support, pipeline, retire, safety, tex_cooked, vmem};

unsafe extern "system" {
    fn CreateEventW(
        attrs: *const c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *const u16,
    ) -> *mut c_void;
    fn CreateWaitableTimerExW(
        attrs: *const c_void,
        name: *const u16,
        flags: u32,
        desired_access: u32,
    ) -> *mut c_void;
    fn SetWaitableTimer(
        timer: *mut c_void,
        due_time: *const i64,
        period: i32,
        completion_routine: *const c_void,
        arg: *const c_void,
        resume: i32,
    ) -> i32;
}

pub static D3D12_DEBUG_ERRORS: AtomicU64 = AtomicU64::new(0);
pub static PRESENT_FRAME_COUNT: AtomicU64 = AtomicU64::new(0);
pub static WORLD_FRAME_COUNT: AtomicU64 = AtomicU64::new(0);
pub static WORLD_ANCHOR_FRAME: AtomicU64 = AtomicU64::new(0);
pub static WORLD_ANCHOR_QPC: AtomicU64 = AtomicU64::new(0);

static PERF_PRESENT_US: AtomicU64 = AtomicU64::new(0);
static PERF_EXECCL_US: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn current_frame() -> u64 {
    PRESENT_FRAME_COUNT.load(Ordering::Acquire)
}

#[inline]
pub fn perf_add_exec_cl(us: u64) {
    PERF_EXECCL_US.fetch_add(us, Ordering::Relaxed);
}

#[inline]
pub fn qpc_now_raw() -> u64 {
    let mut v = 0i64;
    unsafe { QueryPerformanceCounter(&mut v) };
    v as u64
}

#[inline]
pub fn qpc_freq_hz() -> f64 {
    static F: OnceLock<f64> = OnceLock::new();
    *F.get_or_init(|| {
        let mut f = 1i64;
        unsafe { QueryPerformanceFrequency(&mut f) };
        (f as f64).max(1.0)
    })
}

#[inline]
pub fn world_anchor_reached() -> bool {
    WORLD_ANCHOR_QPC.load(Ordering::Acquire) != 0
}

#[inline]
pub fn secs_since_world_anchor() -> Option<f64> {
    let a = WORLD_ANCHOR_QPC.load(Ordering::Acquire);
    if a == 0 {
        return None;
    }
    Some((qpc_now_raw().saturating_sub(a)) as f64 / qpc_freq_hz())
}

#[inline]
pub fn anchor_elapsed_ms() -> i64 {
    secs_since_world_anchor().map_or(-1, |s| (s * 1000.0) as i64)
}

pub static TELEPORT_SETTLED_QPC: AtomicU64 = AtomicU64::new(0);
pub static TELEPORT_SETTLED_ANC_US: AtomicU64 = AtomicU64::new(0);

#[cold]
/// Flushes any opt-in input recording / replay trajectory inside `gta6_platform.dll`
/// before clean `TerminateProcess` exits (`WM_DESTROY`, `SETTLE_AUTO_EXIT`, `ANCHOR_AUTO_EXIT`,
/// `WATCHDOG_MAX_SECONDS`). No-op (one atomic load inside platform) when recording/replay is OFF.
pub fn flush_platform_input_on_exit(reason_code: u32) {
    release_mouse_capture_on_exit();
    notify_platform_mods_shutdown();
    crate::buffer::d1_audit::flush_summary();
    crate::mem_support::d2_audit::flush_summary();
    crate::cmdlist::log_t2_upscale_summary();
    crate::cmdlist::log_t1_material_depth_summary();
    crate::fsr::log_summary();
    crate::ngx::log_summary();
    crate::framegen::shutdown_and_log_summary("exit");
    type FnFlush = extern "system" fn(u32);
    static FN: OnceLock<Option<FnFlush>> = OnceLock::new();
    let f_opt = *FN.get_or_init(|| unsafe {
        let h = GetModuleHandleA(b"snap_platform.dll\0".as_ptr());
        if h.is_null() {
            return None;
        }
        GetProcAddress(h, b"gta6_pc_input_flush_on_exit\0".as_ptr())
            .map(|p| std::mem::transmute::<_, FnFlush>(p))
    });
    if let Some(f) = f_opt {
        f(reason_code);
    }
}

/// Edge-triggered notification to `snap_platform.dll!gta6_pc_set_streaming_3d_active` so
/// background `pc-dstorage` workers run at full 4-thread throughput during boot/loading/warps
/// (`draws_per_frame < 100`) and cap active `zlib` concurrency during live 3D gameplay.
fn notify_platform_streaming_3d_active(wf_cur: u64, draws_per_frame: u64) {
    static CUR_ACTIVE: AtomicBool = AtomicBool::new(false);
    static LOW_DRAW_STREAK: AtomicU32 = AtomicU32::new(0);
    let want_active = if wf_cur > 0 && draws_per_frame >= 100 {
        LOW_DRAW_STREAK.store(0, Ordering::Relaxed);
        true
    } else if CUR_ACTIVE.load(Ordering::Relaxed) {
        // Require 2 consecutive low-draw frames before releasing 3D cap (loading/warp transition).
        let streak = LOW_DRAW_STREAK.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        streak < 2
    } else {
        false
    };
    if CUR_ACTIVE.load(Ordering::Relaxed) == want_active {
        return;
    }
    CUR_ACTIVE.store(want_active, Ordering::Release);
    type FnSet3d = extern "C" fn(u32);
    static FN: OnceLock<Option<FnSet3d>> = OnceLock::new();
    let f_opt = *FN.get_or_init(|| unsafe {
        let h = GetModuleHandleA(b"snap_platform.dll\0".as_ptr());
        if h.is_null() {
            return None;
        }
        GetProcAddress(h, b"gta6_pc_set_streaming_3d_active\0".as_ptr())
            .map(|p| std::mem::transmute::<_, FnSet3d>(p))
    });
    if let Some(f) = f_opt {
        f(u32::from(want_active));
    }
}

pub fn notify_teleport_settled() {
    let now_q = qpc_now_raw();
    let t_anc = secs_since_world_anchor().unwrap_or(0.0).max(0.0);
    let anc_us = ((t_anc * 1_000_000.0).round() as u64).saturating_add(1);
    let epoch_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0u128, |d| d.as_millis());
    if let Some(st_mtx) = SETTLE_CAP_TARGETS.get() {
        st_mtx.lock().0 = 0;
    }
    TELEPORT_SETTLED_ANC_US.store(anc_us, Ordering::Release);
    TELEPORT_SETTLED_QPC.store(now_q, Ordering::Release);
    safety::log_line(&format!(
        "TELEPORT_SETTLED_ANCHOR: Frame #{} wf=#{} t_anc={t_anc:.3}s epoch_ms={epoch_ms} qpc={now_q} qpc_freq={:.0}",
        current_frame(),
        WORLD_FRAME_COUNT.load(Ordering::Relaxed),
        qpc_freq_hz()
    ));
}

#[inline]
pub fn secs_since_teleport_settled() -> Option<f64> {
    let q = TELEPORT_SETTLED_QPC.load(Ordering::Acquire);
    if q == 0 {
        return None;
    }
    Some((qpc_now_raw().saturating_sub(q)) as f64 / qpc_freq_hz())
}

#[inline]
pub fn teleport_settled_anc_sec() -> Option<f64> {
    let us = TELEPORT_SETTLED_ANC_US.load(Ordering::Acquire);
    if us == 0 {
        return None;
    }
    Some((us.saturating_sub(1)) as f64 / 1_000_000.0)
}

#[inline]
pub fn teleport_settled_elapsed_ms() -> i64 {
    secs_since_teleport_settled().map_or(-1, |s| (s * 1000.0) as i64)
}

/// Optional env-gated exit time in seconds after `TELEPORT_SETTLED` (default OFF).
#[inline]
pub fn settle_exit_sec() -> Option<f64> {
    static V: OnceLock<Option<f64>> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_EXIT_AFTER_SETTLE_SEC")
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|&v| v > 0.0)
    })
}

#[inline]
pub fn prof_after_settle_cfg() -> Option<(f64, f64)> {
    static V: OnceLock<Option<(f64, f64)>> = OnceLock::new();
    *V.get_or_init(|| {
        let raw = std::env::var("GTA6_PROF_AFTER_SETTLE_SEC").ok()?;
        let (a, b) = raw.trim().split_once(':')?;
        let off = a.trim().parse::<f64>().ok()?;
        let dur = b.trim().parse::<f64>().ok()?;
        (off >= 0.0 && dur > 0.0).then_some((off, dur))
    })
}

#[derive(Clone, Copy)]
struct PresentPacerCfg {
    enabled: bool,
    target_fps: Option<f64>,
    only_3d: bool,
}

#[inline]
fn diag_present_pacer_cfg() -> PresentPacerCfg {
    static CFG: OnceLock<PresentPacerCfg> = OnceLock::new();
    *CFG.get_or_init(|| {
        let Ok(raw) = std::env::var("GTA6_DIAG_PRESENT_PACER") else {
            if let Some(cap) = crate::pc_settings::fps_cap_override() {
                if cap > 0 {
                    let fps = (cap.clamp(30, 500)) as f64;
                    safety::log_line(&format!(
                        "[PcSettings] Native Present FPS limiter active: target_fps={fps:.1} period_ms={:.3}",
                        1000.0 / fps
                    ));
                    return PresentPacerCfg {
                        enabled: true,
                        target_fps: Some(fps),
                        only_3d: false,
                    };
                }
            }
            return PresentPacerCfg {
                enabled: false,
                target_fps: None,
                only_3d: false,
            };
        };
        let s = raw.trim();
        if s.is_empty() || s == "0" || s.eq_ignore_ascii_case("off") {
            return PresentPacerCfg {
                enabled: false,
                target_fps: None,
                only_3d: false,
            };
        }
        if s.eq_ignore_ascii_case("log") || s.eq_ignore_ascii_case("unlocked") {
            safety::log_line("DIAG_PRESENT_PACER: mode=unlocked+timing_log (no Present wait)");
            return PresentPacerCfg {
                enabled: true,
                target_fps: None,
                only_3d: false,
            };
        }
        let (fps_part, only_3d) = if let Some(prefix) = s.strip_suffix(":3d") {
            (prefix.trim(), true)
        } else {
            (s, false)
        };
        if let Ok(fps) = fps_part.parse::<f64>() {
            if fps > 0.5 && fps <= 1000.0 {
                safety::log_line(&format!(
                    "DIAG_PRESENT_PACER: mode=paced target_fps={fps:.3} period_ms={:.3} only_3d={only_3d} (waitable timer before Present, read-only timing telemetry)",
                    1000.0 / fps
                ));
                return PresentPacerCfg {
                    enabled: true,
                    target_fps: Some(fps),
                    only_3d,
                };
            }
        }
        PresentPacerCfg {
            enabled: false,
            target_fps: None,
            only_3d: false,
        }
    })
}

struct HighResPacer {
    timer: *mut c_void,
    next_target_qpc: f64,
}
unsafe impl Send for HighResPacer {}

static LIVE_FPS_CAP_OVERRIDE: AtomicU32 = AtomicU32::new(u32::MAX);

/// Live-updates the WaitableTimer FPS limiter from PC Display Settings (`0` = uncapped, `30..=500` = capped).
pub fn set_live_fps_cap(cap: u32) {
    let clamped = if cap == 0 { 0 } else { cap.clamp(30, 500) };
    LIVE_FPS_CAP_OVERRIDE.store(clamped, Ordering::Release);
    safety::log_line(&format!(
        "[PcSettings] Live Present FPS limiter updated: cap={clamped} (0=uncapped)"
    ));
}

/// Frame rate limit in force (settings or `GTA6_DIAG_PRESENT_PACER`), if any.
pub fn active_fps_cap() -> Option<f64> {
    match LIVE_FPS_CAP_OVERRIDE.load(Ordering::Acquire) {
        u32::MAX => diag_present_pacer_cfg().target_fps,
        0 => None,
        cap => Some(f64::from(cap)),
    }
}

fn diag_present_pacer_wait(wf_cur: u64) -> f64 {
    // Low-latency SDKs apply the same FPS cap before simulation/input instead of right before Present.
    if crate::streamline::reflex_limits_fps()
        || crate::xess::xell_limits_fps()
        || crate::antilag2::limits_fps()
    {
        return 0.0;
    }
    let live_cap = LIVE_FPS_CAP_OVERRIDE.load(Ordering::Acquire);
    let (target_fps, only_3d) = if live_cap != u32::MAX {
        if live_cap == 0 {
            return 0.0;
        }
        (live_cap as f64, false)
    } else {
        let cfg = diag_present_pacer_cfg();
        let Some(tf) = cfg.target_fps else {
            return 0.0;
        };
        (tf, cfg.only_3d)
    };
    if only_3d && wf_cur == 0 {
        return 0.0;
    }
    static PACER: OnceLock<Mutex<HighResPacer>> = OnceLock::new();
    let mut st = PACER
        .get_or_init(|| {
            // CREATE_WAITABLE_TIMER_MANUAL_RESET (0x1) | CREATE_WAITABLE_TIMER_HIGH_RESOLUTION (0x2)
            // TIMER_ALL_ACCESS (0x1F0003)
            let mut h = unsafe { CreateWaitableTimerExW(std::ptr::null(), std::ptr::null(), 0x3, 0x001F_0003) };
            if h.is_null() {
                h = unsafe { CreateWaitableTimerExW(std::ptr::null(), std::ptr::null(), 0x1, 0x001F_0003) };
            }
            Mutex::new(HighResPacer {
                timer: h,
                next_target_qpc: 0.0,
            })
        })
        .lock();

    let freq = qpc_freq_hz();
    let period_ticks = freq / target_fps;
    let q0 = qpc_now_raw();
    let q0_f = q0 as f64;
    if st.next_target_qpc <= 0.0 {
        st.next_target_qpc = q0_f + period_ticks;
        return 0.0;
    }
    if q0_f >= st.next_target_qpc {
        // Frame overran target cadence: re-anchor to avoid burst catch-up.
        st.next_target_qpc = q0_f + period_ticks;
        return 0.0;
    }
    let target = st.next_target_qpc;
    let rem_us = (target - q0_f) * 1_000_000.0 / freq;
    if rem_us > 500.0 && !st.timer.is_null() {
        let sleep_100ns = -(((rem_us - 400.0) * 10.0) as i64);
        if sleep_100ns < 0 {
            unsafe {
                if SetWaitableTimer(st.timer, &sleep_100ns, 0, std::ptr::null(), std::ptr::null(), 0) != 0 {
                    let _ = WaitForSingleObject(st.timer, 100);
                }
            }
        }
    }
    while (qpc_now_raw() as f64) < target {
        std::hint::spin_loop();
    }
    let q1 = qpc_now_raw();
    st.next_target_qpc = target + period_ticks;
    ((q1.saturating_sub(q0)) as f64 * 1000.0) / freq
}

/// High-resolution half-frame pacing wait between interpolated frame `N-0.5` and real frame `N`.
/// Returns actual elapsed wait time in milliseconds.
fn pace_fg_half_frame(wait_ms: f64) -> f64 {
    if !wait_ms.is_finite() || wait_ms <= 0.25 {
        return 0.0;
    }
    static FG_TIMER: OnceLock<Mutex<usize>> = OnceLock::new();
    let timer_guard = FG_TIMER
        .get_or_init(|| {
            let mut h = unsafe {
                CreateWaitableTimerExW(std::ptr::null(), std::ptr::null(), 0x3, 0x001F_0003)
            };
            if h.is_null() {
                h = unsafe {
                    CreateWaitableTimerExW(std::ptr::null(), std::ptr::null(), 0x1, 0x001F_0003)
                };
            }
            Mutex::new(h as usize)
        })
        .lock();
    let timer_h = *timer_guard as *mut c_void;
    let freq = qpc_freq_hz();
    let q0 = qpc_now_raw();
    let target_ticks = q0 as f64 + (wait_ms * freq / 1000.0);
    let rem_us = wait_ms * 1000.0;
    if rem_us > 500.0 && !timer_h.is_null() {
        let sleep_100ns = -(((rem_us - 400.0) * 10.0) as i64);
        if sleep_100ns < 0 {
            unsafe {
                if SetWaitableTimer(timer_h, &sleep_100ns, 0, std::ptr::null(), std::ptr::null(), 0) != 0 {
                    let _ = WaitForSingleObject(timer_h, 50);
                }
            }
        }
    }
    while (qpc_now_raw() as f64) < target_ticks {
        std::hint::spin_loop();
    }
    let q1 = qpc_now_raw();
    ((q1.saturating_sub(q0)) as f64 * 1000.0) / freq
}

const TIMING_DOMAIN_COUNT: usize = 9;
const TIMING_DOMAIN_RVAS: [(&str, usize); TIMING_DOMAIN_COUNT] = [
    ("ab5d010", 0x0ab5_d010),
    ("abbef40", 0x0abb_ef40),
    ("74fa558", 0x074f_a558),
    ("a943768", 0x0a94_3768),
    ("856c6b4", 0x0856_c6b4),
    ("a943788", 0x0a94_3788),
    ("a958358", 0x0a95_8358), // +0x0c is 0x0a958364 (inlined clamp target)
    ("a958380", 0x0a95_8380),
    ("ab73138", 0x0ab7_3138),
];

#[derive(Clone, Copy, Default)]
struct TimingDomainSample {
    dt_f32: f32,
    seq_u32: u32,
    ms_u32: u32,
}

#[derive(Clone, Copy)]
struct TimingFrameRow {
    frame: u64,
    wf_idx: u64,
    t_anc_sec: f64,
    t_settle_sec: f64,
    qpc_raw: u64,
    qpc_delta_ticks: u64,
    qpc_delta_ms: f64,
    pacer_wait_ms: f64,
    rva_06849844_f32: f32,
    rva_06847660_f32: f32,
    rva_07453cc0_u8: u8,
    rva_07446258_ptr: u64,
    doms: [TimingDomainSample; TIMING_DOMAIN_COUNT],
}

#[inline]
pub fn diag_timing_dispatch_enabled() -> bool {
    crate::diag_hair_tick::enabled()
}

#[cold]
fn dump_timing_dispatch_tsv_now() {
    crate::diag_hair_tick::dump_all_tsv_now(&build_dir());
}

#[inline]
fn diag_timing_out_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        diag_present_pacer_cfg().enabled
            || diag_timing_dispatch_enabled()
            || std::env::var("GTA6_DIAG_TIMING_OUT")
                .is_ok_and(|s| !s.trim().is_empty() && s.trim() != "0")
    })
}

static TIMING_ROWS: OnceLock<Mutex<Vec<TimingFrameRow>>> = OnceLock::new();

fn diag_record_timing_frame(
    frame: u64,
    wf_idx: u64,
    t_anc_sec: f64,
    now_qpc: u64,
    prev_qpc: u64,
    pacer_wait_ms: f64,
) {
    if !diag_timing_out_enabled() {
        return;
    }
    // Verified identical .data RVAs in relinked gta6pc.exe (RVA range 0x067e2000..0x0abce398):
    const RVA_INV_FPS_FLOOR: usize = 0x0684_9844;
    const RVA_MIN_3000_FLOOR: usize = 0x0684_7660;
    const RVA_OLD_LOC_FLAG: usize = 0x0745_3cc0;
    const RVA_PARAM_VAL_PTR: usize = 0x0744_6258;

    static EXE_BASE: OnceLock<usize> = OnceLock::new();
    let base = *EXE_BASE.get_or_init(|| unsafe { GetModuleHandleA(std::ptr::null()) as usize });
    let mut doms = [TimingDomainSample::default(); TIMING_DOMAIN_COUNT];
    let (rva_06849844_f32, rva_06847660_f32, rva_07453cc0_u8, rva_07446258_ptr) = if base != 0 {
        unsafe {
            for (i, &(_, rva)) in TIMING_DOMAIN_RVAS.iter().enumerate() {
                doms[i] = TimingDomainSample {
                    dt_f32: std::ptr::read_volatile((base + rva + 0x0c) as *const f32),
                    seq_u32: std::ptr::read_volatile((base + rva + 0x04) as *const u32),
                    ms_u32: std::ptr::read_volatile((base + rva) as *const u32),
                };
            }
            (
                std::ptr::read_volatile((base + RVA_INV_FPS_FLOOR) as *const f32),
                std::ptr::read_volatile((base + RVA_MIN_3000_FLOOR) as *const f32),
                std::ptr::read_volatile((base + RVA_OLD_LOC_FLAG) as *const u8),
                std::ptr::read_volatile((base + RVA_PARAM_VAL_PTR) as *const u64),
            )
        }
    } else {
        (0.0, 0.0, 0, 0)
    };
    let qpc_delta_ticks = if prev_qpc > 0 {
        now_qpc.saturating_sub(prev_qpc)
    } else {
        0
    };
    let qpc_delta_ms = (qpc_delta_ticks as f64 * 1000.0) / qpc_freq_hz();
    let t_settle_sec = secs_since_teleport_settled().unwrap_or(-1.0);
    if crate::diag_hair_tick::enabled() {
        crate::diag_hair_tick::on_present_frame(
            base,
            frame,
            t_anc_sec,
            t_settle_sec,
            qpc_delta_ms,
            doms[1].dt_f32,
        );
    }
    let rows = TIMING_ROWS.get_or_init(|| Mutex::new(Vec::with_capacity(16384)));
    rows.lock().push(TimingFrameRow {
        frame,
        wf_idx,
        t_anc_sec,
        t_settle_sec,
        qpc_raw: now_qpc,
        qpc_delta_ticks,
        qpc_delta_ms,
        pacer_wait_ms,
        rva_06849844_f32,
        rva_06847660_f32,
        rva_07453cc0_u8,
        rva_07446258_ptr,
        doms,
    });
}

#[cold]
pub fn dump_timing_frames_tsv_now() {
    dump_timing_dispatch_tsv_now();
    let Some(mtx) = TIMING_ROWS.get() else {
        return;
    };
    let rows = mtx.lock().clone();
    if rows.is_empty() {
        return;
    }
    let out_path = std::env::var("GTA6_DIAG_TIMING_OUT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| build_dir().join("timing_frames.tsv"));
    use std::fmt::Write as _;
    use std::io::Write;
    if let Ok(mut f) = std::fs::File::create(&out_path) {
        let mut hdr = String::from(
            "frame\twf_idx\tt_anc_sec\tt_settle_sec\tqpc_raw\tqpc_delta_ticks\tqpc_delta_ms\tpacer_wait_ms\trva_06849844_f32\trva_06847660_f32\trva_07453cc0_u8\trva_07446258_ptr",
        );
        for &(nm, _) in &TIMING_DOMAIN_RVAS {
            let _ = write!(hdr, "\tdom_{nm}_dt_f32\tdom_{nm}_seq_u32\tdom_{nm}_ms_u32");
        }
        let _ = writeln!(f, "{hdr}");
        let mut line = String::with_capacity(512);
        for r in &rows {
            line.clear();
            let _ = write!(
                line,
                "{}\t{}\t{:.6}\t{:.6}\t{}\t{}\t{:.4}\t{:.4}\t{:.8}\t{:.8}\t{}\t0x{:016x}",
                r.frame,
                r.wf_idx,
                r.t_anc_sec,
                r.t_settle_sec,
                r.qpc_raw,
                r.qpc_delta_ticks,
                r.qpc_delta_ms,
                r.pacer_wait_ms,
                r.rva_06849844_f32,
                r.rva_06847660_f32,
                r.rva_07453cc0_u8,
                r.rva_07446258_ptr,
            );
            for d in &r.doms {
                let _ = write!(line, "\t{:.8}\t{}\t{}", d.dt_f32, d.seq_u32, d.ms_u32);
            }
            let _ = writeln!(f, "{line}");
        }
        safety::log_line(&format!(
            "DIAG_TIMING_OUT: wrote {} rows (9 domains) -> {}",
            rows.len(),
            out_path.display()
        ));
    }
}

#[cold]
pub fn dump_frame_times_tsv_now() {
    crate::profile::dump_frame_trace_tsv_now();
    dump_timing_frames_tsv_now();
    let Some(mtx) = ANCHOR_3D_TRACKER.get() else {
        return;
    };
    let pts = mtx.lock().frame_times_sec.clone();
    if pts.len() < 2 {
        return;
    }
    let settle_anc = teleport_settled_anc_sec();
    use std::io::Write;
    let tsv_path = build_dir().join("frame_times_3d.tsv");
    if let Ok(raw_f) = std::fs::File::create(&tsv_path) {
        let mut f = std::io::BufWriter::with_capacity(256 * 1024, raw_f);
        let _ = writeln!(f, "frame\twf_idx\tt_anc_sec\tt_settle_sec\tframe_ms");
        for (idx, w) in pts.windows(2).enumerate() {
            let dt_ms = (w[1].1 - w[0].1) * 1000.0;
            let t_set = settle_anc.map_or(-1.0, |sa| w[1].1 - sa);
            let _ = writeln!(
                f,
                "{}\t{}\t{:.6}\t{:.6}\t{:.4}",
                w[1].0,
                idx + 1,
                w[1].1,
                t_set,
                dt_ms
            );
        }
        let _ = f.flush();
    }
}

/// Optional env-gated 3D verification exit time in seconds after `WORLD_ANCHOR` (default OFF).
#[inline]
pub fn anchor_exit_sec() -> Option<f64> {
    static V: OnceLock<Option<f64>> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_ANCHOR_EXIT_SEC")
            .ok()
            .or_else(|| std::env::var("GTA6_PROF_EXIT_SEC").ok())
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|&v| v > 0.0)
    })
}

struct Anchor3dTracker {
    rt_dispatches_at_anchor: u64,
    rtas_builds_at_anchor: u64,
    frame_times_sec: Vec<(u64, f64)>,
}

static ANCHOR_3D_TRACKER: OnceLock<Mutex<Anchor3dTracker>> = OnceLock::new();

/// Pure helper deciding whether `SETTLE_AUTO_EXIT` / `ANCHOR_AUTO_EXIT` should defer to
/// `profile.rs`. When `GTA6_PROFILE=1` and `GTA6_PROF_AUTO_EXIT=1`, `profile.rs` owns exit;
/// when `GTA6_PROF_AUTO_EXIT=0`, defer ONLY until `profile_report.txt` has been written so
/// `GTA6_EXIT_AFTER_SETTLE_SEC` still triggers clean frame-boundary exit instead of falling
/// through to `GTA6_MAX_SECONDS`.
#[inline]
pub(crate) fn should_defer_auto_exit_to_profile(
    prof_enabled: bool,
    trace_mode: bool,
    prof_auto_exit: bool,
    report_written: bool,
) -> bool {
    prof_enabled && !trace_mode && (prof_auto_exit || !report_written)
}

fn record_and_maybe_exit_anchor_3d(frame: u64, wf_cur: u64, rt_disp_now: u64, rtas_now: u64) {
    if wf_cur == 0 {
        return;
    }
    let Some(t_anc) = secs_since_world_anchor() else {
        return;
    };
    let mtx = ANCHOR_3D_TRACKER.get_or_init(|| {
        Mutex::new(Anchor3dTracker {
            rt_dispatches_at_anchor: rt_disp_now,
            rtas_builds_at_anchor: rtas_now,
            frame_times_sec: Vec::with_capacity(8192),
        })
    });
    let mut tr = mtx.lock();
    if wf_cur == 1 {
        tr.rt_dispatches_at_anchor = rt_disp_now;
        tr.rtas_builds_at_anchor = rtas_now;
        tr.frame_times_sec.clear();
    }
    tr.frame_times_sec.push((frame, t_anc));
    crate::rg_pool::rg_trace_on_present(frame, t_anc);

    if let (Some(exit_settle), Some(t_settle), Some(settle_anc)) = (
        settle_exit_sec(),
        secs_since_teleport_settled(),
        teleport_settled_anc_sec(),
    ) {
        let prof_defers_exit = should_defer_auto_exit_to_profile(
            crate::profile::enabled(),
            crate::profile::trace_mode(),
            crate::profile::auto_exit_enabled(),
            crate::profile::report_written(),
        );
        if !prof_defers_exit && t_settle >= exit_settle {
            safety::mark_clean_exit();
            if !safety::try_claim_clean_exit() {
                drop(tr);
                return;
            }
            crate::osd::shutdown();
            let (off_s, dur_s) = prof_after_settle_cfg().unwrap_or((2.0, 30.0));
            let w0 = settle_anc + off_s;
            let w1 = w0 + dur_s;
            let mut dts: Vec<(u64, f64, f64)> = Vec::new();
            for w in tr.frame_times_sec.windows(2) {
                if w[1].1 >= w0 && w[1].1 <= w1 {
                    let dt_ms = ((w[1].1 - w[0].1) * 1000.0).max(0.001);
                    dts.push((w[1].0, w[1].1, dt_ms));
                }
            }
            drop(tr);
            dump_frame_times_tsv_now();
            // DIAG-ONLY (GTA6_DIAG_AR=1, default OFF): one `enabled()` load, then no-op.
            crate::diag_ar::flush_now();
            crate::vram_ledger::flush_now();
            log_render_1to1_verify(frame, wf_cur, "SETTLE_AUTO_EXIT");
            crate::stutter::flush_on_exit("SETTLE_AUTO_EXIT");
            crate::mem_stats::on_clean_exit_mem_stats("SETTLE_AUTO_EXIT");
            flush_platform_input_on_exit(1);
            if !dts.is_empty() {
                let n = dts.len();
                let f_first = dts.first().unwrap().0;
                let f_last = dts.last().unwrap().0;
                let sum_ms: f64 = dts.iter().map(|x| x.2).sum();
                let avg_ms = sum_ms / (n as f64);
                let avg_fps = 1000.0 / avg_ms.max(1e-6);
                let mut sorted_asc: Vec<f64> = dts.iter().map(|x| x.2).collect();
                sorted_asc.sort_by(|a, b| a.total_cmp(b));
                let pct_asc = |p: f64| -> f64 {
                    let idx = (((n - 1) as f64) * p).round() as usize;
                    sorted_asc[idx.min(n - 1)]
                };
                let med_ms = pct_asc(0.50);
                let p90_ms = pct_asc(0.90);
                let p99_ms = pct_asc(0.99);
                let max_ms = sorted_asc[n - 1];
                let k1 = ((n as f64 * 0.01).ceil() as usize).clamp(1, n);
                let k01 = ((n as f64 * 0.001).ceil() as usize).clamp(1, n);
                let low1_ms = sorted_asc[n - k1..].iter().sum::<f64>() / (k1 as f64);
                let low01_ms = sorted_asc[n - k01..].iter().sum::<f64>() / (k01 as f64);
                let cnt_gt = |thr: f64| sorted_asc.iter().filter(|&&v| v > thr).count();
                let c_cap60 = sorted_asc.iter().filter(|&&v| v <= 17.2).count();
                let (c167, c20, c25, c333, c50) = (
                    cnt_gt(16.7),
                    cnt_gt(20.0),
                    cnt_gt(25.0),
                    cnt_gt(33.3),
                    cnt_gt(50.0),
                );
                safety::log_line(&format!(
                    "TELEPORT_STEADY_SUMMARY (t_anc={w0:.2}..{w1:.2}s, t_settle={off_s:.1}..{:.1}s): frames={n} (#{f_first}..#{f_last}) sum={sum_ms:.1}ms avg={avg_ms:.2}ms/f ({avg_fps:.2}fps) med={med_ms:.2}ms p90={p90_ms:.2}ms p99={p99_ms:.2}ms 1%_low[worst_{k1}]={low1_ms:.2}ms ({:.2}fps) 0.1%_low[worst_{k01}]={low01_ms:.2}ms ({:.2}fps) max={max_ms:.2}ms",
                    off_s + dur_s,
                    1000.0 / low1_ms.max(1e-6),
                    1000.0 / low01_ms.max(1e-6),
                ));
                crate::dxr::log_static_blas_lru_summary();
                safety::log_line(&format!(
                    "TELEPORT_STEADY_THRESHOLDS (n={n}): >16.7ms={c167}({:.1}%) >20ms={c20}({:.1}%) >25ms={c25}({:.1}%) >33.3ms={c333}({:.1}%) >50ms={c50}({:.1}%) | near_60hz_cap(<=17.2ms)={c_cap60}({:.1}%)",
                    (c167 as f64) * 100.0 / (n as f64),
                    (c20 as f64) * 100.0 / (n as f64),
                    (c25 as f64) * 100.0 / (n as f64),
                    (c333 as f64) * 100.0 / (n as f64),
                    (c50 as f64) * 100.0 / (n as f64),
                    (c_cap60 as f64) * 100.0 / (n as f64),
                ));
            }
            drain_video_rec_on_exit();
            crate::user_mark::flush_on_exit("SETTLE_AUTO_EXIT");
            if OUTDOOR_CAP_STATE.load(Ordering::Relaxed) == 2 {
                drain_outdoor_caps_on_exit();
            }
            safety::log_line(&format!(
                "SETTLE_AUTO_EXIT: triggered cleanly at Frame #{frame} (t_anc={t_anc:.2}s, t_settle={t_settle:.2}s)"
            ));
            let _ = crate::pipeline::flush_disk_cache_bounded(std::time::Duration::from_secs(2));
            crate::pipeline::log_pso_and_com_exit_summary("SETTLE_AUTO_EXIT");
            log_debug_error_summary("SETTLE_AUTO_EXIT");
            crate::timer_res::shutdown("SETTLE_AUTO_EXIT", true);
            // Use `ExitProcess(0)` rather than `TerminateProcess` on clean exit so loaded GPU
            // driver DLLs (`nvwgf2umx.dll`, `amdxc64.dll`, `D3D12Core.dll`) run `DLL_PROCESS_DETACH`
            // and flush shader cache index/TOC files (`DXCache\*.toc`) to disk while skipping RAGE CRT atexit.
            #[allow(unreachable_code)]
            { unsafe { ExitProcess(0) }; return; }
        }
    }

    let Some(exit_sec) = anchor_exit_sec() else {
        return;
    };
    let prof_defers_exit = should_defer_auto_exit_to_profile(
        crate::profile::enabled(),
        crate::profile::trace_mode(),
        crate::profile::auto_exit_enabled(),
        crate::profile::report_written(),
    );
    if prof_defers_exit || t_anc < exit_sec {
        return;
    }
    safety::mark_clean_exit();
    if !safety::try_claim_clean_exit() {
        drop(tr);
        return;
    }
    crate::osd::shutdown();

    let rt_disp_3d = rt_disp_now.saturating_sub(tr.rt_dispatches_at_anchor);
    let rtas_3d = rtas_now.saturating_sub(tr.rtas_builds_at_anchor);

    let window_stats = |pts: &[(u64, f64)], t0: f64, t1: f64| -> (usize, u64, u64, f64, f64, f64) {
        let slice: Vec<(u64, f64)> = pts
            .iter()
            .copied()
            .filter(|&(_, t)| t >= t0 && t <= t1)
            .collect();
        if slice.len() < 2 {
            return (0, 0, 0, 0.0, 0.0, 0.0);
        }
        let f_first = slice.first().unwrap().0;
        let f_last = slice.last().unwrap().0;
        let dt = (slice.last().unwrap().1 - slice.first().unwrap().1).max(1e-6);
        let intervals = slice.len() - 1;
        let ms = (dt * 1000.0) / (intervals as f64);
        let fps = (intervals as f64) / dt;
        (intervals, f_first, f_last, dt, ms, fps)
    };

    // Exact per-frame durations (1 entry per frame, zero multi-frame averaging)
    let window_lows = |pts: &[(u64, f64)], t0: f64, t1: f64| -> (usize, usize, f64, f64, usize, f64, f64, f64) {
        let mut dts_ms: Vec<f64> = Vec::with_capacity(pts.len());
        for w in pts.windows(2) {
            let t_end = w[1].1;
            if t_end >= t0 && t_end <= t1 {
                let dt_ms = ((w[1].1 - w[0].1) * 1000.0).max(0.001);
                dts_ms.push(dt_ms);
            }
        }
        if dts_ms.is_empty() {
            return (0, 0, 0.0, 0.0, 0, 0.0, 0.0, 0.0);
        }
        dts_ms.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
        let n = dts_ms.len();
        let k_1pct = ((n as f64 * 0.01).ceil() as usize).clamp(1, n);
        let k_01pct = ((n as f64 * 0.001).ceil() as usize).clamp(1, n);
        let avg_1pct = dts_ms[..k_1pct].iter().sum::<f64>() / (k_1pct as f64);
        let avg_01pct = dts_ms[..k_01pct].iter().sum::<f64>() / (k_01pct as f64);
        let max_1f = dts_ms[0];
        (
            n,
            k_1pct,
            avg_1pct,
            1000.0 / avg_1pct.max(1e-6),
            k_01pct,
            avg_01pct,
            1000.0 / avg_01pct.max(1e-6),
            max_1f,
        )
    };

    let pts = &tr.frame_times_sec;
    let (n_all, f0_all, f1_all, dt_all, ms_all, fps_all) = window_stats(pts, 0.0, exit_sec + 1.0);
    let (n_30_60, f0_30, f1_30, dt_30, ms_30, fps_30) = window_stats(pts, 30.0, 60.0);
    let (nf_all, k1_all, low1_ms_all, low1_fps_all, k01_all, low01_ms_all, low01_fps_all, max1f_all) =
        window_lows(pts, 0.0, exit_sec + 1.0);
    let (nf_30, k1_30, low1_ms_30, low1_fps_30, k01_30, low01_ms_30, low01_fps_30, max1f_30) =
        window_lows(pts, 30.0, 60.0);

    // Dump exact per-frame durations (1 row per frame) to build/frame_times_3d.tsv
    dump_timing_frames_tsv_now();
    {
        use std::io::Write;
        let tsv_path = build_dir().join("frame_times_3d.tsv");
        if let Ok(mut f) = std::fs::File::create(&tsv_path) {
            let _ = writeln!(f, "frame\twf_idx\tt_anc_sec\tframe_ms");
            for (idx, w) in pts.windows(2).enumerate() {
                let dt_ms = (w[1].1 - w[0].1) * 1000.0;
                let _ = writeln!(f, "{}\t{}\t{:.6}\t{:.4}", w[1].0, idx + 1, w[1].1, dt_ms);
            }
        }
    }

    // Fixed 10s buckets [0..10], [10..20], ..., [80..90]
    let n_buckets = ((exit_sec.round() as usize) / 10).max(1);
    let mut bucket_strs = Vec::with_capacity(n_buckets);
    let mut worst_bucket = (0usize, 0usize, 0.0f64, 0.0f64, 0.0f64);
    for b in 0..n_buckets {
        let b0 = (b * 10) as f64;
        let b1 = ((b + 1) * 10) as f64;
        let (nb, _, _, dtb, msb, fpsb) = window_stats(pts, b0, b1);
        bucket_strs.push(format!("[{:.0}..{:.0}s: {}f {:.2}ms/f={:.2}fps]", b0, b1, nb, msb, fpsb));
        if nb > 0 && msb > worst_bucket.3 {
            worst_bucket = (b * 10, (b + 1) * 10, dtb, msb, fpsb);
        }
    }

    // Exact worst sliding 10.0s window inside [0..exit_sec]
    let mut worst_slide = (0.0f64, 0.0f64, 0usize, 0.0f64, 0.0f64);
    let mut j = 0usize;
    for i in 0..pts.len() {
        let t_start = pts[i].1;
        if t_start + 9.5 > t_anc {
            break;
        }
        while j + 1 < pts.len() && pts[j + 1].1 <= t_start + 10.0 {
            j += 1;
        }
        if j > i {
            let dt = pts[j].1 - t_start;
            if dt >= 9.0 {
                let cnt = j - i;
                let ms = (dt * 1000.0) / (cnt as f64);
                let fps = (cnt as f64) / dt;
                if ms > worst_slide.3 {
                    worst_slide = (t_start, pts[j].1, cnt, ms, fps);
                }
            }
        }
    }

    drop(tr);
    log_render_1to1_verify(frame, wf_cur, "ANCHOR_AUTO_EXIT");
    crate::stutter::flush_on_exit("ANCHOR_AUTO_EXIT");
    crate::mem_stats::on_clean_exit_mem_stats("ANCHOR_AUTO_EXIT");
    flush_platform_input_on_exit(2);
    crate::profile::flush_report_on_exit("anchor auto-exit");
    let rtg_hit = crate::dxr_geom_sidecar::sidecar_hit_count();
    let rtg_miss = crate::dxr_geom_sidecar::missing_sidecar_count();
    let rtg_live = crate::dxr_geom_sidecar::sidecar_live_count();
    safety::log_line(&format!(
        "ANCHOR_3D_SUMMARY (t_anc=0..{t_anc:.2}s): 3d_rt_dispatches={rt_disp_3d} 3d_rtas_builds={rtas_3d} rt_geom=(hit={rtg_hit}/miss={rtg_miss}/live={rtg_live}) | steady_30_60s=({n_30_60}f #{f0_30}..#{f1_30} / {dt_30:.3}s => {ms_30:.2} ms/f = {fps_30:.2} fps) | overall_0_{exit_sec:.0}s=({n_all}f #{f0_all}..#{f1_all} / {dt_all:.3}s => {ms_all:.2} ms/f = {fps_all:.2} fps) | slowest_10s_bucket=({}..{}s / {:.3}s => {:.2} ms/f = {:.2} fps) | slowest_10s_sliding=({:.2}..{:.2}s {}f => {:.2} ms/f = {:.2} fps)",
        worst_bucket.0,
        worst_bucket.1,
        worst_bucket.2,
        worst_bucket.3,
        worst_bucket.4,
        worst_slide.0,
        worst_slide.1,
        worst_slide.2,
        worst_slide.3,
        worst_slide.4,
    ));
    safety::log_line(&format!(
        "ANCHOR_3D_LOWS_1F: overall_0_{exit_sec:.0}s=({nf_all}f: 1%_low[worst_{k1_all}f]={low1_ms_all:.2} ms/f={low1_fps_all:.2} fps, 0.1%_low[worst_{k01_all}f]={low01_ms_all:.2} ms/f={low01_fps_all:.2} fps, max_1f={max1f_all:.2} ms) | steady_30_60s=({nf_30}f: 1%_low[worst_{k1_30}f]={low1_ms_30:.2} ms/f={low1_fps_30:.2} fps, 0.1%_low[worst_{k01_30}f]={low01_ms_30:.2} ms/f={low01_fps_30:.2} fps, max_1f={max1f_30:.2} ms)"
    ));
    safety::log_line(&format!("ANCHOR_3D_10S_BUCKETS: {}", bucket_strs.join(" ")));
    drain_video_rec_on_exit();
    crate::user_mark::flush_on_exit("ANCHOR_AUTO_EXIT");
    if OUTDOOR_CAP_STATE.load(Ordering::Relaxed) == 2 {
        drain_outdoor_caps_on_exit();
    }
    safety::log_line(&format!(
        "ANCHOR_AUTO_EXIT: triggered cleanly at Frame #{frame} (t_anc={t_anc:.2}s)"
    ));
    let _ = crate::pipeline::flush_disk_cache_bounded(std::time::Duration::from_secs(2));
    crate::pipeline::log_pso_and_com_exit_summary("ANCHOR_AUTO_EXIT");
    log_debug_error_summary("ANCHOR_AUTO_EXIT");
    crate::timer_res::shutdown("ANCHOR_AUTO_EXIT", true);
    unsafe { ExitProcess(0) };
}

#[inline]
fn perf_disable_probe_pixels() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("GTA6_PERF_DISABLE_PROBE_PIXELS").is_ok_and(|s| s == "1"))
}

fn build_dir() -> PathBuf {
    std::env::var("GTA6_BUILD_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(r"build"))
}

pub fn desktop_physical_size() -> Option<(u32, u32)> {
    unsafe {
        let mut dm: DEVMODEW = std::mem::zeroed();
        dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        if EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut dm) != 0
            && dm.dmPelsWidth >= 640
            && dm.dmPelsHeight >= 360
        {
            Some((dm.dmPelsWidth & !1, dm.dmPelsHeight & !1))
        } else {
            None
        }
    }
}

static LIVE_DISPLAY_WH: AtomicU64 = AtomicU64::new(0);
static PENDING_DISPLAY_RES_WH: AtomicU64 = AtomicU64::new(0);
static PENDING_DISPLAY_REQ: Mutex<Option<(u32, bool, u32, u32)>> = Mutex::new(None);

#[derive(Clone, Debug)]
pub struct DxgiOutputInfo {
    pub index: u32,
    pub name: String,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub modes: Vec<(u32, u32)>,
}

pub fn current_refresh_hz() -> u32 {
    unsafe {
        let mut dm: DEVMODEW = std::mem::zeroed();
        dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        if EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut dm) != 0
            && dm.dmDisplayFrequency >= 24
            && dm.dmDisplayFrequency <= 1000
        {
            dm.dmDisplayFrequency
        } else {
            60
        }
    }
}

pub fn current_window_borderless() -> bool {
    ENGINE_BORDERLESS.load(Ordering::Acquire)
}

pub fn set_live_display_size(w: u32, h: u32) {
    let cw = (w.clamp(640, 7680)) & !1;
    let ch = (h.clamp(360, 4320)) & !1;
    LIVE_DISPLAY_WH.store(((cw as u64) << 32) | (ch as u64), Ordering::Release);
}

pub fn display_size() -> (u32, u32) {
    let live = LIVE_DISPLAY_WH.load(Ordering::Acquire);
    if live != 0 {
        return ((live >> 32) as u32, (live & 0xFFFF_FFFF) as u32);
    }
    static SZ: OnceLock<(u32, u32)> = OnceLock::new();
    *SZ.get_or_init(|| {
        if let Ok(v) = std::env::var("GTA6_DISPLAY_MODE") {
            let s = v.trim().to_ascii_lowercase();
            match s.as_str() {
                "" | "auto" | "desktop" => {}
                "720p" => return (1280, 720),
                "900p" => return (1600, 900),
                "1080p" => return (1920, 1080),
                "1440p" => return (2560, 1440),
                "4k" | "2160p" => return (3840, 2160),
                _ => {
                    if let Some((a, b)) = s.split_once('x') {
                        if let (Ok(w), Ok(h)) = (a.parse::<u32>(), b.parse::<u32>()) {
                            if w >= 640 && h >= 360 {
                                return (w & !1, h & !1);
                            }
                        }
                    }
                }
            }
        }
        if let Some((w, h)) = crate::pc_settings::display_resolution_override() {
            safety::log_line(&format!(
                "[PcSettings] settings.json display resolution -> {w}x{h}"
            ));
            return (w, h);
        }
        // Pinned Series X native 4K baseline (100% internal scale, no auto-follow desktop).
        // Players explicitly choose their preferred resolution in SnapLauncher or in-game settings.
        (3840, 2160)
    })
}

/// Enumerates real Windows display outputs and hardware-supported modes via Win32 GDI
/// (`EnumDisplayDevicesW` + `EnumDisplaySettingsW`), working identically on real GPUs and WARP.
pub fn enumerate_dxgi_outputs_and_modes() -> Vec<DxgiOutputInfo> {
    const DISPLAY_DEVICE_ATTACHED_TO_DESKTOP: u32 = 0x0000_0001;
    let mut out = Vec::new();
    let mut dev_idx = 0u32;
    while dev_idx < 16 {
        let mut dd: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
        dd.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
        if unsafe { EnumDisplayDevicesW(std::ptr::null(), dev_idx, &mut dd, 0) } == 0 {
            break;
        }
        dev_idx += 1;
        if (dd.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP) == 0 {
            continue;
        }
        let mut cur_dm: DEVMODEW = unsafe { std::mem::zeroed() };
        cur_dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        if unsafe { EnumDisplaySettingsW(dd.DeviceName.as_ptr(), ENUM_CURRENT_SETTINGS, &mut cur_dm) } == 0 {
            continue;
        }
        let (left, top) = unsafe {
            (
                cur_dm.Anonymous1.Anonymous2.dmPosition.x,
                cur_dm.Anonymous1.Anonymous2.dmPosition.y,
            )
        };
        let mon_w = cur_dm.dmPelsWidth & !1;
        let mon_h = cur_dm.dmPelsHeight & !1;
        let right = left + (mon_w as i32);
        let bottom = top + (mon_h as i32);

        let end = dd.DeviceName.iter().position(|&c| c == 0).unwrap_or(dd.DeviceName.len());
        let raw = String::from_utf16_lossy(&dd.DeviceName[..end]);
        let out_idx = out.len() as u32;
        let dev_short = raw.trim_start_matches(r"\\.\");
        let name = if crate::ui_is_zh_hans() {
            format!("显示器 {} ({mon_w}x{mon_h}) {dev_short}", out_idx + 1)
        } else {
            format!("Display {} ({mon_w}x{mon_h}) {dev_short}", out_idx + 1)
        };

        let mut modes: Vec<(u32, u32)> = Vec::new();
        let mut mode_idx = 0u32;
        while mode_idx < 512 {
            let mut dm: DEVMODEW = unsafe { std::mem::zeroed() };
            dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            if unsafe { EnumDisplaySettingsW(dd.DeviceName.as_ptr(), mode_idx, &mut dm) } == 0 {
                break;
            }
            mode_idx += 1;
            let w = dm.dmPelsWidth & !1;
            let h = dm.dmPelsHeight & !1;
            if w >= 1280 && h >= 720 && w <= 7680 && h <= 4320 {
                modes.push((w, h));
            }
        }
        if mon_w >= 1280 && mon_h >= 720 {
            modes.push((mon_w, mon_h));
        }
        for &(cw, ch) in &[(1280u32, 720u32), (1600, 900), (1920, 1080), (2560, 1440), (3840, 2160)] {
            if mon_w == 0 || (cw <= mon_w && ch <= mon_h) {
                modes.push((cw, ch));
            }
        }
        let (cur_w, cur_h) = display_size();
        if cur_w >= 640 && cur_h >= 360 {
            modes.push((cur_w, cur_h));
        }
        modes.sort_unstable();
        modes.dedup();
        out.push(DxgiOutputInfo {
            index: out_idx,
            name,
            left,
            top,
            right,
            bottom,
            modes,
        });
    }
    if out.is_empty() {
        let (dw, dh) = desktop_physical_size().unwrap_or_else(display_size);
        let mut modes = vec![(1280, 720), (1600, 900), (1920, 1080), (2560, 1440), (3840, 2160), (dw, dh)];
        let (cur_w, cur_h) = display_size();
        modes.push((cur_w, cur_h));
        modes.retain(|&(w, h)| w <= dw.max(cur_w) && h <= dh.max(cur_h));
        modes.sort_unstable();
        modes.dedup();
        out.push(DxgiOutputInfo {
            index: 0,
            name: if crate::ui_is_zh_hans() {
                format!("主显示器 ({dw}x{dh})")
            } else {
                format!("Primary Display ({dw}x{dh})")
            },
            left: 0,
            top: 0,
            right: dw as i32,
            bottom: dh as i32,
            modes,
        });
    }
    out
}

/// Queues a live monitor/window-mode/resolution update to run safely on the Win32 window thread
/// and resize the SwapChain buffers on the next Present frame.
pub fn request_live_display_apply(output_index: u32, borderless: bool, width: u32, height: u32) {
    let cw = (width.clamp(640, 7680)) & !1;
    let ch = (height.clamp(360, 4320)) & !1;
    set_live_display_size(cw, ch);
    *PENDING_DISPLAY_REQ.lock() = Some((output_index, borderless, cw, ch));
    PENDING_DISPLAY_RES_WH.store(((cw as u64) << 32) | (ch as u64), Ordering::Release);
    PENDING_RESIZE_BUFFERS.store(true, Ordering::Release);
    let raw_hwnd = ENGINE_HWND.load(Ordering::Acquire);
    if raw_hwnd != 0 {
        unsafe {
            let _ = PostMessageW(
                raw_hwnd as windows_sys::Win32::Foundation::HWND,
                WM_APP_DISPLAY_APPLY,
                0,
                0,
            );
        }
    }
    safety::log_line(&format!(
        "[PcSettings][Display] queued live display apply: output={output_index} borderless={borderless} res={cw}x{ch}"
    ));
}

unsafe fn apply_pending_display_on_wnd_thread(hwnd: windows_sys::Win32::Foundation::HWND) {
    let Some((output_index, borderless, req_w, req_h)) = PENDING_DISPLAY_REQ.lock().take() else {
        return;
    };
    let outputs = enumerate_dxgi_outputs_and_modes();
    let target_mon = outputs
        .get(output_index as usize)
        .or_else(|| outputs.first());
    let (mx, my, mw, mh) = if let Some(m) = target_mon {
        (m.left, m.top, (m.right - m.left).max(640), (m.bottom - m.top).max(360))
    } else {
        let (dw, dh) = desktop_physical_size().unwrap_or((req_w, req_h));
        (0, 0, dw as i32, dh as i32)
    };
    ENGINE_BORDERLESS.store(borderless, Ordering::Release);
    if borderless {
        let style = (WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX | WS_VISIBLE) as isize;
        unsafe {
            SetWindowLongPtrW(hwnd, GWL_STYLE, style);
            SetWindowPos(
                hwnd,
                HWND_TOP,
                mx,
                my,
                mw,
                mh,
                SWP_FRAMECHANGED | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            );
        }
        safety::log_line(&format!(
            "[PcSettings][Display] WndThread applied borderless on output={output_index} rect=({mx},{my} {mw}x{mh}) buf={req_w}x{req_h}"
        ));
    } else {
        let style = (WS_OVERLAPPEDWINDOW | WS_VISIBLE) as isize;
        let cw = (req_w as i32).min(mw);
        let ch = (req_h as i32).min(mh);
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: cw,
            bottom: ch,
        };
        unsafe { AdjustWindowRect(&mut rc, WS_OVERLAPPEDWINDOW, 0) };
        let ow = rc.right - rc.left;
        let oh = rc.bottom - rc.top;
        let wx = mx + ((mw - ow) / 2).max(0);
        let wy = my + ((mh - oh) / 2).max(0);
        unsafe {
            SetWindowLongPtrW(hwnd, GWL_STYLE, style);
            SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                wx,
                wy,
                ow,
                oh,
                SWP_FRAMECHANGED | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            );
        }
        safety::log_line(&format!(
            "[PcSettings][Display] WndThread applied windowed on output={output_index} client={cw}x{ch} outer={ow}x{oh} at ({wx},{wy})"
        ));
    }
    PENDING_RESIZE_BUFFERS.store(true, Ordering::Release);
}

const RVA_ENG_OUT_W: usize = 0x08fd_c560;
const RVA_ENG_OUT_H: usize = 0x091a_c9fc;
const RVA_ENG_RENDER_W: usize = 0x099f_ecf8;
const RVA_ENG_RENDER_H: usize = 0x099f_ecfc;
const RVA_ENG_MAX_RENDER_W: usize = 0x08fd_c558;
const RVA_ENG_MAX_RENDER_H: usize = 0x08fd_c55c;
const RVA_RAGE_HEAP_ALLOC: usize = 0x04f9_7130;
const RVA_RAGE_SC_DIM_W: usize = 0x075e_6fe0;
const RVA_RAGE_SC_DIM_H: usize = 0x075e_6fe4;
const RVA_RAGE_G_SC_W: usize = 0x0a94_38cc;
const RVA_RAGE_G_SC_H: usize = 0x0a94_38d0;
const RVA_RAGE_ASPECT_RATIO: usize = 0x0a94_3960;

/// Collects deduplicated, even-aligned PC display modes for RAGE's native output mode table
/// (`0x05a38910`), ensuring non-16:9 panels (16:10 `2560x1600`, 21:9 `3440x1440`, etc.) and any
/// configured custom resolution always match exactly in `FindClosestDisplayMode` (`0x05c46eb0`).
fn collect_rage_display_modes(
    enumerated: &[(u32, u32)],
    active: (u32, u32),
    desktop: Option<(u32, u32)>,
) -> Vec<(u32, u32)> {
    const BASELINE_MODES: [(u32, u32); 8] = [
        (1280, 720),
        (1664, 936),
        (1920, 1080),
        (1920, 1200),
        (2560, 1440),
        (2560, 1600),
        (3440, 1440),
        (3840, 2160),
    ];
    let mut modes = Vec::with_capacity(enumerated.len() + BASELINE_MODES.len() + 2);
    let mut push_valid = |(w, h): (u32, u32)| {
        let ew = w & !1;
        let eh = h & !1;
        if (640..=7680).contains(&ew) && (360..=4320).contains(&eh) {
            modes.push((ew, eh));
        }
    };
    for &m in enumerated {
        push_valid(m);
    }
    for m in BASELINE_MODES {
        push_valid(m);
    }
    if let Some(d) = desktop {
        push_valid(d);
    }
    push_valid(active);
    modes.sort_unstable();
    modes.dedup();
    modes
}

/// Replaces Xbox's hardcoded 5-mode 16:9 TV table builder (`0x05a38910`) at build time with real
/// Windows PC display mode enumeration so RAGE's `CVideoSettings::PopulateSgaInitParams`
/// (`0x01e0fb30 -> 0x05c46eb0`) never snaps 16:10 / 21:9 / custom PC resolutions back to 16:9.
pub unsafe fn enum_display_modes_rage(adapter: *mut u8) {
    if adapter.is_null() {
        return;
    }
    let base = crate::big0::exe_base();
    if base == 0 {
        return;
    }
    let active = display_size();
    let desktop = desktop_physical_size();
    let (desk_w, desk_h) = desktop.unwrap_or(active);
    let enumerated: Vec<(u32, u32)> = enumerate_dxgi_outputs_and_modes()
        .into_iter()
        .flat_map(|o| o.modes)
        .collect();
    let modes = collect_rage_display_modes(&enumerated, active, desktop);

    const MODE_STRIDE: usize = 0x2c;
    const DXGI_FMT_R8G8B8A8_UNORM: u8 = 0x1c;
    let total_bytes = modes.len() * MODE_STRIDE;

    unsafe {
        // Exact adapter/output[0] header fields initialized by original 0x05a38910:
        //   +0x154 = output count (1), +0x4cc = 1, +0x158..0x298 = output[0] (0x140 bytes).
        *(adapter.add(0x154) as *mut u32) = 1;
        *(adapter.add(0x4cc) as *mut u32) = 1;
        std::ptr::write_bytes(adapter.add(0x158), 0, 0x140);

        // output[0].DeviceName (WCHAR[32] at +0x158): "PC\0"
        let name_ptr = adapter.add(0x158) as *mut u16;
        *name_ptr.add(0) = b'P' as u16;
        *name_ptr.add(1) = b'C' as u16;
        *name_ptr.add(2) = 0;

        // output[0].DesktopCoordinates (RECT at output+0x40 = adapter+0x198): (0, 0, desk_w, desk_h)
        // Read by FindClosestDisplayMode Pass 3 (0x05c47036) & DisplayAdapter::vt[0] (0x02475ce1).
        *(adapter.add(0x198) as *mut i32) = 0;
        *(adapter.add(0x19c) as *mut i32) = 0;
        *(adapter.add(0x1a0) as *mut i32) = desk_w as i32;
        *(adapter.add(0x1a4) as *mut i32) = desk_h as i32;

        // Allocate via RAGE's native heap allocator (0x04f97130) so DisplayAdapter::~DisplayAdapter
        // (0x02475f1f -> 0x04d9c130) frees it cleanly on shutdown.
        let rage_alloc: unsafe extern "C" fn(usize) -> *mut u8 =
            std::mem::transmute(base + RVA_RAGE_HEAP_ALLOC);
        let buf = if total_bytes > 0 {
            rage_alloc(total_bytes)
        } else {
            std::ptr::null_mut()
        };
        if !buf.is_null() {
            std::ptr::write_bytes(buf, 0, total_bytes);
            for (i, &(w, h)) in modes.iter().enumerate() {
                let entry = buf.add(i * MODE_STRIDE);
                *(entry.add(0x00) as *mut u32) = w;
                *(entry.add(0x04) as *mut u32) = h;
                *(entry.add(0x08) as *mut u32) = 60;
                *(entry.add(0x0c) as *mut u32) = 1;
                *entry.add(0x10) = DXGI_FMT_R8G8B8A8_UNORM;
            }
            *(adapter.add(0x26c) as *mut u32) = modes.len() as u32;
            *(adapter.add(0x288) as *mut *mut u8) = buf;
        } else {
            *(adapter.add(0x26c) as *mut u32) = 0;
            *(adapter.add(0x288) as *mut *mut u8) = std::ptr::null_mut();
        }
    }
    safety::log_line(&format!(
        "[NativeDisplayModes] enumerated {} PC modes for RAGE output (active={}x{}, desktop={}x{})",
        modes.len(),
        active.0,
        active.1,
        desk_w,
        desk_h
    ));
}

/// Reads RAGE's live SwapChain dimensions (`SC_DIM` at `exe+0x075e6fe0/fe4`), returning `None`
/// before `sga::Device::Init` (`0x02478481 -> 0x05eb24f0`) populates them.
pub fn read_engine_swapchain_dims() -> Option<(u32, u32)> {
    let base = crate::big0::exe_base();
    if base == 0 {
        return None;
    }
    let (w, h) = unsafe {
        (
            std::ptr::read_volatile((base + RVA_RAGE_SC_DIM_W) as *const u32),
            std::ptr::read_volatile((base + RVA_RAGE_SC_DIM_H) as *const u32),
        )
    };
    (w >= 640 && h >= 360).then_some((w, h))
}

/// Reads RAGE's live SwapChain global dimensions (`G_SC` at `exe+0x0a9438cc/d0`).
pub fn read_engine_g_sc_dims() -> Option<(u32, u32)> {
    let base = crate::big0::exe_base();
    if base == 0 {
        return None;
    }
    let (w, h) = unsafe {
        (
            std::ptr::read_volatile((base + RVA_RAGE_G_SC_W) as *const u32),
            std::ptr::read_volatile((base + RVA_RAGE_G_SC_H) as *const u32),
        )
    };
    (w >= 640 && h >= 360).then_some((w, h))
}

/// Reads RAGE's live rendered aspect ratio (`exe+0x0a943960`, set by `0x01e0fcc4`/`0x0224357a`/
/// `0x01eb9b1b`), falling back to `None` when not yet initialized.
pub fn read_engine_aspect_ratio() -> Option<f32> {
    let base = crate::big0::exe_base();
    if base == 0 {
        return None;
    }
    let aspect = unsafe { std::ptr::read_volatile((base + RVA_RAGE_ASPECT_RATIO) as *const f32) };
    (aspect.is_finite() && (0.5..=5.0).contains(&aspect)).then_some(aspect)
}

static LAST_ENG_3D_DIMS: AtomicU64 = AtomicU64::new(0);
static ENG_3D_SIZE_CHANGES: AtomicU64 = AtomicU64::new(0);

fn read_engine_render_dims() -> ((u32, u32), (u32, u32), (u32, u32)) {
    let base = crate::big0::exe_base();
    if base == 0 {
        return ((0, 0), (0, 0), (0, 0));
    }
    unsafe {
        let ow = *((base + RVA_ENG_OUT_W) as *const u32);
        let oh = *((base + RVA_ENG_OUT_H) as *const u32);
        let rw = *((base + RVA_ENG_RENDER_W) as *const u32);
        let rh = *((base + RVA_ENG_RENDER_H) as *const u32);
        let mw = *((base + RVA_ENG_MAX_RENDER_W) as *const u32);
        let mh = *((base + RVA_ENG_MAX_RENDER_H) as *const u32);
        ((ow, oh), (rw, rh), (mw, mh))
    }
}

fn monitor_and_maybe_log_render_1to1(frame: u64, wf_cur: u64) {
    if wf_cur > 0 {
        let ((ow, oh), (rw, rh), (mw, mh)) = read_engine_render_dims();
        let pack = ((ow as u64 & 0xFFFF) << 48)
            | ((oh as u64 & 0xFFFF) << 32)
            | ((rw as u64 & 0xFFFF) << 16)
            | (rh as u64 & 0xFFFF);
        let prev = LAST_ENG_3D_DIMS.swap(pack, Ordering::Relaxed);
        if prev != 0 && prev != pack {
            let c = ENG_3D_SIZE_CHANGES.fetch_add(1, Ordering::Relaxed) + 1;
            safety::log_line(&format!(
                "WARN: Engine 3D render dims changed (#{c}) at Frame #{frame} (wf=#{wf_cur}): out={ow}x{oh} render={rw}x{rh} max={mw}x{mh}"
            ));
        }
    }
    if frame == 60 || wf_cur == 1 || wf_cur == 2 {
        let stage = if wf_cur == 1 {
            "WORLD_ANCHOR"
        } else if wf_cur == 2 {
            "3D_FRAME_2"
        } else {
            "STARTUP_F60"
        };
        log_render_1to1_verify(frame, wf_cur, stage);
    }
}

pub fn log_render_1to1_verify(frame: u64, wf_cur: u64, stage: &str) {
    let ((ow, oh), (rw, rh), (mw, mh)) = read_engine_render_dims();
    let ((dw_3d, dh_3d, df_3d), pass_resizes) = cmdlist::main_3d_depth_info();
    let q_w = if rw > 0 { rw } else { ow };
    let q_h = if rh > 0 { rh } else { oh };
    let ((d_cnt, d_fmts), (c_cnt, c_fmts)) = crate::image::scene_targets_for_dim(q_w, q_h);
    let sub_w = (ow * 2) / 3;
    let sub_h = (oh * 2) / 3;
    let ((sub_d_cnt, _), (sub_c_cnt, _)) = if (sub_w, sub_h) != (q_w, q_h) {
        crate::image::scene_targets_for_dim(sub_w, sub_h)
    } else {
        ((0, Vec::new()), (0, Vec::new()))
    };
    let eng_changes = ENG_3D_SIZE_CHANGES.load(Ordering::Relaxed);
    let total_changes = eng_changes + pass_resizes;
    let depth_str = if dw_3d > 0 {
        format!("{dw_3d}x{dh_3d}(active_dsv_fmt={df_3d},dsvs={d_cnt},fmts={d_fmts:?})")
    } else {
        format!("{q_w}x{q_h}(dsvs={d_cnt},fmts={d_fmts:?})")
    };
    safety::log_line(&format!(
        "RENDER_1TO1_VERIFY[{stage} f=#{frame} wf=#{wf_cur}]: output={ow}x{oh} 3d_render={rw}x{rh} 3d_max={mw}x{mh} main_3d_depth={depth_str} main_3d_color={q_w}x{q_h}(rts={c_cnt},fmts={c_fmts:?}) sub_2_3_targets({sub_w}x{sub_h})={} size_changes_in_3d={total_changes}",
        sub_d_cnt + sub_c_cnt
    ));
    if dw_3d > 0 && q_w > 0 && (dw_3d != q_w || dh_3d != q_h) {
        safety::log_line(&format!(
            "WARN: RENDER_1TO1_VERIFY[{stage}] RenderGraph depth/color dimension split detected! main_3d_depth={dw_3d}x{dh_3d} != main_3d_color={q_w}x{q_h} (output={ow}x{oh})"
        ));
    }
}

/// Uncapped per-ID and per-(ID, resource-name) D3D12 Debug Layer error tracker
/// (diagnostic-only, active only when `debug_enabled`).
const DEBUG_BY_OBJ_MAX_KEYS: usize = 512;

struct DebugErrorTracker {
    by_id: std::collections::BTreeMap<i32, (u64, String)>,
    by_id_name: std::collections::BTreeMap<(i32, String), u64>,
    by_id_overflow: std::collections::BTreeMap<i32, u64>,
}

static D3D12_DEBUG_BY_ID: OnceLock<Mutex<DebugErrorTracker>> = OnceLock::new();
static WARP_SUPPRESSED_ID622: AtomicU64 = AtomicU64::new(0);

/// Parses `0x<hex>:'<name>'` immediately at `s` after optional delimiters (` `, `=`, `(`, `:`).
fn parse_hex_quoted_at(s: &str) -> Option<&str> {
    let trimmed = s.trim_start_matches(|c: char| matches!(c, ' ' | '=' | '(' | ':'));
    let after_0x = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))?;
    let hex_len = after_0x.bytes().take_while(|b| b.is_ascii_hexdigit()).count();
    if hex_len == 0 {
        return None;
    }
    let after_hex = &after_0x[hex_len..];
    let after_colon_quote = after_hex.strip_prefix(":'")?;
    let end = after_colon_quote.find('\'')?;
    let name = &after_colon_quote[..end];
    (!name.is_empty()).then_some(name)
}

/// Extracts a stable primary object name from a D3D12 Debug Layer error string.
///
/// Priority rule (avoiding fragmentation across `CL_DIRECT_*` command lists):
/// 1. Explicit resource-anchored `0x<hex>:'<name>'` (`pResource`, `pDstResource`, `pSrcResource`,
///    `Resource` / `resource` immediately followed by `[ =(:]*0x<hex>:'<name>'`).
/// 2. Legacy `Name: '<name>'` syntax.
/// 3. Generic scan of all `0x<hex>:'<name>'` tokens: prefers the first non-command-list object
///    (not starting with `CL_` and not `Unnamed ID3D12GraphicsCommandList Object`), falling back
///    to a command-list name if no resource object is present, else `"<unnamed>"`.
fn extract_debug_obj_name(txt: &str) -> String {
    let lower = txt.to_ascii_lowercase();
    for tag in ["presource", "pdstresource", "psrcresource", "resource"] {
        let mut off = 0usize;
        while let Some(rel) = lower[off..].find(tag) {
            let start = off + rel;
            let end = start + tag.len();
            // Require word boundary before tag so e.g. "Subresource" does not match "resource".
            let boundary_ok = start == 0 || !lower.as_bytes()[start - 1].is_ascii_alphanumeric();
            if boundary_ok {
                if let Some(name) = parse_hex_quoted_at(&txt[end..]) {
                    return name.to_string();
                }
            }
            off = end;
        }
    }
    if let Some(pos) = txt.find("Name: '") {
        let after = &txt[pos + 7..];
        if let Some(end) = after.find('\'') {
            let name = &after[..end];
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    let mut first_cl: Option<&str> = None;
    let bytes = txt.as_bytes();
    let mut i = 0usize;
    while i + 4 < bytes.len() {
        if bytes[i] == b'0' && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X') {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if prev_ok {
                if let Some(name) = parse_hex_quoted_at(&txt[i..]) {
                    let is_cl = name.starts_with("CL_")
                        || name == "Unnamed ID3D12GraphicsCommandList Object";
                    if !is_cl {
                        return name.to_string();
                    }
                    if first_cl.is_none() {
                        first_cl = Some(name);
                    }
                }
            }
        }
        i += 1;
    }
    first_cl.unwrap_or("<unnamed>").to_string()
}

pub fn log_debug_error_summary(reason: &str) {
    let (us_srv, us_uav) = crate::descriptors::unaligned_struct_counts();
    safety::log_line(&format!(
        "DESC_UNALIGNED_STRUCT_SUMMARY[{reason}]: srv={us_srv} uav={us_uav}"
    ));
    let Some(g) = device::gpu() else { return };
    if !g.debug_enabled {
        return;
    }
    poll_debug_messages(false);
    let total = D3D12_DEBUG_ERRORS.load(Ordering::Relaxed);
    let warp_id622 = WARP_SUPPRESSED_ID622.load(Ordering::Relaxed);
    let Some(mtx) = D3D12_DEBUG_BY_ID.get() else {
        safety::log_line(&format!(
            "D3D12_DEBUG_SUMMARY[{reason}]: total={total} distinct_ids=0 logged_cap=300 warp_id622_wave32_gt4={warp_id622} by_id=[]"
        ));
        log_rldo_summary_if_enabled(g, reason);
        return;
    };
    let tr = mtx.lock();
    let mut parts = Vec::with_capacity(tr.by_id.len());
    for (&id, (cnt, _)) in tr.by_id.iter() {
        parts.push(format!("{id}:{cnt}"));
    }
    safety::log_line(&format!(
        "D3D12_DEBUG_SUMMARY[{reason}]: total={total} distinct_ids={} logged_cap=300 warp_id622_wave32_gt4={warp_id622} by_obj_keys={}/{DEBUG_BY_OBJ_MAX_KEYS} by_id=[{}]",
        tr.by_id.len(),
        tr.by_id_name.len(),
        parts.join(", ")
    ));
    for ((id, name), cnt) in tr.by_id_name.iter() {
        safety::log_line(&format!(
            "D3D12_DEBUG_BY_OBJ[id={id} count={cnt}]: {name}"
        ));
    }
    for (&id, &dropped) in tr.by_id_overflow.iter() {
        safety::log_line(&format!(
            "D3D12_DEBUG_BY_OBJ_OVERFLOW[id={id} count={dropped}]: <exceeded_{DEBUG_BY_OBJ_MAX_KEYS}_keys>"
        ));
    }
    for (&id, (cnt, sample)) in tr.by_id.iter() {
        safety::log_line(&format!(
            "D3D12_DEBUG_SAMPLE[id={id} count={cnt}]: {sample}"
        ));
    }
    drop(tr);
    log_rldo_summary_if_enabled(g, reason);
}

fn log_rldo_summary_if_enabled(g: &device::NativeGpu, reason: &str) {
    if !g.debug_enabled || !safety::diag_com_audit_enabled() {
        return;
    }
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_MESSAGE, D3D12_RLDO_IGNORE_INTERNAL, D3D12_RLDO_SUMMARY, ID3D12DebugDevice,
        ID3D12InfoQueue,
    };
    let Ok(dbg_dev) = g.device.cast::<ID3D12DebugDevice>() else {
        return;
    };
    let Ok(iq) = g.device.cast::<ID3D12InfoQueue>() else {
        return;
    };
    let _ql = INFO_QUEUE_LOCK.lock();
    unsafe {
        iq.ClearStoredMessages();
        let _ = dbg_dev.ReportLiveDeviceObjects(D3D12_RLDO_SUMMARY | D3D12_RLDO_IGNORE_INTERNAL);
        let n = iq.GetNumStoredMessages();
        let mut buf = Vec::new();
        let mut logged = 0u32;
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
                    ));
                    let clean = txt.trim().replace('\r', "").replace('\n', " | ");
                    if !clean.is_empty() && logged < 32 {
                        logged += 1;
                        safety::log_line(&format!("RLDO_POST_NATIVE_RELEASE[{reason}]: {clean}"));
                    }
                }
            }
        }
        iq.ClearStoredMessages();
    }
}

static INFO_QUEUE_LOCK: Mutex<()> = Mutex::new(());

pub fn poll_debug_messages(force_all: bool) {
    let _ = poll_debug_messages_and_last_err_id(force_all);
}

pub fn poll_debug_messages_and_last_err_id(force_all: bool) -> i32 {
    let Some(g) = device::gpu() else { return -1 };
    if !g.debug_enabled {
        return -1;
    }
    let _iq_guard = INFO_QUEUE_LOCK.lock();
    let Ok(iq) = g.device.cast::<ID3D12InfoQueue>() else {
        return -1;
    };
    let mut last_err_id = -1i32;
    unsafe {
        let n = iq.GetNumStoredMessages();
        let mut buf: Vec<u8> = Vec::new();
        for i in 0..n {
            let mut len = 0usize;
            if iq.GetMessage(i, None, &mut len).is_err() || len == 0 {
                continue;
            }
            buf.resize(len, 0);
            let msg_ptr = buf.as_mut_ptr().cast::<D3D12_MESSAGE>();
            if iq.GetMessage(i, Some(msg_ptr), &mut len).is_ok() {
                let m = &*msg_ptr;
                let txt = String::from_utf8_lossy(std::slice::from_raw_parts(
                    m.pDescription,
                    m.DescriptionByteLength.saturating_sub(1),
                ));
                if m.Severity == D3D12_MESSAGE_SEVERITY_CORRUPTION
                    || m.Severity == D3D12_MESSAGE_SEVERITY_ERROR
                {
                    last_err_id = m.ID.0;
                    if g.caps.is_warp && m.ID.0 == 622 {
                        WARP_SUPPRESSED_ID622.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    let c = D3D12_DEBUG_ERRORS.fetch_add(1, Ordering::Relaxed) + 1;
                    let obj_name = extract_debug_obj_name(&txt);
                    {
                        let mut tr = D3D12_DEBUG_BY_ID
                            .get_or_init(|| {
                                Mutex::new(DebugErrorTracker {
                                    by_id: std::collections::BTreeMap::new(),
                                    by_id_name: std::collections::BTreeMap::new(),
                                    by_id_overflow: std::collections::BTreeMap::new(),
                                })
                            })
                            .lock();
                        let entry = tr
                            .by_id
                            .entry(m.ID.0)
                            .or_insert_with(|| (0, txt.as_ref().to_owned()));
                        entry.0 += 1;
                        let key = (m.ID.0, obj_name);
                        if let Some(v) = tr.by_id_name.get_mut(&key) {
                            *v += 1;
                        } else if tr.by_id_name.len() < DEBUG_BY_OBJ_MAX_KEYS {
                            tr.by_id_name.insert(key, 1);
                        } else {
                            *tr.by_id_overflow.entry(m.ID.0).or_insert(0) += 1;
                        }
                    }
                    if force_all || c <= 300 {
                        safety::log_line(&format!("D3D12 ERROR #{c} [id={}]: {txt}", m.ID.0));
                    } else if c == 301 {
                        safety::log_line(
                            "D3D12 ERROR log cap (300) reached; continuing exact uncapped per-ID counting (full breakdown emitted in D3D12_DEBUG_SUMMARY on exit).",
                        );
                    }
                } else if force_all {
                    safety::log_line(&format!(
                        "D3D12 MSG [sev={} id={}]: {txt}",
                        m.Severity.0, m.ID.0
                    ));
                }
            }
        }
        if n > 0 {
            iq.ClearStoredMessages();
        }
    }
    last_err_id
}

#[cfg(test)]
mod debug_obj_name_tests {
    use super::extract_debug_obj_name;

    #[test]
    fn extracts_primary_resource_names() {
        assert_eq!(
            extract_debug_obj_name(
                "ID3D12CommandQueue1::ExecuteCommandLists: Barrier layout(D3D12_BARRIER_LAYOUT_SHADER_RESOURCE), pResource = 0x000001F07D3BEFC0:'Img_1715x964x1_m1_f19_fl0x2_lay6', subresource = [0], does not match expected layout (D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_GENERIC_READ) using D3D12_COMMAND_LIST_TYPE_DIRECT command list 0x000001F00FB1A3F0:'CL_DIRECT_54')"
            ),
            "Img_1715x964x1_m1_f19_fl0x2_lay6"
        );
        assert_eq!(
            extract_debug_obj_name(
                "ID3D12CommandQueue1::ExecuteCommandLists: Resource 0x000001F143F44A40:'RG_1715x964x1_m1_f41_fl0x4_lay-1_off0xdaf0000', subresource [0] has been accessed before, a barrier that specifies D3D12_BARRIER_SYNC_NONE as SyncBefore is invalid in the same ExecuteCommandLists scope."
            ),
            "RG_1715x964x1_m1_f41_fl0x4_lay-1_off0xdaf0000"
        );
        assert_eq!(
            extract_debug_obj_name(
                "ID3D12CommandList::BuildRaytracingAccelerationStructure: pDesc->DestAccelerationStructureData + SizeInBytes - 1 (0x0000000398e532f7) exceeds end of the virtual address range of Resource (0x000001F0DB533160:'RtasSlab_67108864B_va0x394e40000', GPU VA Range: 0x0000000394e40000 - 0x0000000398e3ffff)."
            ),
            "RtasSlab_67108864B_va0x394e40000"
        );
        assert_eq!(
            extract_debug_obj_name(
                "ID3D12CommandQueue1::ExecuteCommandLists: Placed resources... Resource (0x000001F159110900:'RG_1715x964x1_m1_f61_fl0x5_lay-1_off0x700000'), Subresource (0) is not initialized but is used in Function (ID3D12CommandList::DrawInstanced) on Command List (0x000001EB8070E9F0:'CL_DIRECT_30')."
            ),
            "RG_1715x964x1_m1_f61_fl0x5_lay-1_off0x700000"
        );
        assert_eq!(
            extract_debug_obj_name(
                "ID3D12CommandQueue1::ExecuteCommandLists: Using CopyBufferRegion on Command List (0x000001F00FFE6910:'CL_DIRECT_79'): Resource state (0x200: D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT) of resource (0x000001F0126C4DE0:'Unnamed ID3D12Resource Object') (subresource: 0) is invalid for use as a source buffer."
            ),
            "Unnamed ID3D12Resource Object"
        );
        assert_eq!(
            extract_debug_obj_name("Legacy format Name: 'LegacyTex_0' failed"),
            "LegacyTex_0"
        );
        assert_eq!(
            extract_debug_obj_name("Only CL (0x1234:'CL_DIRECT_1') failed"),
            "CL_DIRECT_1"
        );
        assert_eq!(extract_debug_obj_name("No object info"), "<unnamed>");
    }
}

struct UiCompositeState {
    _rtv_heap: ID3D12DescriptorHeap,
    rtv_cpu: [D3D12_CPU_DESCRIPTOR_HANDLE; 3],
    srv_heap: ID3D12DescriptorHeap,
    srv_cpu: [D3D12_CPU_DESCRIPTOR_HANDLE; 3],
    srv_gpu: [D3D12_GPU_DESCRIPTOR_HANDLE; 3],
    root_sig: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

/// Swapchain-sized UI color+alpha target for DLSS Frame Generation (premultiplied RGBA8).
/// Triple-buffered per backbuffer slot `idx` to avoid overwriting an in-flight generated frame's UI.
struct DlssgUiTarget {
    tex: ID3D12Resource,
    _rtv_heap: ID3D12DescriptorHeap,
    rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
}

const DLSSG_UI_CLEAR: [f32; 4] = [0.0; 4];

fn create_dlssg_ui_target(device: &ID3D12Device, w: u32, h: u32) -> Option<DlssgUiTarget> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(w),
        Height: h,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        ..Default::default()
    };
    let clear = D3D12_CLEAR_VALUE {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        Anonymous: D3D12_CLEAR_VALUE_0 {
            Color: DLSSG_UI_CLEAR,
        },
    };
    unsafe {
        let mut tex: Option<ID3D12Resource> = None;
        device
            .CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                Some(&clear),
                &mut tex,
            )
            .ok()?;
        let tex = tex?;
        let rtv_heap: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 1,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            })
            .ok()?;
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_resource(device, &tex, crate::vram_ledger::Cat::Swapchain);
            crate::vram_ledger::track_desc_heap(device, &rtv_heap, crate::vram_ledger::Cat::DescHeap);
        }
        let rtv = rtv_heap.GetCPUDescriptorHandleForHeapStart();
        device.CreateRenderTargetView(&tex, None, rtv);
        Some(DlssgUiTarget {
            tex,
            _rtv_heap: rtv_heap,
            rtv,
        })
    }
}

fn create_ui_composite_state(
    device: &ID3D12Device,
    backbuffers: &[ID3D12Resource],
) -> Option<UiCompositeState> {
    unsafe {
        let rtv_heap: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 3,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            })
            .ok()?;
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_desc_heap(device, &rtv_heap, crate::vram_ledger::Cat::DescHeap);
        }
        let rtv_inc =
            device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize;
        let rtv_base = rtv_heap.GetCPUDescriptorHandleForHeapStart().ptr;
        let mut rtv_cpu = [D3D12_CPU_DESCRIPTOR_HANDLE::default(); 3];
        for (i, bb) in backbuffers.iter().enumerate() {
            rtv_cpu[i] = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: rtv_base + i * rtv_inc,
            };
            device.CreateRenderTargetView(bb, None, rtv_cpu[i]);
        }

        let srv_heap: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 3,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .ok()?;
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_desc_heap(device, &srv_heap, crate::vram_ledger::Cat::DescHeap);
        }
        let srv_inc = device
            .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
            as usize;
        let srv_c0 = srv_heap.GetCPUDescriptorHandleForHeapStart().ptr;
        let srv_g0 = srv_heap.GetGPUDescriptorHandleForHeapStart().ptr;
        let mut srv_cpu = [D3D12_CPU_DESCRIPTOR_HANDLE::default(); 3];
        let mut srv_gpu = [D3D12_GPU_DESCRIPTOR_HANDLE::default(); 3];
        for i in 0..3 {
            srv_cpu[i] = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: srv_c0 + i * srv_inc,
            };
            srv_gpu[i] = D3D12_GPU_DESCRIPTOR_HANDLE {
                ptr: srv_g0 + (i * srv_inc) as u64,
            };
        }

        let srv_range = D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: 1,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND,
        };
        let root_param = D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                    NumDescriptorRanges: 1,
                    pDescriptorRanges: &srv_range,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        };
        let static_samp = D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
            MaxLOD: f32::MAX,
            ShaderRegister: 0,
            RegisterSpace: 0,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            ..Default::default()
        };
        let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: 1,
            pParameters: &root_param,
            NumStaticSamplers: 1,
            pStaticSamplers: &static_samp,
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
        };
        let mut rs_blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
        D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut rs_blob, None)
            .ok()?;
        let rs_blob = rs_blob?;
        let rs_bytes = std::slice::from_raw_parts(
            rs_blob.GetBufferPointer() as *const u8,
            rs_blob.GetBufferSize(),
        );
        let root_sig: ID3D12RootSignature = device.CreateRootSignature(0, rs_bytes).ok()?;

        let mut blend = D3D12_BLEND_DESC::default();
        blend.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D12_BLEND_ONE,
            DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ONE,
            DestBlendAlpha: D3D12_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            LogicOp: D3D12_LOGIC_OP_NOOP,
            RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
            ..Default::default()
        };
        let mut rtv_fmts = [DXGI_FORMAT_UNKNOWN; 8];
        rtv_fmts[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        let pso_desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(root_sig.clone())),
            VS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: crate::internal_shaders::VS_UI_COMPOSITE.as_ptr().cast(),
                BytecodeLength: crate::internal_shaders::VS_UI_COMPOSITE.len(),
            },
            PS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: crate::internal_shaders::PS_UI_COMPOSITE.as_ptr().cast(),
                BytecodeLength: crate::internal_shaders::PS_UI_COMPOSITE.len(),
            },
            BlendState: blend,
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            RTVFormats: rtv_fmts,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let pso_res = device.CreateGraphicsPipelineState::<ID3D12PipelineState>(&pso_desc);
        std::mem::ManuallyDrop::drop(&mut { pso_desc }.pRootSignature);
        let pso = pso_res.ok()?;
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_pso(&pso);
        }

        Some(UiCompositeState {
            _rtv_heap: rtv_heap,
            rtv_cpu,
            srv_heap,
            srv_cpu,
            srv_gpu,
            root_sig,
            pso,
        })
    }
}

struct SwapChainState {
    _hwnd: HWND,
    swap_chain: IDXGISwapChain4,
    waitable_obj: HANDLE,
    use_waitable: bool,
    allow_tearing: bool,
    backbuffers: Vec<ID3D12Resource>,
    present_allocs: [ID3D12CommandAllocator; 3],
    present_list: ID3D12GraphicsCommandList,
    present_fences: [u64; 3],
    ui_comp: Option<UiCompositeState>,
    /// Triple-buffered UI color+alpha layer per swapchain slot for DLSS-G (created lazily on use).
    dlssg_ui: [Option<DlssgUiTarget>; 3],
    width: u32,
    height: u32,
    last_client_wh: u64,
}
unsafe impl Send for SwapChainState {}

static SWAP_CHAIN: Mutex<Option<SwapChainState>> = Mutex::new(None);

struct ProbePipe {
    alloc: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    fv: u64,
    event: HANDLE,
}
unsafe impl Send for ProbePipe {}

static PROBE_PIPE: OnceLock<Option<Mutex<ProbePipe>>> = OnceLock::new();

fn probe_pipe() -> Option<&'static Mutex<ProbePipe>> {
    PROBE_PIPE
        .get_or_init(|| {
            let g = device::gpu()?;
            unsafe {
                let alloc: ID3D12CommandAllocator = g
                    .device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .ok()?;
                let list: ID3D12GraphicsCommandList = g
                    .device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
                    .ok()?;
                let _ = list.Close();
                let fence: ID3D12Fence = g.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
                let ev = HANDLE(CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()));
                Some(Mutex::new(ProbePipe {
                    alloc,
                    list,
                    fence,
                    fv: 0,
                    event: ev,
                }))
            }
        })
        .as_ref()
}

static ENGINE_HWND: AtomicUsize = AtomicUsize::new(0);
static TITLE_CUSTOM_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Non-blocking window title updater safe to call from watchdog threads:
/// uses `SendMessageTimeoutW(WM_SETTEXT, SMTO_ABORTIFHUNG, 50ms)` so a busy UI thread can NEVER
/// stall the watchdog. Passing `None` restores `"snap"` with zero Win32 calls in steady state.
pub fn set_loading_title(status: Option<&str>) {
    unsafe extern "system" {
        fn SendMessageTimeoutW(
            hwnd: windows_sys::Win32::Foundation::HWND,
            msg: u32,
            wparam: usize,
            lparam: isize,
            fu_flags: u32,
            u_timeout: u32,
            lpdw_result: *mut usize,
        ) -> isize;
    }
    const WM_SETTEXT: u32 = 0x000C;
    const SMTO_ABORTIFHUNG: u32 = 0x0002;

    let hwnd_raw = ENGINE_HWND.load(Ordering::Acquire);
    if hwnd_raw == 0 {
        return;
    }
    let text: String = match status {
        Some(s) => {
            TITLE_CUSTOM_ACTIVE.store(true, Ordering::Release);
            s.to_string()
        }
        None => {
            if !TITLE_CUSTOM_ACTIVE.swap(false, Ordering::AcqRel) {
                return;
            }
            "Snap".to_string()
        }
    };
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let mut res: usize = 0;
    unsafe {
        let _ = SendMessageTimeoutW(
            hwnd_raw as windows_sys::Win32::Foundation::HWND,
            WM_SETTEXT,
            0,
            wide.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            50,
            &mut res,
        );
    }
}
static ENGINE_WND_TID: AtomicU32 = AtomicU32::new(0);
static ENGINE_BORDERLESS: AtomicBool = AtomicBool::new(false);
static ENGINE_MINIMIZED: AtomicBool = AtomicBool::new(false);
static PENDING_RESIZE_BUFFERS: AtomicBool = AtomicBool::new(false);
static LATEST_CLIENT_WH: AtomicU64 = AtomicU64::new(0);

#[inline]
fn pack_client_wh(w: u32, h: u32) -> u64 {
    ((w as u64) << 32) | (h as u64)
}

/// Default OFF: RAGE already paces GPU submission via its native D3D12 fence ring
/// (`[0x075ddb60]`, `max_inflight=1`) and `present.rs` waits on per-backbuffer
/// `sc.present_fences[idx]` across 3 buffers. Combining `FRAME_LATENCY_WAITABLE_OBJECT`
/// (`SetMaximumFrameLatency(2)`) with `Present(0, DXGI_PRESENT_ALLOW_TEARING)` and an
/// end-of-frame `WaitForSingleObject` is redundant and conflicts with DXGI/WDDM flip-queue
/// pacing on high-refresh/VRR displays. Keep opt-in diagnostic switch for A/B testing only.
#[inline]
fn diag_swapchain_waitable() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("GTA6_DIAG_SWAPCHAIN_WAITABLE")
            .is_ok_and(|s| matches!(s.trim(), "1" | "true" | "TRUE" | "on" | "ON"))
    })
}

#[inline]
fn swap_chain_flags(allow_tearing: bool, use_waitable: bool) -> DXGI_SWAP_CHAIN_FLAG {
    let mut flags = DXGI_SWAP_CHAIN_FLAG(0);
    if use_waitable {
        flags |= DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
    }
    if allow_tearing {
        flags |= DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING;
    }
    flags
}

#[inline]
fn should_resize_swap_chain(force: bool, latest_wh: u64, last_wh: u64, minimized: bool) -> bool {
    if minimized {
        return false;
    }
    if force {
        return true;
    }
    latest_wh != 0 && latest_wh != last_wh
}
static SAVED_WINDOWED_RECT: Mutex<Option<RECT>> = Mutex::new(None);
static WND_PROC_FIRST_LOGGED: AtomicBool = AtomicBool::new(false);

fn enable_per_monitor_dpi_awareness() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| unsafe {
        let u32_mod = GetModuleHandleA(c"user32.dll".as_ptr().cast());
        if !u32_mod.is_null() {
            if let Some(p) =
                GetProcAddress(u32_mod, c"SetProcessDpiAwarenessContext".as_ptr().cast())
            {
                let set_ctx: unsafe extern "system" fn(isize) -> i32 = std::mem::transmute(p);
                // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = (DPI_AWARENESS_CONTEXT)-4
                let _ = set_ctx(-4);
            }
        }
    });
}

fn compute_window_layout(width: u32, height: u32) -> (u32, u32, bool) {
    let preview_win = std::env::var("GTA6_WINDOW_PREVIEW").is_ok_and(|s| s == "1");
    let force_windowed = std::env::var("GTA6_WINDOWED").is_ok_and(|s| s == "1")
        || crate::pc_settings::window_mode_override() == Some(crate::pc_settings::WindowMode::Windowed);
    let desk_opt = desktop_physical_size();
    if preview_win {
        (width.min(1280), height.min(720), false)
    } else if !force_windowed && desk_opt.is_some_and(|(dw, dh)| width >= dw && height >= dh) {
        let (dw, dh) = desk_opt.unwrap();
        (dw, dh, true)
    } else if let Some((dw, dh)) = desk_opt {
        (width.min(dw), height.min(dh), false)
    } else {
        (width, height, false)
    }
}

unsafe fn toggle_borderless_fullscreen(hwnd: windows_sys::Win32::Foundation::HWND) {
    let now_borderless = !ENGINE_BORDERLESS.load(Ordering::Acquire);
    ENGINE_BORDERLESS.store(now_borderless, Ordering::Release);
    if now_borderless {
        let mut rc: RECT = unsafe { std::mem::zeroed() };
        if unsafe { GetWindowRect(hwnd, &mut rc) } != 0 {
            *SAVED_WINDOWED_RECT.lock() = Some(rc);
        }
        let mon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let mut mi: MONITORINFO = unsafe { std::mem::zeroed() };
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        let (mx, my, mw, mh) = if !mon.is_null() && unsafe { GetMonitorInfoW(mon, &mut mi) } != 0 {
            let r = mi.rcMonitor;
            (r.left, r.top, r.right - r.left, r.bottom - r.top)
        } else {
            let (dw, dh) = desktop_physical_size().unwrap_or_else(display_size);
            (0, 0, dw as i32, dh as i32)
        };
        let style = (WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX | WS_VISIBLE) as isize;
        unsafe {
            SetWindowLongPtrW(hwnd, GWL_STYLE, style);
            SetWindowPos(
                hwnd,
                HWND_TOP,
                mx,
                my,
                mw,
                mh,
                SWP_FRAMECHANGED | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            );
        }
        safety::log_line(&format!(
            "NativeSingleWindow: Alt+Enter -> borderless fullscreen ({mw}x{mh} at {mx},{my})"
        ));
    } else {
        let style = (WS_OVERLAPPEDWINDOW | WS_VISIBLE) as isize;
        let (wx, wy, ww, wh) = if let Some(rc) = *SAVED_WINDOWED_RECT.lock() {
            (rc.left, rc.top, (rc.right - rc.left).max(640), (rc.bottom - rc.top).max(360))
        } else {
            let (dw, dh) = display_size();
            let cw = dw.min(1280) as i32;
            let ch = dh.min(720) as i32;
            let mut rc = RECT { left: 0, top: 0, right: cw, bottom: ch };
            unsafe { AdjustWindowRect(&mut rc, WS_OVERLAPPEDWINDOW, 0) };
            (40, 40, rc.right - rc.left, rc.bottom - rc.top)
        };
        let _cur = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
        unsafe {
            SetWindowLongPtrW(hwnd, GWL_STYLE, style);
            SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                wx,
                wy,
                ww,
                wh,
                SWP_FRAMECHANGED | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            );
        }
        safety::log_line(&format!(
            "NativeSingleWindow: Alt+Enter -> windowed ({ww}x{wh} at {wx},{wy})"
        ));
    }
    PENDING_RESIZE_BUFFERS.store(true, Ordering::Release);
}

/// Replaces `0x0247853a` (`call [CreateWindowExA]`) in RAGE `sga` window initialization.
/// Sizes and styles the engine's single `sgaWindowClass` window to match `GTA6_DISPLAY_MODE`
/// and records its `HWND` so `IDXGISwapChain4` attaches directly to it (zero second window).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_native_create_engine_window(
    dw_ex_style: u32,
    lp_class_name: *const u8,
    _lp_window_name: *const u8,
    _dw_style: u32,
    _x: i32,
    _y: i32,
    _n_width: i32,
    _n_height: i32,
    hwnd_parent: windows_sys::Win32::Foundation::HWND,
    hmenu: HMENU,
    hinstance: HINSTANCE,
    lp_param: *const c_void,
) -> windows_sys::Win32::Foundation::HWND {
    enable_per_monitor_dpi_awareness();
    let (disp_w, disp_h) = display_size();
    let (win_w, win_h, borderless) = compute_window_layout(disp_w, disp_h);
    let (style, pos_x, pos_y, outer_w, outer_h) = if borderless {
        (
            WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX | WS_VISIBLE,
            0,
            0,
            win_w as i32,
            win_h as i32,
        )
    } else {
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: win_w as i32,
            bottom: win_h as i32,
        };
        unsafe { AdjustWindowRect(&mut rc, WS_OVERLAPPEDWINDOW, 0) };
        (
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            40,
            40,
            rc.right - rc.left,
            rc.bottom - rc.top,
        )
    };
    let title = c"Snap";
    let hwnd = unsafe {
        CreateWindowExA(
            dw_ex_style,
            lp_class_name,
            title.as_ptr().cast(),
            style,
            pos_x,
            pos_y,
            outer_w,
            outer_h,
            hwnd_parent,
            hmenu,
            hinstance,
            lp_param,
        )
    };
    if !hwnd.is_null() {
        let tid = unsafe { GetCurrentThreadId() };
        ENGINE_HWND.store(hwnd as usize, Ordering::Release);
        ENGINE_WND_TID.store(tid, Ordering::Release);
        ENGINE_BORDERLESS.store(borderless, Ordering::Release);
        if !borderless {
            let mut rc: RECT = unsafe { std::mem::zeroed() };
            if unsafe { GetWindowRect(hwnd, &mut rc) } != 0 {
                *SAVED_WINDOWED_RECT.lock() = Some(rc);
            }
        }
        unsafe { ShowWindow(hwnd, SW_SHOW) };
        notify_platform_kbm_register_hwnd(hwnd);
        safety::log_line(&format!(
            "NativeSingleWindow: created sgaWindowClass HWND={:#x} tid={tid} client={win_w}x{win_h} outer={outer_w}x{outer_h} borderless={borderless} (display_mode={disp_w}x{disp_h})",
            hwnd as usize
        ));
    } else {
        safety::log_line("WARN: NativeSingleWindow CreateWindowExA returned NULL");
    }
    hwnd
}

fn notify_platform_kbm_register_hwnd(hwnd: windows_sys::Win32::Foundation::HWND) {
    type FnReg = unsafe extern "system" fn(*mut c_void);
    static FN: OnceLock<Option<FnReg>> = OnceLock::new();
    let f_opt = *FN.get_or_init(|| unsafe {
        let h = GetModuleHandleA(b"snap_platform.dll\0".as_ptr());
        if h.is_null() {
            return None;
        }
        GetProcAddress(h, b"gta6_pc_kbm_register_hwnd\0".as_ptr())
            .map(|p| std::mem::transmute::<_, FnReg>(p))
    });
    if let Some(f) = f_opt {
        unsafe { f(hwnd as *mut c_void) };
    }
}

/// Window message posted from `snap_platform::pc_kbm` whenever the engine's 3D vs UI mouse
/// capture eligibility transitions (`wparam = 0|1`, `lparam = reason_code`).
const WM_APP_KBM_CAPTURE_SYNC: u32 = WM_APP + 0x6B;
const WM_APP_DISPLAY_APPLY: u32 = WM_APP + 0x6C;

const CAP_REASON_3D_ACTIVE: u8 = 1;
const CAP_REASON_NO_FOCUS: u8 = 2;
const CAP_REASON_MINIMIZED: u8 = 3;
const CAP_REASON_SIZE_MOVE: u8 = 4;
const CAP_REASON_EXIT: u8 = 14;
const CAP_REASON_MENU_LOOP: u8 = 16;

static MOUSE_CAPTURE_ACTIVE: AtomicBool = AtomicBool::new(false);
static WND_HAS_FOCUS: AtomicBool = AtomicBool::new(true);
static WND_IN_SIZE_MOVE: AtomicBool = AtomicBool::new(false);
static WND_IN_MENU_LOOP: AtomicBool = AtomicBool::new(false);

/// Reason why the engine window is legitimately paused from producing new frames
/// (Win32 modal menu loop, interactive drag/resize loop, or minimized state).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowPauseReason {
    MenuLoop,
    SizeMove,
    Minimized,
}

impl WindowPauseReason {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MenuLoop => "menu_loop",
            Self::SizeMove => "size_move",
            Self::Minimized => "minimized",
        }
    }
}

/// Lock-free query for the watchdog thread: returns `Some(reason)` while the engine window
/// is inside a Win32 modal menu loop (`WM_ENTERMENULOOP`), interactive drag/resize
/// (`WM_ENTERSIZEMOVE`), or minimized (`SIZE_MINIMIZED`).
#[inline]
pub fn window_pause_reason() -> Option<WindowPauseReason> {
    if WND_IN_MENU_LOOP.load(Ordering::Acquire) {
        Some(WindowPauseReason::MenuLoop)
    } else if WND_IN_SIZE_MOVE.load(Ordering::Acquire) {
        Some(WindowPauseReason::SizeMove)
    } else if ENGINE_MINIMIZED.load(Ordering::Acquire) {
        Some(WindowPauseReason::Minimized)
    } else {
        None
    }
}

/// Returns true for `WM_SYSKEYUP` virtual keys that would otherwise fall through to
/// `DefWindowProcA` and synthesize `WM_SYSCOMMAND(SC_KEYMENU)`, entering a synchronous
/// Win32 menu modal loop on `WS_SYSMENU` windows and stalling `sga::Present`.
/// - `VK_MENU (0x12)`: standalone Alt release (Alt is bound to action `40 INPUT_CHARACTER_WHEEL`).
///   `Alt+F4` (`WM_SYSKEYDOWN VK_F4`), `Alt+Enter` (`WM_SYSKEYDOWN VK_RETURN`), and `Alt+Tab`
///   do not depend on `WM_SYSKEYUP(VK_MENU)`.
/// - `VK_F10 (0x79)` and the active OSD hotkey VK are always swallowed.
#[inline]
pub(crate) fn should_swallow_syskeyup(wparam: usize, osd_hotkey_vk: u32) -> bool {
    const VK_MENU: usize = 0x12;
    const VK_F10: usize = 0x79;
    wparam == VK_MENU || wparam == VK_F10 || wparam == osd_hotkey_vk as usize
}

/// Returns true if Shift or Control is currently held (used for `Shift+F10` / `Ctrl+F10`
/// live 3-tier OSD cycling while bare `F10` toggles On/Off).
#[inline]
fn osd_cycle_modifier_down() -> bool {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetKeyState(n_virt_key: i32) -> i16;
    }
    const VK_SHIFT: i32 = 0x10;
    const VK_CONTROL: i32 = 0x11;
    unsafe { (GetKeyState(VK_SHIFT) < 0) || (GetKeyState(VK_CONTROL) < 0) }
}

/// Returns true for `WM_SYSCOMMAND` requests that activate the Win32 menu bar / system menu
/// modal loop (`SC_KEYMENU = 0xF100`, `SC_MOUSEMENU = 0xF090`), masking the low 4 system-internal
/// bits (`wparam & 0xFFF0`) per Win32 specification.
/// Preserves `SC_CLOSE` (`Alt+F4` / titlebar X), `SC_MINIMIZE`, `SC_MAXIMIZE`, `SC_RESTORE`,
/// `SC_MOVE`, `SC_SIZE`, etc.
#[inline]
pub(crate) fn should_swallow_syscommand(wparam: usize) -> bool {
    const SC_MOUSEMENU: usize = 0xF090;
    const SC_KEYMENU: usize = 0xF100;
    matches!(wparam & 0xFFF0, SC_KEYMENU | SC_MOUSEMENU)
}
static CURSOR_HIDE_DEPTH: AtomicI32 = AtomicI32::new(0);
static LAST_LOGGED_CAPTURE: AtomicU8 = AtomicU8::new(0xFF);
static KBM_CAP_DIAG_FLAG: AtomicU8 = AtomicU8::new(0);

#[inline]
fn kbm_cap_diag_enabled() -> bool {
    match KBM_CAP_DIAG_FLAG.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let on = std::env::var("GTA6_KBM_DIAG")
                .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"));
            KBM_CAP_DIAG_FLAG.store(if on { 2 } else { 1 }, Ordering::Release);
            on
        }
    }
}

fn capture_reason_name(code: u8) -> &'static str {
    match code {
        0 => "init",
        1 => "3d_active",
        2 => "no_focus",
        3 => "minimized",
        4 => "size_move",
        5 => "sys_ui",
        6 => "pause",
        7 => "map",
        8 => "phone",
        9 => "wheel_active",
        10 => "cursor_ui",
        11 => "not_3d",
        12 => "look_ctx_off",
        13 => "cam_idle",
        14 => "exit",
        15 => "cutscene",
        16 => "menu_loop",
        _ => "unknown",
    }
}

unsafe fn client_screen_rect(hwnd: windows_sys::Win32::Foundation::HWND) -> Option<RECT> {
    if hwnd.is_null() {
        return None;
    }
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if unsafe { GetClientRect(hwnd, &mut rc) } == 0 {
        return None;
    }
    if rc.right <= rc.left || rc.bottom <= rc.top {
        return None;
    }
    let mut tl = POINT {
        x: rc.left,
        y: rc.top,
    };
    let mut br = POINT {
        x: rc.right,
        y: rc.bottom,
    };
    if unsafe { ClientToScreen(hwnd, &mut tl) } == 0
        || unsafe { ClientToScreen(hwnd, &mut br) } == 0
    {
        return None;
    }
    if br.x <= tl.x || br.y <= tl.y {
        return None;
    }
    Some(RECT {
        left: tl.x,
        top: tl.y,
        right: br.x,
        bottom: br.y,
    })
}

/// Tracks whether `SetCursor(NULL)` has already been applied while captured in `HTCLIENT`,
/// avoiding redundant Win32 `SetCursor(NULL)` transitions on every high-rate `WM_SETCURSOR`.
static CURSOR_NULL_APPLIED: AtomicBool = AtomicBool::new(false);
static NON_INTERACTIVE_DESKTOP_LOGGED: AtomicBool = AtomicBool::new(false);

/// Applies or releases Win32 mouse capture (`ClipCursor` + paired `ShowCursor` + `SetCursor`)
/// strictly on the window thread (`ENGINE_WND_TID`). Skips all cursor manipulation when the
/// thread is running on a non-interactive/hidden desktop (e.g. `WinSta0\gta6-bench`) because
/// Win32 `ClipCursor` is shared across `WinSta0` and would lock the user's `Default` desktop cursor.
/// Emits `[KBM] capture=... cursor=...` ONLY on state changes (zero per-frame log spam).
unsafe fn apply_mouse_capture_on_wnd_thread(
    hwnd: windows_sys::Win32::Foundation::HWND,
    want_capture: bool,
    reason_code: u8,
    force_reclip: bool,
) {
    if !is_thread_on_input_desktop() {
        let was_captured = MOUSE_CAPTURE_ACTIVE.swap(false, Ordering::AcqRel);
        CURSOR_NULL_APPLIED.store(false, Ordering::Relaxed);
        // Only release our own prior clip (e.g. UAC/Win+L while actively captured on Default).
        // On a hidden desktop (was_captured == false), never call ClipCursor(NULL) either so we
        // do not interfere with the active foreground application on Default desktop.
        if was_captured {
            unsafe { ClipCursor(std::ptr::null()) };
        }
        let depth = CURSOR_HIDE_DEPTH.swap(0, Ordering::AcqRel);
        for _ in 0..depth {
            unsafe { ShowCursor(1) };
        }
        if depth > 0 {
            let arrow = unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) };
            if !arrow.is_null() {
                unsafe { SetCursor(arrow) };
            }
        }
        if (want_capture || was_captured)
            && !NON_INTERACTIVE_DESKTOP_LOGGED.swap(true, Ordering::AcqRel)
        {
            LAST_LOGGED_CAPTURE.store(0, Ordering::Release);
            let (thread_desk, input_desk) = thread_and_input_desktop_names();
            safety::log_line(&format!(
                "[KBM] capture=0 cursor=untouched reason=non_interactive_desktop thread='{}' input='{}'",
                thread_desk.as_deref().unwrap_or("<unknown>"),
                input_desk.as_deref().unwrap_or("<none>"),
            ));
        }
        return;
    }
    NON_INTERACTIVE_DESKTOP_LOGGED.store(false, Ordering::Relaxed);

    let client_rc = if want_capture {
        unsafe { client_screen_rect(hwnd) }
    } else {
        None
    };
    let effective_capture = want_capture && client_rc.is_some();
    let prev = LAST_LOGGED_CAPTURE.load(Ordering::Acquire);
    let target_u8 = u8::from(effective_capture);

    if effective_capture {
        let rc = client_rc.unwrap();
        let clip_ok = unsafe { ClipCursor(&rc) } != 0;
        if CURSOR_HIDE_DEPTH.load(Ordering::Relaxed) == 0 {
            let mut calls = 0i32;
            while calls < 8 {
                let cnt = unsafe { ShowCursor(0) };
                calls += 1;
                if cnt < 0 {
                    break;
                }
            }
            CURSOR_HIDE_DEPTH.store(calls, Ordering::Release);
        }
        if !CURSOR_NULL_APPLIED.swap(true, Ordering::Relaxed) {
            unsafe { SetCursor(std::ptr::null_mut()) };
        }
        MOUSE_CAPTURE_ACTIVE.store(true, Ordering::Release);

        if prev != 1 {
            LAST_LOGGED_CAPTURE.store(1, Ordering::Release);
            let reason = capture_reason_name(reason_code);
            if kbm_cap_diag_enabled() {
                let mut os_clip = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                let os_clip_ok = unsafe { GetClipCursor(&mut os_clip) } != 0;
                let mut ci: CURSORINFO = unsafe { std::mem::zeroed() };
                ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
                let ci_ok = unsafe { GetCursorInfo(&mut ci) } != 0;
                let depth = CURSOR_HIDE_DEPTH.load(Ordering::Relaxed);
                safety::log_line(&format!(
                    "[KBM] capture=1 cursor=hidden reason={reason} client=({},{},{},{}) clip_ok={clip_ok} os_clip_ok={os_clip_ok} os_clip=({},{},{},{}) os_cursor_ok={ci_ok} os_cursor_showing={} hide_depth={depth}",
                    rc.left,
                    rc.top,
                    rc.right,
                    rc.bottom,
                    os_clip.left,
                    os_clip.top,
                    os_clip.right,
                    os_clip.bottom,
                    u8::from(ci_ok && (ci.flags & CURSOR_SHOWING) != 0),
                ));
            } else {
                safety::log_line(&format!(
                    "[KBM] capture=1 cursor=hidden reason={reason} client=({},{},{},{})",
                    rc.left, rc.top, rc.right, rc.bottom
                ));
            }
        } else if force_reclip && kbm_cap_diag_enabled() {
            safety::log_line(&format!(
                "[KBM_DIAG] reclip client=({},{},{},{}) clip_ok={clip_ok}",
                rc.left, rc.top, rc.right, rc.bottom
            ));
        }
    } else {
        MOUSE_CAPTURE_ACTIVE.store(false, Ordering::Release);
        CURSOR_NULL_APPLIED.store(false, Ordering::Relaxed);
        unsafe { ClipCursor(std::ptr::null()) };
        let depth = CURSOR_HIDE_DEPTH.swap(0, Ordering::AcqRel);
        for _ in 0..depth {
            unsafe { ShowCursor(1) };
        }
        if depth > 0 {
            let arrow = unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) };
            if !arrow.is_null() {
                unsafe { SetCursor(arrow) };
            }
        }
        if prev != target_u8 {
            LAST_LOGGED_CAPTURE.store(0, Ordering::Release);
            let reason = capture_reason_name(reason_code);
            if kbm_cap_diag_enabled() {
                let mut os_clip = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                let os_clip_ok = unsafe { GetClipCursor(&mut os_clip) } != 0;
                let mut ci: CURSORINFO = unsafe { std::mem::zeroed() };
                ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
                let ci_ok = unsafe { GetCursorInfo(&mut ci) } != 0;
                safety::log_line(&format!(
                    "[KBM] capture=0 cursor=visible reason={reason} os_clip_ok={os_clip_ok} os_clip=({},{},{},{}) os_cursor_ok={ci_ok} os_cursor_showing={} restored_depth={depth} hide_depth=0",
                    os_clip.left,
                    os_clip.top,
                    os_clip.right,
                    os_clip.bottom,
                    u8::from(ci_ok && (ci.flags & CURSOR_SHOWING) != 0),
                ));
            } else {
                safety::log_line(&format!("[KBM] capture=0 cursor=visible reason={reason}"));
            }
        }
    }
}

/// Safe exit cleanup callable from any thread (releases `ClipCursor(NULL)` when we had active
/// capture or are on the interactive input desktop, and pairs `ShowCursor(1)` on `ENGINE_WND_TID`).
fn release_mouse_capture_on_exit() {
    let was_captured = MOUSE_CAPTURE_ACTIVE.swap(false, Ordering::AcqRel);
    CURSOR_NULL_APPLIED.store(false, Ordering::Relaxed);
    if was_captured || is_thread_on_input_desktop() {
        unsafe { ClipCursor(std::ptr::null()) };
    }
    let on_wnd_tid = unsafe { GetCurrentThreadId() } == ENGINE_WND_TID.load(Ordering::Acquire);
    let mut restored = 0i32;
    if on_wnd_tid {
        restored = CURSOR_HIDE_DEPTH.swap(0, Ordering::AcqRel);
        for _ in 0..restored {
            unsafe { ShowCursor(1) };
        }
        if restored > 0 {
            let arrow = unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) };
            if !arrow.is_null() {
                unsafe { SetCursor(arrow) };
            }
        }
    }
    if was_captured || LAST_LOGGED_CAPTURE.swap(0, Ordering::AcqRel) == 1 {
        safety::log_line(&format!(
            "[KBM] capture=0 cursor=visible reason=exit restored_depth={restored} on_wnd_tid={on_wnd_tid}"
        ));
    }
}

fn notify_platform_kbm_wnd_msg(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> i32 {
    type FnMsg = unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> i32;
    static FN: OnceLock<Option<FnMsg>> = OnceLock::new();
    let f_opt = *FN.get_or_init(|| unsafe {
        let h = GetModuleHandleA(b"snap_platform.dll\0".as_ptr());
        if h.is_null() {
            return None;
        }
        GetProcAddress(h, b"gta6_pc_kbm_on_wnd_msg\0".as_ptr())
            .map(|p| std::mem::transmute::<_, FnMsg>(p))
    });
    if let Some(f) = f_opt {
        unsafe { f(hwnd as *mut c_void, msg, wparam, lparam) }
    } else {
        0
    }
}

/// Replaces `0x0247a660` (`sgaWindowClass` `lpfnWndProc`, originally `jmp [DefWindowProcA]`).
/// Handles window close, minimize/resize (`ResizeBuffers`), `Alt+Enter` borderless toggle,
/// native 3D mouse capture (`ClipCursor` + paired `ShowCursor` + `WM_SETCURSOR`), F8 PC Controls UI,
/// and forwards Raw Input / mouse / focus / hotplug messages to `snap_platform::pc_kbm`.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_native_wnd_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> LRESULT {
    if !WND_PROC_FIRST_LOGGED.swap(true, Ordering::Relaxed) {
        let tid = unsafe { GetCurrentThreadId() };
        safety::log_line(&format!(
            "NativeSingleWindow: gta6_native_wnd_proc active on HWND={:#x} tid={tid} (first msg={msg:#x})",
            hwnd as usize
        ));
    }
    match msg {
        WM_ERASEBKGND => return 1,
        WM_SETCURSOR => {
            if MOUSE_CAPTURE_ACTIVE.load(Ordering::Acquire) {
                if (lparam & 0xFFFF) as u32 == HTCLIENT {
                    if !CURSOR_NULL_APPLIED.swap(true, Ordering::Relaxed) {
                        unsafe { SetCursor(std::ptr::null_mut()) };
                    }
                    return 1;
                }
                // Cursor touched a non-client area (or system chrome); re-arm SetCursor(NULL)
                // for the next HTCLIENT transition.
                CURSOR_NULL_APPLIED.store(false, Ordering::Relaxed);
            } else {
                CURSOR_NULL_APPLIED.store(false, Ordering::Relaxed);
            }
        }
        WM_APP_DISPLAY_APPLY => {
            unsafe { apply_pending_display_on_wnd_thread(hwnd) };
            return 0;
        }
        WM_APP_KBM_CAPTURE_SYNC => {
            let want = wparam != 0;
            let mut reason = (lparam as usize & 0xFF) as u8;
            let has_focus = WND_HAS_FOCUS.load(Ordering::Acquire);
            let minimized = ENGINE_MINIMIZED.load(Ordering::Acquire);
            let size_move = WND_IN_SIZE_MOVE.load(Ordering::Acquire);
            let menu_loop = WND_IN_MENU_LOOP.load(Ordering::Acquire);
            let effective_want = want && has_focus && !minimized && !size_move && !menu_loop;
            if want && !effective_want {
                reason = if !has_focus {
                    CAP_REASON_NO_FOCUS
                } else if minimized {
                    CAP_REASON_MINIMIZED
                } else if menu_loop {
                    CAP_REASON_MENU_LOOP
                } else {
                    CAP_REASON_SIZE_MOVE
                };
            }
            unsafe { apply_mouse_capture_on_wnd_thread(hwnd, effective_want, reason, false) };
            return 0;
        }
        WM_CLOSE => {
            safety::mark_clean_exit();
            unsafe { apply_mouse_capture_on_wnd_thread(hwnd, false, CAP_REASON_EXIT, false) };
            crate::osd::shutdown();
            crate::keybind_hud::shutdown();
            safety::log_line("NativeSingleWindow: WM_CLOSE received — requesting clean frame-boundary exit");
            if current_frame() > 0 {
                safety::request_frame_boundary_clean_exit(safety::CLEAN_EXIT_WINDOW_CLOSED);
                let deadline = Instant::now() + std::time::Duration::from_millis(1000);
                while !safety::is_clean_exit_claimed() && Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                if safety::is_clean_exit_claimed() {
                    // Present thread is running clean GPU drain + ExitProcess(0) while HWND stays alive.
                    std::thread::sleep(std::time::Duration::from_secs(6));
                    unsafe { ExitProcess(0) };
                }
            }
            safety::log_line("NativeSingleWindow: WM_CLOSE fallback — destroying window");
            unsafe { DestroyWindow(hwnd) };
            return 0;
        }
        WM_DESTROY => {
            safety::mark_clean_exit();
            unsafe { apply_mouse_capture_on_wnd_thread(hwnd, false, CAP_REASON_EXIT, false) };
            crate::osd::shutdown();
            crate::keybind_hud::shutdown();
            if current_frame() > 0 {
                safety::request_frame_boundary_clean_exit(safety::CLEAN_EXIT_WINDOW_CLOSED);
                let deadline = Instant::now() + std::time::Duration::from_millis(1000);
                while !safety::is_clean_exit_claimed() && Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
            if safety::try_claim_clean_exit() {
                execute_window_closed_clean_exit(false);
            } else {
                unsafe { PostQuitMessage(0) };
                // Present thread is running clean frame-boundary drain + ExitProcess(0).
                std::thread::sleep(std::time::Duration::from_secs(6));
                #[allow(unreachable_code)]
                {
                    unsafe { ExitProcess(0) };
                    return 0;
                }
            }
        }
        WM_KEYDOWN => {
            if wparam == crate::osd::hotkey_vk() as usize {
                if (lparam & (1 << 30)) == 0 {
                    if osd_cycle_modifier_down() {
                        let _ = crate::osd::cycle_mode("wm_keydown_cycle");
                    } else {
                        let _ = crate::osd::toggle_visible("wm_keydown");
                    }
                }
                return 0;
            }
            if wparam == crate::keybind_hud::hotkey_vk() as usize {
                if (lparam & (1 << 30)) == 0 {
                    if crate::keybind_hud::toggle_from_hotkey() {
                        return 0;
                    }
                } else {
                    return 0;
                }
            }
            if crate::user_mark::enabled()
                && wparam == crate::user_mark::hotkey_vk() as usize
                && (lparam & (1 << 30)) == 0
            {
                let _ = crate::user_mark::request_mark();
                return 0;
            }
            let _ = notify_platform_kbm_wnd_msg(hwnd, msg, wparam, lparam);
            return 0;
        }
        WM_KEYUP => {
            if wparam == crate::osd::hotkey_vk() as usize {
                return 0;
            }
            if crate::user_mark::enabled() && wparam == crate::user_mark::hotkey_vk() as usize {
                return 0;
            }
            let _ = notify_platform_kbm_wnd_msg(hwnd, msg, wparam, lparam);
            return 0;
        }
        WM_SYSKEYDOWN => {
            if wparam == crate::osd::hotkey_vk() as usize {
                if (lparam & (1 << 30)) == 0 {
                    if osd_cycle_modifier_down() {
                        let _ = crate::osd::cycle_mode("wm_syskeydown_cycle");
                    } else {
                        let _ = crate::osd::toggle_visible("wm_syskeydown");
                    }
                }
                return 0;
            }
            // Alt+Enter (VK_RETURN = 0x0D, bit 29 = Alt down, bit 30 = previous key state 0)
            const VK_RETURN: usize = 0x0D;
            const VK_F4: usize = 0x73;
            if wparam == VK_RETURN && (lparam & (1 << 29)) != 0 && (lparam & (1 << 30)) == 0 {
                unsafe { toggle_borderless_fullscreen(hwnd) };
                if MOUSE_CAPTURE_ACTIVE.load(Ordering::Acquire) {
                    unsafe {
                        apply_mouse_capture_on_wnd_thread(hwnd, true, CAP_REASON_3D_ACTIVE, true)
                    };
                }
                return 0;
            }
            // Preserve standard Win32 Alt+F4 window close via DefWindowProcA.
            if wparam == VK_F4 && (lparam & (1 << 29)) != 0 {
                return unsafe { DefWindowProcA(hwnd, msg, wparam, lparam) };
            }
            let _ = notify_platform_kbm_wnd_msg(hwnd, msg, wparam, lparam);
            return 0;
        }
        WM_SYSKEYUP => {
            if wparam == crate::osd::hotkey_vk() as usize {
                return 0;
            }
            const VK_F4: usize = 0x73;
            if wparam == VK_F4 && (lparam & (1 << 29)) != 0 {
                return unsafe { DefWindowProcA(hwnd, msg, wparam, lparam) };
            }
            // Deliver WM_SYSKEYUP (including Alt/VK_MENU release) to pc_kbm first so held state clears
            // cleanly when Mods overlays or WM_KEY* input is active, then swallow VK_MENU/VK_F10
            // (and never fall through to DefWindowProcA -> SC_KEYMENU modal loop, BUG #21).
            let _ = notify_platform_kbm_wnd_msg(hwnd, msg, wparam, lparam);
            if should_swallow_syskeyup(wparam, crate::osd::hotkey_vk()) {
                return 0;
            }
            return 0;
        }
        WM_SYSCOMMAND => {
            // Swallow SC_KEYMENU / SC_MOUSEMENU to prevent Win32 system-menu modal loops;
            // keep SC_CLOSE (Alt+F4 / X), SC_MINIMIZE, SC_MAXIMIZE, SC_RESTORE, SC_MOVE, SC_SIZE.
            if should_swallow_syscommand(wparam) {
                return 0;
            }
        }
        WM_ENTERMENULOOP => {
            WND_IN_MENU_LOOP.store(true, Ordering::Release);
            safety::on_window_pause_enter("menu_loop");
            unsafe { apply_mouse_capture_on_wnd_thread(hwnd, false, CAP_REASON_MENU_LOOP, false) };
            safety::log_line(&format!(
                "NativeSingleWindow: WM_ENTERMENULOOP (popup={wparam}) — loading watchdog paused"
            ));
        }
        WM_EXITMENULOOP => {
            WND_IN_MENU_LOOP.store(false, Ordering::Release);
            safety::on_window_pause_exit("menu_loop");
            safety::log_line(&format!(
                "NativeSingleWindow: WM_EXITMENULOOP (popup={wparam}) — loading watchdog resumed"
            ));
        }
        WM_MOUSEMOVE => {
            let _ = notify_platform_kbm_wnd_msg(hwnd, msg, wparam, lparam);
        }
        WM_MOVE => {
            if MOUSE_CAPTURE_ACTIVE.load(Ordering::Acquire) {
                unsafe {
                    apply_mouse_capture_on_wnd_thread(hwnd, true, CAP_REASON_3D_ACTIVE, true)
                };
            }
        }
        WM_ENTERSIZEMOVE => {
            WND_IN_SIZE_MOVE.store(true, Ordering::Release);
            safety::on_window_pause_enter("size_move");
            unsafe { apply_mouse_capture_on_wnd_thread(hwnd, false, CAP_REASON_SIZE_MOVE, false) };
            let _ = notify_platform_kbm_wnd_msg(hwnd, msg, wparam, lparam);
        }
        WM_EXITSIZEMOVE => {
            WND_IN_SIZE_MOVE.store(false, Ordering::Release);
            safety::on_window_pause_exit("size_move");
            let want = notify_platform_kbm_wnd_msg(hwnd, msg, wparam, lparam) != 0;
            if want
                && WND_HAS_FOCUS.load(Ordering::Acquire)
                && !ENGINE_MINIMIZED.load(Ordering::Acquire)
                && !WND_IN_MENU_LOOP.load(Ordering::Acquire)
            {
                unsafe {
                    apply_mouse_capture_on_wnd_thread(hwnd, true, CAP_REASON_3D_ACTIVE, true)
                };
            }
        }
        WM_SIZE => {
            if wparam == SIZE_MINIMIZED as usize {
                if !ENGINE_MINIMIZED.swap(true, Ordering::AcqRel) {
                    safety::on_window_pause_enter("minimized");
                }
                unsafe {
                    apply_mouse_capture_on_wnd_thread(hwnd, false, CAP_REASON_MINIMIZED, false)
                };
                let _ = notify_platform_kbm_wnd_msg(hwnd, msg, wparam, lparam);
            } else {
                if ENGINE_MINIMIZED.swap(false, Ordering::AcqRel) {
                    safety::on_window_pause_exit("minimized");
                }
                let cw = (lparam & 0xFFFF) as u32;
                let ch = ((lparam >> 16) & 0xFFFF) as u32;
                if cw >= 64 && ch >= 64 {
                    LATEST_CLIENT_WH.store(pack_client_wh(cw, ch), Ordering::Release);
                }
                let want = notify_platform_kbm_wnd_msg(hwnd, msg, wparam, lparam) != 0;
                let has_focus = WND_HAS_FOCUS.load(Ordering::Acquire);
                let in_sm = WND_IN_SIZE_MOVE.load(Ordering::Acquire);
                let in_menu = WND_IN_MENU_LOOP.load(Ordering::Acquire);
                let can_cap = want && has_focus && !in_sm && !in_menu;
                if can_cap || MOUSE_CAPTURE_ACTIVE.load(Ordering::Acquire) {
                    let reason = if can_cap {
                        CAP_REASON_3D_ACTIVE
                    } else if !has_focus {
                        CAP_REASON_NO_FOCUS
                    } else if in_menu {
                        CAP_REASON_MENU_LOOP
                    } else if in_sm {
                        CAP_REASON_SIZE_MOVE
                    } else {
                        6 // pause / ui
                    };
                    unsafe {
                        apply_mouse_capture_on_wnd_thread(hwnd, can_cap, reason, true)
                    };
                }
            }
            return 0;
        }
        WM_KILLFOCUS => {
            WND_HAS_FOCUS.store(false, Ordering::Release);
            unsafe { apply_mouse_capture_on_wnd_thread(hwnd, false, CAP_REASON_NO_FOCUS, false) };
            let _ = notify_platform_kbm_wnd_msg(hwnd, msg, wparam, lparam);
        }
        WM_SETFOCUS => {
            WND_HAS_FOCUS.store(true, Ordering::Release);
            let want = notify_platform_kbm_wnd_msg(hwnd, msg, wparam, lparam) != 0;
            if want
                && !ENGINE_MINIMIZED.load(Ordering::Acquire)
                && !WND_IN_SIZE_MOVE.load(Ordering::Acquire)
                && !WND_IN_MENU_LOOP.load(Ordering::Acquire)
            {
                unsafe {
                    apply_mouse_capture_on_wnd_thread(hwnd, true, CAP_REASON_3D_ACTIVE, true)
                };
            }
        }
        WM_ACTIVATE => {
            let state = (wparam & 0xFFFF) as u32;
            if state == WA_INACTIVE {
                WND_HAS_FOCUS.store(false, Ordering::Release);
                unsafe {
                    apply_mouse_capture_on_wnd_thread(hwnd, false, CAP_REASON_NO_FOCUS, false)
                };
                let _ = notify_platform_kbm_wnd_msg(hwnd, msg, wparam, lparam);
            } else {
                WND_HAS_FOCUS.store(true, Ordering::Release);
                let want = notify_platform_kbm_wnd_msg(hwnd, msg, wparam, lparam) != 0;
                if want
                    && !ENGINE_MINIMIZED.load(Ordering::Acquire)
                    && !WND_IN_SIZE_MOVE.load(Ordering::Acquire)
                    && !WND_IN_MENU_LOOP.load(Ordering::Acquire)
                {
                    unsafe {
                        apply_mouse_capture_on_wnd_thread(hwnd, true, CAP_REASON_3D_ACTIVE, true)
                    };
                }
            }
        }
        WM_ACTIVATEAPP => {
            if wparam == 0 {
                WND_HAS_FOCUS.store(false, Ordering::Release);
                unsafe {
                    apply_mouse_capture_on_wnd_thread(hwnd, false, CAP_REASON_NO_FOCUS, false)
                };
                let _ = notify_platform_kbm_wnd_msg(hwnd, msg, wparam, lparam);
            } else {
                WND_HAS_FOCUS.store(true, Ordering::Release);
                let want = notify_platform_kbm_wnd_msg(hwnd, msg, wparam, lparam) != 0;
                if want
                    && !ENGINE_MINIMIZED.load(Ordering::Acquire)
                    && !WND_IN_SIZE_MOVE.load(Ordering::Acquire)
                    && !WND_IN_MENU_LOOP.load(Ordering::Acquire)
                {
                    unsafe {
                        apply_mouse_capture_on_wnd_thread(hwnd, true, CAP_REASON_3D_ACTIVE, true)
                    };
                }
            }
        }
        // Raw Input & device hotplug -> snap_platform::pc_kbm.
        // Fall through to DefWindowProcA for mandatory WM_INPUT cleanup and Alt+F4/Alt+Tab/IME.
        0x00FF | 0x00FE => {
            let _ = notify_platform_kbm_wnd_msg(hwnd, msg, wparam, lparam);
        }
        _ => {}
    }
    unsafe { DefWindowProcA(hwnd, msg, wparam, lparam) }
}

/// Waits until both Direct queue and DLSS-G input-processing fence are idle.
fn drain_swap_chain(sc: &SwapChainState) -> bool {
    let mut drain_fv = sc.present_fences.iter().copied().max().unwrap_or(0);
    if !safety::is_submission_frozen() {
        let cur_fv = device::signal_main_fence();
        if cur_fv > drain_fv {
            drain_fv = cur_fv;
        }
    }
    if drain_fv > 0 {
        if !device::wait_queue_fence_inner(0, drain_fv, false) || safety::is_submission_frozen() {
            return false;
        }
    }
    crate::streamline::wait_dlssg_inputs_fence()
}

/// Drops every reference to the back buffers & per-slot UI targets (GPU must be idle).
fn release_back_buffers(sc: &mut SwapChainState) {
    sc.ui_comp = None;
    sc.dlssg_ui = [None, None, None];
    sc.backbuffers.clear();
    crate::osd::invalidate_backbuffer_views();
    crate::keybind_hud::invalidate_backbuffer_views();
}

/// Handles lazy NVIDIA Streamline and Intel XeSS-FG swapchain proxy transitions (activation,
/// clean deactivation back to pure native DXGI swapchain, and live switching between proxies)
/// by draining the GPU and releasing all swapchain/backbuffer COM refs before teardown.
fn switch_streamline_swap_chain(g: &device::NativeGpu) -> Option<(u32, u32)> {
    let sl_pending = crate::streamline::swapchain_transition_pending();
    let xe_pending = crate::xess::swapchain_transition_pending();
    if (!sl_pending && !xe_pending) || ENGINE_MINIMIZED.load(Ordering::Acquire) {
        return None;
    }
    let mut sc_guard = SWAP_CHAIN.lock();
    let size = if let Some(sc) = sc_guard.as_mut() {
        // Freeze outgoing XeFG tagging BEFORE draining `Q_DIRECT_0` so Render Thread cannot
        // submit new `RV_ONLY_NOW` copies onto the outgoing context after the GPU drain.
        if xe_pending {
            crate::xess::begin_swapchain_teardown();
        }
        if !drain_swap_chain(sc) {
            return None;
        }
        let sz = (sc.width, sc.height);
        crate::streamline::stop_generation(false);
        release_back_buffers(sc);
        let waitable = sc.waitable_obj;
        *sc_guard = None;
        if !waitable.0.is_null() {
            unsafe { windows_sys::Win32::Foundation::CloseHandle(waitable.0) };
        }
        Some(sz)
    } else {
        None
    };
    // Deactivate outgoing proxy first so at most one proxy owns a swapchain at a time.
    let eff_vendor = g.caps.effective_vendor_id();
    let want_xefg = crate::framegen::requested_mode().is_xefg();
    if want_xefg {
        if sl_pending {
            crate::streamline::apply_swapchain_transition(
                &g.device,
                eff_vendor,
                g.caps.is_warp,
            );
        }
        if xe_pending {
            crate::xess::apply_swapchain_transition_after_release(&g.device);
        }
    } else {
        if xe_pending {
            crate::xess::apply_swapchain_transition_after_release(&g.device);
        }
        if sl_pending {
            crate::streamline::apply_swapchain_transition(
                &g.device,
                eff_vendor,
                g.caps.is_warp,
            );
        }
    }
    if let Some((w, h)) = size {
        safety::log_line(&format!(
            "NativeSingleWindow: swapchain {w}x{h} released for vendor proxy transition (streamline={} xefg={})",
            crate::streamline::session_live(),
            crate::xess::xefg_swapchain_active()
        ));
    }
    size
}

fn resize_swap_chain_buffers(g: &device::NativeGpu, sc: &mut SwapChainState) {
    crate::xess::on_resize_begin();
    if !drain_swap_chain(sc) {
        crate::xess::on_resize_end();
        return;
    }
    crate::framegen::on_resize_or_mode_change("resize_buffers", sc.width, sc.height);
    crate::afrr::on_device_reset();
    crate::streamline::stop_generation(true);
    crate::streamline::on_display_resized();
    release_back_buffers(sc);
    let sc_flags = swap_chain_flags(sc.allow_tearing, sc.use_waitable);
    let hr = unsafe {
        sc.swap_chain.ResizeBuffers(
            3,
            sc.width,
            sc.height,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            sc_flags,
        )
    };
    if let Err(e) = hr {
        safety::log_line(&format!(
            "WARN: NativeSingleWindow ResizeBuffers({}x{}) failed: {e}",
            sc.width, sc.height
        ));
    }
    unsafe {
        if let (Ok(b0), Ok(b1), Ok(b2)) = (
            sc.swap_chain.GetBuffer::<ID3D12Resource>(0),
            sc.swap_chain.GetBuffer::<ID3D12Resource>(1),
            sc.swap_chain.GetBuffer::<ID3D12Resource>(2),
        ) {
            if crate::vram_ledger::enabled() {
                crate::vram_ledger::track_resource(&g.device, &b0, crate::vram_ledger::Cat::Swapchain);
                crate::vram_ledger::track_resource(&g.device, &b1, crate::vram_ledger::Cat::Swapchain);
                crate::vram_ledger::track_resource(&g.device, &b2, crate::vram_ledger::Cat::Swapchain);
            }
            sc.backbuffers = vec![b0, b1, b2];
            sc.ui_comp = create_ui_composite_state(&g.device, &sc.backbuffers);
            sc.present_fences = [0, 0, 0];
            safety::log_line(&format!(
                "NativeSingleWindow: SwapChain ResizeBuffers({}x{}, 3 buffers) OK (no device recreate)",
                sc.width, sc.height
            ));
        }
    }
    crate::xess::on_resize_end();
}

fn ensure_swap_chain(g: &device::NativeGpu, width: u32, height: u32) -> bool {
    let mut sc_guard = SWAP_CHAIN.lock();
    if sc_guard.is_some() {
        return true;
    }
    let raw_hwnd = ENGINE_HWND.load(Ordering::Acquire);
    if raw_hwnd == 0 {
        safety::log_line("WARN: NativeSingleWindow ensure_swap_chain called before ENGINE_HWND was created");
        return false;
    }
    let hwnd = HWND(raw_hwnd as *mut c_void);
    let (win_w, win_h, borderless) = compute_window_layout(width, height);
    unsafe { ShowWindow(raw_hwnd as windows_sys::Win32::Foundation::HWND, SW_SHOW) };
    let allow_tearing = if g.caps.is_warp {
        false
    } else {
        g.factory.cast::<IDXGIFactory5>().ok().is_some_and(|f5| {
            let mut sup: u32 = 0;
            unsafe {
                f5.CheckFeatureSupport(
                    DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                    (&mut sup as *mut u32).cast(),
                    std::mem::size_of::<u32>() as u32,
                )
            }
            .is_ok()
                && sup != 0
        })
    };
    let use_waitable = diag_swapchain_waitable();
    let sc_flags = swap_chain_flags(allow_tearing, use_waitable).0 as u32;
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 3,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: sc_flags,
    };
    unsafe {
        let sc1 = if let Some(proxy) =
            crate::xess::create_swap_chain(&g.factory, &g.direct_queue, hwnd, &desc)
        {
            Ok(proxy)
        } else if let Some(proxy) =
            crate::streamline::create_swap_chain(&g.factory, &g.direct_queue, hwnd, &desc)
        {
            Ok(proxy)
        } else {
            g.factory
                .CreateSwapChainForHwnd(&g.direct_queue, hwnd, &desc, None, None)
        };
        let Ok(sc1) = sc1 else {
            safety::log_line("WARN: CreateSwapChainForHwnd failed");
            return false;
        };
        let _ = g
            .factory
            .MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
        let Ok(sc4) = sc1.cast::<IDXGISwapChain4>() else {
            return false;
        };
        let waitable_obj = if use_waitable {
            let _ = sc4.SetMaximumFrameLatency(2);
            sc4.GetFrameLatencyWaitableObject()
        } else {
            HANDLE(std::ptr::null_mut())
        };
        let mut init_crc: RECT = std::mem::zeroed();
        let init_client_wh = if GetClientRect(
            raw_hwnd as windows_sys::Win32::Foundation::HWND,
            &mut init_crc,
        ) != 0
        {
            let cw = (init_crc.right - init_crc.left).max(0) as u32;
            let ch = (init_crc.bottom - init_crc.top).max(0) as u32;
            if cw >= 64 && ch >= 64 {
                pack_client_wh(cw, ch)
            } else {
                pack_client_wh(win_w, win_h)
            }
        } else {
            pack_client_wh(win_w, win_h)
        };
        let (Ok(b0), Ok(b1), Ok(b2)) = (
            sc4.GetBuffer::<ID3D12Resource>(0),
            sc4.GetBuffer::<ID3D12Resource>(1),
            sc4.GetBuffer::<ID3D12Resource>(2),
        ) else {
            return false;
        };
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_resource(&g.device, &b0, crate::vram_ledger::Cat::Swapchain);
            crate::vram_ledger::track_resource(&g.device, &b1, crate::vram_ledger::Cat::Swapchain);
            crate::vram_ledger::track_resource(&g.device, &b2, crate::vram_ledger::Cat::Swapchain);
        }
        let (Ok(a0), Ok(a1), Ok(a2)) = (
            g.device
                .CreateCommandAllocator::<ID3D12CommandAllocator>(D3D12_COMMAND_LIST_TYPE_DIRECT),
            g.device
                .CreateCommandAllocator::<ID3D12CommandAllocator>(D3D12_COMMAND_LIST_TYPE_DIRECT),
            g.device
                .CreateCommandAllocator::<ID3D12CommandAllocator>(D3D12_COMMAND_LIST_TYPE_DIRECT),
        ) else {
            return false;
        };
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_cmd_alloc(&a0);
            crate::vram_ledger::track_cmd_alloc(&a1);
            crate::vram_ledger::track_cmd_alloc(&a2);
        }
        let Ok(plist) = g.device.CreateCommandList::<_, _, ID3D12GraphicsCommandList>(
            0,
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            &a0,
            None,
        ) else {
            return false;
        };
        if g.debug_enabled {
            let wide: Vec<u16> = "NativeCL_Present\0".encode_utf16().collect();
            let _ = plist.SetName(PCWSTR(wide.as_ptr()));
        }
        let _ = plist.Close();
        let bbs = vec![b0, b1, b2];
        let ui_comp = create_ui_composite_state(&g.device, &bbs);
        let pres_tid = GetCurrentThreadId();
        let wnd_tid = ENGINE_WND_TID.load(Ordering::Acquire);
        safety::log_line(&format!(
            "Created native Windows Flip-Model IDXGISwapChain4 (waitable_flag={use_waitable}, waitable={:#x}, allow_tearing={allow_tearing}) on engine sgaWindowClass HWND={raw_hwnd:#x} (swapchain={width}x{height}, window={win_w}x{win_h}, borderless={borderless}, wnd_tid={wnd_tid}, pres_tid={pres_tid}, 3 buffers, ui_4k_comp={})",
            waitable_obj.0 as usize,
            ui_comp.is_some()
        ));
        *sc_guard = Some(SwapChainState {
            _hwnd: hwnd,
            swap_chain: sc4,
            waitable_obj,
            use_waitable,
            allow_tearing,
            backbuffers: bbs,
            present_allocs: [a0, a1, a2],
            present_list: plist,
            present_fences: [0, 0, 0],
            ui_comp,
            dlssg_ui: [None, None, None],
            width,
            height,
            last_client_wh: init_client_wh,
        });
    }
    true
}

pub(crate) fn push_transition_barrier(
    list: &ID3D12GraphicsCommandList,
    res: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
    before_lay: i32,
    after_lay: i32,
) {
    if device::gpu().is_some_and(|g| g.caps.enhanced_barriers_supported) {
        if let Ok(cl7) = list.cast::<ID3D12GraphicsCommandList7>() {
            if before_lay != after_lay {
                let (sb, ab) = crate::image::default_sync_access_for_layout(before_lay);
                let (sa, aa) = crate::image::default_sync_access_for_layout(after_lay);
                let mut tb = D3D12_TEXTURE_BARRIER {
                    SyncBefore: sb,
                    SyncAfter: sa,
                    AccessBefore: ab,
                    AccessAfter: aa,
                    LayoutBefore: D3D12_BARRIER_LAYOUT(before_lay),
                    LayoutAfter: D3D12_BARRIER_LAYOUT(after_lay),
                    pResource: std::mem::ManuallyDrop::new(Some(res.clone())),
                    Subresources: D3D12_BARRIER_SUBRESOURCE_RANGE {
                        IndexOrFirstMipLevel: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        NumMipLevels: 0,
                        FirstArraySlice: 0,
                        NumArraySlices: 0,
                        FirstPlane: 0,
                        NumPlanes: 0,
                    },
                    Flags: D3D12_TEXTURE_BARRIER_FLAG_NONE,
                };
                let grp = D3D12_BARRIER_GROUP {
                    Type: D3D12_BARRIER_TYPE_TEXTURE,
                    NumBarriers: 1,
                    Anonymous: D3D12_BARRIER_GROUP_0 {
                        pTextureBarriers: &tb,
                    },
                };
                unsafe {
                    cl7.Barrier(std::slice::from_ref(&grp));
                    std::mem::ManuallyDrop::drop(&mut tb.pResource);
                }
                if crate::diag_gpu_audit::enabled() {
                    crate::diag_gpu_audit::note_present_barrier();
                }
            }
            return;
        }
    }
    let mut b = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: std::mem::ManuallyDrop::new(Some(res.clone())),
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    };
    unsafe {
        list.ResourceBarrier(std::slice::from_ref(&b));
        let mut tr = std::mem::ManuallyDrop::take(&mut b.Anonymous.Transition);
        std::mem::ManuallyDrop::drop(&mut tr.pResource);
    }
}

fn probe_present_pixels(
    g: &device::NativeGpu,
    src_res: &ID3D12Resource,
    frame: u64,
    force_dump: bool,
    cap_view_idx: usize,
) {
    let Some(pp_mtx) = probe_pipe() else { return };
    let sdesc = unsafe { src_res.GetDesc() };
    let w = sdesc.Width as u32;
    let h = sdesc.Height;
    let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let mut total_bytes = 0u64;
    unsafe {
        g.device.GetCopyableFootprints(
            &sdesc,
            0,
            1,
            0,
            Some(&mut fp),
            None,
            None,
            Some(&mut total_bytes),
        );
    }
    if total_bytes == 0 || total_bytes > 64 * 1024 * 1024 {
        return;
    }
    let Some(rb) = mem_support::create_buffer_raw(
        &g.device,
        total_bytes,
        D3D12_HEAP_TYPE_READBACK,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    ) else {
        return;
    };
    // Build-time `0x04dc0016` transitions presented RTs to `D3D12_BARRIER_LAYOUT_COMMON (0)`.
    let cur_d3d = D3D12_RESOURCE_STATE_COMMON;
    let src_lay = 0i32;
    let need_tr = true;
    {
        let mut pp = pp_mtx.lock();
        unsafe {
            let _ = pp.alloc.Reset();
            let _ = pp.list.Reset(&pp.alloc, None);
            if need_tr {
                push_transition_barrier(
                    &pp.list,
                    src_res,
                    cur_d3d,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    src_lay,
                    7,
                );
            }
            let dloc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(rb.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp },
            };
            let sloc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(src_res.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            pp.list.CopyTextureRegion(&dloc, 0, 0, 0, &sloc, None);
            std::mem::ManuallyDrop::drop(&mut { dloc }.pResource);
            std::mem::ManuallyDrop::drop(&mut { sloc }.pResource);
            if need_tr {
                push_transition_barrier(
                    &pp.list,
                    src_res,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    cur_d3d,
                    7,
                    src_lay,
                );
            }
            let _ = pp.list.Close();
            if let Ok(cl) = pp.list.cast::<ID3D12CommandList>() {
                pp.fv += 1;
                let wait_v = pp.fv;
                {
                    let _dq = g.direct_queue_lock.lock();
                    g.direct_queue.ExecuteCommandLists(&[Some(cl)]);
                    let _ = g.direct_queue.Signal(&pp.fence, wait_v);
                    crate::sync_ring::record(
                        g.direct_queue_slot as usize,
                        crate::sync_ring::OP_SIGNAL,
                        crate::sync_ring::TAG_PROBE_SIG,
                        pp.fence.as_raw(),
                        wait_v,
                        0,
                    );
                }
                if !device::wait_fence_until_complete(
                    &pp.fence,
                    wait_v,
                    pp.event.0,
                    "present_pixel_probe",
                ) {
                    return;
                }
            }
        }
    }
    let mut ptr: *mut c_void = std::ptr::null_mut();
    if unsafe { rb.Map(0, None, Some(&mut ptr)) }.is_err() || ptr.is_null() {
        return;
    }
    let pitch = fp.Footprint.RowPitch as usize;
    let base = ptr.cast::<u8>();
    let step = if force_dump
        || std::env::var("GTA6_DUMP_FULLRES").is_ok_and(|v| v.trim() == "1")
    {
        1usize
    } else if w >= 2560 {
        4usize
    } else {
        2usize
    };
    let dw = (w as usize) / step;
    let dh = (h as usize) / step;
    let mut nonzero = 0u64;
    let mut min_v = 255u8;
    let mut max_v = 0u8;
    let want_dump = force_dump
        || std::env::var("GTA6_DUMP_FRAMES").is_ok_and(|v| !v.is_empty() && v != "0");
    let mut rgb = if want_dump {
        Vec::with_capacity(dw * dh * 3)
    } else {
        Vec::new()
    };
    for y in 0..dh {
        let row = unsafe { base.add((y * step) * pitch) };
        for x in 0..dw {
            let px = unsafe { row.add((x * step) * 4) };
            let r = unsafe { *px };
            let gr = unsafe { *px.add(1) };
            let b = unsafe { *px.add(2) };
            let m = r.max(gr).max(b);
            let mn = r.min(gr).min(b);
            if m > 2 {
                nonzero += 1;
            }
            if mn < min_v {
                min_v = mn;
            }
            if m > max_v {
                max_v = m;
            }
            if want_dump {
                rgb.push(r);
                rgb.push(gr);
                rgb.push(b);
            }
        }
    }
    let cx = (w as usize / 2) * 4;
    let cy = (h as usize / 2) * pitch;
    let center = unsafe {
        [
            *base.add(cy + cx),
            *base.add(cy + cx + 1),
            *base.add(cy + cx + 2),
            *base.add(cy + cx + 3),
        ]
    };
    unsafe { rb.Unmap(0, None) };
    let t_anc = secs_since_world_anchor().unwrap_or(-1.0);
    safety::log_line(&format!(
        "GPU Readback Frame #{frame} (t_anc={t_anc:.2}s, {w}x{h} fmt={}): nonzero={nonzero}/{} min={min_v} max={max_v} center_rgba={center:?}",
        sdesc.Format.0,
        dw * dh
    ));
    if want_dump {
        let cap_dir = std::env::var("GTA6_CAPTURE_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| build_dir().join("captures"));
        let _ = std::fs::create_dir_all(&cap_dir);
        let out_path = if cap_view_idx > 0 {
            cap_dir.join(format!("view_{cap_view_idx:02}_f{frame:05}.ppm"))
        } else {
            cap_dir.join(format!("gpu_frame_{frame:04}.ppm"))
        };
        if let Ok(mut f) = std::fs::File::create(&out_path) {
            use std::io::Write;
            let _ = write!(f, "P6\n{dw} {dh}\n255\n");
            let _ = f.write_all(&rgb);
            safety::log_line(&format!(
                "Captured native frame #{frame} (view=#{cap_view_idx}, {dw}x{dh}, t_anc={t_anc:.2}s) -> {}",
                out_path.display()
            ));
        }
    }
}

// =============================================================================
// Default-OFF Async Timestamped PNG Capture Diagnostic (`GTA6_OUTDOOR_CAP_SEC`)
// Zero calls, zero allocations, zero threads on the default path (`OUTDOOR_CAP_STATE == 1`).
// =============================================================================

static OUTDOOR_CAP_STATE: AtomicU8 = AtomicU8::new(0);
static OUTDOOR_CAP_INFLIGHT: AtomicU64 = AtomicU64::new(0);
const OUTDOOR_CAP_RING: usize = 4;

struct OutdoorCapJob {
    wait_fv: u64,
    rb: ID3D12Resource,
    busy: Arc<AtomicBool>,
    frame: u64,
    t_anc: f64,
    w: u32,
    h: u32,
    pitch: usize,
}
unsafe impl Send for OutdoorCapJob {}

struct OutdoorCapPipe {
    allocs: [ID3D12CommandAllocator; OUTDOOR_CAP_RING],
    list: ID3D12GraphicsCommandList,
    rbs: [ID3D12Resource; OUTDOOR_CAP_RING],
    rb_bytes: u64,
    busy: [Arc<AtomicBool>; OUTDOOR_CAP_RING],
    slot_fvs: [u64; OUTDOOR_CAP_RING],
    fence: ID3D12Fence,
    fg_event: HANDLE,
    next_fv: u64,
    cursor: usize,
    tx: std::sync::mpsc::Sender<OutdoorCapJob>,
}
unsafe impl Send for OutdoorCapPipe {}

static OUTDOOR_CAP_PIPE: OnceLock<Mutex<Option<OutdoorCapPipe>>> = OnceLock::new();
static OUTDOOR_CAP_TARGETS: OnceLock<Mutex<(usize, Vec<f64>)>> = OnceLock::new();
static SETTLE_CAP_TARGETS: OnceLock<Mutex<(usize, Vec<f64>)>> = OnceLock::new();

fn crc32_ieee(chunks: &[&[u8]]) -> u32 {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    let tbl = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for i in 0..256u32 {
            let mut c = i;
            for _ in 0..8 {
                c = if (c & 1) != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            t[i as usize] = c;
        }
        t
    });
    let mut crc = 0xFFFF_FFFFu32;
    for sl in chunks {
        for &b in *sl {
            crc = tbl[((crc ^ (b as u32)) & 0xFF) as usize] ^ (crc >> 8);
        }
    }
    !crc
}

fn write_png_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let crc = crc32_ieee(&[tag.as_slice(), data]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// Lossless RGB8 PNG encoder from a mapped `DXGI_FORMAT_R8G8B8A8_UNORM` readback slice.
pub(crate) fn encode_rgba_to_png_bytes(rgba: &[u8], w: u32, h: u32, pitch: usize) -> Option<Vec<u8>> {
    let wu = w as usize;
    let hu = h as usize;
    if wu == 0 || hu == 0 || pitch < wu * 4 || rgba.len() < hu * pitch {
        return None;
    }
    let mut raw_scan = Vec::with_capacity(hu * (1 + wu * 3));
    for y in 0..hu {
        raw_scan.push(0u8); // PNG filter type 0 (None)
        let row = &rgba[y * pitch..y * pitch + wu * 4];
        for px in row.chunks_exact(4) {
            raw_scan.push(px[0]);
            raw_scan.push(px[1]);
            raw_scan.push(px[2]);
        }
    }
    let bound = zlib_rs::compress_bound(raw_scan.len());
    let mut zbuf = vec![0u8; bound];
    let cfg = zlib_rs::DeflateConfig {
        level: 1,
        window_bits: 15,
        ..zlib_rs::DeflateConfig::new(1)
    };
    let (zslice, rc) = zlib_rs::compress_slice(&mut zbuf, &raw_scan, cfg);
    if rc != zlib_rs::ReturnCode::Ok {
        return None;
    }
    let mut png_out = Vec::with_capacity(zslice.len() + 64);
    png_out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&w.to_be_bytes());
    ihdr[4..8].copy_from_slice(&h.to_be_bytes());
    ihdr[8] = 8; // 8-bit
    ihdr[9] = 2; // RGB
    write_png_chunk(&mut png_out, b"IHDR", &ihdr);
    write_png_chunk(&mut png_out, b"IDAT", zslice);
    write_png_chunk(&mut png_out, b"IEND", &[]);
    Some(png_out)
}

#[cold]
fn parse_cap_targets_raw(raw: &str) -> Vec<f64> {
    let mut v = Vec::new();
    for part in raw.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let cols: Vec<&str> = p.split(':').collect();
        if cols.len() == 3 {
            if let (Ok(s0), Ok(s1), Ok(step)) = (
                cols[0].trim().parse::<f64>(),
                cols[1].trim().parse::<f64>(),
                cols[2].trim().parse::<f64>(),
            ) {
                if s0 >= 0.0 && s1 >= s0 && step >= 0.2 {
                    let mut cur = s0;
                    while cur <= s1 + 1e-6 && v.len() < 512 {
                        v.push(cur);
                        cur += step;
                    }
                }
            }
        } else if let Ok(ts) = p.parse::<f64>() {
            if ts >= 0.0 {
                v.push(ts);
            }
        }
    }
    v.sort_by(|a, b| a.total_cmp(b));
    let mut dedup: Vec<f64> = Vec::with_capacity(v.len());
    for ts in v {
        if dedup.last().is_none_or(|&prev| (ts - prev).abs() >= 0.05) {
            dedup.push(ts);
        }
    }
    dedup
}

#[cold]
fn parse_outdoor_cap_targets() -> Vec<f64> {
    std::env::var("GTA6_OUTDOOR_CAP_SEC")
        .map(|s| parse_cap_targets_raw(&s))
        .unwrap_or_default()
}

#[cold]
fn parse_settle_cap_targets() -> Vec<f64> {
    std::env::var("GTA6_CAP_AFTER_SETTLE_SEC")
        .map(|s| parse_cap_targets_raw(&s))
        .unwrap_or_default()
}

#[cold]
fn parse_proc_cap_targets() -> Vec<f64> {
    std::env::var("GTA6_PROC_CAP_SEC")
        .map(|s| parse_cap_targets_raw(&s))
        .unwrap_or_default()
}

static PROC_CAP_TARGETS: OnceLock<Mutex<(usize, Vec<f64>)>> = OnceLock::new();
static PROC_CAP_T0: OnceLock<Instant> = OnceLock::new();

#[cold]
fn init_outdoor_cap_pipe(g: &device::NativeGpu, total_bytes: u64) -> Option<OutdoorCapPipe> {
    let mk_alloc = || unsafe {
        g.device
            .CreateCommandAllocator::<ID3D12CommandAllocator>(D3D12_COMMAND_LIST_TYPE_DIRECT)
            .ok()
    };
    let (a0, a1, a2, a3) = (mk_alloc()?, mk_alloc()?, mk_alloc()?, mk_alloc()?);
    let list = unsafe {
        g.device
            .CreateCommandList::<_, _, ID3D12GraphicsCommandList>(
                0,
                D3D12_COMMAND_LIST_TYPE_DIRECT,
                &a0,
                None,
            )
            .ok()?
    };
    unsafe {
        let _ = list.Close();
    }
    let mk_rb = || {
        mem_support::create_buffer_raw(
            &g.device,
            total_bytes,
            D3D12_HEAP_TYPE_READBACK,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )
    };
    let (r0, r1, r2, r3) = (mk_rb()?, mk_rb()?, mk_rb()?, mk_rb()?);
    let fence: ID3D12Fence = unsafe { g.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()? };
    crate::sync_ring::register_fence_name(fence.as_raw(), crate::sync_ring::FNAME_OUTDOOR_CAP);
    let fg_ev_raw = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
    if fg_ev_raw.is_null() {
        return None;
    }
    let bg_fence = fence.clone();
    let (tx, rx) = std::sync::mpsc::channel::<OutdoorCapJob>();
    std::thread::Builder::new()
        .name("gta6-outdoor-cap-bg".into())
        .spawn(move || {
            let bg_ev_raw = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
            let bg_ev = HANDLE(bg_ev_raw);
            let mut raw_scan = Vec::<u8>::new();
            let mut zbuf = Vec::<u8>::new();
            let mut png_out = Vec::<u8>::new();
            while let Ok(job) = rx.recv() {
                if !device::wait_fence_until_complete(
                    &bg_fence,
                    job.wait_fv,
                    bg_ev.0,
                    "present_outdoor_cap_bg",
                ) {
                    job.busy.store(false, Ordering::Release);
                    OUTDOOR_CAP_INFLIGHT.fetch_sub(1, Ordering::Release);
                    continue;
                }
                let mut ptr: *mut c_void = std::ptr::null_mut();
                let mapped_ok =
                    unsafe { job.rb.Map(0, None, Some(&mut ptr)) }.is_ok() && !ptr.is_null();
                if mapped_ok {
                    let w = job.w as usize;
                    let h = job.h as usize;
                    let scan_len = h * (1 + w * 3);
                    raw_scan.clear();
                    raw_scan.reserve(scan_len);
                    let base = ptr.cast::<u8>();
                    for y in 0..h {
                        raw_scan.push(0u8);
                        let row = unsafe { base.add(y * job.pitch) };
                        for x in 0..w {
                            let px = unsafe { row.add(x * 4) };
                            unsafe {
                                raw_scan.push(*px);
                                raw_scan.push(*px.add(1));
                                raw_scan.push(*px.add(2));
                            }
                        }
                    }
                    unsafe { job.rb.Unmap(0, None) };
                    job.busy.store(false, Ordering::Release);

                    let bound = zlib_rs::compress_bound(raw_scan.len());
                    if zbuf.len() < bound {
                        zbuf.resize(bound, 0);
                    }
                    let cfg = zlib_rs::DeflateConfig {
                        level: 1,
                        window_bits: 15,
                        ..zlib_rs::DeflateConfig::new(1)
                    };
                    let (zslice, rc) = zlib_rs::compress_slice(&mut zbuf, &raw_scan, cfg);
                    if rc == zlib_rs::ReturnCode::Ok {
                        png_out.clear();
                        png_out.reserve(zslice.len() + 64);
                        png_out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
                        let mut ihdr = [0u8; 13];
                        ihdr[0..4].copy_from_slice(&job.w.to_be_bytes());
                        ihdr[4..8].copy_from_slice(&job.h.to_be_bytes());
                        ihdr[8] = 8; // 8-bit
                        ihdr[9] = 2; // RGB
                        write_png_chunk(&mut png_out, b"IHDR", &ihdr);
                        write_png_chunk(&mut png_out, b"IDAT", zslice);
                        write_png_chunk(&mut png_out, b"IEND", &[]);

                        let cap_dir = std::env::var("GTA6_CAPTURE_DIR")
                            .ok()
                            .filter(|s| !s.trim().is_empty())
                            .map(PathBuf::from)
                            .unwrap_or_else(|| build_dir().join("captures"));
                        let _ = std::fs::create_dir_all(&cap_dir);
                        let fname = format!("out_f{:05}_t{:.1}s.png", job.frame, job.t_anc);
                        let out_path = cap_dir.join(fname);
                        if std::fs::write(&out_path, &png_out).is_ok() {
                            let t_set_str = secs_since_teleport_settled()
                                .map_or_else(String::new, |ts| format!(", t_settle={ts:.2}s"));
                            safety::log_line(&format!(
                                "OUTDOOR_CAP: Saved frame #{} (t_anc={:.2}s{t_set_str}, {}x{}) -> {}",
                                job.frame,
                                job.t_anc,
                                job.w,
                                job.h,
                                out_path.display()
                            ));
                        }
                    }
                } else {
                    job.busy.store(false, Ordering::Release);
                }
                OUTDOOR_CAP_INFLIGHT.fetch_sub(1, Ordering::Release);
            }
        })
        .ok()?;

    Some(OutdoorCapPipe {
        allocs: [a0, a1, a2, a3],
        list,
        rbs: [r0, r1, r2, r3],
        rb_bytes: total_bytes,
        busy: [
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        ],
        slot_fvs: [0; OUTDOOR_CAP_RING],
        fence,
        fg_event: HANDLE(fg_ev_raw),
        next_fv: 0,
        cursor: 0,
        tx,
    })
}

struct PreparedOutdoorCap {
    cl: ID3D12CommandList,
    fence: ID3D12Fence,
    wait_fv: u64,
    tx: std::sync::mpsc::Sender<OutdoorCapJob>,
    job: OutdoorCapJob,
}

#[cold]
fn try_prepare_outdoor_cap(
    g: &device::NativeGpu,
    backbuf: &ID3D12Resource,
    frame: u64,
) -> Option<PreparedOutdoorCap> {
    let t_proc = PROC_CAP_T0.get_or_init(Instant::now).elapsed().as_secs_f64();
    let t_anc_opt = secs_since_world_anchor();
    let t_anc = t_anc_opt.unwrap_or(t_proc);
    let mut due = false;
    {
        let p_mtx = PROC_CAP_TARGETS.get_or_init(|| Mutex::new((0, parse_proc_cap_targets())));
        let mut pg = p_mtx.lock();
        if pg.0 < pg.1.len() && t_proc >= pg.1[pg.0] {
            due = true;
            while pg.0 < pg.1.len() && t_proc >= pg.1[pg.0] {
                pg.0 += 1;
            }
        }
    }
    if let Some(t_a) = t_anc_opt {
        let tgt_mtx =
            OUTDOOR_CAP_TARGETS.get_or_init(|| Mutex::new((0, parse_outdoor_cap_targets())));
        let mut tg = tgt_mtx.lock();
        if tg.0 < tg.1.len() && t_a >= tg.1[tg.0] {
            due = true;
            while tg.0 < tg.1.len() && t_a >= tg.1[tg.0] {
                tg.0 += 1;
            }
        }
    }
    if let Some(t_set) = secs_since_teleport_settled() {
        let st_mtx =
            SETTLE_CAP_TARGETS.get_or_init(|| Mutex::new((0, parse_settle_cap_targets())));
        let mut sg = st_mtx.lock();
        if sg.0 < sg.1.len() && t_set >= sg.1[sg.0] {
            due = true;
            while sg.0 < sg.1.len() && t_set >= sg.1[sg.0] {
                sg.0 += 1;
            }
        }
    }
    if !due {
        return None;
    }
    let sdesc = unsafe { backbuf.GetDesc() };
    let w = sdesc.Width as u32;
    let h = sdesc.Height;
    let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let mut total_bytes = 0u64;
    unsafe {
        g.device.GetCopyableFootprints(
            &sdesc,
            0,
            1,
            0,
            Some(&mut fp),
            None,
            None,
            Some(&mut total_bytes),
        );
    }
    if total_bytes == 0 || total_bytes > 64 * 1024 * 1024 {
        return None;
    }
    let pipe_mtx = OUTDOOR_CAP_PIPE.get_or_init(|| Mutex::new(None));
    let mut guard = pipe_mtx.lock();
    if guard.as_ref().is_none_or(|p| p.rb_bytes < total_bytes) {
        *guard = init_outdoor_cap_pipe(g, total_bytes);
    }
    let cp = guard.as_mut()?;

    let mut chosen: Option<usize> = None;
    for off in 0..OUTDOOR_CAP_RING {
        let idx = (cp.cursor + off) % OUTDOOR_CAP_RING;
        if !cp.busy[idx].swap(true, Ordering::AcqRel) {
            cp.cursor = (idx + 1) % OUTDOOR_CAP_RING;
            chosen = Some(idx);
            break;
        }
    }
    let slot = match chosen {
        Some(s) => s,
        None => {
            let idx = cp.cursor;
            cp.cursor = (idx + 1) % OUTDOOR_CAP_RING;
            let wait_prev = cp.slot_fvs[idx];
            if wait_prev > 0 {
                let _st = crate::sync_ring::ScopedThreadState::enter(
                    crate::sync_ring::THR_CPU_OUTDOOR_CAP_WAIT,
                    cp.fence.as_raw(),
                    wait_prev,
                    idx as u64,
                );
                if !device::wait_fence_until_complete(
                    &cp.fence,
                    wait_prev,
                    cp.fg_event.0,
                    "present_outdoor_cap_wait",
                ) {
                    return None;
                }
            }
            let deadline = Instant::now() + std::time::Duration::from_millis(500);
            while cp.busy[idx].swap(true, Ordering::AcqRel) {
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            idx
        }
    };

    if cp.slot_fvs[slot] > 0
        && !device::wait_fence_until_complete(
            &cp.fence,
            cp.slot_fvs[slot],
            cp.fg_event.0,
            "present_outdoor_cap_slot",
        )
    {
        cp.busy[slot].store(false, Ordering::Release);
        return None;
    }
    unsafe {
        let _ = cp.allocs[slot].Reset();
        let _ = cp.list.Reset(&cp.allocs[slot], None);
        push_transition_barrier(
            &cp.list,
            backbuf,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            0,
            7,
        );
        let dloc = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(cp.rbs[slot].clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp },
        };
        let sloc = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(backbuf.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        cp.list.CopyTextureRegion(&dloc, 0, 0, 0, &sloc, None);
        std::mem::ManuallyDrop::drop(&mut { dloc }.pResource);
        std::mem::ManuallyDrop::drop(&mut { sloc }.pResource);
        push_transition_barrier(
            &cp.list,
            backbuf,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COMMON,
            7,
            0,
        );
        let _ = cp.list.Close();
        let Ok(cl) = cp.list.cast::<ID3D12CommandList>() else {
            cp.busy[slot].store(false, Ordering::Release);
            return None;
        };
        cp.next_fv += 1;
        let wait_fv = cp.next_fv;
        cp.slot_fvs[slot] = wait_fv;
        Some(PreparedOutdoorCap {
            cl,
            fence: cp.fence.clone(),
            wait_fv,
            tx: cp.tx.clone(),
            job: OutdoorCapJob {
                wait_fv,
                rb: cp.rbs[slot].clone(),
                busy: cp.busy[slot].clone(),
                frame,
                t_anc,
                w,
                h,
                pitch: fp.Footprint.RowPitch as usize,
            },
        })
    }
}

// =============================================================================
// Default-OFF Async Unique-Frame Video Recorder (`GTA6_DIAG_VIDEO_OUT=<out.mp4>`)
// Captures backbuffer or 3D scene via 12-slot D3D12 READBACK ring:
// - Direct 1:1 CopyTextureRegion (zero shader!) when source <= 1280x720
// - 1280x720 GPU bilinear downsample when source > 1280x720 (with safe intermediate copy for backbuffer)
// - Optional simultaneous 1:1 native full-res ROI crop (`GTA6_DIAG_VIDEO_CROP_OUT` + `GTA6_DIAG_VIDEO_CROP_NORM`)
// - Supports settle-time (`t_settle`) OR anchor-time (`GTA6_DIAG_VIDEO_ANCHOR_START_SEC`) trigger
// =============================================================================

static VID_REC_STATE: AtomicU8 = AtomicU8::new(0); // 0=uninit, 1=off, 2=active, 3=done
static VID_REC_DROPPED: AtomicU64 = AtomicU64::new(0);
static VID_REC_CAPTURED: AtomicU64 = AtomicU64::new(0);
static VID_REC_BG_DONE: AtomicBool = AtomicBool::new(false);
const VID_REC_RING: usize = 12;

struct VidRecJob {
    wait_fv: u64,
    rb: ID3D12Resource,
    crop_rb: Option<ID3D12Resource>,
    busy: Arc<AtomicBool>,
    frame: u64,
    t_anc: f64,
    t_settle: f64,
    dom_ms: u32,
    dom_seq: u32,
    w: u32,
    h: u32,
    pitch: usize,
    crop_w: u32,
    crop_h: u32,
    crop_pitch: usize,
}
unsafe impl Send for VidRecJob {}

struct VidCropSpec {
    out_mp4: String,
    box_rect: D3D12_BOX,
    w: u32,
    h: u32,
    fp: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    rbs: Vec<ID3D12Resource>,
}

struct VidRecPipe {
    allocs: Vec<ID3D12CommandAllocator>,
    list: ID3D12GraphicsCommandList,
    rbs: Vec<ID3D12Resource>,
    busy: Vec<Arc<AtomicBool>>,
    slot_fvs: Vec<u64>,
    fence: ID3D12Fence,
    next_fv: u64,
    cursor: usize,
    tx: Option<std::sync::mpsc::Sender<VidRecJob>>,
    join: Option<std::thread::JoinHandle<()>>,
    dur_sec: f64,
    anchor_start_sec: Option<f64>,
    use_backbuffer: bool,
    direct_copy: bool,
    // Optional intermediate SRV-capable texture when `use_backbuffer && !direct_copy`
    srv_src: Option<ID3D12Resource>,
    // Optional 1280x720 GPU bilinear downsample pipeline when `!direct_copy`
    rt_half: Option<ID3D12Resource>,
    rt_w: u32,
    rt_h: u32,
    rt_fp: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    _rtv_heap: Option<ID3D12DescriptorHeap>,
    rtv_cpu: D3D12_CPU_DESCRIPTOR_HANDLE,
    srv_heap: Option<ID3D12DescriptorHeap>,
    srv_cpu: D3D12_CPU_DESCRIPTOR_HANDLE,
    srv_gpu: D3D12_GPU_DESCRIPTOR_HANDLE,
    root_sig: Option<ID3D12RootSignature>,
    pso_opaque: Option<ID3D12PipelineState>,
    crop: Option<VidCropSpec>,
}
unsafe impl Send for VidRecPipe {}

static VID_REC_PIPE: OnceLock<Mutex<Option<VidRecPipe>>> = OnceLock::new();

fn parse_crop_norm(raw: &str, src_w: u32, src_h: u32) -> Option<(u32, u32, u32, u32)> {
    let parts: Vec<f64> = raw
        .split(',')
        .filter_map(|p| p.trim().parse::<f64>().ok())
        .collect();
    if parts.len() != 4 {
        return None;
    }
    let (x0, y0, nw, nh) = (parts[0], parts[1], parts[2], parts[3]);
    if !(0.0..1.0).contains(&x0) || !(0.0..1.0).contains(&y0) || nw <= 0.01 || nh <= 0.01 {
        return None;
    }
    let left = (((x0 * src_w as f64).round() as u32) & !1).min(src_w.saturating_sub(16));
    let top = (((y0 * src_h as f64).round() as u32) & !1).min(src_h.saturating_sub(16));
    let mut cw = (((nw * src_w as f64).round() as u32) & !1).max(16);
    let mut ch = (((nh * src_h as f64).round() as u32) & !1).max(16);
    if left + cw > src_w {
        cw = (src_w - left) & !1;
    }
    if top + ch > src_h {
        ch = (src_h - top) & !1;
    }
    if cw < 16 || ch < 16 {
        return None;
    }
    Some((left, top, cw, ch))
}

#[cold]
fn init_vid_rec_pipe(
    g: &device::NativeGpu,
    src_tex: &ID3D12Resource,
    out_mp4: String,
    dur_sec: f64,
    anchor_start_sec: Option<f64>,
    use_backbuffer: bool,
) -> Option<VidRecPipe> {
    let sdesc = unsafe { src_tex.GetDesc() };
    let src_w = sdesc.Width as u32;
    let src_h = sdesc.Height;
    let direct_copy = src_w <= 1280 && src_h <= 720;
    let (rt_w, rt_h) = if direct_copy {
        (src_w, src_h)
    } else {
        (1280u32, 720u32)
    };
    let mut rt_fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let mut total_bytes = 0u64;
    let copy_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: rt_w as u64,
        Height: rt_h,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
    };
    unsafe {
        g.device.GetCopyableFootprints(
            &copy_desc,
            0,
            1,
            0,
            Some(&mut rt_fp),
            None,
            None,
            Some(&mut total_bytes),
        );
    }
    if total_bytes == 0 {
        return None;
    }

    let hp_def = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };

    let (srv_src, rt_half, rtv_heap, rtv_cpu, srv_heap, srv_cpu, srv_gpu, root_sig, pso_opaque) =
        if direct_copy {
            (
                None,
                None,
                None,
                D3D12_CPU_DESCRIPTOR_HANDLE::default(),
                None,
                D3D12_CPU_DESCRIPTOR_HANDLE::default(),
                D3D12_GPU_DESCRIPTOR_HANDLE::default(),
                None,
                None,
            )
        } else {
            let srv_src_opt = if use_backbuffer {
                let mut sc_tex: Option<ID3D12Resource> = None;
                let sc_desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Alignment: 0,
                    Width: src_w as u64,
                    Height: src_h,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                    Flags: D3D12_RESOURCE_FLAG_NONE,
                };
                unsafe {
                    g.device
                        .CreateCommittedResource(
                            &hp_def,
                            D3D12_HEAP_FLAG_NONE,
                            &sc_desc,
                            D3D12_RESOURCE_STATE_COMMON,
                            None,
                            &mut sc_tex,
                        )
                        .ok()?;
                }
                if crate::vram_ledger::enabled() {
                    if let Some(ref r) = sc_tex {
                        crate::vram_ledger::track_resource(&g.device, r, crate::vram_ledger::Cat::Diag);
                    }
                }
                sc_tex
            } else {
                None
            };
            let mut rt_half_opt: Option<ID3D12Resource> = None;
            unsafe {
                g.device
                    .CreateCommittedResource(
                        &hp_def,
                        D3D12_HEAP_FLAG_NONE,
                        &copy_desc,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        None,
                        &mut rt_half_opt,
                    )
                    .ok()?;
            }
            let rt_half = rt_half_opt?;
            if crate::vram_ledger::enabled() {
                crate::vram_ledger::track_resource(&g.device, &rt_half, crate::vram_ledger::Cat::Diag);
            }
            let rtv_heap: ID3D12DescriptorHeap = unsafe {
                g.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                        NumDescriptors: 1,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                        NodeMask: 0,
                    })
                    .ok()?
            };
            let rtv_cpu = unsafe { rtv_heap.GetCPUDescriptorHandleForHeapStart() };
            unsafe { g.device.CreateRenderTargetView(&rt_half, None, rtv_cpu) };
            let srv_heap: ID3D12DescriptorHeap = unsafe {
                g.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: 1,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
                    .ok()?
            };
            let srv_cpu = unsafe { srv_heap.GetCPUDescriptorHandleForHeapStart() };
            let srv_gpu = unsafe { srv_heap.GetGPUDescriptorHandleForHeapStart() };
            let (root_sig, pso_opaque) = unsafe {
                let srv_range = D3D12_DESCRIPTOR_RANGE {
                    RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                    NumDescriptors: 1,
                    BaseShaderRegister: 0,
                    RegisterSpace: 0,
                    OffsetInDescriptorsFromTableStart: D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND,
                };
                let root_param = D3D12_ROOT_PARAMETER {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                    Anonymous: D3D12_ROOT_PARAMETER_0 {
                        DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                            NumDescriptorRanges: 1,
                            pDescriptorRanges: &srv_range,
                        },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
                };
                let static_samp = D3D12_STATIC_SAMPLER_DESC {
                    Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
                    MaxLOD: f32::MAX,
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
                    ..Default::default()
                };
                let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
                    NumParameters: 1,
                    pParameters: &root_param,
                    NumStaticSamplers: 1,
                    pStaticSamplers: &static_samp,
                    Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
                };
                let mut rs_blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
                D3D12SerializeRootSignature(
                    &rs_desc,
                    D3D_ROOT_SIGNATURE_VERSION_1,
                    &mut rs_blob,
                    None,
                )
                .ok()?;
                let rs_blob = rs_blob?;
                let rs_bytes = std::slice::from_raw_parts(
                    rs_blob.GetBufferPointer() as *const u8,
                    rs_blob.GetBufferSize(),
                );
                let root_sig: ID3D12RootSignature =
                    g.device.CreateRootSignature(0, rs_bytes).ok()?;
                let mut blend = D3D12_BLEND_DESC::default();
                blend.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
                    BlendEnable: false.into(),
                    LogicOp: D3D12_LOGIC_OP_NOOP,
                    RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
                    ..Default::default()
                };
                let mut rtv_fmts = [DXGI_FORMAT_UNKNOWN; 8];
                rtv_fmts[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
                let pso_desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::ManuallyDrop::new(Some(root_sig.clone())),
                    VS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: crate::internal_shaders::VS_UI_COMPOSITE.as_ptr().cast(),
                        BytecodeLength: crate::internal_shaders::VS_UI_COMPOSITE.len(),
                    },
                    PS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: crate::internal_shaders::PS_UI_COMPOSITE.as_ptr().cast(),
                        BytecodeLength: crate::internal_shaders::PS_UI_COMPOSITE.len(),
                    },
                    BlendState: blend,
                    SampleMask: u32::MAX,
                    RasterizerState: D3D12_RASTERIZER_DESC {
                        FillMode: D3D12_FILL_MODE_SOLID,
                        CullMode: D3D12_CULL_MODE_NONE,
                        DepthClipEnable: false.into(),
                        ..Default::default()
                    },
                    PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                    NumRenderTargets: 1,
                    RTVFormats: rtv_fmts,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    ..Default::default()
                };
                let pso_res = g
                    .device
                    .CreateGraphicsPipelineState::<ID3D12PipelineState>(&pso_desc);
                std::mem::ManuallyDrop::drop(&mut { pso_desc }.pRootSignature);
                (root_sig, pso_res.ok()?)
            };
            (
                srv_src_opt,
                Some(rt_half),
                Some(rtv_heap),
                rtv_cpu,
                Some(srv_heap),
                srv_cpu,
                srv_gpu,
                Some(root_sig),
                Some(pso_opaque),
            )
        };

    // Optional simultaneous 1:1 native full-res ROI crop
    let crop_spec: Option<VidCropSpec> = (|| {
        let crop_out = std::env::var("GTA6_DIAG_VIDEO_CROP_OUT")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != "0")?;
        let crop_norm = std::env::var("GTA6_DIAG_VIDEO_CROP_NORM")
            .ok()
            .unwrap_or_else(|| "0.25,0.20,0.40,0.65".to_string());
        let (left, top, cw, ch) = parse_crop_norm(&crop_norm, src_w, src_h)?;
        let cdesc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: cw as u64,
            Height: ch,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let mut cfp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut cbytes = 0u64;
        unsafe {
            g.device.GetCopyableFootprints(
                &cdesc,
                0,
                1,
                0,
                Some(&mut cfp),
                None,
                None,
                Some(&mut cbytes),
            );
        }
        if cbytes == 0 {
            return None;
        }
        let mut crbs = Vec::with_capacity(VID_REC_RING);
        for _ in 0..VID_REC_RING {
            crbs.push(mem_support::create_buffer_raw(
                &g.device,
                cbytes,
                D3D12_HEAP_TYPE_READBACK,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )?);
        }
        Some(VidCropSpec {
            out_mp4: crop_out,
            box_rect: D3D12_BOX {
                left,
                top,
                front: 0,
                right: left + cw,
                bottom: top + ch,
                back: 1,
            },
            w: cw,
            h: ch,
            fp: cfp,
            rbs: crbs,
        })
    })();

    let mut allocs = Vec::with_capacity(VID_REC_RING);
    for _ in 0..VID_REC_RING {
        allocs.push(
            unsafe {
                g.device
                    .CreateCommandAllocator::<ID3D12CommandAllocator>(
                        D3D12_COMMAND_LIST_TYPE_DIRECT,
                    )
                    .ok()?
            },
        );
    }
    let list = unsafe {
        g.device
            .CreateCommandList::<_, _, ID3D12GraphicsCommandList>(
                0,
                D3D12_COMMAND_LIST_TYPE_DIRECT,
                &allocs[0],
                None,
            )
            .ok()?
    };
    unsafe {
        let _ = list.Close();
    }
    let mut rbs = Vec::with_capacity(VID_REC_RING);
    for _ in 0..VID_REC_RING {
        rbs.push(mem_support::create_buffer_raw(
            &g.device,
            total_bytes,
            D3D12_HEAP_TYPE_READBACK,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?);
    }
    let fence: ID3D12Fence = unsafe { g.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()? };
    crate::sync_ring::register_fence_name(fence.as_raw(), crate::sync_ring::FNAME_VID_REC);
    let bg_fence = fence.clone();
    let (tx, rx) = std::sync::mpsc::channel::<VidRecJob>();
    let ff_exe = std::env::var("GTA6_DIAG_FFMPEG_EXE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "ffmpeg.exe".to_string());
    let crf_full = std::env::var("GTA6_DIAG_VIDEO_CRF")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| if direct_copy { "12" } else { "14" }.to_string());
    let out_mp4_bg = out_mp4.clone();
    let pts_path_bg = format!("{out_mp4_bg}.pts.tsv");
    let crop_bg_info = crop_spec.as_ref().map(|c| (c.out_mp4.clone(), c.w, c.h));
    let join = std::thread::Builder::new()
        .name("gta6-video-rec-bg".into())
        .spawn(move || {
            use std::io::Write;
            use std::process::{Command, Stdio};
            let spawn_ff = |path: &str, w: u32, h: u32, crf: &str| {
                if let Some(parent) = std::path::Path::new(path).parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                Command::new(&ff_exe)
                    .args([
                        "-y",
                        "-hide_banner",
                        "-loglevel",
                        "warning",
                        "-f",
                        "rawvideo",
                        "-pix_fmt",
                        "rgba",
                        "-s",
                        &format!("{w}x{h}"),
                        "-r",
                        "60",
                        "-i",
                        "pipe:0",
                        "-c:v",
                        "libx264",
                        "-preset",
                        "ultrafast",
                        "-threads",
                        "2",
                        "-crf",
                        crf,
                        "-pix_fmt",
                        "yuv420p",
                        "-movflags",
                        "+faststart",
                        path,
                    ])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
            };
            let mut child = match spawn_ff(&out_mp4_bg, rt_w, rt_h, &crf_full) {
                Ok(c) => c,
                Err(e) => {
                    safety::log_line(&format!("DIAG_VIDEO_REC: failed to spawn ffmpeg: {e}"));
                    while let Ok(job) = rx.recv() {
                        job.busy.store(false, Ordering::Release);
                    }
                    VID_REC_BG_DONE.store(true, Ordering::Release);
                    return;
                }
            };
            let mut crop_child = crop_bg_info.as_ref().and_then(|(cp, cw, ch)| {
                match spawn_ff(cp, *cw, *ch, "10") {
                    Ok(c) => Some(c),
                    Err(e) => {
                        safety::log_line(&format!("DIAG_VIDEO_REC: failed to spawn crop ffmpeg: {e}"));
                        None
                    }
                }
            });
            safety::log_line(&format!(
                "DIAG_VIDEO_REC: bg spawned ffmpeg pid={} crop_pid={:?}",
                child.id(),
                crop_child.as_ref().map(|c| c.id())
            ));
            let mut stdin = child.stdin.take();
            let mut crop_stdin = crop_child.as_mut().and_then(|c| c.stdin.take());
            let mut logged_write_err = false;
            let bg_ev_raw = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
            let bg_ev = HANDLE(bg_ev_raw);
            let mut cur_buf = vec![0u8; (rt_w as usize) * (rt_h as usize) * 4];
            let mut crop_buf = crop_bg_info
                .as_ref()
                .map(|(_, cw, ch)| vec![0u8; (*cw as usize) * (*ch as usize) * 4])
                .unwrap_or_default();
            let mut pts_list: Vec<(u64, f64, f64, u32, u32)> = Vec::with_capacity(4096);

            let copy_rb = |rb: &ID3D12Resource, w: u32, h: u32, pitch: usize, dst: &mut [u8]| -> bool {
                let mut ptr: *mut c_void = std::ptr::null_mut();
                let ok = unsafe { rb.Map(0, None, Some(&mut ptr)) }.is_ok() && !ptr.is_null();
                if !ok {
                    return false;
                }
                let row_bytes = (w as usize) * 4;
                let h_u = h as usize;
                let src = ptr.cast::<u8>();
                if pitch == row_bytes && dst.len() == row_bytes * h_u {
                    unsafe {
                        std::ptr::copy_nonoverlapping(src, dst.as_mut_ptr(), dst.len());
                    }
                } else {
                    for y in 0..h_u {
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                src.add(y * pitch),
                                dst.as_mut_ptr().add(y * row_bytes),
                                row_bytes,
                            );
                        }
                    }
                }
                unsafe { rb.Unmap(0, None) };
                true
            };

            while let Ok(job) = rx.recv() {
                if !device::wait_fence_until_complete(
                    &bg_fence,
                    job.wait_fv,
                    bg_ev.0,
                    "present_video_rec_bg",
                ) {
                    job.busy.store(false, Ordering::Release);
                    continue;
                }
                let ok_full = copy_rb(&job.rb, job.w, job.h, job.pitch, &mut cur_buf);
                let ok_crop = if let Some(ref crb) = job.crop_rb {
                    copy_rb(crb, job.crop_w, job.crop_h, job.crop_pitch, &mut crop_buf)
                } else {
                    false
                };
                job.busy.store(false, Ordering::Release);
                if ok_full {
                    if let Some(ref mut wtr) = stdin {
                        if let Err(e) = wtr.write_all(&cur_buf) {
                            if !logged_write_err {
                                logged_write_err = true;
                                safety::log_line(&format!("DIAG_VIDEO_REC: ffmpeg stdin write_all error: {e}"));
                            }
                        }
                    }
                    if ok_crop {
                        if let Some(ref mut cwtr) = crop_stdin {
                            let _ = cwtr.write_all(&crop_buf);
                        }
                    }
                    pts_list.push((job.frame, job.t_anc, job.t_settle, job.dom_ms, job.dom_seq));
                }
            }
            drop(stdin);
            drop(crop_stdin);
            let status = child.wait();
            let cstatus = crop_child.map(|mut c| c.wait());
            let write_pts = |path: &str| {
                if let Ok(mut pf) = std::fs::File::create(path) {
                    let _ = writeln!(pf, "idx\tframe\tt_anc_sec\tt_settle_sec\tdom_abbef40_ms\tdom_abbef40_seq");
                    for (i, &(fr, ta, ts, dms, dseq)) in pts_list.iter().enumerate() {
                        let _ = writeln!(pf, "{i}\t{fr}\t{ta:.6}\t{ts:.6}\t{dms}\t{dseq}");
                    }
                }
            };
            write_pts(&pts_path_bg);
            if let Some((ref cp, _, _)) = crop_bg_info {
                write_pts(&format!("{cp}.pts.tsv"));
            }
            safety::log_line(&format!(
                "DIAG_VIDEO_REC: finished captured={} encoded_unique={} dropped={} status={status:?} crop_status={cstatus:?} -> {}",
                VID_REC_CAPTURED.load(Ordering::Relaxed),
                pts_list.len(),
                VID_REC_DROPPED.load(Ordering::Relaxed),
                out_mp4_bg
            ));
            VID_REC_BG_DONE.store(true, Ordering::Release);
        })
        .ok()?;

    let crop_desc_str = crop_spec.as_ref().map_or_else(
        || "none".to_string(),
        |c| {
            format!(
                "{}x{}@({},{}) -> {}",
                c.w, c.h, c.box_rect.left, c.box_rect.top, c.out_mp4
            )
        },
    );
    safety::log_line(&format!(
        "DIAG_VIDEO_REC: started src={}x{} out={}x{} (direct_copy={direct_copy}, backbuf={use_backbuffer}, anchor_start={anchor_start_sec:?}) dur={dur_sec:.1}s crop=[{crop_desc_str}] -> {}",
        src_w, src_h, rt_w, rt_h, out_mp4
    ));
    Some(VidRecPipe {
        allocs,
        list,
        rbs,
        busy: (0..VID_REC_RING).map(|_| Arc::new(AtomicBool::new(false))).collect(),
        slot_fvs: vec![0; VID_REC_RING],
        fence,
        next_fv: 0,
        cursor: 0,
        tx: Some(tx),
        join: Some(join),
        dur_sec,
        anchor_start_sec,
        use_backbuffer,
        direct_copy,
        srv_src,
        rt_half,
        rt_w,
        rt_h,
        rt_fp,
        _rtv_heap: rtv_heap,
        rtv_cpu,
        srv_heap,
        srv_cpu,
        srv_gpu,
        root_sig,
        pso_opaque,
        crop: crop_spec,
    })
}

struct PreparedVidRec {
    cl: ID3D12CommandList,
    fence: ID3D12Fence,
    wait_fv: u64,
    tx: std::sync::mpsc::Sender<VidRecJob>,
    job: VidRecJob,
}

#[cold]
fn try_prepare_vid_rec(
    g: &device::NativeGpu,
    scene_tex: &ID3D12Resource,
    backbuf_tex: &ID3D12Resource,
    frame: u64,
) -> Option<PreparedVidRec> {
    static ANCHOR_START_CFG: OnceLock<Option<f64>> = OnceLock::new();
    let anchor_start = *ANCHOR_START_CFG.get_or_init(|| {
        std::env::var("GTA6_DIAG_VIDEO_ANCHOR_START_SEC")
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|&v| v >= 0.0)
    });
    static USE_BACKBUF_CFG: OnceLock<bool> = OnceLock::new();
    let use_backbuf = *USE_BACKBUF_CFG.get_or_init(|| {
        std::env::var("GTA6_DIAG_VIDEO_USE_BACKBUFFER").is_ok_and(|v| v.trim() == "1")
    });
    let t_anc = secs_since_world_anchor().unwrap_or(-1.0);
    let t_set = secs_since_teleport_settled().unwrap_or(-1.0);
    let t_rel = if let Some(a0) = anchor_start {
        if t_anc < a0 {
            return None;
        }
        t_anc - a0
    } else {
        if t_set < 0.0 {
            return None;
        }
        t_set
    };
    let src_tex = if use_backbuf { backbuf_tex } else { scene_tex };
    let pipe_mtx = VID_REC_PIPE.get_or_init(|| Mutex::new(None));
    let mut guard = pipe_mtx.lock();
    if let Some(ref mut vp) = *guard {
        if t_rel > vp.dur_sec + 0.08 {
            vp.tx.take();
            VID_REC_STATE.store(3, Ordering::Release);
            return None;
        }
    } else {
        let out_mp4 = std::env::var("GTA6_DIAG_VIDEO_OUT")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())?;
        let dur_sec = std::env::var("GTA6_DIAG_VIDEO_DUR_SEC")
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|&v| v > 0.5 && v <= 300.0)
            .unwrap_or(30.0);
        if t_rel > dur_sec + 0.08 {
            VID_REC_STATE.store(3, Ordering::Release);
            return None;
        }
        *guard = init_vid_rec_pipe(g, src_tex, out_mp4, dur_sec, anchor_start, use_backbuf);
        if guard.is_none() {
            VID_REC_STATE.store(3, Ordering::Release);
            return None;
        }
    }
    let vp = guard.as_mut()?;
    let tx = vp.tx.as_ref()?.clone();

    // Non-blocking slot acquisition: NEVER stall the render thread!
    let mut chosen: Option<usize> = None;
    for off in 0..VID_REC_RING {
        let idx = (vp.cursor + off) % VID_REC_RING;
        if !vp.busy[idx].load(Ordering::Acquire) {
            let prev_fv = vp.slot_fvs[idx];
            if prev_fv == 0 || unsafe { vp.fence.GetCompletedValue() } >= prev_fv {
                if !vp.busy[idx].swap(true, Ordering::AcqRel) {
                    vp.cursor = (idx + 1) % VID_REC_RING;
                    chosen = Some(idx);
                    break;
                }
            }
        }
    }
    let Some(slot) = chosen else {
        VID_REC_DROPPED.fetch_add(1, Ordering::Relaxed);
        return None;
    };

    let (dom_ms, dom_seq) = {
        let base = crate::big0::exe_base();
        if base != 0 {
            unsafe {
                (
                    std::ptr::read_volatile((base + 0x0abb_ef40) as *const u32),
                    std::ptr::read_volatile((base + 0x0abb_ef44) as *const u32),
                )
            }
        } else {
            (0, 0)
        }
    };

    unsafe {
        let _ = vp.allocs[slot].Reset();
        let _ = vp.list.Reset(&vp.allocs[slot], None);
        if vp.direct_copy {
            push_transition_barrier(
                &vp.list,
                src_tex,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                0,
                7,
            );
            let dloc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(vp.rbs[slot].clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: vp.rt_fp },
            };
            let sloc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(src_tex.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            vp.list.CopyTextureRegion(&dloc, 0, 0, 0, &sloc, None);
            std::mem::ManuallyDrop::drop(&mut { dloc }.pResource);
            std::mem::ManuallyDrop::drop(&mut { sloc }.pResource);
            if let Some(ref c) = vp.crop {
                let cdloc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::ManuallyDrop::new(Some(c.rbs[slot].clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: c.fp },
                };
                let csloc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::ManuallyDrop::new(Some(src_tex.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                vp.list
                    .CopyTextureRegion(&cdloc, 0, 0, 0, &csloc, Some(&c.box_rect));
                std::mem::ManuallyDrop::drop(&mut { cdloc }.pResource);
                std::mem::ManuallyDrop::drop(&mut { csloc }.pResource);
            }
            push_transition_barrier(
                &vp.list,
                src_tex,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_COMMON,
                7,
                0,
            );
        } else {
            let need_copy_src = vp.crop.is_some() || vp.srv_src.is_some();
            if need_copy_src {
                push_transition_barrier(
                    &vp.list,
                    src_tex,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    0,
                    7,
                );
                if let Some(ref c) = vp.crop {
                    let cdloc = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::ManuallyDrop::new(Some(c.rbs[slot].clone())),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: c.fp },
                    };
                    let csloc = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::ManuallyDrop::new(Some(src_tex.clone())),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                    };
                    vp.list
                        .CopyTextureRegion(&cdloc, 0, 0, 0, &csloc, Some(&c.box_rect));
                    std::mem::ManuallyDrop::drop(&mut { cdloc }.pResource);
                    std::mem::ManuallyDrop::drop(&mut { csloc }.pResource);
                }
            }
            let sample_tex: &ID3D12Resource = if let Some(ref ss) = vp.srv_src {
                push_transition_barrier(
                    &vp.list,
                    ss,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    0,
                    8,
                );
                vp.list.CopyResource(ss, src_tex);
                push_transition_barrier(
                    &vp.list,
                    src_tex,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COMMON,
                    7,
                    0,
                );
                push_transition_barrier(
                    &vp.list,
                    ss,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    8,
                    6,
                );
                ss
            } else {
                if need_copy_src {
                    push_transition_barrier(
                        &vp.list,
                        src_tex,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                        7,
                        6,
                    );
                } else {
                    push_transition_barrier(
                        &vp.list,
                        src_tex,
                        D3D12_RESOURCE_STATE_COMMON,
                        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                        0,
                        6,
                    );
                }
                src_tex
            };
            let sdesc = sample_tex.GetDesc();
            let srv_fmt = if sdesc.Format == DXGI_FORMAT_R8G8B8A8_TYPELESS {
                DXGI_FORMAT_R8G8B8A8_UNORM
            } else {
                sdesc.Format
            };
            let srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: srv_fmt,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                        ..Default::default()
                    },
                },
            };
            g.device
                .CreateShaderResourceView(sample_tex, Some(&srv_desc), vp.srv_cpu);
            let rt_half = vp.rt_half.as_ref()?;
            let srv_heap = vp.srv_heap.as_ref()?;
            let root_sig = vp.root_sig.as_ref()?;
            let pso_opaque = vp.pso_opaque.as_ref()?;
            push_transition_barrier(
                &vp.list,
                rt_half,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                7,
                2,
            );
            vp.list.SetDescriptorHeaps(&[Some(srv_heap.clone())]);
            vp.list.SetGraphicsRootSignature(root_sig);
            vp.list.SetPipelineState(pso_opaque);
            vp.list.SetGraphicsRootDescriptorTable(0, vp.srv_gpu);
            vp.list.OMSetRenderTargets(1, Some(&vp.rtv_cpu), false, None);
            let vp_rect = D3D12_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: vp.rt_w as f32,
                Height: vp.rt_h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            let sc_rect = windows::Win32::Foundation::RECT {
                left: 0,
                top: 0,
                right: vp.rt_w as i32,
                bottom: vp.rt_h as i32,
            };
            vp.list.RSSetViewports(std::slice::from_ref(&vp_rect));
            vp.list.RSSetScissorRects(std::slice::from_ref(&sc_rect));
            vp.list.IASetPrimitiveTopology(
                windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY(4),
            );
            vp.list.DrawInstanced(3, 1, 0, 0);
            push_transition_barrier(
                &vp.list,
                sample_tex,
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                D3D12_RESOURCE_STATE_COMMON,
                6,
                0,
            );
            push_transition_barrier(
                &vp.list,
                rt_half,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                2,
                7,
            );
            let dloc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(vp.rbs[slot].clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: vp.rt_fp },
            };
            let sloc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(rt_half.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            vp.list.CopyTextureRegion(&dloc, 0, 0, 0, &sloc, None);
            std::mem::ManuallyDrop::drop(&mut { dloc }.pResource);
            std::mem::ManuallyDrop::drop(&mut { sloc }.pResource);
        }
        let _ = vp.list.Close();
        let Ok(cl) = vp.list.cast::<ID3D12CommandList>() else {
            vp.busy[slot].store(false, Ordering::Release);
            return None;
        };
        vp.next_fv += 1;
        let wait_fv = vp.next_fv;
        vp.slot_fvs[slot] = wait_fv;
        VID_REC_CAPTURED.fetch_add(1, Ordering::Relaxed);
        let (crop_rb, crop_w, crop_h, crop_pitch) = if let Some(ref c) = vp.crop {
            (
                Some(c.rbs[slot].clone()),
                c.w,
                c.h,
                c.fp.Footprint.RowPitch as usize,
            )
        } else {
            (None, 0, 0, 0)
        };
        Some(PreparedVidRec {
            cl,
            fence: vp.fence.clone(),
            wait_fv,
            tx,
            job: VidRecJob {
                wait_fv,
                rb: vp.rbs[slot].clone(),
                crop_rb,
                busy: vp.busy[slot].clone(),
                frame,
                t_anc,
                t_settle: t_set,
                dom_ms,
                dom_seq,
                w: vp.rt_w,
                h: vp.rt_h,
                pitch: vp.rt_fp.Footprint.RowPitch as usize,
                crop_w,
                crop_h,
                crop_pitch,
            },
        })
    }
}

#[cold]
pub fn drain_video_rec_on_exit() {
    let Some(mtx) = VID_REC_PIPE.get() else {
        return;
    };
    let join = {
        let mut guard = mtx.lock();
        if let Some(ref mut vp) = *guard {
            vp.tx.take();
            vp.join.take()
        } else {
            None
        }
    };
    if let Some(jh) = join {
        let _g = safety::CpuDecompGuard::enter();
        let deadline = Instant::now() + std::time::Duration::from_secs(8);
        while !VID_REC_BG_DONE.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if VID_REC_BG_DONE.load(Ordering::Acquire) {
            let _ = jh.join();
        } else {
            safety::log_line("DIAG_VIDEO_REC: drain timed out after 8s; proceeding to clean exit");
        }
    }
}

#[cold]
pub fn drain_outdoor_caps_on_exit() {
    drain_video_rec_on_exit();
    if OUTDOOR_CAP_STATE.load(Ordering::Relaxed) != 2 {
        return;
    }
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while OUTDOOR_CAP_INFLIGHT.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

pub fn present_resource(src: Option<&ID3D12Resource>, ui: Option<&ID3D12Resource>) {
    if safety::is_submission_frozen() {
        safety::park_if_submission_frozen();
        return;
    }
    crate::stutter::mark_render_thread();
    crate::sync_ring::note_submission_thread();
    let t_pres = Instant::now();
    let Some(g) = device::gpu() else { return };
    let (w, h) = if let Some(s) = src {
        let d = unsafe { s.GetDesc() };
        ((d.Width as u32).max(640), d.Height.max(360))
    } else {
        display_size()
    };
    let (w, h) = switch_streamline_swap_chain(g).unwrap_or((w, h));
    if !ensure_swap_chain(g, w, h) {
        return;
    }
    let frame = PRESENT_FRAME_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    crate::stutter::note_sub_tid();
    crate::stutter::deep_event(crate::stutter::DEV_PRES_IN, frame, 0);
    let mut cs_top = cmdlist::NativeCmdListStats::default();
    cmdlist::fill_stats(&mut cs_top);
    let mesh_cnt_top = cs_top.mesh_dispatches;
    let wf_cur = if mesh_cnt_top >= 50 {
        let wf = WORLD_FRAME_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        if wf == 1 {
            WORLD_ANCHOR_FRAME.store(frame, Ordering::Release);
            WORLD_ANCHOR_QPC.store(qpc_now_raw(), Ordering::Release);
            safety::log_line(&format!(
                "WORLD_ANCHOR: first 3D frame (mesh={mesh_cnt_top} >= 50) at Frame #{frame} (wf=#1)"
            ));
            crate::pipeline::log_world_anchor_pso_snapshot();
        }
        wf
    } else {
        0
    };
    if frame == 1 {
        let src_info = src.map(|s| {
            let d = unsafe { s.GetDesc() };
            (d.Width, d.Height, d.Format.0)
        });
        safety::log_line(&format!("Native Present Frame #1: src={src_info:?}"));
    }
    monitor_and_maybe_log_render_1to1(frame, wf_cur);

    let mut pacer_wait_ms = 0.0f64;
    let mut mark_prep: Option<crate::user_mark::PreparedPresentMark> = None;
    let mut present_main_fv: u64 = 0;
    let mut sc_guard = SWAP_CHAIN.lock();
    if let Some(ref mut sc) = *sc_guard {
        if safety::is_submission_frozen() {
            return;
        }
        let minimized = ENGINE_MINIMIZED.load(Ordering::Acquire);
        let req_res = PENDING_DISPLAY_RES_WH.swap(0, Ordering::AcqRel);
        if req_res != 0 {
            let nw = (req_res >> 32) as u32;
            let nh = (req_res & 0xFFFF_FFFF) as u32;
            if nw >= 640 && nh >= 360 {
                sc.width = nw;
                sc.height = nh;
            }
        }
        let force_resize =
            !minimized && (req_res != 0 || PENDING_RESIZE_BUFFERS.swap(false, Ordering::AcqRel));
        let latest_wh = LATEST_CLIENT_WH.load(Ordering::Acquire);
        if should_resize_swap_chain(force_resize, latest_wh, sc.last_client_wh, minimized) {
            resize_swap_chain_buffers(g, sc);
            if latest_wh != 0 {
                sc.last_client_wh = latest_wh;
            }
        }
        if sc.backbuffers.len() < 3 {
            return;
        }
        let st_on = crate::stutter::io_tex_enabled();
        let mut st_waitable_us = 0u64;
        // Optional DXGI frame-latency semaphore (off by default via `GTA6_SWAPCHAIN_WAITABLE`;
        // NOT a GPU fence — backbuffer/allocator lifetime sync is strictly enforced via
        // `sc.present_fences[idx]` in `wait_queue_fence_inner` below).
        if !sc.waitable_obj.0.is_null() {
            let _st = crate::sync_ring::ScopedThreadState::enter(
                crate::sync_ring::THR_SUB_PRESENT_LATENCY,
                std::ptr::null_mut(),
                frame,
                0,
            );
            let t_wo = st_on.then(Instant::now);
            unsafe { WaitForSingleObject(sc.waitable_obj.0 as *mut c_void, 1000) };
            if let Some(t0) = t_wo {
                st_waitable_us = t0.elapsed().as_micros() as u64;
            }
        }
        let mut idx = (unsafe { sc.swap_chain.GetCurrentBackBufferIndex() } as usize) % 3;
        let mut st_bb_wait_us = 0u64;
        let mut st_blit_us = 0u64;
        let mut st_dxgi_us = 0u64;
        let mut pres_cl_to_exec: Option<ID3D12CommandList> = None;
        let mut pres_ts_q0: Option<u32> = None;
        let mut fg_cap_pair_wf: Option<u64> = None;
        let draw_keybind_hud = crate::keybind_hud::poll_visible();
        // Active Streamline / XeSS-FG sessions only (1 relaxed atomic false when all OFF).
        let nv_frame = crate::streamline::begin_present();
        let xe_frame = crate::xess::begin_present();
        let vsync_ok_for_dlssg = crate::streamline::dlssg_vsync_compatible(
            crate::pc_settings::vsync_interval(),
            crate::streamline::dlssg_vsync_supported(),
        );
        let fg_surface_ok = wf_cur >= 2
            && !minimized
            && (ui.is_none() || sc.ui_comp.is_some())
            && src.is_some_and(|s| {
                let d = unsafe { s.GetDesc() };
                d.Width == u64::from(sc.width)
                    && d.Height == sc.height
                    && d.Format == DXGI_FORMAT_R8G8B8A8_UNORM
            });
        let nv_generate = nv_frame
            .as_ref()
            .is_some_and(|f| f.wants_generation(fg_surface_ok && vsync_ok_for_dlssg));
        let xe_generate = xe_frame
            .as_ref()
            .is_some_and(|f| f.wants_generation(fg_surface_ok));
        let fg_ui_needed = nv_generate || xe_generate;
        if fg_ui_needed && ui.is_some() && sc.dlssg_ui[idx].is_none() {
            sc.dlssg_ui[idx] = create_dlssg_ui_target(&g.device, sc.width, sc.height);
        }
        let nv_generate = nv_generate && (ui.is_none() || sc.dlssg_ui[idx].is_some());
        let xe_generate = xe_generate && (ui.is_none() || sc.dlssg_ui[idx].is_some());
        let mut xe_hudless_ok = false;
        let mut xe_ui_ok = false;
        let mut al2_fsrfg_present = false;
        if let Some(src_res) = src {
            if sc.width >= 3840 && sc.height >= 2160 && wf_cur >= 1 {
                if let Some(ui_res) = ui {
                    static LOG_4K_UI: AtomicBool = AtomicBool::new(false);
                    if !LOG_4K_UI.swap(true, Ordering::AcqRel) {
                        let ud = unsafe { ui_res.GetDesc() };
                        safety::log_line(&format!(
                            "[NativePresent] 4K_UI_SPLIT_VERIFIED: disp={}x{} ui_present=true ui_dims={}x{} fmt={} ui_comp={}",
                            sc.width,
                            sc.height,
                            ud.Width,
                            ud.Height,
                            ud.Format.0,
                            u8::from(sc.ui_comp.is_some()),
                        ));
                    }
                }
            }
            let mut plist_already_open = false;
            // Phase 4 Explicit Frame Generation (`NO_SWAPCHAIN_CONTEXT_NOTIFY`):
            // Zero proxy swapchain, fixed max_inflight=1, strictly isolated from watchdog & §4 metrics.
            if crate::framegen::requested_mode() == crate::framegen::FrameGenMode::Fsr3Fg
                && wf_cur >= 2
                && !crate::streamline::dlssg_loaded()
                && !crate::xess::xefg_swapchain_active()
            {
                // Strictly enforce max_inflight = 1 before starting FG interpolation.
                let inflight_max = sc.present_fences.iter().copied().max().unwrap_or(0);
                if inflight_max > 0 {
                    if !device::wait_queue_fence_inner(0, inflight_max, false)
                        || safety::is_submission_frozen()
                    {
                        return;
                    }
                }
                let palloc_fg = &sc.present_allocs[idx];
                let plist_fg = &sc.present_list;
                unsafe {
                    let _ = palloc_fg.Reset();
                    let _ = plist_fg.Reset(palloc_fg, None);
                }
                let fg_res = crate::framegen::record_fg_dispatch_on_present_list(
                    plist_fg,
                    src_res,
                    ui.is_some(),
                    sc.width,
                    sc.height,
                    wf_cur,
                );
                if let Some(ref interp_tex) = fg_res.interp_tex {
                    let dst_fg = &sc.backbuffers[idx];
                    unsafe {
                        push_transition_barrier(
                            plist_fg,
                            dst_fg,
                            D3D12_RESOURCE_STATE_PRESENT,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                            0,
                            8,
                        );
                        crate::framegen::push_legacy_transition_barrier(
                            plist_fg,
                            interp_tex,
                            D3D12_RESOURCE_STATE_COMMON,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                        );
                        plist_fg.CopyResource(dst_fg, interp_tex);
                        crate::framegen::push_legacy_transition_barrier(
                            plist_fg,
                            interp_tex,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                            D3D12_RESOURCE_STATE_COMMON,
                        );
                        if let (Some(ui_res), Some(uc)) = (ui, sc.ui_comp.as_ref()) {
                            push_transition_barrier(
                                plist_fg,
                                dst_fg,
                                D3D12_RESOURCE_STATE_COPY_DEST,
                                D3D12_RESOURCE_STATE_RENDER_TARGET,
                                8,
                                2,
                            );
                            push_transition_barrier(
                                plist_fg,
                                ui_res,
                                D3D12_RESOURCE_STATE_COMMON,
                                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                                0,
                                6,
                            );
                            let srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                    Texture2D: D3D12_TEX2D_SRV {
                                        MostDetailedMip: 0,
                                        MipLevels: 1,
                                        ..Default::default()
                                    },
                                },
                            };
                            g.device
                                .CreateShaderResourceView(ui_res, Some(&srv_desc), uc.srv_cpu[idx]);
                            plist_fg.SetDescriptorHeaps(&[Some(uc.srv_heap.clone())]);
                            plist_fg.SetGraphicsRootSignature(&uc.root_sig);
                            plist_fg.SetPipelineState(&uc.pso);
                            plist_fg.SetGraphicsRootDescriptorTable(0, uc.srv_gpu[idx]);
                            plist_fg.OMSetRenderTargets(1, Some(&uc.rtv_cpu[idx]), false, None);
                            let vp = D3D12_VIEWPORT {
                                TopLeftX: 0.0,
                                TopLeftY: 0.0,
                                Width: sc.width as f32,
                                Height: sc.height as f32,
                                MinDepth: 0.0,
                                MaxDepth: 1.0,
                            };
                            let sc_rect = windows::Win32::Foundation::RECT {
                                left: 0,
                                top: 0,
                                right: sc.width as i32,
                                bottom: sc.height as i32,
                            };
                            plist_fg.RSSetViewports(std::slice::from_ref(&vp));
                            plist_fg.RSSetScissorRects(std::slice::from_ref(&sc_rect));
                            plist_fg.IASetPrimitiveTopology(
                                windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY(4),
                            );
                            plist_fg.DrawInstanced(3, 1, 0, 0);
                            push_transition_barrier(
                                plist_fg,
                                ui_res,
                                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                                D3D12_RESOURCE_STATE_COMMON,
                                6,
                                0,
                            );
                            if crate::osd::is_visible() {
                                crate::osd::record_draw(
                                    g,
                                    plist_fg,
                                    &sc.backbuffers,
                                    idx,
                                    sc.width,
                                    sc.height,
                                );
                            }
                            if draw_keybind_hud {
                                crate::keybind_hud::record_draw(
                                    g,
                                    plist_fg,
                                    &sc.backbuffers,
                                    idx,
                                    sc.width,
                                    sc.height,
                                );
                            }
                            push_transition_barrier(
                                plist_fg,
                                dst_fg,
                                D3D12_RESOURCE_STATE_RENDER_TARGET,
                                D3D12_RESOURCE_STATE_PRESENT,
                                2,
                                0,
                            );
                        } else if crate::osd::is_visible() || draw_keybind_hud {
                            push_transition_barrier(
                                plist_fg,
                                dst_fg,
                                D3D12_RESOURCE_STATE_COPY_DEST,
                                D3D12_RESOURCE_STATE_RENDER_TARGET,
                                8,
                                2,
                            );
                            if crate::osd::is_visible() {
                                crate::osd::record_draw(
                                    g,
                                    plist_fg,
                                    &sc.backbuffers,
                                    idx,
                                    sc.width,
                                    sc.height,
                                );
                            }
                            if draw_keybind_hud {
                                crate::keybind_hud::record_draw(
                                    g,
                                    plist_fg,
                                    &sc.backbuffers,
                                    idx,
                                    sc.width,
                                    sc.height,
                                );
                            }
                            push_transition_barrier(
                                plist_fg,
                                dst_fg,
                                D3D12_RESOURCE_STATE_RENDER_TARGET,
                                D3D12_RESOURCE_STATE_PRESENT,
                                2,
                                0,
                            );
                        } else {
                            push_transition_barrier(
                                plist_fg,
                                dst_fg,
                                D3D12_RESOURCE_STATE_COPY_DEST,
                                D3D12_RESOURCE_STATE_PRESENT,
                                8,
                                0,
                            );
                        }
                        let _ = plist_fg.Close();
                    }
                    let fv_fg = if let Ok(cl_fg) = plist_fg.cast::<ID3D12CommandList>() {
                        let _dq = g.direct_queue_lock.lock();
                        unsafe { g.direct_queue.ExecuteCommandLists(&[Some(cl_fg)]) };
                        safety::on_queue_execute(g.direct_queue_slot)
                    } else {
                        0
                    };
                    if fv_fg != 0 {
                        device::note_queue_submit_fv(0, fv_fg);
                        sc.present_fences[idx] = fv_fg;
                    }
                    // Optional default-OFF diagnostic: capture interpolated frame N-0.5 backbuffer
                    // right before Present so it can be diffed pixel-by-pixel against real frame N.
                    if crate::framegen::diag_capture_interp_enabled()
                        && (wf_cur == 120 || wf_cur == 300 || wf_cur == 600)
                    {
                        probe_present_pixels(g, &sc.backbuffers[idx], frame, true, 90 + (wf_cur / 120) as usize);
                        fg_cap_pair_wf = Some(wf_cur);
                    }
                    // Present interpolated frame N-0.5 (NEVER touches watchdog or §4 frame_times_3d.tsv!).
                    crate::antilag2::mark_end_of_frame_rendering();
                    crate::antilag2::set_frame_gen_frame_type(true);
                    al2_fsrfg_present = true;
                    let vsync_iv = crate::pc_settings::vsync_interval();
                    let pres_flags = if vsync_iv == 0 && sc.allow_tearing {
                        DXGI_PRESENT_ALLOW_TEARING
                    } else {
                        DXGI_PRESENT(0)
                    };
                    let t_fg_pres = Instant::now();
                    let hr_fg = unsafe { sc.swap_chain.Present(vsync_iv, pres_flags) };
                    if hr_fg.is_err() {
                        device::check_device_removed(hr_fg.0, "swap_chain_present_fg_interp");
                    }
                    let fg_qpc = qpc_now_raw();
                    crate::framegen::note_display_present(fg_qpc, qpc_freq_hz(), false, 0.0);

                    // Half-frame pacing before real frame N!
                    let pres_elapsed_ms = t_fg_pres.elapsed().as_secs_f64() * 1000.0;
                    let target_wait = crate::framegen::compute_half_frame_wait_ms(
                        fg_res.ema_native_ms,
                        pres_elapsed_ms,
                        vsync_iv,
                    );
                    if target_wait > 0.25 {
                        let actual_wait = pace_fg_half_frame(target_wait);
                        crate::framegen::note_pacing_error_ms((actual_wait - target_wait).abs());
                    }
                    // Advance to next swapchain backbuffer for real frame N.
                    idx = (unsafe { sc.swap_chain.GetCurrentBackBufferIndex() } as usize) % 3;
                } else {
                    // Reset / history-prime frame: `plist_fg` is open and already recorded
                    // `ffxDispatch(reset=1)` leaving `src` in COMMON; continue real frame N on it.
                    plist_already_open = true;
                }
            }
            if !plist_already_open {
                let need_fv = sc.present_fences[idx];
                if need_fv > 0 {
                    let _st = crate::sync_ring::ScopedThreadState::enter(
                        crate::sync_ring::THR_SUB_PRESENT_BB_FENCE,
                        g.main_fence.as_raw(),
                        need_fv,
                        frame,
                    );
                    let t_bb = st_on.then(Instant::now);
                    let wait_ok = device::wait_queue_fence_inner(0, need_fv, false);
                    if let Some(t0) = t_bb {
                        st_bb_wait_us = t0.elapsed().as_micros() as u64;
                    }
                    if !wait_ok || safety::is_submission_frozen() {
                        return;
                    }
                }
            }
            let dst = &sc.backbuffers[idx];
            let palloc = &sc.present_allocs[idx];
            let plist = &sc.present_list;
            // Build-time `0x04dc0016` transitions presented RTs to `D3D12_BARRIER_LAYOUT_COMMON (0)`.
            let cur_d3d = D3D12_RESOURCE_STATE_COMMON;
            let src_lay = 0i32;
            let need_src_tr = true;
            unsafe {
                if !plist_already_open {
                    let _ = palloc.Reset();
                    let _ = plist.Reset(palloc, None);
                }
                let ts_span = crate::profile::gpu_ts_begin(
                    plist,
                    0,
                    crate::profile::GPU_TAG_NATIVE_PRESENT_BLIT,
                );
                pres_ts_q0 = ts_span.map(|s| s.q0);
                push_transition_barrier(
                    plist,
                    dst,
                    D3D12_RESOURCE_STATE_PRESENT,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    0,
                    8,
                );
                if need_src_tr {
                    push_transition_barrier(
                        plist,
                        src_res,
                        cur_d3d,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        src_lay,
                        7,
                    );
                }
                let sdesc = src_res.GetDesc();
                if sdesc.Width as u32 == sc.width
                    && sdesc.Height == sc.height
                    && sdesc.Format == DXGI_FORMAT_R8G8B8A8_UNORM
                {
                    plist.CopyResource(dst, src_res);
                    if xe_generate {
                        xe_hudless_ok = xe_frame.as_ref().is_some_and(|f| {
                            f.tag_hudless_on_cl(plist, src_res, (sc.width, sc.height))
                        });
                    }
                } else {
                    let bx = D3D12_BOX {
                        left: 0,
                        top: 0,
                        front: 0,
                        right: (sdesc.Width as u32).min(sc.width),
                        bottom: sdesc.Height.min(sc.height),
                        back: 1,
                    };
                    let dloc = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::ManuallyDrop::new(Some(dst.clone())),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                    };
                    let sloc = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::ManuallyDrop::new(Some(src_res.clone())),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                    };
                    plist.CopyTextureRegion(&dloc, 0, 0, 0, &sloc, Some(&bx));
                    std::mem::ManuallyDrop::drop(&mut { dloc }.pResource);
                    std::mem::ManuallyDrop::drop(&mut { sloc }.pResource);
                }
                if let (Some(ui_res), Some(uc)) = (ui, sc.ui_comp.as_ref()) {
                    push_transition_barrier(
                        plist,
                        dst,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        8,
                        2,
                    );
                    push_transition_barrier(
                        plist,
                        ui_res,
                        D3D12_RESOURCE_STATE_COMMON,
                        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                        0,
                        6,
                    );
                    let srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                            Texture2D: D3D12_TEX2D_SRV {
                                MostDetailedMip: 0,
                                MipLevels: 1,
                                ..Default::default()
                            },
                        },
                    };
                    g.device
                        .CreateShaderResourceView(ui_res, Some(&srv_desc), uc.srv_cpu[idx]);
                    plist.SetDescriptorHeaps(&[Some(uc.srv_heap.clone())]);
                    plist.SetGraphicsRootSignature(&uc.root_sig);
                    plist.SetPipelineState(&uc.pso);
                    plist.SetGraphicsRootDescriptorTable(0, uc.srv_gpu[idx]);
                    plist.OMSetRenderTargets(1, Some(&uc.rtv_cpu[idx]), false, None);
                    let vp = D3D12_VIEWPORT {
                        TopLeftX: 0.0,
                        TopLeftY: 0.0,
                        Width: sc.width as f32,
                        Height: sc.height as f32,
                        MinDepth: 0.0,
                        MaxDepth: 1.0,
                    };
                    let sc_rect = windows::Win32::Foundation::RECT {
                        left: 0,
                        top: 0,
                        right: sc.width as i32,
                        bottom: sc.height as i32,
                    };
                    plist.RSSetViewports(std::slice::from_ref(&vp));
                    plist.RSSetScissorRects(std::slice::from_ref(&sc_rect));
                    plist.IASetPrimitiveTopology(
                        windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY(4),
                    );
                    plist.DrawInstanced(3, 1, 0, 0);
                    if crate::diag_gpu_audit::enabled() {
                        crate::diag_gpu_audit::note_present_ui_comp();
                    }
                    let xe_tag_ui = xe_generate && xe_hudless_ok;
                    if let (true, Some(t)) = (nv_generate || xe_tag_ui, sc.dlssg_ui[idx].as_ref()) {
                        // Draw UI color+alpha onto this slot's dedicated transparent target
                        // (shared between DLSS-G and Intel XeSS-FG).
                        let (common, rt) =
                            (D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_RENDER_TARGET);
                        push_transition_barrier(plist, &t.tex, common, rt, 0, 2);
                        plist.OMSetRenderTargets(1, Some(&t.rtv), false, None);
                        plist.ClearRenderTargetView(t.rtv, &DLSSG_UI_CLEAR, None);
                        plist.DrawInstanced(3, 1, 0, 0);
                        if xe_tag_ui {
                            push_transition_barrier(
                                plist,
                                &t.tex,
                                rt,
                                D3D12_RESOURCE_STATE_COPY_SOURCE,
                                2,
                                7,
                            );
                            xe_ui_ok = xe_frame.as_ref().is_some_and(|f| {
                                f.tag_ui_on_cl(plist, &t.tex, (sc.width, sc.height))
                            });
                            push_transition_barrier(
                                plist,
                                &t.tex,
                                D3D12_RESOURCE_STATE_COPY_SOURCE,
                                common,
                                7,
                                0,
                            );
                        } else {
                            push_transition_barrier(plist, &t.tex, rt, common, 2, 0);
                        }
                    }
                    push_transition_barrier(
                        plist,
                        ui_res,
                        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                        D3D12_RESOURCE_STATE_COMMON,
                        6,
                        0,
                    );
                    if crate::osd::is_visible() {
                        crate::osd::record_draw(g, plist, &sc.backbuffers, idx, sc.width, sc.height);
                    }
                    if draw_keybind_hud {
                        crate::keybind_hud::record_draw(
                            g,
                            plist,
                            &sc.backbuffers,
                            idx,
                            sc.width,
                            sc.height,
                        );
                    }
                    let (dst_state, dst_lay) = (D3D12_RESOURCE_STATE_RENDER_TARGET, 2i32);
                    if crate::user_mark::enabled() {
                        mark_prep = crate::user_mark::prepare_present_copy(
                            g, plist, dst, dst_state, dst_lay, sc.width, sc.height, wf_cur,
                        );
                    }
                    if !mark_prep.as_ref().is_some_and(|m| m.did_transition_to_present) {
                        push_transition_barrier(
                            plist,
                            dst,
                            dst_state,
                            D3D12_RESOURCE_STATE_PRESENT,
                            dst_lay,
                            0,
                        );
                    }
                } else if crate::osd::is_visible() || draw_keybind_hud {
                    push_transition_barrier(
                        plist,
                        dst,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        8,
                        2,
                    );
                    if crate::osd::is_visible() {
                        crate::osd::record_draw(g, plist, &sc.backbuffers, idx, sc.width, sc.height);
                    }
                    if draw_keybind_hud {
                        crate::keybind_hud::record_draw(
                            g,
                            plist,
                            &sc.backbuffers,
                            idx,
                            sc.width,
                            sc.height,
                        );
                    }
                    let (dst_state, dst_lay) = (D3D12_RESOURCE_STATE_RENDER_TARGET, 2i32);
                    if crate::user_mark::enabled() {
                        mark_prep = crate::user_mark::prepare_present_copy(
                            g, plist, dst, dst_state, dst_lay, sc.width, sc.height, wf_cur,
                        );
                    }
                    if !mark_prep.as_ref().is_some_and(|m| m.did_transition_to_present) {
                        push_transition_barrier(
                            plist,
                            dst,
                            dst_state,
                            D3D12_RESOURCE_STATE_PRESENT,
                            dst_lay,
                            0,
                        );
                    }
                } else {
                    let (dst_state, dst_lay) = (D3D12_RESOURCE_STATE_COPY_DEST, 8i32);
                    if crate::user_mark::enabled() {
                        mark_prep = crate::user_mark::prepare_present_copy(
                            g, plist, dst, dst_state, dst_lay, sc.width, sc.height, wf_cur,
                        );
                    }
                    if !mark_prep.as_ref().is_some_and(|m| m.did_transition_to_present) {
                        push_transition_barrier(
                            plist,
                            dst,
                            dst_state,
                            D3D12_RESOURCE_STATE_PRESENT,
                            dst_lay,
                            0,
                        );
                    }
                }
                if need_src_tr {
                    push_transition_barrier(
                        plist,
                        src_res,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        cur_d3d,
                        7,
                        src_lay,
                    );
                }
                if let Some(sp) = ts_span {
                    crate::profile::gpu_ts_end(plist, sp);
                }
                let _ = plist.Close();
                if let Ok(cl) = plist.cast::<ID3D12CommandList>() {
                    pres_cl_to_exec = Some(cl);
                }
            }
        }
        let inject_ms = safety::diag_inject_hang_ms();
        let inject_mode = safety::diag_inject_hang_mode();
        if inject_ms > 0
            && (inject_mode == "loading" || inject_mode == "between_present")
            && frame == safety::diag_inject_hang_frame()
        {
            let _g = safety::CpuDecompGuard::enter();
            let _bb_inj = crate::blackbox::ScopedThreadOp::enter(
                crate::blackbox::OP_DIAG_INJECT,
                "diag_inject_loading",
                1,
            );
            safety::log_line(&format!(
                "DIAG: Injecting artificial slow loading ({inject_mode}) of {inject_ms}ms before Present Frame #{frame} to verify 15s loading watchdog"
            ));
            std::thread::sleep(std::time::Duration::from_millis(inject_ms));
        }
        if safety::diag_inject_device_removed_frame() == frame && frame > 0 {
            safety::log_line(&format!(
                "DIAG: Injecting synthetic DeviceRemoved at Present Frame #{frame} to verify BlackBox capture"
            ));
            safety::trip_device_removed(0x887A_0005u32 as i32, "diag_inject_device_removed");
        }
        if safety::diag_test_panic_frame() == frame && frame > 0 {
            safety::log_line(&format!(
                "DIAG: Injecting synthetic Rust panic in gta6_native at Present Frame #{frame} to verify BlackBox capture"
            ));
            panic!("GTA6_DIAG_TEST_PANIC_FRAME triggered at frame #{frame}");
        }
        if safety::diag_test_seh_frame() == frame && frame > 0 {
            safety::log_line(&format!(
                "DIAG: Injecting synthetic unhandled SEH AV (0xC0000005) at Present Frame #{frame} to verify Breakpad disable + BlackBox capture"
            ));
            unsafe {
                std::ptr::write_volatile(0x18usize as *mut u64, 0xDEAD_BEEF_CAFE_BABEu64);
            }
        }
        if safety::diag_test_oom_frame() == frame && frame > 0 {
            let oom_mb = safety::diag_test_oom_mb().max(4096);
            safety::log_line(&format!(
                "DIAG: Injecting synthetic OOM ({oom_mb} MiB) at Present Frame #{frame} to verify Job IOCP + BlackBox capture"
            ));
            let v: Vec<u8> = Vec::with_capacity(oom_mb.saturating_mul(1024 * 1024));
            std::hint::black_box(v);
        }
        safety::on_present_begin();
        if inject_ms > 0
            && inject_mode == "inside_present"
            && frame == safety::diag_inject_hang_frame()
        {
            let _bb_inj = crate::blackbox::ScopedThreadOp::enter(
                crate::blackbox::OP_DIAG_INJECT,
                "diag_inject_inside_present",
                1,
            );
            safety::log_line(&format!(
                "DIAG: Injecting artificial CPU hang (inside_present) of {inject_ms}ms inside Present Frame #{frame} to verify 3s inside_present watchdog"
            ));
            std::thread::sleep(std::time::Duration::from_millis(inject_ms));
        }
        let mut pre_present_probe: Option<(bool, usize)> = None;
        if !perf_disable_probe_pixels() && src.is_some() {
            let mut force_cap = false;
            let mut cap_view_idx = 0usize;
            if let Some(t_anc) = secs_since_world_anchor() {
                static CAP_TARGETS: OnceLock<Box<[(f64, AtomicBool)]>> = OnceLock::new();
                let targets = CAP_TARGETS.get_or_init(|| {
                    let mut v = Vec::new();
                    if let Ok(s) = std::env::var("GTA6_CHAR_DUMP_SEC") {
                        for part in s.split(',') {
                            if let Ok(ts) = part.trim().parse::<f64>() {
                                if ts >= 0.0 {
                                    v.push((ts, AtomicBool::new(false)));
                                }
                            }
                        }
                    }
                    v.into_boxed_slice()
                });
                for (idx0, (target_s, done)) in targets.iter().enumerate() {
                    if t_anc >= *target_s && !done.swap(true, Ordering::AcqRel) {
                        force_cap = true;
                        cap_view_idx = idx0 + 1;
                        break;
                    }
                }
            }
            static PROBE_PIXELS_ENV: OnceLock<bool> = OnceLock::new();
            let probe_env_on = *PROBE_PIXELS_ENV
                .get_or_init(|| std::env::var("GTA6_PROBE_PIXELS").is_ok_and(|v| v.trim() == "1"));
            let world_probe = if wf_cur > 0 {
                safety::adapter_is_warp()
                    || wf_cur == 1
                    || wf_cur == 5
                    || (wf_cur % 30 == 0)
            } else {
                mesh_cnt_top > 0 && frame % 30 == 0 && frame <= 3600
            };
            if let Some(wf_p) = fg_cap_pair_wf {
                pre_present_probe = Some((true, 80 + (wf_p / 120) as usize));
            }
            if pre_present_probe.is_none() && (force_cap
                || (probe_env_on
                    && !crate::profile::enabled()
                    && anchor_exit_sec().is_none()
                    && settle_exit_sec().is_none()
                    && (frame == 3
                        || frame == 60
                        || frame == 300
                        || frame == 610
                        || frame == 670
                        || (frame >= 790 && frame % 120 == 70)
                        || world_probe)))
            {
                pre_present_probe = Some((force_cap, cap_view_idx));
            }
        }
        let t_sub = st_on.then(Instant::now);
        if let Some((force_cap, cap_view_idx)) = pre_present_probe {
            if let Some(cl) = pres_cl_to_exec.take() {
                let _dq = g.direct_queue_lock.lock();
                if crate::diag_gpu_audit::enabled() {
                    crate::diag_gpu_audit::maybe_refresh_clock_cal(&g.direct_queue, frame);
                    if let Some(q0) = pres_ts_q0.take() {
                        crate::diag_gpu_audit::tag_present_submit(q0);
                    }
                }
                unsafe { g.direct_queue.ExecuteCommandLists(&[Some(cl)]) };
            }
            if let Some(src_res) = src {
                let probe_target = if (ui.is_some() && sc.ui_comp.is_some())
                    || crate::osd::is_visible()
                    || draw_keybind_hud
                {
                    &sc.backbuffers[idx]
                } else {
                    src_res
                };
                probe_present_pixels(g, probe_target, frame, force_cap, cap_view_idx);
            }
        }
        let mut outdoor_cap_prep: Option<PreparedOutdoorCap> = None;
        match OUTDOOR_CAP_STATE.load(Ordering::Relaxed) {
            1 => {}
            2 => {
                if src.is_some() {
                    outdoor_cap_prep = try_prepare_outdoor_cap(g, &sc.backbuffers[idx], frame);
                }
            }
            _ => {
                let on = std::env::var("GTA6_OUTDOOR_CAP_SEC")
                    .is_ok_and(|s| !s.trim().is_empty() && s.trim() != "0")
                    || std::env::var("GTA6_CAP_AFTER_SETTLE_SEC")
                        .is_ok_and(|s| !s.trim().is_empty() && s.trim() != "0")
                    || std::env::var("GTA6_PROC_CAP_SEC")
                        .is_ok_and(|s| !s.trim().is_empty() && s.trim() != "0");
                OUTDOOR_CAP_STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
                if on && src.is_some() {
                    outdoor_cap_prep = try_prepare_outdoor_cap(g, &sc.backbuffers[idx], frame);
                }
            }
        }
        let mut vid_rec_prep: Option<PreparedVidRec> = None;
        match VID_REC_STATE.load(Ordering::Relaxed) {
            1 | 3 => {}
            2 => {
                if let Some(src_res) = src {
                    vid_rec_prep = try_prepare_vid_rec(g, src_res, &sc.backbuffers[idx], frame);
                }
            }
            _ => {
                let on = std::env::var("GTA6_DIAG_VIDEO_OUT")
                    .is_ok_and(|s| !s.trim().is_empty() && s.trim() != "0");
                VID_REC_STATE.store(if on { 2 } else { 1 }, Ordering::Release);
                if on {
                    if let Some(src_res) = src {
                        vid_rec_prep = try_prepare_vid_rec(g, src_res, &sc.backbuffers[idx], frame);
                    }
                }
            }
        }
        pacer_wait_ms = diag_present_pacer_wait(wf_cur);
        let fv = {
            let _dq = g.direct_queue_lock.lock();
            if crate::diag_gpu_audit::enabled() {
                crate::diag_gpu_audit::maybe_refresh_clock_cal(&g.direct_queue, frame);
            }
            if let Some(cl) = pres_cl_to_exec {
                if crate::diag_gpu_audit::enabled()
                    && let Some(q0) = pres_ts_q0.take()
                {
                    crate::diag_gpu_audit::tag_present_submit(q0);
                }
                unsafe { g.direct_queue.ExecuteCommandLists(&[Some(cl)]) };
            }
            if let Some(vr) = vid_rec_prep {
                unsafe {
                    g.direct_queue.ExecuteCommandLists(&[Some(vr.cl)]);
                    let _ = g.direct_queue.Signal(&vr.fence, vr.wait_fv);
                }
                crate::sync_ring::record(
                    g.direct_queue_slot as usize,
                    crate::sync_ring::OP_SIGNAL,
                    crate::sync_ring::TAG_VID_REC_SIG,
                    vr.fence.as_raw(),
                    vr.wait_fv,
                    0,
                );
                if vr.tx.send(vr.job).is_err() {
                    // channel closed
                }
            }
            if let Some(cap) = outdoor_cap_prep {
                unsafe {
                    g.direct_queue.ExecuteCommandLists(&[Some(cap.cl)]);
                    let _ = g.direct_queue.Signal(&cap.fence, cap.wait_fv);
                }
                crate::sync_ring::record(
                    g.direct_queue_slot as usize,
                    crate::sync_ring::OP_SIGNAL,
                    crate::sync_ring::TAG_OUTDOOR_CAP_SIG,
                    cap.fence.as_raw(),
                    cap.wait_fv,
                    0,
                );
                OUTDOOR_CAP_INFLIGHT.fetch_add(1, Ordering::AcqRel);
                if cap.tx.send(cap.job).is_err() {
                    OUTDOOR_CAP_INFLIGHT.fetch_sub(1, Ordering::Release);
                }
            }
            safety::on_queue_execute(g.direct_queue_slot)
        };
        // Release `g.direct_queue_lock` strictly BEFORE `IDXGISwapChain4::Present` so any
        // DXGI/DWM/driver present blocking never starves concurrent `Q_DIRECT_0` callers
        // (e.g., cross-queue Signal/Wait or watchdog ticks). `SWAP_CHAIN.lock()` still
        // serializes `Present` against `ResizeBuffers`.
        if let Some(t0) = t_sub {
            st_blit_us = t0.elapsed().as_micros() as u64;
        }
        if let Some(f) = &nv_frame {
            f.configure_generation(
                nv_generate,
                src,
                ui.and(sc.dlssg_ui[idx].as_ref()).map(|t| &t.tex),
                (sc.width, sc.height),
            );
            f.mark_present_start();
        }
        if let Some(f) = &xe_frame {
            f.configure_generation(xe_generate && xe_hudless_ok, xe_ui_ok);
            f.mark_present_start();
        }
        if al2_fsrfg_present {
            crate::antilag2::set_frame_gen_frame_type(false);
        } else {
            crate::antilag2::mark_end_of_frame_rendering();
        }
        let t_dxgi = st_on.then(Instant::now);
        let hr = {
            let _bb_pres = crate::blackbox::ScopedThreadOp::enter_fmt(
                crate::blackbox::OP_PRESENT,
                1,
                |sb| {
                    use std::fmt::Write as _;
                    let _ = write!(sb, "frame={frame}");
                },
            );
            let _st = crate::sync_ring::ScopedThreadState::enter(
                crate::sync_ring::THR_SUB_PRESENT_DXGI,
                g.main_fence.as_raw(),
                fv,
                frame,
            );
            let vsync_iv = crate::pc_settings::vsync_interval();
            let pres_flags = if vsync_iv == 0 && sc.allow_tearing {
                DXGI_PRESENT_ALLOW_TEARING
            } else {
                DXGI_PRESENT(0)
            };
            unsafe { sc.swap_chain.Present(vsync_iv, pres_flags) }
        };
        if let Some(f) = &nv_frame {
            f.mark_present_end();
        }
        if let Some(f) = &xe_frame {
            f.mark_present_end();
        }
        // Vendor proxy swapchains (XeSS-FG / Streamline DLSS-G) submit GPU commands onto
        // `Q_DIRECT_0` inside `Present()`. Signal a post-Present fence BEFORE `on_present_complete`
        // so `sc.present_fences[idx]` and `record_present_queue_fvs(frame)` cover all proxy work
        // (zero extra `Signal` on pure native DXGI swapchain when FG is OFF).
        let mut fv = fv;
        if hr.is_ok()
            && !safety::is_submission_frozen()
            && (crate::xess::xefg_swapchain_active() || crate::streamline::session_live())
        {
            let _dq = g.direct_queue_lock.lock();
            let post_fv = safety::on_queue_execute(g.direct_queue_slot);
            if post_fv > fv {
                fv = post_fv;
            }
        }
        crate::sync_ring::record(
            g.direct_queue_slot as usize,
            crate::sync_ring::OP_PRESENT,
            crate::sync_ring::TAG_PRESENT_FLIP,
            std::ptr::null_mut(),
            frame,
            idx as u16,
        );
        if let Some(t0) = t_dxgi {
            st_dxgi_us = t0.elapsed().as_micros() as u64;
        }
        safety::on_present_complete(frame);
        if st_on {
            crate::stutter::note_present_stages(
                st_waitable_us,
                st_bb_wait_us,
                st_blit_us,
                st_dxgi_us,
                t_pres.elapsed().as_micros() as u64,
            );
        }
        if inject_ms > 0 && inject_mode == "fence" && frame == safety::diag_inject_hang_frame() {
            safety::diag_inject_fence_stall(g.direct_queue_slot);
        }
        if fv != 0 {
            device::note_queue_submit_fv(0, fv);
        }
        if wf_cur == 1 {
            safety::log_line(&format!("FIRST_3D_PRESENT frame={frame} HRESULT={:#010x}", hr.0));
        }
        if hr.is_err() {
            device::check_device_removed(hr.0, "swap_chain_present");
        }
        sc.present_fences[idx] = fv;
        present_main_fv = fv;
    } else {
        safety::on_present_begin();
        device::signal_main_fence();
        safety::on_present_complete(frame);
    }
    drop(sc_guard);
    {
        let eb = crate::big0::exe_base();
        crate::pc_settings::tick_display_rollback();
        if wf_cur > 0 {
            crate::pc_settings::maybe_apply_native_dof(eb);
        }
    }
    PERF_PRESENT_US.fetch_add(t_pres.elapsed().as_micros() as u64, Ordering::Relaxed);

    let t_post = crate::stutter::io_tex_enabled().then(Instant::now);
    crate::framegen::poll_deferred_destroy(frame);
    retire::drain();
    crate::pipeline::trim_pso_lru_periodic();
    let _ = tex_cooked::reclaim_retired(frame);
    crate::desc_pool::on_frame_present_big0_pools(frame);
    crate::mem_pressure::poll_and_trim(frame);
    poll_debug_messages(false);
    crate::profile::on_present_va_frame();
    crate::profile::on_present_frame(frame);
    if crate::diag_shader_capture::enabled() {
        crate::diag_shader_capture::poll_flush();
    }
    if let Some(t0) = t_post {
        let pus = t0.elapsed().as_micros() as u64;
        crate::stutter::note_pres_post_us(pus);
        if pus >= 500 {
            crate::profile::lowframe_note_slow("pres_post_drain", pus, frame);
        }
    }

    let mut cs_now = cmdlist::NativeCmdListStats::default();
    cmdlist::fill_stats(&mut cs_now);
    let mesh_now = cs_now.mesh_dispatches;
    static PREV_FRAME_DRAWS: AtomicU64 = AtomicU64::new(0);
    static PREV_FRAME_MESH: AtomicU64 = AtomicU64::new(0);
    static PREV_FRAME_QPC: AtomicU64 = AtomicU64::new(0);
    let now_qpc = qpc_now_raw();
    let prev_qpc = PREV_FRAME_QPC.swap(now_qpc, Ordering::Relaxed);
    let exact_1f_ms = if prev_qpc > 0 {
        ((now_qpc.saturating_sub(prev_qpc)) as f64 * 1000.0) / qpc_freq_hz()
    } else {
        0.0
    };
    crate::framegen::note_display_present(now_qpc, qpc_freq_hz(), true, exact_1f_ms);
    if crate::osd::is_visible() {
        crate::osd::on_frame_presented(now_qpc, qpc_freq_hz(), exact_1f_ms);
    }
    let prev_draws_1f = PREV_FRAME_DRAWS.swap(cs_now.draws, Ordering::Relaxed);
    let prev_mesh_1f = PREV_FRAME_MESH.swap(mesh_now, Ordering::Relaxed);
    let draws_per_frame = cs_now.draws.saturating_sub(prev_draws_1f);
    let mesh_per_frame = mesh_now.saturating_sub(prev_mesh_1f);
    notify_platform_streaming_3d_active(wf_cur, draws_per_frame);
    notify_platform_mods_lifecycle(frame, wf_cur, draws_per_frame, exact_1f_ms / 1000.0);
    let t_anc = secs_since_world_anchor().unwrap_or(-1.0);
    diag_record_timing_frame(frame, wf_cur, t_anc, now_qpc, prev_qpc, pacer_wait_ms);
    let mark_sub_cnts = crate::stutter::on_frame_complete(frame, wf_cur, t_anc, exact_1f_ms);
    crate::stutter::deep_event(
        crate::stutter::DEV_PRES_OUT,
        frame,
        (exact_1f_ms * 1000.0) as u64,
    );
    if crate::user_mark::enabled() {
        crate::user_mark::on_frame_presented(
            frame,
            wf_cur,
            now_qpc,
            qpc_freq_hz(),
            t_anc,
            exact_1f_ms,
            present_main_fv,
            draws_per_frame,
            mesh_per_frame,
            mark_sub_cnts,
            mark_prep,
        );
    }
    if frame == 1
        || frame % 60 == 0
        || (frame >= 60 && frame <= 140 && frame % 10 == 0)
        || (wf_cur > 0 && (wf_cur <= 20 || safety::adapter_is_warp() || frame % 15 == 0))
        || (mesh_now >= 50 && frame % 15 == 0)
        || (crate::profile::va_stats_enabled()
            && mesh_now > 0
            && (frame % 5 == 0 || safety::adapter_is_warp()))
    {
        let mut ts = tex_cooked::NativeTexStats::default();
        tex_cooked::read_stats(&mut ts, true);
        let mut ds = descriptors::NativeDescStats::default();
        descriptors::fill_stats(&mut ds, true);
        let mut vm = vmem::NativeVmemStats::default();
        vmem::fill_stats(&mut vm);
        let mut ps = pipeline::NativePsoStats::default();
        pipeline::fill_stats(&mut ps, true);

        static LAST_PERF_T: OnceLock<Mutex<(Instant, u64)>> = OnceLock::new();
        let (wall_ms, df) = {
            let mut st = LAST_PERF_T
                .get_or_init(|| Mutex::new((Instant::now(), 0)))
                .lock();
            let dt = st.0.elapsed().as_secs_f64() * 1000.0;
            let df = frame.saturating_sub(st.1).max(1);
            st.0 = Instant::now();
            st.1 = frame;
            (dt, df)
        };
        let r_ms = ts.reup_us_delta as f64 / 1000.0;
        let c_ms = ts.new_us_delta as f64 / 1000.0;
        let g6_ms = ds.pop_us_delta as f64 / 1000.0;
        let pr_ms = PERF_PRESENT_US.swap(0, Ordering::Relaxed) as f64 / 1000.0;
        let pso_ms = ps.fg_compile_us_delta as f64 / 1000.0;
        let ecl_ms = PERF_EXECCL_US.swap(0, Ordering::Relaxed) as f64 / 1000.0;

        let (ws_m, peak_ws_m, cm_m, peak_cm_m) = safety::process_memory_mib();
        static PEAK_DXGI_LOC_BYTES: AtomicU64 = AtomicU64::new(0);
        let (vram_loc_m, peak_vram_loc_m) = if let Some(g) = device::try_gpu() {
            let mut loc = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            if unsafe {
                g.adapter
                    .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut loc)
            }
            .is_ok()
            {
                let cur = loc.CurrentUsage;
                let peak = PEAK_DXGI_LOC_BYTES
                    .fetch_max(cur, Ordering::Relaxed)
                    .max(cur);
                (
                    cur as f64 / (1024.0 * 1024.0),
                    peak as f64 / (1024.0 * 1024.0),
                )
            } else {
                (0.0, PEAK_DXGI_LOC_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0))
            }
        } else {
            (0.0, PEAK_DXGI_LOC_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0))
        };
        let rtas_builds = crate::dxr::rtas_build_calls();
        let rtg_hit = crate::dxr_geom_sidecar::sidecar_hit_count();
        let rtg_miss = crate::dxr_geom_sidecar::missing_sidecar_count();
        let rtg_live = crate::dxr_geom_sidecar::sidecar_live_count();
        safety::log_line(&format!(
            "Frame #{frame}: t_anc={t_anc:.2}s cooked={:.1}M(sparse={}({:.1}M/{}h) sidecar={}/{}) vm_maps={} live_vm={:.1}M upring={:.1}M(w={}/wt={}) draws={} draws_per_frame={draws_per_frame} dispatches={} rt_dispatches={} rtas_builds={rtas_builds} rt_geom=({rtg_hit}/{rtg_miss}/{rtg_live}) mesh={} mesh_per_frame={mesh_per_frame} nat_desc=({},{},unres={}) barriers=({},{}) mem_cur=({ws_m:.1}M_ws/{cm_m:.1}M_commit) mem_peak=({peak_ws_m:.1}M_ws/{peak_cm_m:.1}M_commit) d3d12_errors={} vram_loc=({vram_loc_m:.1}M/{peak_vram_loc_m:.1}M)",
            ts.cooked_vram_bytes as f64 / (1024.0 * 1024.0),
            ts.sparse_tex_count,
            (ts.sparse_tiles_live * 65536) as f64 / (1024.0 * 1024.0),
            ts.tile_pool_heaps,
            ts.sidecar_hits,
            ts.total_cooked_uploads,
            vm.commit_calls,
            (vm.live_pages as f64 * 65536.0) / (1024.0 * 1024.0),
            cs_now.upring_bytes as f64 / (1024.0 * 1024.0),
            cs_now.upring_wraps,
            cs_now.upring_waits,
            cs_now.draws,
            cs_now.dispatches,
            cs_now.rt_dispatches,
            cs_now.mesh_dispatches,
            ds.snapshots,
            ds.copied,
            ds.raw_unresolved,
            cs_now.transitions,
            cs_now.enh_barriers,
            D3D12_DEBUG_ERRORS.load(Ordering::Relaxed),
        ));
        let dc_ms = ds.dyncbv_ns_delta as f64 / 1e6;
        let fg_pso_tot = pipeline::fg_fresh_pso_summary();
        let (rb_tot_c, rb_tot_b, rb_dc, rb_db) = crate::image::readback_copy_stats(true);
        let (dma_bi_c, dma_bi_b, dma_sc_c, dma_sc_b) = crate::buffer::take_upload_dma_stats();
        let (mu_img_c, mu_img_b, mu_fb_c, mu_fb_b) = crate::tex_cooked::take_mapped_upload_stats();
        let (mu_fb_tot, mu_pool_miss) = crate::tex_cooked::mapped_upload_fallback_totals();
        let (sp_tex_f, sp_tile_f) = crate::tex_cooked::spare_tex_heap_fail_count();
        let sp_buf_f = crate::buffer::spare_buf_heap_fail_count();
        let img_gpd_skip = crate::image::img_decommit_gpd_skip_count();
        let tb = crate::tex_cooked::mem_breakdown();
        let bb = crate::buffer::mem_breakdown();
        let vm_warm_mb = crate::vmem::warm_cache_bytes() as f64 / (1024.0 * 1024.0);
        let (vm_wait_us, vm_wait_max_us) = crate::vmem::os_lock_wait_stats();
        let (pz_bg, pz_hit) = crate::vmem::prezero_stats();
        let (as_sp, as_rec, as_new, as_blk) = crate::cmdlist::alloc_swap_stats();
        let (sp_hit, sp_miss, sp_live) = crate::tex_cooked::sparse_pool_stats();
        let spare_mb = (tb.spare_tex_heap_bytes + tb.spare_tile_heap_bytes + bb.spare_buf_heap_bytes)
            as f64
            / (1024.0 * 1024.0);
        let idle_mb = (tb.placed_pool_idle_heap_bytes
            + tb.small_pool_idle_heap_bytes
            + tb.tile_pool_idle_heap_bytes
            + bb.placed_buf_idle_heap_bytes) as f64
            / (1024.0 * 1024.0);
        let r6_mb = crate::vmem::r6_live_saved_bytes() as f64 / (1024.0 * 1024.0);
        let plevel = crate::mem_pressure::level().as_str();
        safety::log_line(&format!(
            "FRAME_PERF #{frame} (1f={exact_1f_ms:.2}ms, {df}f_win={:.1}ms/f = {:.1}fps): reup=({}/{r_ms:.1}ms) new_tex=({}/{c_ms:.1}ms) desc={g6_ms:.1}ms(dc={}/{dc_ms:.1}ms) pres={pr_ms:.1}ms pso=({}/{pso_ms:.1}ms) {fg_pso_tot} ecl={ecl_ms:.1}ms big0_cp=(0.00M/f,0fl) rb_cp=({rb_dc}/{:.2}M tot={rb_tot_c}/{:.1}M) dma_up=(bi:{dma_bi_c}/{:.2}M,sc:{dma_sc_c}/{:.2}M) map_up=(img:{mu_img_c}/{:.2}M,fb:{mu_fb_c}/{:.2}M,fb_tot:{mu_fb_tot},pool_miss:{mu_pool_miss}) caches=(spare:{spare_mb:.0}M,idle:{idle_mb:.0}M,vm_warm:{vm_warm_mb:.1}M,r6:{r6_mb:.0}M,p:{plevel}) fb_cnt=(spare_fail:{sp_tex_f}/{sp_tile_f}/{sp_buf_f},img_gpd_skip:{img_gpd_skip}) vm_lk=({vm_wait_us}us/max={vm_wait_max_us}us) alloc_sw=({as_sp}/{as_rec}/{as_new}/{as_blk}) sp_pool=({sp_hit}/{sp_miss}/{sp_live}) vm_pz=({pz_hit}/{pz_bg})",
            wall_ms / df as f64,
            (df as f64 * 1000.0) / wall_ms.max(0.1),
            ts.reup_calls_delta,
            ts.new_calls_delta,
            ds.dyncbv_cnt_delta,
            ps.fg_compile_calls_delta,
            rb_db as f64 / (1024.0 * 1024.0),
            rb_tot_b as f64 / (1024.0 * 1024.0),
            dma_bi_b as f64 / (1024.0 * 1024.0),
            dma_sc_b as f64 / (1024.0 * 1024.0),
            mu_img_b as f64 / (1024.0 * 1024.0),
            mu_fb_b as f64 / (1024.0 * 1024.0),
        ));
        crate::profile::log_va_stats_interval(frame, df);
        let (_ws_b, _pws_b, cm_b, _pcm_b) = safety::process_memory_bytes();
        crate::mem_stats::check_limit_90pct(cm_b, frame, t_anc);
    }
    crate::mem_stats::on_present_mem_stats(frame, wf_cur, t_anc);
    crate::diag_hang::maybe_log_periodic(frame);

    record_and_maybe_exit_anchor_3d(
        frame,
        wf_cur,
        cs_now.rt_dispatches,
        crate::dxr::rtas_build_calls(),
    );

    let pending_exit = safety::pending_frame_boundary_clean_exit();
    if pending_exit != safety::CLEAN_EXIT_NONE && safety::try_claim_clean_exit() {
        match pending_exit {
            safety::CLEAN_EXIT_WATCHDOG_MAX_SECONDS => {
                let lim = safety::max_seconds_limit().unwrap_or(0);
                safety::run_watchdog_max_seconds_clean_exit(lim, true);
            }
            safety::CLEAN_EXIT_WINDOW_CLOSED => {
                execute_window_closed_clean_exit(true);
            }
            _ => {}
        }
    }
}

#[cold]
fn execute_window_closed_clean_exit(on_present_thread: bool) -> ! {
    safety::mark_clean_exit();
    safety::log_line(&format!(
        "Window closed by user — exiting cleanly (frame_boundary={on_present_thread})"
    ));
    dump_frame_times_tsv_now();
    log_render_1to1_verify(
        current_frame(),
        WORLD_FRAME_COUNT.load(Ordering::Relaxed),
        "WINDOW_CLOSED",
    );
    crate::stutter::flush_on_exit("WINDOW_CLOSED");
    crate::user_mark::flush_on_exit("WINDOW_CLOSED");
    crate::osd::shutdown();
    crate::keybind_hud::shutdown();
    drain_video_rec_on_exit();
    crate::mem_stats::on_clean_exit_mem_stats("WINDOW_CLOSED");
    flush_platform_input_on_exit(3);
    let _ = crate::pipeline::flush_disk_cache_bounded(std::time::Duration::from_secs(2));
    crate::pipeline::log_pso_and_com_exit_summary("WINDOW_CLOSED");
    log_debug_error_summary("WINDOW_CLOSED");
    crate::timer_res::shutdown("WINDOW_CLOSED", true);
    unsafe {
        if !on_present_thread {
            PostQuitMessage(0);
        }
        ExitProcess(0);
    }
    #[allow(unreachable_code)]
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

/// Edge-triggered and per-frame notifications to `snap_platform.dll` native Mod Loader.
/// Zero graphics/bridge logic: simply notifies `post_init` (after first Present), `on_world_ready`
/// (first active 3D frame), and per-frame tick (single relaxed atomic early return when 0 mods active).
fn notify_platform_mods_lifecycle(frame: u64, wf_cur: u64, draws_per_frame: u64, delta_sec: f64) {
    static POST_INIT_SENT: AtomicBool = AtomicBool::new(false);
    static WORLD_READY_SENT: AtomicBool = AtomicBool::new(false);

    if frame >= 1 && !POST_INIT_SENT.swap(true, Ordering::AcqRel) {
        type FnVoid = extern "C" fn();
        static FN_POST: OnceLock<Option<FnVoid>> = OnceLock::new();
        let f_opt = *FN_POST.get_or_init(|| unsafe {
            let h = GetModuleHandleA(b"snap_platform.dll\0".as_ptr());
            if h.is_null() {
                return None;
            }
            GetProcAddress(h, b"gta6_pc_mods_on_post_init\0".as_ptr())
                .map(|p| std::mem::transmute::<_, FnVoid>(p))
        });
        if let Some(f) = f_opt {
            f();
        }
    }

    if wf_cur > 0 && draws_per_frame >= 100 && !WORLD_READY_SENT.swap(true, Ordering::AcqRel) {
        type FnVoid = extern "C" fn();
        static FN_WORLD: OnceLock<Option<FnVoid>> = OnceLock::new();
        let f_opt = *FN_WORLD.get_or_init(|| unsafe {
            let h = GetModuleHandleA(b"snap_platform.dll\0".as_ptr());
            if h.is_null() {
                return None;
            }
            GetProcAddress(h, b"gta6_pc_mods_on_world_ready\0".as_ptr())
                .map(|p| std::mem::transmute::<_, FnVoid>(p))
        });
        if let Some(f) = f_opt {
            f();
        }
    }

    type FnTick = extern "C" fn(f64);
    static FN_TICK: OnceLock<Option<FnTick>> = OnceLock::new();
    let f_opt = *FN_TICK.get_or_init(|| unsafe {
        let h = GetModuleHandleA(b"snap_platform.dll\0".as_ptr());
        if h.is_null() {
            return None;
        }
        GetProcAddress(h, b"gta6_pc_mods_on_frame_tick\0".as_ptr())
            .map(|p| std::mem::transmute::<_, FnTick>(p))
    });
    if let Some(f) = f_opt {
        f(delta_sec);
    }
}

/// Clean exit notification to `snap_platform.dll!gta6_pc_mods_on_shutdown` so active mods
/// (including `vise_core_shutdown`, `ws_stop`, and `Gta6ModStop`) tear down outside Loader Lock.
#[cold]
fn notify_platform_mods_shutdown() {
    type FnVoid = extern "C" fn();
    static FN_SHUTDOWN: OnceLock<Option<FnVoid>> = OnceLock::new();
    let f_opt = *FN_SHUTDOWN.get_or_init(|| unsafe {
        let h = GetModuleHandleA(b"snap_platform.dll\0".as_ptr());
        if h.is_null() {
            return None;
        }
        GetProcAddress(h, b"gta6_pc_mods_on_shutdown\0".as_ptr())
            .map(|p| std::mem::transmute::<_, FnVoid>(p))
    });
    if let Some(f) = f_opt {
        f();
    }
}

/// Returns true iff `thread_desk` and `input_desk` are both non-empty and match ASCII
/// case-insensitively (meaning the calling thread's desktop is the active interactive desktop).
#[inline]
fn desktop_names_match_interactive(thread_desk: Option<&str>, input_desk: Option<&str>) -> bool {
    match (thread_desk, input_desk) {
        (Some(t), Some(i)) if !t.is_empty() && !i.is_empty() => t.eq_ignore_ascii_case(i),
        _ => false,
    }
}

/// Queries `UOI_NAME` for an `HDESK` without closing the handle.
unsafe fn desktop_name_from_handle(hdesk: *mut c_void) -> Option<String> {
    const UOI_NAME: i32 = 2;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetUserObjectInformationW(
            hObj: *mut c_void,
            nIndex: i32,
            pvInfo: *mut c_void,
            nLength: u32,
            lpnLengthNeeded: *mut u32,
        ) -> i32;
    }
    if hdesk.is_null() {
        return None;
    }
    let mut buf = [0u16; 128];
    let mut needed: u32 = 0;
    let ok = unsafe {
        GetUserObjectInformationW(
            hdesk,
            UOI_NAME,
            buf.as_mut_ptr().cast(),
            (buf.len() * std::mem::size_of::<u16>()) as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// Returns `(thread_desktop_name, active_input_desktop_name)` for the calling thread.
/// Never closes the handle returned by `GetThreadDesktop`; always closes `OpenInputDesktop`.
fn thread_and_input_desktop_names() -> (Option<String>, Option<String>) {
    const DESKTOP_READOBJECTS: u32 = 0x0001;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetThreadDesktop(dwThreadId: u32) -> *mut c_void;
        fn OpenInputDesktop(dwFlags: u32, fInherit: i32, dwDesiredAccess: u32) -> *mut c_void;
        fn CloseDesktop(hDesktop: *mut c_void) -> i32;
    }
    let thread_name = unsafe {
        let h_thread = GetThreadDesktop(GetCurrentThreadId());
        desktop_name_from_handle(h_thread)
    };
    let input_name = unsafe {
        let h_input = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if h_input.is_null() {
            None
        } else {
            let name = desktop_name_from_handle(h_input);
            let _ = CloseDesktop(h_input);
            name
        }
    };
    (thread_name, input_name)
}

/// Returns true iff the calling thread's desktop is currently the active interactive input desktop
/// (`GetThreadDesktop` name == `OpenInputDesktop` name). Processes launched on an isolated
/// off-screen desktop such as `WinSta0\gta6-bench` return false so Win32 `ClipCursor`
/// (shared per Window Station `WinSta0`) never locks the user's `Default` desktop cursor.
fn is_thread_on_input_desktop() -> bool {
    let (thread_desk, input_desk) = thread_and_input_desktop_names();
    desktop_names_match_interactive(thread_desk.as_deref(), input_desk.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swap_chain_flags_default_omits_waitable_object() {
        assert_eq!(swap_chain_flags(true, false), DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING);
        assert_eq!(swap_chain_flags(false, false), DXGI_SWAP_CHAIN_FLAG(0));
        assert_eq!(
            swap_chain_flags(true, true),
            DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT | DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING
        );
        assert_eq!(
            swap_chain_flags(false, true),
            DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT
        );
    }

    #[test]
    fn should_resize_swap_chain_suppresses_identical_wm_size_and_minimized() {
        let wh_1440 = pack_client_wh(2560, 1440);
        let wh_1080 = pack_client_wh(1920, 1080);
        // Boot / duplicate WM_SIZE with identical client rect -> no ResizeBuffers
        assert!(!should_resize_swap_chain(false, 0, wh_1440, false));
        assert!(!should_resize_swap_chain(false, wh_1440, wh_1440, false));
        // Actual client dimension change -> ResizeBuffers
        assert!(should_resize_swap_chain(false, wh_1080, wh_1440, false));
        // Alt+Enter forced borderless toggle -> ResizeBuffers even if dimensions match
        assert!(should_resize_swap_chain(true, wh_1440, wh_1440, false));
        // Minimized suppresses both
        assert!(!should_resize_swap_chain(true, wh_1080, wh_1440, true));
        assert!(!should_resize_swap_chain(false, wh_1080, wh_1440, true));
    }

    #[test]
    fn wnd_proc_swallows_menu_loop_triggers_and_preserves_system_shortcuts() {
        const VK_MENU: usize = 0x12;
        const VK_F4: usize = 0x73;
        const VK_F10: usize = 0x79;
        const VK_F11: usize = 0x7A;
        const VK_RETURN: usize = 0x0D;
        const VK_TAB: usize = 0x09;

        // WM_SYSKEYUP: swallow Alt (VK_MENU), F10, and active OSD hotkey; preserve F4/Enter/Tab.
        assert!(should_swallow_syskeyup(VK_MENU, VK_F10 as u32));
        assert!(should_swallow_syskeyup(VK_F10, VK_F10 as u32));
        assert!(should_swallow_syskeyup(VK_F10, VK_F11 as u32));
        assert!(should_swallow_syskeyup(VK_F11, VK_F11 as u32));
        assert!(!should_swallow_syskeyup(VK_F4, VK_F10 as u32));
        assert!(!should_swallow_syskeyup(VK_RETURN, VK_F10 as u32));
        assert!(!should_swallow_syskeyup(VK_TAB, VK_F10 as u32));

        // WM_SYSCOMMAND: swallow SC_KEYMENU/SC_MOUSEMENU (including low 4 system-internal bits);
        // preserve SC_CLOSE (Alt+F4 / X), SC_MINIMIZE, SC_MAXIMIZE, SC_RESTORE, SC_MOVE, SC_SIZE.
        assert!(should_swallow_syscommand(0xF100)); // SC_KEYMENU
        assert!(should_swallow_syscommand(0xF103)); // SC_KEYMENU with low-nibble internal bits
        assert!(should_swallow_syscommand(0xF090)); // SC_MOUSEMENU
        assert!(should_swallow_syscommand(0xF092)); // SC_MOUSEMENU with low-nibble internal bits
        assert!(!should_swallow_syscommand(0xF060)); // SC_CLOSE
        assert!(!should_swallow_syscommand(0xF020)); // SC_MINIMIZE
        assert!(!should_swallow_syscommand(0xF030)); // SC_MAXIMIZE
        assert!(!should_swallow_syscommand(0xF120)); // SC_RESTORE
        assert!(!should_swallow_syscommand(0xF010)); // SC_MOVE
        assert!(!should_swallow_syscommand(0xF000)); // SC_SIZE
    }

    #[test]
    fn collect_rage_display_modes_includes_16_10_21_9_and_custom_resolutions() {
        let modes = collect_rage_display_modes(
            &[(1920, 1080), (2560, 1600), (2560, 1600), (1365, 767)],
            (2560, 1600),
            Some((2560, 1600)),
        );
        // Native 16:10 laptop panel, 21:9, and original 5 Xbox 16:9 modes must all exist verbatim
        assert!(modes.contains(&(2560, 1600)));
        assert!(modes.contains(&(1920, 1200)));
        assert!(modes.contains(&(3440, 1440)));
        assert!(modes.contains(&(1280, 720)));
        assert!(modes.contains(&(1664, 936)));
        assert!(modes.contains(&(1920, 1080)));
        assert!(modes.contains(&(2560, 1440)));
        assert!(modes.contains(&(3840, 2160)));
        // Odd Win32 mode even-aligned and duplicates removed
        assert!(modes.contains(&(1364, 766)));
        let mut deduped = modes.clone();
        deduped.sort_unstable();
        deduped.dedup();
        assert_eq!(modes, deduped);

        // Arbitrary custom windowed/env resolution (e.g. 1600x1000) when Win32 list is empty
        let custom = collect_rage_display_modes(&[], (1600, 1000), None);
        assert!(custom.contains(&(1600, 1000)));
        assert!(custom.contains(&(2560, 1600)));
    }

    #[test]
    fn settle_and_anchor_auto_exit_respect_prof_auto_exit_zero() {
        // Profile disabled -> never defer
        assert!(!should_defer_auto_exit_to_profile(false, false, false, false));
        assert!(!should_defer_auto_exit_to_profile(false, false, true, false));
        // Trace mode -> never defer
        assert!(!should_defer_auto_exit_to_profile(true, true, true, false));
        // Profile enabled + PROF_AUTO_EXIT=1 -> profile.rs owns exit even after report written
        assert!(should_defer_auto_exit_to_profile(true, false, true, false));
        assert!(should_defer_auto_exit_to_profile(true, false, true, true));
        // Profile enabled + PROF_AUTO_EXIT=0 -> defer ONLY until report_written, then allow SETTLE/ANCHOR exit!
        assert!(should_defer_auto_exit_to_profile(true, false, false, false));
        assert!(!should_defer_auto_exit_to_profile(true, false, false, true));
    }

    #[test]
    fn desktop_names_match_interactive_gates_non_interactive_desktops() {
        assert!(desktop_names_match_interactive(Some("Default"), Some("Default")));
        assert!(desktop_names_match_interactive(Some("default"), Some("DEFAULT")));
        assert!(desktop_names_match_interactive(Some("Desktop2"), Some("Desktop2")));
        assert!(!desktop_names_match_interactive(Some("gta6-bench"), Some("Default")));
        assert!(!desktop_names_match_interactive(Some("GTA6-BENCH"), Some("default")));
        assert!(!desktop_names_match_interactive(Some("Default"), None));
        assert!(!desktop_names_match_interactive(None, Some("Default")));
        assert!(!desktop_names_match_interactive(Some(""), Some("Default")));
        assert!(!desktop_names_match_interactive(Some("Default"), Some("")));
    }

    #[test]
    fn thread_desktop_query_returns_non_empty_name() {
        let (thread_desk, _input_desk) = thread_and_input_desktop_names();
        let name = thread_desk.expect("GetThreadDesktop + UOI_NAME must return a desktop name");
        assert!(!name.is_empty(), "thread desktop name must be non-empty");
    }
}
