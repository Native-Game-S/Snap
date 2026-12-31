//! Process-wide Windows multimedia timer resolution service (`winmm.dll` `timeBeginPeriod` /
//! `timeEndPeriod`) with Windows 11 `ProcessPowerThrottling` opt-out and read-only
//! `NtQueryTimerResolution` diagnostics.
//!
//! # Why this lives in `snap_native.dll` (`AGENTS.md` §2 Windows platform service)
//! - `.gta6pc` early entry trampoline calls `gta6_native_early_init` FIRST before CRT startup,
//!   covering BOTH normal gameplay (`safety::early_init`) AND real-exe PSO prewarm
//!   (`snap.exe --prewarm-pso` -> `safety::early_init_prewarm`, which never invokes
//!   `gta6_pc_early_init`).
//! - Uses the documented, per-process reference-counted Win32 `timeBeginPeriod` / `timeEndPeriod`
//!   API rather than undocumented `NtSetTimerResolution` (whose global non-refcounted state can
//!   be undone by unrelated DLLs). `ntdll!NtQueryTimerResolution` is queried read-only strictly
//!   for startup diagnostic logging.
//! - On Windows 11 (Build 22621+ / 26300), explicitly disables
//!   `PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION` so occluded, windowed, backgrounded, or
//!   hidden-desktop (`WinSta0\gta6-bench`) game windows still honor the 1 ms timer request.
//! - Controlled by `GTA6_TIMER_RES_MS` (default `1`; set `0` / `off` / `false` to disable for A/B).

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Instant;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleA, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, Sleep};

const TIMERR_NOERROR: u32 = 0;
const PROCESS_POWER_THROTTLING: i32 = 4;
const PROCESS_POWER_THROTTLING_CURRENT_VERSION: u32 = 1;
const PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION: u32 = 0x4;
const MAX_REQUESTED_PERIOD_MS: u32 = 1000;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TimeCaps {
    pub w_period_min: u32,
    pub w_period_max: u32,
}

#[repr(C)]
struct ProcessPowerThrottlingState {
    version: u32,
    control_mask: u32,
    state_mask: u32,
}

type FnTimeGetDevCaps = unsafe extern "system" fn(*mut TimeCaps, u32) -> u32;
type FnTimePeriod = unsafe extern "system" fn(u32) -> u32;

struct SystemWinmmFns {
    get_dev_caps: FnTimeGetDevCaps,
    begin_period: FnTimePeriod,
    end_period: FnTimePeriod,
}

static SYSTEM_WINMM_MOD: OnceLock<usize> = OnceLock::new();
static SYSTEM_WINMM_FNS: OnceLock<Option<SystemWinmmFns>> = OnceLock::new();

/// Loads the authentic Windows `%SystemRoot%\System32\winmm.dll` via
/// `LOAD_LIBRARY_SEARCH_SYSTEM32`, bypassing the application directory so third-party
/// proxy DLLs placed alongside `snap.exe` (e.g. `assets\winmm.dll`) cannot hijack timer APIs
/// or be implicitly pulled in via `snap_native.dll`'s static import table.
pub(crate) fn load_system_winmm() -> *mut c_void {
    *SYSTEM_WINMM_MOD.get_or_init(|| {
        const WINMM_W: [u16; 10] = [
            b'w' as u16,
            b'i' as u16,
            b'n' as u16,
            b'm' as u16,
            b'm' as u16,
            b'.' as u16,
            b'd' as u16,
            b'l' as u16,
            b'l' as u16,
            0,
        ];
        unsafe {
            LoadLibraryExW(
                WINMM_W.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            ) as usize
        }
    }) as *mut c_void
}

