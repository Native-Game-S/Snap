//! Default-OFF MSI-Afterburner-style in-game performance monitor OSD.
//!
//! Design constraints:
//! - Zero extra windows, zero tray icons, zero settings UI, zero launcher changes.
//! - Default OFF (`OSD_STATE == 1`): single relaxed atomic load per Present frame;
//!   zero D3D12 allocations, zero telemetry threads, zero GPU timestamp queries.
//! - Hotkey toggle: default `F10` (`VK_F10 = 0x79`), overridable via `GTA6_OSD_HOTKEY=<hex VK>`.
//!   `GTA6_OSD_START=1` starts enabled for automated verification and screenshots.
//! - Drawn directly onto the SwapChain backbuffer in `present.rs` prior to `Present`,
//!   using offline-precompiled DXIL (`VS_OSD`/`PS_OSD`) and an embedded 8x16 bitmap atlas.
//! - Hardware telemetry (PDH GPU Engine %, `GetSystemTimes` CPU %, `GlobalMemoryStatusEx` RAM,
//!   DXGI `QueryVideoMemoryInfo` VRAM, optional read-only AMD ADL2 PMLog temp/clock/power) runs
//!   on an on-demand worker thread that starts only when OSD is toggled ON and exits on OFF.

use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{
    DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO,
};
use windows_core::{Interface, PCSTR, PCWSTR};
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;

use crate::osd_font::{ATLAS_COLS, ATLAS_H, ATLAS_W, FONT_8X16, GLYPH_H, GLYPH_W};
use crate::{device, mem_support, present, safety};

const STATE_UNINIT: u8 = 0;
const STATE_OFF: u8 = 1;
const STATE_ON: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum OsdMode {
    Compact = 0,
    Detailed = 1,
}

impl OsdMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "compact" | "simple" | "mini" => Some(Self::Compact),
            "detailed" | "full" | "detail" => Some(Self::Detailed),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Detailed => "detailed",
        }
    }
}

pub const DEFAULT_OSD_VK: u32 = 0x79; // VK_F10
pub const FPS_SMOOTH_WINDOW_SEC: f64 = 0.5;
pub const LOW1_WINDOW_SEC: f64 = 30.0;
pub const SLOW_FRAME_THRESHOLD_MS: f64 = 33.3;
const MAX_FRAME_RING: usize = 16_384;
const MAX_GPU_BUSY_RING: usize = 512;
const REFRESH_INTERVAL_SEC: f64 = 0.25; // 4 Hz text/mesh rebuild
const MAX_QUADS: usize = 1024;
const MAX_VERTS: usize = MAX_QUADS * 6;
const OSD_MARGIN_PX: i32 = 16;

static OSD_STATE: AtomicU8 = AtomicU8::new(STATE_UNINIT);
static OSD_MODE: AtomicU8 = AtomicU8::new(2); // 0=Compact, 1=Detailed, 2=Uninit
static OSD_GEN: AtomicU64 = AtomicU64::new(1);

// =============================================================================
// 1. Hotkey parsing & enable/toggle lifecycle
// =============================================================================

pub fn parse_hex_vk(raw: &str) -> Option<u32> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    let hex = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t);
    let v = u32::from_str_radix(hex, 16).ok()?;
    if (1..255).contains(&v) {
        Some(v)
    } else {
        None
    }
}

pub fn hotkey_vk() -> u32 {
    static VK: OnceLock<u32> = OnceLock::new();
    *VK.get_or_init(|| {
        std::env::var("GTA6_OSD_HOTKEY")
            .ok()
            .and_then(|s| parse_hex_vk(&s))
            .unwrap_or(DEFAULT_OSD_VK)
    })
}

fn log_snap_enabled() -> bool {
    static EN: OnceLock<bool> = OnceLock::new();
    *EN.get_or_init(|| {
        std::env::var("GTA6_OSD_LOG_SNAP")
            .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"))
    })
}

#[cold]
#[inline(never)]
fn init_osd_mode() -> OsdMode {
    let mode = std::env::var("GTA6_OSD_MODE")
        .ok()
        .and_then(|s| OsdMode::parse(&s))
        .or_else(crate::pc_settings::osd_mode_from_settings)
        .unwrap_or(OsdMode::Detailed);
    let _ = OSD_MODE.compare_exchange(2, mode as u8, Ordering::AcqRel, Ordering::Acquire);
    match OSD_MODE.load(Ordering::Acquire) {
        0 => OsdMode::Compact,
        _ => OsdMode::Detailed,
    }
}

#[inline]
pub fn current_mode() -> OsdMode {
    match OSD_MODE.load(Ordering::Relaxed) {
        0 => OsdMode::Compact,
        1 => OsdMode::Detailed,
        _ => init_osd_mode(),
    }
}

pub fn set_mode(mode: OsdMode, source: &str) {
    let prev = OSD_MODE.swap(mode as u8, Ordering::AcqRel);
    if prev != mode as u8 {
        OSD_GEN.fetch_add(1, Ordering::AcqRel);
        safety::log_line(&format!(
            "OSD: mode={} (source={source})",
            mode.as_str()
        ));
    }
}

#[cold]
#[inline(never)]
fn init_osd_state() -> bool {
    let _ = current_mode();
    let env_start = std::env::var("GTA6_OSD_START")
        .ok()
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"));
    let start_on = env_start
        .or_else(crate::pc_settings::osd_enabled_from_settings)
        .unwrap_or(false);
    let target = if start_on { STATE_ON } else { STATE_OFF };
    if OSD_STATE
        .compare_exchange(STATE_UNINIT, target, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        if start_on {
            on_turned_on(if env_start == Some(true) {
                "env_start"
            } else {
                "settings_json"
            });
        }
        return start_on;
    }
    OSD_STATE.load(Ordering::Acquire) == STATE_ON
}

#[inline(always)]
pub fn is_visible() -> bool {
    match OSD_STATE.load(Ordering::Relaxed) {
        STATE_OFF => false,
        STATE_ON => true,
        _ => init_osd_state(),
    }
}

pub fn set_visible(enabled: bool, source: &str) -> bool {
    let _ = is_visible();
    let target = if enabled { STATE_ON } else { STATE_OFF };
    let prev = OSD_STATE.swap(target, Ordering::AcqRel);
    if prev != target {
        if enabled {
            on_turned_on(source);
        } else {
            on_turned_off(source);
        }
    }
    enabled
}

pub fn toggle_visible(source: &str) -> bool {
    // Ensure initialized from env/settings before toggling.
    let _ = is_visible();
    let new_on = loop {
        let cur = OSD_STATE.load(Ordering::Acquire);
        let next = if cur == STATE_ON { STATE_OFF } else { STATE_ON };
        if OSD_STATE
            .compare_exchange(cur, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            break next == STATE_ON;
        }
    };
    if new_on {
        on_turned_on(source);
    } else {
        on_turned_off(source);
    }
    crate::pc_settings::sync_osd_enabled_from_hotkey(new_on);
    new_on
}

fn on_turned_on(source: &str) {
    {
        let mut w = metrics_window().lock();
        w.clear();
    }
    OSD_GEN.fetch_add(1, Ordering::AcqRel);
    crate::profile::set_osd_gpu_ts_active(true);
    start_telemetry_thread();
    let vk = hotkey_vk();
    safety::log_line(&format!("OSD: on (source={source}, hotkey={vk:#04x})"));
}

fn on_turned_off(source: &str) {
    OSD_GEN.fetch_add(1, Ordering::AcqRel);
    crate::profile::set_osd_gpu_ts_active(false);
    stop_telemetry_thread(false);
    let vk = hotkey_vk();
    safety::log_line(&format!("OSD: off (source={source}, hotkey={vk:#04x})"));
}

pub fn shutdown() {
    crate::profile::set_osd_gpu_ts_active(false);
    stop_telemetry_thread(true);
}

// =============================================================================
// 2. Pure testable rolling window metrics (FPS / 1% low / >33.3ms / GPU busy)
// =============================================================================

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameWindowStats {
    pub sample_count_30s: usize,
    pub avg_frame_ms_05s: Option<f64>,
    pub fps_05s: Option<f64>,
    pub low1_ms_30s: Option<f64>,
    pub gt_33_3_count_30s: u32,
    pub gpu_busy_ms_05s: Option<f64>,
}

pub struct OsdMetricsWindow {
    frames: VecDeque<(f64, f64)>,   // (t_sec, frame_ms) over 30s
    gpu_busy: VecDeque<(f64, f64)>, // (t_sec, gpu_busy_ms) over 0.5s
    scratch: Vec<f64>,
}

impl OsdMetricsWindow {
    pub fn new() -> Self {
        Self {
            frames: VecDeque::with_capacity(2048),
            gpu_busy: VecDeque::with_capacity(128),
            scratch: Vec::with_capacity(2048),
        }
    }

    pub fn clear(&mut self) {
        self.frames.clear();
        self.gpu_busy.clear();
    }