fn system_winmm_fns() -> Option<&'static SystemWinmmFns> {
    SYSTEM_WINMM_FNS
        .get_or_init(|| {
            let hmod = load_system_winmm();
            if hmod.is_null() {
                return None;
            }
            unsafe {
                let p_caps = GetProcAddress(hmod, b"timeGetDevCaps\0".as_ptr())?;
                let p_begin = GetProcAddress(hmod, b"timeBeginPeriod\0".as_ptr())?;
                let p_end = GetProcAddress(hmod, b"timeEndPeriod\0".as_ptr())?;
                Some(SystemWinmmFns {
                    get_dev_caps: std::mem::transmute(p_caps),
                    begin_period: std::mem::transmute(p_begin),
                    end_period: std::mem::transmute(p_end),
                })
            }
        })
        .as_ref()
}

unsafe extern "system" {
    fn SetProcessInformation(
        hProcess: HANDLE,
        ProcessInformationClass: i32,
        ProcessInformation: *const c_void,
        ProcessInformationSize: u32,
    ) -> i32;
    fn GetLastError() -> u32;
}

unsafe extern "C" {
    fn atexit(func: unsafe extern "C" fn()) -> i32;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NtTimerResolution {
    /// Coarsest supported period in 100 ns units (typically 156_250 = 15.625 ms).
    pub min_coarse_100ns: u32,
    /// Finest supported period in 100 ns units (typically 5_000 = 0.500 ms).
    pub max_fine_100ns: u32,
    /// Current system-wide timer period in 100 ns units.
    pub current_100ns: u32,
}

impl NtTimerResolution {
    fn format_short(&self) -> String {
        format!(
            "min={:.3}ms,max={:.3}ms,cur={:.3}ms",
            self.min_coarse_100ns as f64 / 10_000.0,
            self.max_fine_100ns as f64 / 10_000.0,
            self.current_100ns as f64 / 10_000.0,
        )
    }
}

static INIT_DONE: AtomicBool = AtomicBool::new(false);
static ACTIVE_PERIOD_MS: AtomicU32 = AtomicU32::new(0);
static REQUESTED_PERIOD: OnceLock<(u32, bool)> = OnceLock::new();

/// Parses `GTA6_TIMER_RES_MS`. Returns `(period_ms, had_warning)`:
/// - `None` or blank -> `(1, false)` (default 1 ms enabled)
/// - `"0"` / `"off"` / `"false"` / `"disable"` / `"disabled"` -> `(0, false)` (disabled)
/// - `"on"` / `"true"` -> `(1, false)`
/// - `1..=1000` -> `(v, false)`
/// - `> 1000` -> `(1000, true)`
/// - invalid -> `(1, true)`
pub fn parse_timer_res_ms(raw: Option<&str>) -> (u32, bool) {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return (1, false);
    };
    if s.eq_ignore_ascii_case("0")
        || s.eq_ignore_ascii_case("off")
        || s.eq_ignore_ascii_case("false")
        || s.eq_ignore_ascii_case("disable")
        || s.eq_ignore_ascii_case("disabled")
    {
        return (0, false);
    }
    if s.eq_ignore_ascii_case("on") || s.eq_ignore_ascii_case("true") {
        return (1, false);
    }
    match s.parse::<u32>() {
        Ok(0) => (0, false),
        Ok(v) if v <= MAX_REQUESTED_PERIOD_MS => (v, false),
        Ok(_) => (MAX_REQUESTED_PERIOD_MS, true),
        Err(_) => (1, true),
    }
}

/// Clamps `requested_ms` into `[w_period_min, w_period_max]` when `timeGetDevCaps` succeeded.
pub fn clamp_to_caps(requested_ms: u32, caps: Option<TimeCaps>) -> u32 {
    if requested_ms == 0 {
        return 0;
    }
    match caps {
        Some(tc) if tc.w_period_min > 0 && tc.w_period_max >= tc.w_period_min => {
            requested_ms.clamp(tc.w_period_min, tc.w_period_max)
        }
        _ => requested_ms,
    }
}

/// Returns the configured `GTA6_TIMER_RES_MS` value (`1` by default, `0` when disabled).
pub fn requested_period_ms() -> u32 {
    REQUESTED_PERIOD
        .get_or_init(|| {
            let env = std::env::var("GTA6_TIMER_RES_MS").ok();
            parse_timer_res_ms(env.as_deref())
        })
        .0
}

#[allow(dead_code)]
pub fn active_period_ms() -> u32 {
    ACTIVE_PERIOD_MS.load(Ordering::Acquire)
}

/// Queries System32 WinMM `timeGetDevCaps`.
pub fn query_dev_caps() -> Result<TimeCaps, u32> {
    let Some(fns) = system_winmm_fns() else {
        return Err(u32::MAX);
    };
    let mut tc = TimeCaps::default();
    let rc = unsafe { (fns.get_dev_caps)(&mut tc, std::mem::size_of::<TimeCaps>() as u32) };
    if rc == TIMERR_NOERROR {
        Ok(tc)
    } else {
        Err(rc)
    }
}

/// Read-only diagnostic query of `ntdll!NtQueryTimerResolution` (never modifies system state).
pub fn query_nt_timer_resolution() -> Option<NtTimerResolution> {
    type NtQueryTimerResolutionFn =
        unsafe extern "system" fn(*mut u32, *mut u32, *mut u32) -> i32;
    let ntdll = unsafe { GetModuleHandleA(b"ntdll.dll\0".as_ptr()) };
    if ntdll.is_null() {
        return None;
    }
    let sym = unsafe { GetProcAddress(ntdll, b"NtQueryTimerResolution\0".as_ptr()) }?;
    let func: NtQueryTimerResolutionFn = unsafe { std::mem::transmute(sym) };
    let (mut min_c, mut max_f, mut cur) = (0u32, 0u32, 0u32);
    let status = unsafe { func(&mut min_c, &mut max_f, &mut cur) };
    if status == 0 {
        Some(NtTimerResolution {
            min_coarse_100ns: min_c,
            max_fine_100ns: max_f,
            current_100ns: cur,
        })
    } else {
        None
    }
}

/// Best-effort opt-out of Windows 11 `PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION`.
/// On Windows 10 builds that predate this flag, `SetProcessInformation` returns `0` harmlessly.
fn opt_out_win11_timer_throttling() -> Result<(), u32> {
    let state = ProcessPowerThrottlingState {
        version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        control_mask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        state_mask: 0,
    };
    let ok = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            PROCESS_POWER_THROTTLING,
            (&state as *const ProcessPowerThrottlingState).cast(),
            std::mem::size_of::<ProcessPowerThrottlingState>() as u32,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(unsafe { GetLastError() })
    }
}

/// Measures 3 consecutive `Sleep(1)` calls once at startup to record real observed wake granularity.
fn probe_sleep_1ms() -> [f64; 3] {
    let mut out = [0.0f64; 3];
    for slot in &mut out {
        let t0 = Instant::now();
        unsafe { Sleep(1) };
        *slot = t0.elapsed().as_secs_f64() * 1000.0;
    }
    out
}

fn release_atomic(slot: &AtomicU32) -> Option<(u32, u32)> {
    let period = slot.swap(0, Ordering::AcqRel);
    if period == 0 {
        return None;
    }
    let rc = match system_winmm_fns() {
        Some(fns) => unsafe { (fns.end_period)(period) },
        None => u32::MAX,
    };
    Some((period, rc))
}

unsafe extern "C" fn atexit_release_timer_res() {
    // Lock-free, zero-allocation teardown on normal `ExitProcess` / `std::process::exit`.
    let _ = release_atomic(&ACTIVE_PERIOD_MS);
}