    pub fn push_frame(&mut self, t_sec: f64, frame_ms: f64) {
        if !t_sec.is_finite() || !frame_ms.is_finite() || frame_ms <= 0.0 || frame_ms > 10_000.0 {
            return;
        }
        if self.frames.len() >= MAX_FRAME_RING {
            self.frames.pop_front();
        }
        self.frames.push_back((t_sec, frame_ms));
        let cutoff = t_sec - LOW1_WINDOW_SEC;
        while let Some(&(ts, _)) = self.frames.front() {
            if ts < cutoff {
                self.frames.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn push_gpu_busy(&mut self, t_sec: f64, busy_ms: f64) {
        if !t_sec.is_finite() || !busy_ms.is_finite() || busy_ms < 0.0 || busy_ms > 5_000.0 {
            return;
        }
        if self.gpu_busy.len() >= MAX_GPU_BUSY_RING {
            self.gpu_busy.pop_front();
        }
        self.gpu_busy.push_back((t_sec, busy_ms));
        let cutoff = t_sec - FPS_SMOOTH_WINDOW_SEC;
        while self.gpu_busy.len() > 8 {
            if let Some(&(ts, _)) = self.gpu_busy.front() {
                if ts < cutoff {
                    self.gpu_busy.pop_front();
                    continue;
                }
            }
            break;
        }
    }

    pub fn compute_stats(&mut self) -> FrameWindowStats {
        let n = self.frames.len();
        let mut out = FrameWindowStats {
            sample_count_30s: n,
            ..Default::default()
        };
        if n > 0 {
            let latest_t = self.frames.back().map_or(0.0, |&(t, _)| t);
            let fps_cutoff = latest_t - FPS_SMOOTH_WINDOW_SEC;

            let mut sum_05s = 0.0f64;
            let mut cnt_05s = 0u32;
            let mut gt33 = 0u32;

            self.scratch.clear();
            self.scratch.reserve(n);
            for &(ts, ms) in &self.frames {
                if ts >= fps_cutoff {
                    sum_05s += ms;
                    cnt_05s += 1;
                }
                if ms > SLOW_FRAME_THRESHOLD_MS {
                    gt33 += 1;
                }
                self.scratch.push(ms);
            }
            if cnt_05s > 0 && sum_05s > 0.0 {
                let avg = sum_05s / (cnt_05s as f64);
                out.avg_frame_ms_05s = Some(avg);
                out.fps_05s = Some(1000.0 / avg);
            }
            out.gt_33_3_count_30s = gt33;

            // 1% low = arithmetic mean of slowest ceil(0.01 * n) frames in the 30s window.
            let k = ((n as f64) * 0.01).ceil() as usize;
            let k = k.clamp(1, n);
            let split = n - k;
            self.scratch.select_nth_unstable_by(split, |a, b| a.total_cmp(b));
            let slow_sum: f64 = self.scratch[split..].iter().sum();
            out.low1_ms_30s = Some(slow_sum / (k as f64));
        }

        if !self.gpu_busy.is_empty() {
            let latest_t = self.gpu_busy.back().map_or(0.0, |&(t, _)| t);
            let cut = latest_t - FPS_SMOOTH_WINDOW_SEC;
            let mut sum = 0.0f64;
            let mut cnt = 0u32;
            for &(ts, ms) in &self.gpu_busy {
                if ts >= cut {
                    sum += ms;
                    cnt += 1;
                }
            }
            if cnt == 0 {
                for &(_, ms) in &self.gpu_busy {
                    sum += ms;
                    cnt += 1;
                }
            }
            if cnt > 0 {
                out.gpu_busy_ms_05s = Some(sum / (cnt as f64));
            }
        }
        out
    }
}

static METRICS_WIN: OnceLock<Mutex<OsdMetricsWindow>> = OnceLock::new();

fn metrics_window() -> &'static Mutex<OsdMetricsWindow> {
    METRICS_WIN.get_or_init(|| Mutex::new(OsdMetricsWindow::new()))
}

pub fn on_frame_presented(now_qpc: u64, qpc_freq: f64, exact_1f_ms: f64) {
    if !is_visible() {
        return;
    }
    let t_sec = (now_qpc as f64) / qpc_freq.max(1.0);
    metrics_window().lock().push_frame(t_sec, exact_1f_ms);
}

pub fn record_gpu_busy_ms(_frame: u64, busy_ms: f64) {
    if !is_visible() {
        return;
    }
    let t_sec = (present::qpc_now_raw() as f64) / present::qpc_freq_hz().max(1.0);
    metrics_window().lock().push_gpu_busy(t_sec, busy_ms);
}

// =============================================================================
// 3. Hardware telemetry snapshot + PDH / SystemTimes / GlobalMemoryStatusEx / ADL2
// =============================================================================

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HardwareTelemetry {
    pub gpu_util_pct: Option<f64>,
    pub vram_used_gb: Option<f64>,
    pub vram_budget_gb: Option<f64>,
    pub cpu_util_pct: Option<f64>,
    pub ram_used_gb: Option<f64>,
    pub ram_total_gb: Option<f64>,
    pub amd_temp_c: Option<i32>,
    pub amd_clk_mhz: Option<i32>,
    pub amd_pwr_w: Option<i32>,
}

static LATEST_HW: Mutex<HardwareTelemetry> = Mutex::new(HardwareTelemetry {
    gpu_util_pct: None,
    vram_used_gb: None,
    vram_budget_gb: None,
    cpu_util_pct: None,
    ram_used_gb: None,
    ram_total_gb: None,
    amd_temp_c: None,
    amd_clk_mhz: None,
    amd_pwr_w: None,
});

pub fn bytes_to_gb(bytes: u64) -> f64 {
    (bytes as f64) / (1024.0 * 1024.0 * 1024.0)
}

/// Pure function aggregating `\GPU Engine(*)\Utilization Percentage` PDH samples.
///
/// Matches Windows Task Manager semantics for the active DXGI adapter LUID:
/// sums across all processes sharing each `(phys, eng)` hardware engine on the adapter,
/// clamps each engine to `100.0`, and takes the maximum across all engines on that adapter.
/// Falls back to summing/maxing by engine type for the current process PID if no LUID match exists.
pub fn aggregate_pdh_gpu_utilization(
    items: &[(&str, f64)],
    luid_needle_lower: &str,
    pid_needle_lower: &str,
) -> Option<f64> {
    let mut by_engine: HashMap<String, f64> = HashMap::new();
    let mut luid_hits = 0usize;
    if !luid_needle_lower.is_empty() {
        for &(name, val) in items {
            if !val.is_finite() || val < 0.0 || val > 100.0 {
                continue;
            }
            let low = name.to_ascii_lowercase();
            if let Some(pos) = low.find(luid_needle_lower) {
                luid_hits += 1;
                let suffix = &low[pos + luid_needle_lower.len()..];
                let key = if let Some(ppos) = suffix.find("phys_") {
                    suffix[ppos..].to_string()
                } else {
                    suffix.to_string()
                };
                *by_engine.entry(key).or_insert(0.0) += val;
            }
        }
    }
    if luid_hits > 0 {
        let max_eng = by_engine
            .values()
            .copied()
            .fold(0.0f64, f64::max)
            .clamp(0.0, 100.0);
        return Some(max_eng);
    }

    if !pid_needle_lower.is_empty() {
        let mut pid_hits = 0usize;
        let mut u3d = 0.0f64;
        let mut ucomp = 0.0f64;
        let mut ucopy = 0.0f64;
        let mut uother = 0.0f64;
        for &(name, val) in items {
            if !val.is_finite() || val < 0.0 || val > 100.0 {
                continue;
            }
            let low = name.to_ascii_lowercase();
            if !low.contains(pid_needle_lower) {
                continue;
            }
            pid_hits += 1;
            if low.contains("engtype_3d") {
                u3d += val;
            } else if low.contains("engtype_compute") {
                ucomp += val;
            } else if low.contains("engtype_copy") {
                ucopy += val;
            } else {
                uother += val;
            }
        }
        if pid_hits > 0 {
            return Some(u3d.max(ucomp).max(ucopy).max(uother).clamp(0.0, 100.0));
        }
    }
    None
}

/// Combines Windows PDH `\GPU Engine(*)` utilization with optional AMD ADL2 hardware `ACT_GFX`.
/// Under Windows 11 HAGS on AMD RDNA4 (e.g. RX 9070), PDH 3D/Compute counters can underreport near 0%
/// while ADL2 `ACT_GFX` (`sensor[19]`) reports true hardware utilization; non-AMD/WARP uses pure PDH.
pub fn combine_gpu_util_pct(pdh_pct: Option<f64>, adl_act_gfx: Option<i32>) -> Option<f64> {
    let adl_f = adl_act_gfx.map(|v| (v as f64).clamp(0.0, 100.0));
    match (pdh_pct, adl_f) {
        (Some(p), Some(a)) => Some(p.max(a).clamp(0.0, 100.0)),
        (Some(p), None) => Some(p.clamp(0.0, 100.0)),
        (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

// --- Win32 SystemTimes & GlobalMemoryStatusEx ---

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WinFileTime {
    low: u32,
    high: u32,
}

impl WinFileTime {
    #[inline]
    fn as_u64(self) -> u64 {
        ((self.high as u64) << 32) | (self.low as u64)
    }
}

#[repr(C)]
struct WinMemoryStatusEx {
    dw_length: u32,
    dw_memory_load: u32,
    ull_total_phys: u64,
    ull_avail_phys: u64,
    ull_total_page_file: u64,
    ull_avail_page_file: u64,
    ull_total_virtual: u64,
    ull_avail_virtual: u64,
    ull_avail_extended_virtual: u64,
}

unsafe extern "system" {
    fn GetSystemTimes(
        lp_idle_time: *mut WinFileTime,
        lp_kernel_time: *mut WinFileTime,
        lp_user_time: *mut WinFileTime,
    ) -> i32;
    fn GlobalMemoryStatusEx(lp_buffer: *mut WinMemoryStatusEx) -> i32;
}

unsafe extern "C" {
    fn malloc(size: usize) -> *mut c_void;
}

fn read_system_times() -> Option<(u64, u64, u64)> {
    let mut idle = WinFileTime::default();
    let mut kern = WinFileTime::default();
    let mut user = WinFileTime::default();
    let ok = unsafe { GetSystemTimes(&mut idle, &mut kern, &mut user) };
    if ok != 0 {
        Some((idle.as_u64(), kern.as_u64(), user.as_u64()))
    } else {
        None
    }
}

pub fn compute_cpu_pct(prev: (u64, u64, u64), cur: (u64, u64, u64)) -> Option<f64> {
    let d_idle = cur.0.saturating_sub(prev.0);
    let d_kern = cur.1.saturating_sub(prev.1);
    let d_user = cur.2.saturating_sub(prev.2);
    let d_tot = d_kern.saturating_add(d_user);
    if d_tot == 0 {
        return None;
    }
    let busy = d_tot.saturating_sub(d_idle);
    Some(((busy as f64) * 100.0 / (d_tot as f64)).clamp(0.0, 100.0))
}

fn read_system_ram_gb() -> Option<(f64, f64)> {
    let mut ms = WinMemoryStatusEx {
        dw_length: std::mem::size_of::<WinMemoryStatusEx>() as u32,
        dw_memory_load: 0,
        ull_total_phys: 0,
        ull_avail_phys: 0,
        ull_total_page_file: 0,
        ull_avail_page_file: 0,
        ull_total_virtual: 0,
        ull_avail_virtual: 0,
        ull_avail_extended_virtual: 0,
    };
    if unsafe { GlobalMemoryStatusEx(&mut ms) } != 0 && ms.ull_total_phys > 0 {
        let used = ms.ull_total_phys.saturating_sub(ms.ull_avail_phys);
        Some((bytes_to_gb(used), bytes_to_gb(ms.ull_total_phys)))
    } else {
        None
    }
}

fn read_dxgi_vram_gb() -> Option<(f64, f64)> {
    let g = device::try_gpu()?;
    let mut loc = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    if unsafe {
        g.adapter
            .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut loc)
    }
    .is_ok()
    {
        Some((bytes_to_gb(loc.CurrentUsage), bytes_to_gb(loc.Budget)))
    } else {
        None
    }
}

fn active_adapter_luid_needle() -> String {
    let Some(g) = device::try_gpu() else {
        return String::new();
    };
    if let Ok(desc) = unsafe { g.adapter.GetDesc1() } {
        let hi = desc.AdapterLuid.HighPart as u32;
        let lo = desc.AdapterLuid.LowPart;
        if hi != 0 || lo != 0 {
            return format!("luid_0x{hi:08x}_0x{lo:08x}_");
        }
    }
    String::new()
}

// --- Dynamic PDH GPU Engine Sampler (pdh.dll) ---

const PDH_FMT_DOUBLE: u32 = 0x0000_0200;

#[repr(C)]
struct PdhFmtCounterValue {
    c_status: u32,
    double_value: f64,
}

#[repr(C)]
struct PdhFmtCounterValueItemW {
    sz_name: *const u16,
    fmt_value: PdhFmtCounterValue,
}

type FnPdhOpenQueryW = unsafe extern "system" fn(*const u16, usize, *mut *mut c_void) -> u32;
type FnPdhAddEnglishCounterW =
    unsafe extern "system" fn(*mut c_void, *const u16, usize, *mut *mut c_void) -> u32;
type FnPdhCollectQueryData = unsafe extern "system" fn(*mut c_void) -> u32;
type FnPdhGetFormattedCounterArrayW =
    unsafe extern "system" fn(*mut c_void, u32, *mut u32, *mut u32, *mut c_void) -> u32;
type FnPdhCloseQuery = unsafe extern "system" fn(*mut c_void) -> u32;

struct PdhGpuSampler {
    hmod: HMODULE,
    query: *mut c_void,
    counter: *mut c_void,
    fn_collect: FnPdhCollectQueryData,
    fn_get_arr: FnPdhGetFormattedCounterArrayW,
    fn_close: FnPdhCloseQuery,
    buf: Vec<u64>,
    luid_needle: String,
    pid_needle: String,
}

impl PdhGpuSampler {
    fn open(luid_needle: String, pid_needle: String) -> Option<Self> {
        unsafe {
            let dll: Vec<u16> = "pdh.dll\0".encode_utf16().collect();
            let hmod = LoadLibraryW(dll.as_ptr());
            if hmod.is_null() {
                return None;
            }
            let sym = |name: &[u8]| GetProcAddress(hmod, name.as_ptr());
            let (Some(p_open), Some(p_add), Some(p_col), Some(p_arr), Some(p_cls)) = (
                sym(b"PdhOpenQueryW\0"),
                sym(b"PdhAddEnglishCounterW\0"),
                sym(b"PdhCollectQueryData\0"),
                sym(b"PdhGetFormattedCounterArrayW\0"),
                sym(b"PdhCloseQuery\0"),
            ) else {
                FreeLibrary(hmod);
                return None;
            };
            let fn_open: FnPdhOpenQueryW = std::mem::transmute(p_open);
            let fn_add: FnPdhAddEnglishCounterW = std::mem::transmute(p_add);
            let fn_collect: FnPdhCollectQueryData = std::mem::transmute(p_col);
            let fn_get_arr: FnPdhGetFormattedCounterArrayW = std::mem::transmute(p_arr);
            let fn_close: FnPdhCloseQuery = std::mem::transmute(p_cls);

            let mut query: *mut c_void = std::ptr::null_mut();
            if fn_open(std::ptr::null(), 0, &mut query) != 0 || query.is_null() {
                FreeLibrary(hmod);
                return None;
            }
            let path: Vec<u16> = "\\GPU Engine(*)\\Utilization Percentage\0"
                .encode_utf16()
                .collect();
            let mut counter: *mut c_void = std::ptr::null_mut();
            if fn_add(query, path.as_ptr(), 0, &mut counter) != 0 || counter.is_null() {
                fn_close(query);
                FreeLibrary(hmod);
                return None;
            }
            // Prime first baseline sample.
            let _ = fn_collect(query);
            Some(Self {
                hmod,
                query,
                counter,
                fn_collect,
                fn_get_arr,
                fn_close,
                buf: Vec::with_capacity(8192),
                luid_needle,
                pid_needle,
            })
        }
    }

    fn sample(&mut self) -> Option<f64> {
        unsafe {
            if (self.fn_collect)(self.query) != 0 {
                return None;
            }
            let mut buf_sz: u32 = 0;
            let mut item_cnt: u32 = 0;
            let _ = (self.fn_get_arr)(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut buf_sz,
                &mut item_cnt,
                std::ptr::null_mut(),
            );
            if buf_sz == 0 || buf_sz > 32 * 1024 * 1024 {
                return None;
            }
            let words = (buf_sz as usize).div_ceil(8);
            if self.buf.len() < words {
                self.buf.resize(words, 0);
            }
            let rc = (self.fn_get_arr)(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut buf_sz,
                &mut item_cnt,
                self.buf.as_mut_ptr().cast(),
            );
            if rc != 0 || item_cnt == 0 {
                return None;
            }
            let raw_items = std::slice::from_raw_parts(
                self.buf.as_ptr().cast::<PdhFmtCounterValueItemW>(),
                item_cnt as usize,
            );
            let mut parsed: Vec<(String, f64)> = Vec::with_capacity(raw_items.len());
            for it in raw_items {
                if it.sz_name.is_null() || it.fmt_value.c_status != 0 {
                    continue;
                }
                let mut len = 0usize;
                while len < 512 && *it.sz_name.add(len) != 0 {
                    len += 1;
                }
                let ws = std::slice::from_raw_parts(it.sz_name, len);
                parsed.push((String::from_utf16_lossy(ws), it.fmt_value.double_value));
            }
            let refs: Vec<(&str, f64)> = parsed.iter().map(|(s, v)| (s.as_str(), *v)).collect();
            aggregate_pdh_gpu_utilization(&refs, &self.luid_needle, &self.pid_needle)
        }
    }
}

impl Drop for PdhGpuSampler {
    fn drop(&mut self) {
        unsafe {
            if !self.query.is_null() {
                let _ = (self.fn_close)(self.query);
            }
            if !self.hmod.is_null() {
                FreeLibrary(self.hmod);
            }
        }
    }
}

// --- Optional Read-Only AMD ADL2 PMLogData Sampler (atiadlxx.dll) ---

#[repr(C)]
#[derive(Clone, Copy)]
struct AdlAdapterInfo {
    i_size: i32,
    i_adapter_index: i32,
    str_udid: [u8; 256],
    i_bus_number: i32,
    i_device_number: i32,
    i_function_number: i32,
    i_vendor_id: i32,
    str_adapter_name: [u8; 256],
    str_display_name: [u8; 256],
    i_present: i32,
    i_exist: i32,
    str_driver_path: [u8; 256],
    str_driver_path_ext: [u8; 256],
    str_pnp_string: [u8; 256],
    i_os_display_index: i32,
}

impl Default for AdlAdapterInfo {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AdlSingleSensorData {
    supported: i32,
    value: i32,
}

#[repr(C)]
struct AdlPmLogDataOutput {
    size: i32,
    sensors: [AdlSingleSensorData; 256],
}

type AdlMallocCb = unsafe extern "C" fn(i32) -> *mut c_void;
type FnAdl2MainControlCreate = unsafe extern "C" fn(AdlMallocCb, i32, *mut *mut c_void) -> i32;
type FnAdl2MainControlDestroy = unsafe extern "C" fn(*mut c_void) -> i32;
type FnAdl2NumAdapters = unsafe extern "C" fn(*mut c_void, *mut i32) -> i32;
type FnAdl2AdapterInfoGet = unsafe extern "C" fn(*mut c_void, *mut AdlAdapterInfo, i32) -> i32;
type FnAdl2QueryPmLog = unsafe extern "C" fn(*mut c_void, i32, *mut AdlPmLogDataOutput) -> i32;

unsafe extern "C" fn adl_malloc_cb(sz: i32) -> *mut c_void {
    if sz <= 0 {
        return std::ptr::null_mut();
    }
    unsafe { malloc(sz as usize) }
}

struct AmdAdlSampler {
    hmod: HMODULE,
    ctx: *mut c_void,
    adapter_idx: i32,
    fn_destroy: FnAdl2MainControlDestroy,
    fn_query_pm: FnAdl2QueryPmLog,
}

impl AmdAdlSampler {
    fn try_open() -> Option<Self> {
        let g = device::try_gpu()?;
        if g.caps.is_warp || g.caps.effective_vendor_id() != 0x1002 {
            return None;
        }
        let target_name = g.caps.name.to_ascii_lowercase();
        unsafe {
            let dll: Vec<u16> = "atiadlxx.dll\0".encode_utf16().collect();
            let hmod = LoadLibraryW(dll.as_ptr());
            if hmod.is_null() {
                return None;
            }
            let sym = |name: &[u8]| GetProcAddress(hmod, name.as_ptr());
            let (Some(p_create), Some(p_destroy), Some(p_num), Some(p_info), Some(p_pm)) = (
                sym(b"ADL2_Main_Control_Create\0"),
                sym(b"ADL2_Main_Control_Destroy\0"),
                sym(b"ADL2_Adapter_NumberOfAdapters_Get\0"),
                sym(b"ADL2_Adapter_AdapterInfo_Get\0"),
                sym(b"ADL2_New_QueryPMLogData_Get\0"),
            ) else {
                FreeLibrary(hmod);
                return None;
            };
            let fn_create: FnAdl2MainControlCreate = std::mem::transmute(p_create);
            let fn_destroy: FnAdl2MainControlDestroy = std::mem::transmute(p_destroy);
            let fn_num: FnAdl2NumAdapters = std::mem::transmute(p_num);
            let fn_info: FnAdl2AdapterInfoGet = std::mem::transmute(p_info);
            let fn_query_pm: FnAdl2QueryPmLog = std::mem::transmute(p_pm);

            let mut ctx: *mut c_void = std::ptr::null_mut();
            if fn_create(adl_malloc_cb, 1, &mut ctx) != 0 || ctx.is_null() {
                FreeLibrary(hmod);
                return None;
            }
            let mut n: i32 = 0;
            if fn_num(ctx, &mut n) != 0 || n <= 0 || n > 128 {
                let _ = fn_destroy(ctx);
                FreeLibrary(hmod);
                return None;
            }
            let mut arr = vec![AdlAdapterInfo::default(); n as usize];
            let elem_sz = std::mem::size_of::<AdlAdapterInfo>() as i32;
            for a in &mut arr {
                a.i_size = elem_sz;
            }
            let total_sz = elem_sz * n;
            if fn_info(ctx, arr.as_mut_ptr(), total_sz) != 0 {
                let _ = fn_destroy(ctx);
                FreeLibrary(hmod);
                return None;
            }
            // Pick best matching AMD adapter (exact DXGI name match > RX/PRO discrete > first AMD).
            let mut best_exact: Option<i32> = None;
            let mut best_discrete: Option<i32> = None;
            let mut best_any: Option<i32> = None;
            for a in &arr {
                let nul = a
                    .str_adapter_name
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(a.str_adapter_name.len());
                let nm = String::from_utf8_lossy(&a.str_adapter_name[..nul]).to_ascii_lowercase();
                if !target_name.is_empty() && (nm.contains(&target_name) || target_name.contains(&nm)) {
                    best_exact = Some(a.i_adapter_index);
                    break;
                }
                if best_discrete.is_none()
                    && (nm.contains("rx ") || nm.contains("radeon rx") || nm.contains("pro "))
                {
                    best_discrete = Some(a.i_adapter_index);
                }
                if best_any.is_none() && a.i_vendor_id == 0x1002 {
                    best_any = Some(a.i_adapter_index);
                }
            }
            let Some(adapter_idx) = best_exact.or(best_discrete).or(best_any) else {
                let _ = fn_destroy(ctx);
                FreeLibrary(hmod);
                return None;
            };
            Some(Self {
                hmod,
                ctx,
                adapter_idx,
                fn_destroy,
                fn_query_pm,
            })
        }
    }

    /// Returns `(temp_edge_c, gfx_clk_mhz, board_power_w, act_gfx_pct)`.
    fn sample(&self) -> (Option<i32>, Option<i32>, Option<i32>, Option<i32>) {
        let mut pm = AdlPmLogDataOutput {
            size: std::mem::size_of::<AdlPmLogDataOutput>() as i32,
            sensors: [AdlSingleSensorData::default(); 256],
        };
        let rc = unsafe { (self.fn_query_pm)(self.ctx, self.adapter_idx, &mut pm) };
        if rc != 0 {
            return (None, None, None, None);
        }
        let s = |idx: usize| -> Option<i32> {
            let d = pm.sensors[idx];
            if d.supported != 0 && d.value >= 0 {
                Some(d.value)
            } else {
                None
            }
        };
        // ADL_PMLOG_SENSORS: 1=CLK_GFXCLK, 8=TEMP_EDGE, 19=ACT_GFX, 73=BOARD_POWER (fallback 58/38).
        let temp = s(8);
        let clk = s(1);
        let pwr = s(73).or_else(|| s(58)).or_else(|| s(38));
        let act_gfx = s(19).filter(|&v| v <= 100);
        (temp, clk, pwr, act_gfx)
    }
}

impl Drop for AmdAdlSampler {
    fn drop(&mut self) {
        unsafe {
            if !self.ctx.is_null() {
                let _ = (self.fn_destroy)(self.ctx);
            }
            if !self.hmod.is_null() {
                FreeLibrary(self.hmod);
            }
        }
    }
}

/// Read-only hardware GPU sensor snapshot for automatic diagnostic reports (F9 / auto low-FPS).
/// Strictly read-only (never alters clocks, power limits, or driver profiles); fields unavailable
/// on the current driver/GPU remain `None` and are reported honestly as unavailable.
#[derive(Clone, Debug, Default)]
pub struct GpuHwSensorSnapshot {
    pub adapter_name: String,
    pub vendor_id: u32,
    pub vram_used_mib: Option<f64>,
    pub vram_budget_mib: Option<f64>,
    pub gpu_clk_mhz: Option<i32>,
    pub mem_clk_mhz: Option<i32>,
    pub temp_c: Option<i32>,
    pub power_w: Option<i32>,
    pub gpu_util_pct: Option<i32>,
    pub source: &'static str,
}

/// Read-only NVIDIA NVAPI physical-GPU sensor probe (thermal / clocks / utilization).
/// Returns `(temp_c, gpu_clk_mhz, mem_clk_mhz, gpu_util_pct)`; never modifies driver state.
fn query_nvapi_sensors_readonly() -> (Option<i32>, Option<i32>, Option<i32>, Option<i32>) {
    type FnQuery = unsafe extern "C" fn(u32) -> *const c_void;
    type FnInit = unsafe extern "C" fn() -> i32;
    type FnEnumGpus = unsafe extern "C" fn(*mut *mut c_void, *mut u32) -> i32;
    type FnGetThermal = unsafe extern "C" fn(*mut c_void, u32, *mut c_void) -> i32;
    type FnGetClocks = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
    type FnGetPstates = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;

    let dll: Vec<u16> = "nvapi64.dll\0".encode_utf16().collect();
    let hmod = unsafe { LoadLibraryW(dll.as_ptr()) };
    if hmod.is_null() {
        return (None, None, None, None);
    }
    let mut temp_c = None;
    let mut gpu_clk = None;
    let mut mem_clk = None;
    let mut util_pct = None;
    unsafe {
        if let Some(p_qi) = GetProcAddress(hmod, b"nvapi_QueryInterface\0".as_ptr()) {
            let qi: FnQuery = std::mem::transmute(p_qi);
            let p_init = qi(0x0150_e828); // NvAPI_Initialize
            let p_enum = qi(0xe5ac_921f); // NvAPI_EnumPhysicalGPUs
            if !p_init.is_null() && !p_enum.is_null() {
                let fn_init: FnInit = std::mem::transmute(p_init);
                let fn_enum: FnEnumGpus = std::mem::transmute(p_enum);
                if fn_init() == 0 {
                    let mut handles = [std::ptr::null_mut::<c_void>(); 64];
                    let mut cnt: u32 = 0;
                    if fn_enum(handles.as_mut_ptr(), &mut cnt) == 0 && cnt > 0 && !handles[0].is_null() {
                        let gpu = handles[0];
                        // NvAPI_GPU_GetThermalSettings (V1: version = (1<<16) | 56 = 0x10038)
                        let p_th = qi(0xe364_0a56);
                        if !p_th.is_null() {
                            #[repr(C)]
                            struct NvThermalSensor {
                                controller: i32,
                                default_min: i32,
                                default_max: i32,
                                current_temp: i32,
                                target: i32,
                            }
                            #[repr(C)]
                            struct NvThermalSettingsV1 {
                                version: u32,
                                count: u32,
                                sensors: [NvThermalSensor; 3],
                            }
                            let fn_th: FnGetThermal = std::mem::transmute(p_th);
                            let mut th: NvThermalSettingsV1 = std::mem::zeroed();
                            th.version = (1u32 << 16) | (std::mem::size_of::<NvThermalSettingsV1>() as u32);
                            if fn_th(gpu, 15, (&mut th as *mut NvThermalSettingsV1).cast()) == 0
                                && th.count > 0
                                && (1..=130).contains(&th.sensors[0].current_temp)
                            {
                                temp_c = Some(th.sensors[0].current_temp);
                            }
                        }
                        // NvAPI_GPU_GetAllClockFrequencies (V2: clock_type=0 current, domain 0=GPU, 4=MEM)
                        let p_clk = qi(0xdcb6_16c3);
                        if !p_clk.is_null() {
                            #[repr(C)]
                            #[derive(Clone, Copy)]
                            struct NvClockDomain {
                                flags: u32, // bit 0 = bIsPresent
                                freq_khz: u32,
                            }
                            #[repr(C)]
                            struct NvClockFreqsV2 {
                                version: u32,
                                clock_type: u32, // 0 = NV_GPU_CLOCK_FREQUENCIES_CURRENT_FREQ
                                domains: [NvClockDomain; 32],
                            }
                            let fn_clk: FnGetClocks = std::mem::transmute(p_clk);
                            let mut cf: NvClockFreqsV2 = std::mem::zeroed();
                            cf.version = (2u32 << 16) | (std::mem::size_of::<NvClockFreqsV2>() as u32);
                            cf.clock_type = 0;
                            if fn_clk(gpu, (&mut cf as *mut NvClockFreqsV2).cast()) == 0 {
                                if (cf.domains[0].flags & 1) != 0 && cf.domains[0].freq_khz > 0 {
                                    gpu_clk = Some((cf.domains[0].freq_khz / 1000) as i32);
                                }
                                if (cf.domains[4].flags & 1) != 0 && cf.domains[4].freq_khz > 0 {
                                    mem_clk = Some((cf.domains[4].freq_khz / 1000) as i32);
                                }
                            }
                        }
                        // NvAPI_GPU_GetDynamicPstatesInfoEx (V1: utilization[0]=GPU)
                        let p_ps = qi(0x60de_d2ed);
                        if !p_ps.is_null() {
                            #[repr(C)]
                            #[derive(Clone, Copy)]
                            struct NvUtilEntry {
                                present: u32,
                                percentage: u32,
                            }
                            #[repr(C)]
                            struct NvDynamicPstatesV1 {
                                version: u32,
                                flags: u32,
                                utilization: [NvUtilEntry; 8],
                            }
                            let fn_ps: FnGetPstates = std::mem::transmute(p_ps);
                            let mut ps: NvDynamicPstatesV1 = std::mem::zeroed();
                            ps.version = (1u32 << 16) | (std::mem::size_of::<NvDynamicPstatesV1>() as u32);
                            if fn_ps(gpu, (&mut ps as *mut NvDynamicPstatesV1).cast()) == 0
                                && (ps.utilization[0].present & 1) != 0
                                && ps.utilization[0].percentage <= 100
                            {
                                util_pct = Some(ps.utilization[0].percentage as i32);
                            }
                        }
                    }
                }
            }
        }
        FreeLibrary(hmod);
    }
    (temp_c, gpu_clk, mem_clk, util_pct)
}

/// Captures a one-shot read-only GPU sensor + DXGI VRAM snapshot for F9 / auto low-FPS reports.
/// Zero background threads and zero steady-state cost when not called.
pub fn query_gpu_hw_sensors_oneshot() -> GpuHwSensorSnapshot {
    let mut snap = GpuHwSensorSnapshot {
        source: "DXGI only",
        ..Default::default()
    };
    let Some(g) = device::try_gpu() else {
        return snap;
    };
    let eff_vendor = g.caps.effective_vendor_id();
    snap.adapter_name = g.caps.name.clone();
    snap.vendor_id = eff_vendor;
    let mut vmi = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    if unsafe {
        g.adapter
            .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut vmi)
    }
    .is_ok()
    {
        snap.vram_used_mib = Some(vmi.CurrentUsage as f64 / (1024.0 * 1024.0));
        snap.vram_budget_mib = Some(vmi.Budget as f64 / (1024.0 * 1024.0));
    }
    if g.caps.is_warp {
        snap.source = "WARP (DXGI only)";
        return snap;
    }
    if eff_vendor == 0x1002 {
        if let Some(adl) = AmdAdlSampler::try_open() {
            let (temp, clk, pwr, util) = adl.sample();
            snap.temp_c = temp;
            snap.gpu_clk_mhz = clk;
            snap.power_w = pwr;
            snap.gpu_util_pct = util;
            snap.source = "DXGI + AMD ADL2 (read-only)";
        }
    } else if eff_vendor == 0x10de {
        let (temp, clk, mclk, util) = query_nvapi_sensors_readonly();
        snap.temp_c = temp;
        snap.gpu_clk_mhz = clk;
        snap.mem_clk_mhz = mclk;
        snap.gpu_util_pct = util;
        snap.source = if temp.is_some() || clk.is_some() || util.is_some() {
            "DXGI + NVIDIA NVAPI (read-only; board power N/A via public NVAPI)"
        } else {
            "DXGI only (NVAPI unavailable)"
        };
    }
    snap
}

/// Fast direct DXGI LOCAL VRAM query `(current_usage_mb, budget_mb)` for Settings UI InfoPanel.
pub fn query_dxgi_vram_mb() -> Option<(u32, u32)> {
    let g = device::try_gpu()?;
    let mut vmi = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    unsafe {
        g.adapter
            .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut vmi)
            .ok()?;
    }
    let used_mb = (vmi.CurrentUsage / (1024 * 1024)) as u32;
    let budget_mb = (vmi.Budget / (1024 * 1024)) as u32;
    Some((used_mb, budget_mb))
}

struct TelemetryWorker {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

static TELEMETRY_WORKER: Mutex<Option<TelemetryWorker>> = Mutex::new(None);

fn start_telemetry_thread() {
    let mut guard = TELEMETRY_WORKER.lock();
    if let Some(ref w) = *guard {
        if !w.stop.load(Ordering::Acquire) {
            return;
        }
    }
    // Detach any old stopping worker cleanly.
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let handle = std::thread::Builder::new()
        .name("snap-osd-telemetry".into())
        .spawn(move || {
            let luid_needle = active_adapter_luid_needle();
            let pid_needle = format!("pid_{}_", unsafe { GetCurrentProcessId() });
            let mut pdh = PdhGpuSampler::open(luid_needle, pid_needle);
            let adl = AmdAdlSampler::try_open();
            let mut prev_cpu = read_system_times();

            while !stop_bg.load(Ordering::Acquire) {
                // Sleep 250 ms in 25 ms slices so turning OFF exits promptly.
                for _ in 0..10 {
                    if stop_bg.load(Ordering::Acquire) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                if stop_bg.load(Ordering::Acquire) {
                    return;
                }
                let pdh_gpu_pct = pdh.as_mut().and_then(|p| p.sample());
                let cur_cpu = read_system_times();
                let cpu_pct = match (prev_cpu, cur_cpu) {
                    (Some(p), Some(c)) => compute_cpu_pct(p, c),
                    _ => None,
                };
                prev_cpu = cur_cpu;
                let ram = read_system_ram_gb();
                let vram = read_dxgi_vram_gb();
                let (amd_temp, amd_clk, amd_pwr, amd_act_gfx) = adl
                    .as_ref()
                    .map_or((None, None, None, None), |a| a.sample());
                let gpu_pct = combine_gpu_util_pct(pdh_gpu_pct, amd_act_gfx);

                let mut dst = LATEST_HW.lock();
                if gpu_pct.is_some() {
                    dst.gpu_util_pct = gpu_pct;
                }
                if let Some((u, b)) = vram {
                    dst.vram_used_gb = Some(u);
                    dst.vram_budget_gb = Some(b);
                }
                if cpu_pct.is_some() {
                    dst.cpu_util_pct = cpu_pct;
                }
                if let Some((u, t)) = ram {
                    dst.ram_used_gb = Some(u);
                    dst.ram_total_gb = Some(t);
                }
                dst.amd_temp_c = amd_temp;
                dst.amd_clk_mhz = amd_clk;
                dst.amd_pwr_w = amd_pwr;
            }
        })
        .ok();
    *guard = Some(TelemetryWorker { stop, handle });
}

fn stop_telemetry_thread(wait_join: bool) {
    let worker = {
        let mut guard = TELEMETRY_WORKER.lock();
        if let Some(ref w) = *guard {
            w.stop.store(true, Ordering::Release);
        }
        guard.take()
    };
    if wait_join {
        if let Some(mut w) = worker {
            if let Some(jh) = w.handle.take() {
                let _ = jh.join();
            }
        }
    }
    *LATEST_HW.lock() = HardwareTelemetry::default();
}

// =============================================================================
// 4. Pure testable text formatting & layout / vertex generation
// =============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OsdLine {
    pub label: String,
    pub value: String,
}

impl OsdLine {
    pub fn full_text(&self) -> String {
        let mut s = String::with_capacity(self.label.len() + self.value.len());
        s.push_str(&self.label);
        s.push_str(&self.value);
        s
    }

    pub fn char_len(&self) -> usize {
        self.label.len() + self.value.len()
    }
}

pub fn format_osd_lines_with_mode(
    fs: &FrameWindowStats,
    hw: &HardwareTelemetry,
    mode: OsdMode,
    upscale_line: Option<String>,
) -> Vec<OsdLine> {
    format_osd_lines_with_mode_and_fg(
        fs,
        hw,
        mode,
        upscale_line,
        crate::framegen::FrameGenOsdSnapshot::default(),
    )
}

fn fg_osd_short_tag(ver_major: u8) -> &'static str {
    match ver_major {
        4..=9 => "FG4",
        3 => "FG3",
        _ => "FG",
    }
}

/// Formats OSD lines with mandatory dual-metric FPS display whenever Frame Generation is active:
/// ALWAYS displays native real-frame FPS/ms alongside display FPS `[FG4 x2]`/`[FG3 x2]`/`[FG x2]`
/// (never display-only FPS!), and keeps `1% low` / `>33.3ms` strictly on native real frames (`AGENTS.md §4`).
pub fn format_osd_lines_with_mode_and_fg(
    fs: &FrameWindowStats,
    hw: &HardwareTelemetry,
    mode: OsdMode,
    upscale_line: Option<String>,
    fg: crate::framegen::FrameGenOsdSnapshot,
) -> Vec<OsdLine> {
    let (fg_tag, fg_mult) = if fg.dlssg_shown > 0 {
        ("DLSSG", fg.dlssg_shown)
    } else if fg.xefg_shown > 0 {
        ("XeFG", fg.xefg_shown)
    } else {
        (fg_osd_short_tag(fg.ver_major), 2)
    };
    let fps_line = if fg.active {
        let nat_str = match fs.fps_05s {
            Some(f) => format!("{:>3}", f.round().clamp(0.0, 9999.0) as u32),
            None => " --".to_string(),
        };
        let ms_str = match fs.avg_frame_ms_05s {
            Some(m) => format!("{m:>4.1}"),
            None => "  --".to_string(),
        };
        let disp_fps = fg.display_fps_05s.or_else(|| fs.fps_05s.map(|f| f * f64::from(fg_mult)));
        let disp_str = match disp_fps {
            Some(f) => format!("{:>3}", f.round().clamp(0.0, 9999.0) as u32),
            None => " --".to_string(),
        };
        OsdLine {
            label: "FPS   ".to_string(),
            value: format!("Nat {nat_str} ({ms_str}ms) -> Disp {disp_str} [{fg_tag} x{fg_mult}]"),
        }
    } else {
        let fps_str = match fs.fps_05s {
            Some(f) => format!("{:>4}", f.round().clamp(0.0, 9999.0) as u32),
            None => "  --".to_string(),
        };
        let ms_str = match fs.avg_frame_ms_05s {
            Some(m) => format!("{m:>5.1}"),
            None => "   --".to_string(),
        };
        OsdLine {
            label: "FPS   ".to_string(),
            value: format!("{fps_str}  frame {ms_str} ms"),
        }
    };

    if mode == OsdMode::Compact {
        let mut lines = Vec::with_capacity(2);
        lines.push(fps_line);
        let low1_str = match fs.low1_ms_30s {
            Some(m) => format!("{m:>5.1}"),
            None => "   --".to_string(),
        };
        lines.push(OsdLine {
            label: "1% low".to_string(),
            value: format!(" {low1_str} ms  >33.3ms {:>3}", fs.gt_33_3_count_30s),
        });
        return lines;
    }

    let mut lines = format_osd_lines(fs, hw);
    if !lines.is_empty() && fg.active {
        lines[0] = fps_line;
    }
    if let Some(up_val) = upscale_line {
        let full_up = if fg.active {
            format!("{up_val} | {fg_tag} x{fg_mult}")
        } else {
            up_val
        };
        lines.push(OsdLine {
            label: "UPSC  ".to_string(),
            value: full_up,
        });
    }
    if fg.active {
        let value = if fg.dlssg_shown > 0 {
            let avg = if fg.dlssg_shown_avg > 0.0 {
                format!("{:.2}", fg.dlssg_shown_avg)
            } else {
                "--".to_string()
            };
            let status = if fg.dlssg_status == 0 {
                "OK".to_string()
            } else {
                format!("ERR {:#x}", fg.dlssg_status)
            };
            format!(" gen={} shown/frame {avg} status {status}", fg.generated_frames)
        } else if fg.xefg_shown > 0 {
            let avg = if fg.xefg_shown_avg > 0.0 {
                format!("{:.2}", fg.xefg_shown_avg)
            } else {
                "--".to_string()
            };
            let status = if fg.xefg_status == 0 {
                "OK".to_string()
            } else if fg.xefg_status > 0 {
                format!("WARN {}", fg.xefg_status)
            } else {
                format!("ERR {}", fg.xefg_status)
            };
            format!(" gen={} shown/frame {avg} status {status}", fg.generated_frames)
        } else {
            format!(
                " gen={} disp {:.1}ms pace_err {:.1}ms",
                fg.generated_frames, fg.last_dispatch_ms, fg.last_pacing_err_ms
            )
        };
        lines.push(OsdLine {
            label: "FG    ".to_string(),
            value,
        });
    }
    lines
}

/// Low-latency row of the detailed OSD (`REFLEX`, `AL2`, or `XELL`); `None` while inactive.
fn reflex_osd_line(mode: crate::streamline::ReflexMode) -> Option<OsdLine> {
    use crate::streamline::ReflexMode;
    match mode {
        ReflexMode::On => Some(OsdLine {
            label: "REFLEX".to_string(),
            value: " On".to_string(),
        }),
        ReflexMode::Boost => Some(OsdLine {
            label: "REFLEX".to_string(),
            value: " On+Boost".to_string(),
        }),
        ReflexMode::Off => {
            if crate::xess::xell_active() {
                Some(OsdLine {
                    label: "XELL  ".to_string(),
                    value: " On".to_string(),
                })
            } else if crate::antilag2::is_active() {
                Some(OsdLine {
                    label: "AL2   ".to_string(),
                    value: " On".to_string(),
                })
            } else {
                None
            }
        }
    }
}

pub fn format_osd_lines(fs: &FrameWindowStats, hw: &HardwareTelemetry) -> Vec<OsdLine> {
    let mut lines = Vec::with_capacity(6);

    // Line 1: FPS   71   frame 14.0 ms
    let fps_str = match fs.fps_05s {
        Some(f) => format!("{:>4}", f.round().clamp(0.0, 9999.0) as u32),
        None => "  --".to_string(),
    };
    let ms_str = match fs.avg_frame_ms_05s {
        Some(m) => format!("{m:>5.1}"),
        None => "   --".to_string(),
    };
    lines.push(OsdLine {
        label: "FPS   ".to_string(),
        value: format!("{fps_str}  frame {ms_str} ms"),
    });

    // Line 2: 1% low 29.0 ms  >33.3ms 2
    let low1_str = match fs.low1_ms_30s {
        Some(m) => format!("{m:>5.1}"),
        None => "   --".to_string(),
    };
    lines.push(OsdLine {
        label: "1% low".to_string(),
        value: format!(" {low1_str} ms  >33.3ms {:>3}", fs.gt_33_3_count_30s),
    });

    // Line 3: GPU   98%  busy 13.9 ms
    let gpu_pct_str = match hw.gpu_util_pct {
        Some(p) => format!("{:>3}%", p.round().clamp(0.0, 100.0) as u32),
        None => " --%".to_string(),
    };
    let busy_str = match fs.gpu_busy_ms_05s {
        Some(b) => format!("{b:>5.1}"),
        None => "   --".to_string(),
    };
    lines.push(OsdLine {
        label: "GPU   ".to_string(),
        value: format!("{gpu_pct_str}  busy  {busy_str} ms"),
    });

    // Line 4: VRAM  10.9/15.6 GB
    let vram_str = match (hw.vram_used_gb, hw.vram_budget_gb) {
        (Some(u), Some(b)) => format!("{u:>4.1}/{b:<4.1} GB"),
        _ => "  --/--   GB".to_string(),
    };
    lines.push(OsdLine {
        label: "VRAM  ".to_string(),
        value: format!(" {vram_str}"),
    });

    // Line 5: CPU   42%  RAM 21.3/31.8 GB
    let cpu_str = match hw.cpu_util_pct {
        Some(p) => format!("{:>3}%", p.round().clamp(0.0, 100.0) as u32),
        None => " --%".to_string(),
    };
    let ram_str = match (hw.ram_used_gb, hw.ram_total_gb) {
        (Some(u), Some(t)) => format!("{u:>4.1}/{t:<4.1} GB"),
        _ => "  --/--   GB".to_string(),
    };
    lines.push(OsdLine {
        label: "CPU   ".to_string(),
        value: format!("{cpu_str}  RAM {ram_str}"),
    });

    // Optional Line 6 (AMD ADL2): GPU temp 61C  clk 2712MHz  pwr 240W
    if hw.amd_temp_c.is_some() || hw.amd_clk_mhz.is_some() || hw.amd_pwr_w.is_some() {
        let t_str = match hw.amd_temp_c {
            Some(t) => format!("{t:>2}C"),
            None => "--C".to_string(),
        };
        let c_str = match hw.amd_clk_mhz {
            Some(c) => format!("{c:>4}MHz"),
            None => "----MHz".to_string(),
        };
        let p_str = match hw.amd_pwr_w {
            Some(p) => format!("{p:>3}W"),
            None => "---W".to_string(),
        };
        lines.push(OsdLine {
            label: "GPU   ".to_string(),
            value: format!(" temp {t_str}  clk {c_str}  pwr {p_str}"),
        });
    }

    lines
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OsdVertex {
    pub pos: [f32; 2],
    pub uv: [f32; 2],
    pub color: [f32; 4],
}

#[inline]
pub fn osd_scale_for_resolution(width: u32, height: u32) -> u32 {
    if width >= 2560 || height >= 1440 {
        2
    } else {
        1
    }
}

#[inline]
fn adjust_color_for_format(c: [f32; 4], hdr_linear: bool) -> [f32; 4] {
    if !hdr_linear {
        return c;
    }
    // scRGB linear FP16: convert sRGB to linear and target ~160 nits white (2.0).
    [
        c[0].powf(2.2) * 2.0,
        c[1].powf(2.2) * 2.0,
        c[2].powf(2.2) * 2.0,
        c[3],
    ]
}

#[inline]
fn push_quad(
    verts: &mut Vec<OsdVertex>,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    u0: f32,
    v0: f32,
    u1: f32,
    v1: f32,
    inv_w: f32,
    inv_h: f32,
    color: [f32; 4],
) {
    if verts.len() + 6 > MAX_VERTS {
        return;
    }
    let nx0 = x0 * inv_w * 2.0 - 1.0;
    let nx1 = x1 * inv_w * 2.0 - 1.0;
    let ny0 = 1.0 - y0 * inv_h * 2.0;
    let ny1 = 1.0 - y1 * inv_h * 2.0;

    verts.push(OsdVertex { pos: [nx0, ny0], uv: [u0, v0], color });
    verts.push(OsdVertex { pos: [nx1, ny0], uv: [u1, v0], color });
    verts.push(OsdVertex { pos: [nx1, ny1], uv: [u1, v1], color });
    verts.push(OsdVertex { pos: [nx0, ny0], uv: [u0, v0], color });
    verts.push(OsdVertex { pos: [nx1, ny1], uv: [u1, v1], color });
    verts.push(OsdVertex { pos: [nx0, ny1], uv: [u0, v1], color });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OsdRectPx {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
    pub scale: u32,
}

/// Builds pixel-snapped top-right OSD vertices (backdrop + 1px dark offset outline + glyphs).
/// Pure function, fully unit-testable without D3D12.
pub fn build_osd_vertices(
    lines: &[OsdLine],
    width: u32,
    height: u32,
    hdr_linear: bool,
) -> (Vec<OsdVertex>, OsdRectPx) {
    let scale = osd_scale_for_resolution(width, height);
    let max_cols = lines.iter().map(OsdLine::char_len).max().unwrap_or(0) as i32;
    let num_lines = lines.len() as i32;
    if width == 0 || height == 0 || max_cols == 0 || num_lines == 0 {
        return (
            Vec::new(),
            OsdRectPx {
                x0: 0,
                y0: 0,
                x1: 0,
                y1: 0,
                scale,
            },
        );
    }

    let cw = (GLYPH_W * scale) as i32;
    let ch = (GLYPH_H * scale) as i32;
    let line_step = ch + (2 * scale) as i32;
    let pad_x = (8 * scale) as i32;
    let pad_y = (6 * scale) as i32;

    let text_w = max_cols * cw;
    let text_h = (num_lines - 1) * line_step + ch;
    let box_w = text_w + pad_x * 2;
    let box_h = text_h + pad_y * 2;

    let x0 = ((width as i32) - OSD_MARGIN_PX - box_w).max(0);
    let y0 = OSD_MARGIN_PX.min(((height as i32) - box_h).max(0));
    let x1 = (x0 + box_w).min(width as i32);
    let y1 = (y0 + box_h).min(height as i32);

    let inv_w = 1.0f32 / (width as f32);
    let inv_h = 1.0f32 / (height as f32);

    let bg_col = adjust_color_for_format([0.03, 0.04, 0.06, 0.72], hdr_linear);
    let sh_col = adjust_color_for_format([0.0, 0.0, 0.0, 0.85], hdr_linear);
    let lbl_col = adjust_color_for_format([1.00, 0.64, 0.18, 1.0], hdr_linear);
    let val_col = adjust_color_for_format([0.95, 0.97, 1.00, 1.0], hdr_linear);

    let mut verts = Vec::with_capacity(MAX_VERTS.min(6 + (max_cols * num_lines * 12) as usize));

    // 1. Translucent dark backdrop strip (samples center of solid white cell 0).
    let solid_u = 4.0f32 / (ATLAS_W as f32);
    let solid_v = 8.0f32 / (ATLAS_H as f32);
    push_quad(
        &mut verts,
        x0 as f32,
        y0 as f32,
        x1 as f32,
        y1 as f32,
        solid_u,
        solid_v,
        solid_u,
        solid_v,
        inv_w,
        inv_h,
        bg_col,
    );

    let cell_u = (GLYPH_W as f32) / (ATLAS_W as f32);
    let cell_v = (GLYPH_H as f32) / (ATLAS_H as f32);
    let sh_off = scale as f32;

    // 2. Dark 1px offset backing then foreground glyphs for every non-space ASCII character.
    for (li, line) in lines.iter().enumerate() {
        let base_y = (y0 + pad_y + (li as i32) * line_step) as f32;
        let label_len = line.label.len();
        let full = line.full_text();
        for (ci, b) in full.bytes().enumerate() {
            if b <= 0x20 || b > 0x7E {
                continue;
            }
            let cell_idx = (b - 0x20) as u32 + 1;
            let ac = cell_idx % ATLAS_COLS;
            let ar = cell_idx / ATLAS_COLS;
            let u0 = (ac as f32) * cell_u;
            let v0 = (ar as f32) * cell_v;
            let u1 = u0 + cell_u;
            let v1 = v0 + cell_v;

            let gx0 = (x0 + pad_x + (ci as i32) * cw) as f32;
            let gy0 = base_y;
            let gx1 = gx0 + (cw as f32);
            let gy1 = gy0 + (ch as f32);

            push_quad(
                &mut verts,
                gx0 + sh_off,
                gy0 + sh_off,
                gx1 + sh_off,
                gy1 + sh_off,
                u0,
                v0,
                u1,
                v1,
                inv_w,
                inv_h,
                sh_col,
            );
            let col = if ci < label_len { lbl_col } else { val_col };
            push_quad(
                &mut verts, gx0, gy0, gx1, gy1, u0, v0, u1, v1, inv_w, inv_h, col,
            );
        }
    }

    (
        verts,
        OsdRectPx {
            x0,
            y0,
            x1,
            y1,
            scale,
        },
    )
}

/// Builds the 128x128 R8_UNORM font atlas bytes (cell 0 = solid 0xFF, cells 1..=95 = ASCII).
pub fn build_font_atlas_r8() -> Vec<u8> {
    let mut img = vec![0u8; (ATLAS_W * ATLAS_H) as usize];
    // Cell 0: solid white (0xFF) for translucent backdrop rectangles.
    for r in 0..GLYPH_H {
        let row_off = (r * ATLAS_W) as usize;
        for c in 0..GLYPH_W as usize {
            img[row_off + c] = 0xFF;
        }
    }
    // Cells 1..=95: ASCII 0x20..=0x7E.
    for (gi, rows) in FONT_8X16.iter().enumerate() {
        let cell_idx = (gi as u32) + 1;
        let ac = cell_idx % ATLAS_COLS;
        let ar = cell_idx / ATLAS_COLS;
        let bx = (ac * GLYPH_W) as usize;
        let by = (ar * GLYPH_H) as usize;
        for (r, &bits) in rows.iter().enumerate() {
            let row_off = (by + r) * (ATLAS_W as usize) + bx;
            for c in 0..8usize {
                if ((bits >> (7 - c)) & 1) != 0 {
                    img[row_off + c] = 0xFF;
                }
            }
        }
    }
    img
}

// =============================================================================
// 5. Lazy D3D12 Overlay Pipeline & Rendering
// =============================================================================

struct OsdGpuOverlay {
    root_sig: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    pso_format: DXGI_FORMAT,
    srv_heap: ID3D12DescriptorHeap,
    srv_gpu: D3D12_GPU_DESCRIPTOR_HANDLE,
    _rtv_heap: ID3D12DescriptorHeap,
    rtv_cpu: [D3D12_CPU_DESCRIPTOR_HANDLE; 3],
    rtv_raw_ptrs: [usize; 3],
    font_tex: ID3D12Resource,
    font_upload: Option<ID3D12Resource>,
    font_fp: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    font_uploaded: bool,
    vb: [ID3D12Resource; 3],
    vb_ptr: [*mut u8; 3],
    vb_gpu: [u64; 3],
    slot_gen: [u64; 3],
    cached_verts: Vec<OsdVertex>,
    mesh_gen: u64,
    last_osd_gen: u64,
    last_dims: (u32, u32),
    last_fmt: DXGI_FORMAT,
    last_refresh: Option<Instant>,
}
unsafe impl Send for OsdGpuOverlay {}

static GPU_OVERLAY: Mutex<Option<OsdGpuOverlay>> = Mutex::new(None);

fn create_osd_pso(
    device: &ID3D12Device,
    root_sig: &ID3D12RootSignature,
    rtv_fmt: DXGI_FORMAT,
) -> Option<ID3D12PipelineState> {
    unsafe {
        let input_elems = [
            D3D12_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(c"POSITION".as_ptr().cast()),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 0,
                InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            },
            D3D12_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(c"TEXCOORD".as_ptr().cast()),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 8,
                InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            },
            D3D12_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(c"COLOR".as_ptr().cast()),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 16,
                InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            },
        ];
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
        rtv_fmts[0] = rtv_fmt;
        let pso_desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(root_sig.clone())),
            VS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: crate::internal_shaders::VS_OSD.as_ptr().cast(),
                BytecodeLength: crate::internal_shaders::VS_OSD.len(),
            },
            PS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: crate::internal_shaders::PS_OSD.as_ptr().cast(),
                BytecodeLength: crate::internal_shaders::PS_OSD.len(),
            },
            BlendState: blend,
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            InputLayout: D3D12_INPUT_LAYOUT_DESC {
                pInputElementDescs: input_elems.as_ptr(),
                NumElements: input_elems.len() as u32,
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
        Some(pso)
    }
}

#[cold]
fn create_osd_gpu_overlay(
    g: &device::NativeGpu,
    rtv_fmt: DXGI_FORMAT,
) -> Option<OsdGpuOverlay> {
    let dev = &g.device;
    unsafe {
        // 1. Root signature: 1 SRV descriptor table (t0) + 1 static point sampler (s0).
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
            Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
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
            Flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
        };
        let mut rs_blob: Option<ID3DBlob> = None;
        D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut rs_blob, None)
            .ok()?;
        let rs_blob = rs_blob?;
        let rs_bytes = std::slice::from_raw_parts(
            rs_blob.GetBufferPointer() as *const u8,
            rs_blob.GetBufferSize(),
        );
        let root_sig: ID3D12RootSignature = dev.CreateRootSignature(0, rs_bytes).ok()?;
        let pso = create_osd_pso(dev, &root_sig, rtv_fmt)?;

        // 2. SRV heap (1 descriptor) & RTV heap (3 backbuffer descriptors).
        let srv_heap: ID3D12DescriptorHeap = dev
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 1,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .ok()?;
        let rtv_heap: ID3D12DescriptorHeap = dev
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 3,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            })
            .ok()?;
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_desc_heap(dev, &srv_heap, crate::vram_ledger::Cat::Diag);
            crate::vram_ledger::track_desc_heap(dev, &rtv_heap, crate::vram_ledger::Cat::Diag);
        }
        let srv_cpu = srv_heap.GetCPUDescriptorHandleForHeapStart();
        let srv_gpu = srv_heap.GetGPUDescriptorHandleForHeapStart();
        let rtv_inc = dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize;
        let rtv_base = rtv_heap.GetCPUDescriptorHandleForHeapStart().ptr;
        let rtv_cpu = [
            D3D12_CPU_DESCRIPTOR_HANDLE { ptr: rtv_base },
            D3D12_CPU_DESCRIPTOR_HANDLE { ptr: rtv_base + rtv_inc },
            D3D12_CPU_DESCRIPTOR_HANDLE { ptr: rtv_base + 2 * rtv_inc },
        ];

        // 3. 128x128 R8_UNORM font atlas texture + one-shot UPLOAD staging buffer.
        let tex_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: ATLAS_W as u64,
            Height: ATLAS_H,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let def_hp = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let mut font_tex_opt: Option<ID3D12Resource> = None;
        dev.CreateCommittedResource(
            &def_hp,
            D3D12_HEAP_FLAG_NONE,
            &tex_desc,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut font_tex_opt,
        )
        .ok()?;
        let font_tex = font_tex_opt?;
        if g.debug_enabled {
            let w: Vec<u16> = "OSD_FontAtlas_R8\0".encode_utf16().collect();
            let _ = font_tex.SetName(PCWSTR(w.as_ptr()));
        }
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_resource(dev, &font_tex, crate::vram_ledger::Cat::Diag);
        }

        let mut font_fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut up_bytes = 0u64;
        dev.GetCopyableFootprints(
            &tex_desc,
            0,
            1,
            0,
            Some(&mut font_fp),
            None,
            None,
            Some(&mut up_bytes),
        );
        let font_upload = mem_support::create_buffer_raw(
            dev,
            up_bytes,
            D3D12_HEAP_TYPE_UPLOAD,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        )?;
        let atlas_bytes = build_font_atlas_r8();
        let mut up_ptr: *mut c_void = std::ptr::null_mut();
        font_upload.Map(0, None, Some(&mut up_ptr)).ok()?;
        let row_pitch = font_fp.Footprint.RowPitch as usize;
        let dst_u8 = up_ptr.cast::<u8>();
        for y in 0..(ATLAS_H as usize) {
            std::ptr::copy_nonoverlapping(
                atlas_bytes.as_ptr().add(y * (ATLAS_W as usize)),
                dst_u8.add(y * row_pitch),
                ATLAS_W as usize,
            );
        }
        font_upload.Unmap(0, None);

        let srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8_UNORM,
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
        dev.CreateShaderResourceView(&font_tex, Some(&srv_desc), srv_cpu);

        // 4. Triple-buffered persistently mapped UPLOAD vertex buffers (1 per swapchain slot).
        let vb_bytes = (MAX_VERTS * std::mem::size_of::<OsdVertex>()) as u64;
        let mut vbs: Vec<ID3D12Resource> = Vec::with_capacity(3);
        let mut vb_ptr = [std::ptr::null_mut::<u8>(); 3];
        let mut vb_gpu = [0u64; 3];
        for i in 0..3 {
            let b = mem_support::create_buffer_raw(
                dev,
                vb_bytes,
                D3D12_HEAP_TYPE_UPLOAD,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            )?;
            let mut p: *mut c_void = std::ptr::null_mut();
            b.Map(0, None, Some(&mut p)).ok()?;
            vb_ptr[i] = p.cast::<u8>();
            vb_gpu[i] = b.GetGPUVirtualAddress();
            if crate::vram_ledger::enabled() {
                crate::vram_ledger::track_resource(dev, &b, crate::vram_ledger::Cat::Diag);
            }
            vbs.push(b);
        }
        let vb: [ID3D12Resource; 3] = vbs.try_into().ok()?;

        safety::log_line(&format!(
            "OSD: initialized D3D12 overlay resources (atlas={ATLAS_W}x{ATLAS_H} R8, vb_slot={}KB, rtv_fmt={})",
            vb_bytes / 1024,
            rtv_fmt.0
        ));

        Some(OsdGpuOverlay {
            root_sig,
            pso,
            pso_format: rtv_fmt,
            srv_heap,
            srv_gpu,
            _rtv_heap: rtv_heap,
            rtv_cpu,
            rtv_raw_ptrs: [0; 3],
            font_tex,
            font_upload: Some(font_upload),
            font_fp,
            font_uploaded: false,
            vb,
            vb_ptr,
            vb_gpu,
            slot_gen: [0; 3],
            cached_verts: Vec::with_capacity(1024),
            mesh_gen: 0,
            last_osd_gen: 0,
            last_dims: (0, 0),
            last_fmt: DXGI_FORMAT_UNKNOWN,
            last_refresh: None,
        })
    }
}