/// Initializes process-wide Windows timer resolution (`timeBeginPeriod`).
/// Safe and idempotent; intended to be called from `safety::early_init` and `safety::early_init_prewarm`.
pub fn init(mode: &str) {
    if INIT_DONE.swap(true, Ordering::SeqCst) {
        return;
    }
    let (req_ms, had_warn) = *REQUESTED_PERIOD.get_or_init(|| {
        let env = std::env::var("GTA6_TIMER_RES_MS").ok();
        parse_timer_res_ms(env.as_deref())
    });
    if had_warn {
        let raw = std::env::var("GTA6_TIMER_RES_MS").unwrap_or_default();
        crate::safety::log_line(&format!(
            "WARN TimerRes[{mode}]: invalid/out-of-range GTA6_TIMER_RES_MS='{raw}', using {req_ms}ms"
        ));
    }

    let caps_res = query_dev_caps();
    let caps_opt = caps_res.ok();
    let caps_str = match caps_res {
        Ok(tc) => format!("ok(min={}ms,max={}ms)", tc.w_period_min, tc.w_period_max),
        Err(rc) => format!("err(rc={rc})"),
    };
    let nt_before = query_nt_timer_resolution();
    let nt_before_str = nt_before
        .map(|r| r.format_short())
        .unwrap_or_else(|| "unavailable".to_string());

    if req_ms == 0 {
        let probe = probe_sleep_1ms();
        crate::safety::log_line(&format!(
            "TimerRes[{mode}]: DISABLED (GTA6_TIMER_RES_MS=0) | caps={caps_str} | nt_res=({nt_before_str}) | sleep1_probe_ms=[{:.2}, {:.2}, {:.2}]",
            probe[0], probe[1], probe[2],
        ));
        return;
    }

    let eff_ms = clamp_to_caps(req_ms, caps_opt);
    let throttle_str = match opt_out_win11_timer_throttling() {
        Ok(()) => "ok".to_string(),
        Err(err) => format!("skipped(err={err})"),
    };

    let begin_rc = match system_winmm_fns() {
        Some(fns) => unsafe { (fns.begin_period)(eff_ms) },
        None => u32::MAX,
    };
    let applied_ms = if begin_rc == TIMERR_NOERROR {
        ACTIVE_PERIOD_MS.store(eff_ms, Ordering::Release);
        let _ = unsafe { atexit(atexit_release_timer_res) };
        eff_ms
    } else {
        0
    };

    let nt_after = query_nt_timer_resolution();
    let nt_after_str = nt_after
        .map(|r| r.format_short())
        .unwrap_or_else(|| "unavailable".to_string());
    let probe = probe_sleep_1ms();

    if applied_ms > 0 {
        crate::safety::log_line(&format!(
            "TimerRes[{mode}]: ACTIVE applied={applied_ms}ms (req={req_ms}ms, eff={eff_ms}ms, begin_rc={begin_rc}) | caps={caps_str} | win11_throttle_optout={throttle_str} | nt_before=({nt_before_str}) nt_after=({nt_after_str}) | sleep1_probe_ms=[{:.2}, {:.2}, {:.2}]",
            probe[0], probe[1], probe[2],
        ));
    } else {
        crate::safety::log_line(&format!(
            "WARN TimerRes[{mode}]: timeBeginPeriod({eff_ms}ms) FAILED rc={begin_rc} (fallback: default OS timer) | caps={caps_str} | win11_throttle_optout={throttle_str} | nt_res=({nt_after_str}) | sleep1_probe_ms=[{:.2}, {:.2}, {:.2}]",
            probe[0], probe[1], probe[2],
        ));
    }
}

/// Paired lock-free `timeEndPeriod` cleanup before process exit / watchdog termination.
/// Idempotent: only the first caller executes `timeEndPeriod`. Pass `emit_log = false` on
/// crash/fatal watchdog paths to guarantee zero mutex/I/O dependency.
pub fn shutdown(reason: &str, emit_log: bool) {
    if let Some((period, rc)) = release_atomic(&ACTIVE_PERIOD_MS) {
        if emit_log {
            crate::safety::log_line(&format!(
                "TimerRes: released timeEndPeriod({period}ms) rc={rc} (reason={reason})"
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_timer_res_ms_handles_defaults_disable_bounds_and_invalid() {
        assert_eq!(parse_timer_res_ms(None), (1, false));
        assert_eq!(parse_timer_res_ms(Some("")), (1, false));
        assert_eq!(parse_timer_res_ms(Some("   ")), (1, false));
        assert_eq!(parse_timer_res_ms(Some("1")), (1, false));
        assert_eq!(parse_timer_res_ms(Some("on")), (1, false));
        assert_eq!(parse_timer_res_ms(Some("TRUE")), (1, false));
        assert_eq!(parse_timer_res_ms(Some("0")), (0, false));
        assert_eq!(parse_timer_res_ms(Some("off")), (0, false));
        assert_eq!(parse_timer_res_ms(Some("FALSE")), (0, false));
        assert_eq!(parse_timer_res_ms(Some("disabled")), (0, false));
        assert_eq!(parse_timer_res_ms(Some("4")), (4, false));
        assert_eq!(parse_timer_res_ms(Some("1000")), (1000, false));
        assert_eq!(parse_timer_res_ms(Some("5000")), (1000, true));
        assert_eq!(parse_timer_res_ms(Some("bogus")), (1, true));
        assert_eq!(parse_timer_res_ms(Some("-1")), (1, true));
    }

    #[test]
    fn clamp_to_caps_respects_device_bounds() {
        let caps = TimeCaps {
            w_period_min: 2,
            w_period_max: 16,
        };
        assert_eq!(clamp_to_caps(0, Some(caps)), 0);
        assert_eq!(clamp_to_caps(1, Some(caps)), 2);
        assert_eq!(clamp_to_caps(8, Some(caps)), 8);
        assert_eq!(clamp_to_caps(100, Some(caps)), 16);
        assert_eq!(clamp_to_caps(1, None), 1);
        assert_eq!(
            clamp_to_caps(
                1,
                Some(TimeCaps {
                    w_period_min: 0,
                    w_period_max: 0
                })
            ),
            1
        );
    }

    #[test]
    fn winmm_caps_begin_end_and_idempotent_release_work() {
        let caps = query_dev_caps().expect("timeGetDevCaps must succeed on Windows");
        assert!(caps.w_period_min >= 1, "wPeriodMin={}", caps.w_period_min);
        assert!(
            caps.w_period_max >= caps.w_period_min,
            "wPeriodMax={} < wPeriodMin={}",
            caps.w_period_max,
            caps.w_period_min
        );

        let nt = query_nt_timer_resolution().expect("NtQueryTimerResolution should succeed");
        assert!(nt.min_coarse_100ns >= nt.max_fine_100ns);
        assert!(nt.current_100ns >= nt.max_fine_100ns);

        let eff = clamp_to_caps(1, Some(caps));
        let slot = AtomicU32::new(0);
        let fns = system_winmm_fns().expect("System32 winmm functions must resolve");
        let begin_rc = unsafe { (fns.begin_period)(eff) };
        assert_eq!(begin_rc, TIMERR_NOERROR, "timeBeginPeriod({eff}) failed");
        slot.store(eff, Ordering::Release);

        // Verify Sleep(1) returns promptly (well under 15.625 ms coarse quantum).
        let probe = probe_sleep_1ms();
        let min_ms = probe.iter().copied().fold(f64::INFINITY, f64::min);
        assert!(
            min_ms < 10.0,
            "Sleep(1) unexpectedly slow under timeBeginPeriod({eff}): {probe:?}"
        );

        // First release pairs timeEndPeriod; second release is a no-op.
        assert_eq!(release_atomic(&slot), Some((eff, TIMERR_NOERROR)));
        assert_eq!(release_atomic(&slot), None);
    }

    #[test]
    fn system_winmm_resolves_from_system32() {
        use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;
        let hmod = load_system_winmm();
        assert!(!hmod.is_null(), "LOAD_LIBRARY_SEARCH_SYSTEM32 winmm.dll failed");
        let mut buf = [0u16; 512];
        let n = unsafe { GetModuleFileNameW(hmod, buf.as_mut_ptr(), buf.len() as u32) } as usize;
        assert!(n > 0 && n < buf.len());
        let path = String::from_utf16_lossy(&buf[..n]).to_ascii_lowercase();
        assert!(
            path.contains("\\system32\\winmm.dll") || path.contains("\\syswow64\\winmm.dll"),
            "winmm.dll must come from System32, got: {path}"
        );
    }
}