/// Invalidates cached back-buffer RTV pointers when swapchain buffers are released.
pub fn invalidate_backbuffer_views() {
    if let Some(ov) = GPU_OVERLAY.lock().as_mut() {
        ov.rtv_raw_ptrs = [0; 3];
    }
}

/// Records the OSD overlay draw onto `backbuffers[idx]`.
///
/// Caller contract (`present.rs`):
/// - `backbuffers[idx]` MUST already be in `D3D12_RESOURCE_STATE_RENDER_TARGET` (layout 2).
/// - Caller transitions `backbuffers[idx]` from `RENDER_TARGET` to `PRESENT` afterwards.
/// - Never called when `!is_visible()`.
pub fn record_draw(
    g: &device::NativeGpu,
    plist: &ID3D12GraphicsCommandList,
    backbuffers: &[ID3D12Resource],
    idx: usize,
    width: u32,
    height: u32,
) {
    if !is_visible() || backbuffers.len() < 3 || idx >= 3 || width == 0 || height == 0 {
        return;
    }
    let bb_desc = unsafe { backbuffers[idx].GetDesc() };
    let rtv_fmt = bb_desc.Format;

    let mut guard = GPU_OVERLAY.lock();
    if guard.is_none() {
        *guard = create_osd_gpu_overlay(g, rtv_fmt);
    }
    let Some(ov) = guard.as_mut() else {
        return;
    };

    // Rebuild PSO if swapchain format ever changed (e.g. SDR <-> HDR).
    if ov.pso_format != rtv_fmt {
        if let Some(new_pso) = create_osd_pso(&g.device, &ov.root_sig, rtv_fmt) {
            ov.pso = new_pso;
            ov.pso_format = rtv_fmt;
        } else {
            return;
        }
    }

    // Refresh RTV descriptors if swapchain buffers changed (initial or after ResizeBuffers).
    let cur_ptrs = [
        backbuffers[0].as_raw() as usize,
        backbuffers[1].as_raw() as usize,
        backbuffers[2].as_raw() as usize,
    ];
    if ov.rtv_raw_ptrs != cur_ptrs {
        for i in 0..3 {
            unsafe {
                g.device
                    .CreateRenderTargetView(&backbuffers[i], None, ov.rtv_cpu[i]);
            }
        }
        ov.rtv_raw_ptrs = cur_ptrs;
    }

    // One-shot font atlas upload on first visible draw (COMMON -> COPY_DEST -> PIXEL_SHADER_RESOURCE).
    if !ov.font_uploaded {
        if let Some(ref up_buf) = ov.font_upload {
            present::push_transition_barrier(
                plist,
                &ov.font_tex,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_DEST,
                0,
                8,
            );
            unsafe {
                let dloc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::ManuallyDrop::new(Some(ov.font_tex.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                let sloc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::ManuallyDrop::new(Some(up_buf.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: ov.font_fp },
                };
                plist.CopyTextureRegion(&dloc, 0, 0, 0, &sloc, None);
                std::mem::ManuallyDrop::drop(&mut { dloc }.pResource);
                std::mem::ManuallyDrop::drop(&mut { sloc }.pResource);
            }
            present::push_transition_barrier(
                plist,
                &ov.font_tex,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                8,
                6,
            );
            ov.font_uploaded = true;
        }
    }

    // Refresh text & CPU vertices at 4 Hz (250 ms) or on resize/format/toggle change.
    let cur_osd_gen = OSD_GEN.load(Ordering::Acquire);
    let now = Instant::now();
    let need_refresh = ov.last_refresh.is_none_or(|t| t.elapsed().as_secs_f64() >= REFRESH_INTERVAL_SEC)
        || ov.last_dims != (width, height)
        || ov.last_fmt != rtv_fmt
        || ov.last_osd_gen != cur_osd_gen;

    if need_refresh {
        let fstats = metrics_window().lock().compute_stats();
        let mut hw = *LATEST_HW.lock();
        if hw.vram_used_gb.is_none() {
            if let Some((u, b)) = read_dxgi_vram_gb() {
                hw.vram_used_gb = Some(u);
                hw.vram_budget_gb = Some(b);
            }
        }
        if hw.ram_used_gb.is_none() {
            if let Some((u, t)) = read_system_ram_gb() {
                hw.ram_used_gb = Some(u);
                hw.ram_total_gb = Some(t);
            }
        }
        let mode = current_mode();
        let upscale_line = if mode == OsdMode::Detailed {
            let (active, rw, rh, scale_pct, rcas_pct) =
                crate::fsr::active_upscaler_osd_info(width, height);
            let s = match active {
                crate::fsr::UpscaleMode::Fsr => {
                    let tag = crate::fsr::detected_upscaler_short_tag();
                    format!(" {tag:<4} {scale_pct:>3}% RCAS {rcas_pct:>3}%  {rw}x{rh}->{width}x{height}")
                }
                crate::fsr::UpscaleMode::Dlss => {
                    let tag = if (rw, rh) == (width, height) { "DLAA" } else { "DLSS" };
                    let preset = match crate::streamline::requested_dlss_preset() {
                        crate::streamline::DlssPreset::Default => String::new(),
                        p => format!("-{}", p.as_str().to_ascii_uppercase()),
                    };
                    format!(" {tag}{preset} {scale_pct:>3}%  {rw}x{rh}->{width}x{height}")
                }
                crate::fsr::UpscaleMode::Xess => {
                    let tag = if (rw, rh) == (width, height) { "XeAA" } else { "XeSS" };
                    format!(" {tag} {scale_pct:>3}%  {rw}x{rh}->{width}x{height}")
                }
                crate::fsr::UpscaleMode::Taa2 => {
                    format!(" TAA2 {scale_pct:>3}%  {rw}x{rh}->{width}x{height}")
                }
            };
            Some(s)
        } else {
            None
        };
        let fg_snap = crate::framegen::osd_snapshot();
        let mut lines = format_osd_lines_with_mode_and_fg(&fstats, &hw, mode, upscale_line, fg_snap);
        if mode == OsdMode::Detailed {
            lines.extend(reflex_osd_line(crate::streamline::active_reflex_mode()));
        }
        let hdr_linear = rtv_fmt == DXGI_FORMAT_R16G16B16A16_FLOAT;
        let (verts, rect) = build_osd_vertices(&lines, width, height, hdr_linear);
        if log_snap_enabled() {
            let joined: Vec<String> = lines.iter().map(OsdLine::full_text).collect();
            let t_anc = present::secs_since_world_anchor().unwrap_or(-1.0);
            safety::log_line(&format!(
                "OSD_SNAP t_anc={t_anc:.2}s res={width}x{height} scale={} rect=({},{})..({},{}) n30s={} | {}",
                rect.scale,
                rect.x0,
                rect.y0,
                rect.x1,
                rect.y1,
                fstats.sample_count_30s,
                joined.join(" ; ")
            ));
        }
        ov.cached_verts = verts;
        ov.mesh_gen = ov.mesh_gen.wrapping_add(1);
        ov.last_osd_gen = cur_osd_gen;
        ov.last_dims = (width, height);
        ov.last_fmt = rtv_fmt;
        ov.last_refresh = Some(now);
    }

    let vcnt = ov.cached_verts.len();
    if vcnt == 0 {
        return;
    }

    // Upload into this swapchain slot's VB only if mesh generation changed.
    if ov.slot_gen[idx] != ov.mesh_gen {
        let copy_bytes = vcnt * std::mem::size_of::<OsdVertex>();
        unsafe {
            std::ptr::copy_nonoverlapping(
                ov.cached_verts.as_ptr().cast::<u8>(),
                ov.vb_ptr[idx],
                copy_bytes,
            );
        }
        ov.slot_gen[idx] = ov.mesh_gen;
    }

    let vbv = D3D12_VERTEX_BUFFER_VIEW {
        BufferLocation: ov.vb_gpu[idx],
        SizeInBytes: (vcnt * std::mem::size_of::<OsdVertex>()) as u32,
        StrideInBytes: std::mem::size_of::<OsdVertex>() as u32,
    };
    let vp = D3D12_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: width as f32,
        Height: height as f32,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    };
    let sc_rect = windows::Win32::Foundation::RECT {
        left: 0,
        top: 0,
        right: width as i32,
        bottom: height as i32,
    };

    unsafe {
        let _ = &ov.vb[idx]; // keep upload resource alive
        plist.SetDescriptorHeaps(&[Some(ov.srv_heap.clone())]);
        plist.SetGraphicsRootSignature(&ov.root_sig);
        plist.SetPipelineState(&ov.pso);
        plist.SetGraphicsRootDescriptorTable(0, ov.srv_gpu);
        plist.OMSetRenderTargets(1, Some(&ov.rtv_cpu[idx]), false, None);
        plist.RSSetViewports(std::slice::from_ref(&vp));
        plist.RSSetScissorRects(std::slice::from_ref(&sc_rect));
        plist.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        plist.IASetVertexBuffers(0, Some(std::slice::from_ref(&vbv)));
        plist.DrawInstanced(vcnt as u32, 1, 0, 0);
    }
}

// =============================================================================
// 6. Unit tests (pure logic: 1% low, >33.3ms, FPS smoothing, formatting, vertices, PDH)
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_hex_parser_accepts_prefixed_and_bare_hex() {
        assert_eq!(parse_hex_vk("0x79"), Some(0x79));
        assert_eq!(parse_hex_vk("0X7A"), Some(0x7A));
        assert_eq!(parse_hex_vk("79"), Some(0x79));
        assert_eq!(parse_hex_vk("7b"), Some(0x7B));
        assert_eq!(parse_hex_vk("0"), None);
        assert_eq!(parse_hex_vk("0x100"), None);
        assert_eq!(parse_hex_vk("not_hex"), None);
    }

    #[test]
    fn window_stats_under_full_window_and_slow_frames() {
        let mut w = OsdMetricsWindow::new();
        // Empty window
        let s0 = w.compute_stats();
        assert_eq!(s0.sample_count_30s, 0);
        assert!(s0.fps_05s.is_none());
        assert!(s0.low1_ms_30s.is_none());
        assert_eq!(s0.gt_33_3_count_30s, 0);

        // Under 30s (10 frames, k = ceil(0.1) = 1 -> slowest single frame)
        let durs = [14.0, 15.0, 16.0, 14.5, 40.0, 15.5, 14.0, 15.0, 35.0, 14.0];
        let mut t = 10.0;
        for &d in &durs {
            t += d / 1000.0;
            w.push_frame(t, d);
        }
        let s = w.compute_stats();
        assert_eq!(s.sample_count_30s, 10);
        assert_eq!(s.gt_33_3_count_30s, 2); // 40.0 and 35.0
        assert!((s.low1_ms_30s.unwrap() - 40.0).abs() < 1e-9);
        let exp_avg: f64 = durs.iter().sum::<f64>() / 10.0;
        assert!((s.avg_frame_ms_05s.unwrap() - exp_avg).abs() < 1e-9);
        assert!((s.fps_05s.unwrap() - 1000.0 / exp_avg).abs() < 1e-6);
    }

    #[test]
    fn window_stats_all_slow_frames() {
        let mut w = OsdMetricsWindow::new();
        let mut t = 0.0;
        for i in 0..200 {
            let d = 50.0 + (i as f64) * 0.1; // all > 33.3 ms
            t += d / 1000.0;
            w.push_frame(t, d);
        }
        let s = w.compute_stats();
        assert_eq!(s.sample_count_30s, 200);
        assert_eq!(s.gt_33_3_count_30s, 200);
        // Top 1% of 200 = 2 slowest frames: 69.8 and 69.9 -> mean 69.85
        assert!((s.low1_ms_30s.unwrap() - 69.85).abs() < 1e-6);
    }

    #[test]
    fn window_stats_rolls_off_frames_older_than_30s() {
        let mut w = OsdMetricsWindow::new();
        // Inject 5 very slow frames at t = 1.0..1.5s
        for i in 0..5 {
            w.push_frame(1.0 + (i as f64) * 0.1, 80.0);
        }
        // Now push 1000 fast 10ms frames from t = 25.0s..35.0s (t > 31.5 evicts the 80ms spikes)
        let mut t = 25.0;
        for _ in 0..1000 {
            t += 0.01;
            w.push_frame(t, 10.0);
        }
        let s = w.compute_stats();
        assert_eq!(s.sample_count_30s, 1000);
        assert_eq!(s.gt_33_3_count_30s, 0);
        assert!((s.low1_ms_30s.unwrap() - 10.0).abs() < 1e-9);
        assert!((s.avg_frame_ms_05s.unwrap() - 10.0).abs() < 1e-9);
        assert!((s.fps_05s.unwrap() - 100.0).abs() < 1e-6);
    }

    #[test]
    fn window_stats_fps_smoothing_only_uses_recent_half_second() {
        let mut w = OsdMetricsWindow::new();
        // Old 20ms frames at t=1.0..2.0s
        for i in 0..50 {
            w.push_frame(1.0 + (i as f64) * 0.02, 20.0);
        }
        // Recent 10ms frames at t=4.5..5.0s
        for i in 0..50 {
            w.push_frame(4.51 + (i as f64) * 0.01, 10.0);
        }
        let s = w.compute_stats();
        // 0.5s window has only the 10ms frames -> 100 fps
        assert!((s.avg_frame_ms_05s.unwrap() - 10.0).abs() < 1e-9);
        assert!((s.fps_05s.unwrap() - 100.0).abs() < 1e-6);
        // 30s window still has the 20ms frames -> 1% low = 20.0ms
        assert!((s.low1_ms_30s.unwrap() - 20.0).abs() < 1e-9);
    }

    #[test]
    fn formatting_alignment_and_optional_amd_line() {
        let fs = FrameWindowStats {
            sample_count_30s: 1800,
            avg_frame_ms_05s: Some(14.0),
            fps_05s: Some(71.4),
            low1_ms_30s: Some(29.0),
            gt_33_3_count_30s: 2,
            gpu_busy_ms_05s: Some(13.9),
        };
        let hw_core = HardwareTelemetry {
            gpu_util_pct: Some(98.2),
            vram_used_gb: Some(10.9),
            vram_budget_gb: Some(15.6),
            cpu_util_pct: Some(42.0),
            ram_used_gb: Some(21.3),
            ram_total_gb: Some(31.8),
            amd_temp_c: None,
            amd_clk_mhz: None,
            amd_pwr_w: None,
        };
        let core_lines = format_osd_lines(&fs, &hw_core);
        assert_eq!(core_lines.len(), 5);
        assert_eq!(core_lines[0].full_text(), "FPS     71  frame  14.0 ms");
        assert_eq!(core_lines[1].full_text(), "1% low  29.0 ms  >33.3ms   2");
        assert_eq!(core_lines[2].full_text(), "GPU    98%  busy   13.9 ms");
        assert_eq!(core_lines[3].full_text(), "VRAM   10.9/15.6 GB");
        assert_eq!(core_lines[4].full_text(), "CPU    42%  RAM 21.3/31.8 GB");
        // All label columns aligned to 6 chars.
        assert!(core_lines.iter().all(|l| l.label.len() == 6));

        let mut hw_amd = hw_core;
        hw_amd.amd_temp_c = Some(61);
        hw_amd.amd_clk_mhz = Some(2712);
        hw_amd.amd_pwr_w = Some(240);
        let amd_lines = format_osd_lines(&fs, &hw_amd);
        assert_eq!(amd_lines.len(), 6);
        assert_eq!(
            amd_lines[5].full_text(),
            "GPU    temp 61C  clk 2712MHz  pwr 240W"
        );

        let compact = format_osd_lines_with_mode(&fs, &hw_amd, OsdMode::Compact, None);
        assert_eq!(compact.len(), 2);
        assert_eq!(compact[0].full_text(), "FPS     71  frame  14.0 ms");
        assert_eq!(compact[1].full_text(), "1% low  29.0 ms  >33.3ms   2");

        let detailed = format_osd_lines_with_mode(
            &fs,
            &hw_core,
            OsdMode::Detailed,
            Some(" FSR3  67% RCAS  50%  1706x960->2560x1440".into()),
        );
        assert_eq!(detailed.len(), 6);
        assert_eq!(
            detailed[5].full_text(),
            "UPSC   FSR3  67% RCAS  50%  1706x960->2560x1440"
        );

        // Dual-metric OSD when Frame Generation is active (NEVER display-only FPS!).
        let fg_on = crate::framegen::FrameGenOsdSnapshot {
            active: true,
            dlssg_shown: 0,
            dlssg_shown_avg: 0.0,
            dlssg_status: 0,
            display_fps_05s: Some(141.0),
            generated_frames: 320,
            last_dispatch_ms: 0.7,
            last_pacing_err_ms: 0.3,
            ver_major: 0,
            ..Default::default()
        };
        let fg_compact = format_osd_lines_with_mode_and_fg(&fs, &hw_core, OsdMode::Compact, None, fg_on);
        assert_eq!(fg_compact.len(), 2);
        assert_eq!(fg_compact[0].full_text(), "FPS   Nat  71 (14.0ms) -> Disp 141 [FG x2]");
        assert_eq!(fg_compact[1].full_text(), "1% low  29.0 ms  >33.3ms   2");

        let fg_det = format_osd_lines_with_mode_and_fg(
            &fs,
            &hw_core,
            OsdMode::Detailed,
            Some(" FSR3  67% RCAS  50%  1706x960->2560x1440".into()),
            fg_on,
        );
        assert_eq!(fg_det.len(), 7);
        assert_eq!(fg_det[0].full_text(), "FPS   Nat  71 (14.0ms) -> Disp 141 [FG x2]");
        assert_eq!(fg_det[5].full_text(), "UPSC   FSR3  67% RCAS  50%  1706x960->2560x1440 | FG x2");
        assert_eq!(fg_det[6].full_text(), "FG     gen=320 disp 0.7ms pace_err 0.3ms");

        // DLSS Frame Generation + Reflex OSD formatting
        let dlssg = crate::framegen::FrameGenOsdSnapshot {
            active: true,
            dlssg_shown: 3,
            dlssg_shown_avg: 2.98,
            display_fps_05s: Some(125.4),
            generated_frames: 1234,
            ..Default::default()
        };
        let line = |fg, i: usize| {
            let l = format_osd_lines_with_mode_and_fg(
                &fs,
                &hw_core,
                OsdMode::Detailed,
                Some(" DLSS  75%".into()),
                fg,
            );
            l[i].full_text()
        };
        assert_eq!(line(dlssg, 0), "FPS   Nat  71 (14.0ms) -> Disp 125 [DLSSG x3]");
        assert_eq!(line(dlssg, 5), "UPSC   DLSS  75% | DLSSG x3");
        assert_eq!(line(dlssg, 6), "FG     gen=1234 shown/frame 2.98 status OK");
        let bad = crate::framegen::FrameGenOsdSnapshot {
            dlssg_shown_avg: 0.0,
            dlssg_status: 2,
            ..dlssg
        };
        assert_eq!(line(bad, 6), "FG     gen=1234 shown/frame -- status ERR 0x2");

        use crate::streamline::ReflexMode;
        assert_eq!(reflex_osd_line(ReflexMode::Off), None);
        assert_eq!(reflex_osd_line(ReflexMode::On).unwrap().full_text(), "REFLEX On");
        assert_eq!(reflex_osd_line(ReflexMode::Boost).unwrap().full_text(), "REFLEX On+Boost");

        // Auto-detected FSR 4 + ML FG4 badge formatting
        let fg4_on = crate::framegen::FrameGenOsdSnapshot {
            ver_major: 4,
            ..fg_on
        };
        let fg4_det = format_osd_lines_with_mode_and_fg(
            &fs,
            &hw_core,
            OsdMode::Detailed,
            Some(" FSR4  67% RCAS  50%  1706x960->2560x1440".into()),
            fg4_on,
        );
        assert_eq!(fg4_det[0].full_text(), "FPS   Nat  71 (14.0ms) -> Disp 141 [FG4 x2]");
        assert_eq!(fg4_det[5].full_text(), "UPSC   FSR4  67% RCAS  50%  1706x960->2560x1440 | FG4 x2");

        // Auto-detected FSR 3 + FG3 badge formatting
        let fg3_on = crate::framegen::FrameGenOsdSnapshot {
            ver_major: 3,
            ..fg_on
        };
        let fg3_det = format_osd_lines_with_mode_and_fg(
            &fs,
            &hw_core,
            OsdMode::Detailed,
            Some(" FSR3  67% RCAS  50%  1706x960->2560x1440".into()),
            fg3_on,
        );
        assert_eq!(fg3_det[0].full_text(), "FPS   Nat  71 (14.0ms) -> Disp 141 [FG3 x2]");
        assert_eq!(fg3_det[5].full_text(), "UPSC   FSR3  67% RCAS  50%  1706x960->2560x1440 | FG3 x2");
    }

    #[test]
    fn vertex_generation_1x_and_2x_stays_in_top_right_bounds() {
        let lines = format_osd_lines(
            &FrameWindowStats {
                sample_count_30s: 600,
                avg_frame_ms_05s: Some(14.0),
                fps_05s: Some(71.0),
                low1_ms_30s: Some(29.0),
                gt_33_3_count_30s: 2,
                gpu_busy_ms_05s: Some(13.9),
            },
            &HardwareTelemetry {
                gpu_util_pct: Some(98.0),
                vram_used_gb: Some(10.9),
                vram_budget_gb: Some(15.6),
                cpu_util_pct: Some(42.0),
                ram_used_gb: Some(21.3),
                ram_total_gb: Some(31.8),
                amd_temp_c: Some(61),
                amd_clk_mhz: Some(2712),
                amd_pwr_w: Some(240),
            },
        );

        // 1080p -> 1x scale
        let (v1080, r1080) = build_osd_vertices(&lines, 1920, 1080, false);
        assert_eq!(r1080.scale, 1);
        assert_eq!(r1080.x1, 1920 - OSD_MARGIN_PX);
        assert_eq!(r1080.y0, OSD_MARGIN_PX);
        assert!(r1080.x0 > 1920 / 2 && r1080.y1 < 1080 / 2);
        assert!(!v1080.is_empty() && v1080.len() % 6 == 0);
        for v in &v1080 {
            assert!(v.pos[0] >= -1.0 && v.pos[0] <= 1.0);
            assert!(v.pos[1] >= -1.0 && v.pos[1] <= 1.0);
            assert!(v.uv[0] >= 0.0 && v.uv[0] <= 1.0);
            assert!(v.uv[1] >= 0.0 && v.uv[1] <= 1.0);
        }

        // 1440p -> 2x scale
        let (v1440, r1440) = build_osd_vertices(&lines, 2560, 1440, false);
        assert_eq!(r1440.scale, 2);
        assert_eq!(r1440.x1, 2560 - OSD_MARGIN_PX);
        assert_eq!(r1440.y0, OSD_MARGIN_PX);
        assert_eq!((r1440.x1 - r1440.x0), 2 * (r1080.x1 - r1080.x0));
        assert_eq!((r1440.y1 - r1440.y0), 2 * (r1080.y1 - r1080.y0));
        assert_eq!(v1440.len(), v1080.len());

        // HDR linear FP16 color scaling
        let (vhdr, _) = build_osd_vertices(&lines, 2560, 1440, true);
        assert!(vhdr[6 + 6].color[0] > 1.5); // foreground text boosted to linear HDR
    }

    #[test]
    fn pdh_gpu_aggregation_matches_luid_and_falls_back_to_pid() {
        let items = [
            ("pid_100_luid_0x00000000_0x00012345_phys_0_eng_0_engtype_3D", 82.5),
            ("pid_200_luid_0x00000000_0x00012345_phys_0_eng_0_engtype_3D", 5.0),
            ("pid_100_luid_0x00000000_0x00012345_phys_0_eng_1_engtype_Compute", 40.0),
            ("pid_300_luid_0x00000000_0x00099999_phys_0_eng_0_engtype_3D", 99.0),
        ];
        let u = aggregate_pdh_gpu_utilization(&items, "luid_0x00000000_0x00012345_", "pid_100_");
        assert!((u.unwrap() - 87.5).abs() < 1e-6);

        // Fallback to PID when LUID not present
        let u_fb = aggregate_pdh_gpu_utilization(&items, "luid_0x00000000_0xdeadbeef_", "pid_100_");
        assert!((u_fb.unwrap() - 82.5).abs() < 1e-6);

        // HAGS AMD fallback combines PDH + ADL2 ACT_GFX
        assert_eq!(combine_gpu_util_pct(Some(3.0), Some(99)), Some(99.0));
        assert_eq!(combine_gpu_util_pct(Some(98.0), None), Some(98.0));
        assert_eq!(combine_gpu_util_pct(None, Some(95)), Some(95.0));
        assert_eq!(combine_gpu_util_pct(None, None), None);
    }

    #[test]
    fn cpu_pct_and_gb_conversion_are_exact() {
        // kernel includes idle: d_kern=100, d_idle=60, d_user=100 => total=200, busy=140 => 70%
        let pct = compute_cpu_pct((1000, 2000, 3000), (1060, 2100, 3100)).unwrap();
        assert!((pct - 70.0).abs() < 1e-9);
        assert!((bytes_to_gb(10 * 1024 * 1024 * 1024) - 10.0).abs() < 1e-9);
    }

    #[test]
    fn font_atlas_has_solid_cell_zero_and_nonempty_ascii() {
        let img = build_font_atlas_r8();
        assert_eq!(img.len(), (ATLAS_W * ATLAS_H) as usize);
        // Cell 0 top-left is solid 0xFF
        assert_eq!(img[0], 0xFF);
        assert_eq!(img[(15 * ATLAS_W + 7) as usize], 0xFF);
        // Cell 1 (' ') is blank 0x00
        assert_eq!(img[8], 0x00);
        // Cell for '0' (0x30 - 0x20 + 1 = 17 => row 1, col 1) has lit pixels
        let mut lit = 0usize;
        for r in 0..16usize {
            for c in 0..8usize {
                if img[(16 + r) * (ATLAS_W as usize) + 8 + c] != 0 {
                    lit += 1;
                }
            }
        }
        assert!(lit > 20);
    }
}
