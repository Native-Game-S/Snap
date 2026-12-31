//! Default-OFF Diagnostic Teleport & World-Coordinate Sampler (`GTA6_TELEPORT`, `GTA6_PRINT_POS`).
//!
//! Strictly opt-in via environment variables:
//!   - `GTA6_TELEPORT=<preset_name>` (reads `tools/routes/teleport_presets.tsv`, or `GTA6_TELEPORT_CONFIG`)
//!   - `GTA6_PRINT_POS=1` (logs local player flat world coordinates, camera orientation/FOV, clock, and weather)
//!
//! When neither variable is set, `pc_input::gta6_pc_pad_poll_state` caches `DIAG_TP_FLAG = 1`
//! and never calls into this module (zero calls, zero allocations, zero threads on default path).
//!
//! Runs exclusively on RAGE's main `CGameSkeleton::Update(2)` thread (`0x01e09dfd -> ioPad::PollSlots`),
//! driving Rockstar's own `CWarpManager::SetWarp` (`0x01c0f870`), `CNewLoadScene`, `camInterface`,
//! `CClock`, and `g_weather` subsystems directly with zero hooks, zero VEH, and zero EXE patch changes.

use parking_lot::Mutex;
use std::cell::UnsafeCell;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

use crate::pc_input::{PcGamepadState, native_anchor_elapsed_ms};
use crate::pc_log;
use crate::pc_storage;

// Verified RAGE v1.0.2.1 RVAs (relative to `gta6pc.exe` module base):
const RVA_LOCAL_PLAYER_PED_PTR: usize = 0x0ab5_6e38;
const RVA_IS_PLAYER_SWITCH_ACTIVE: usize = 0x051e_d070;
const RVA_UNPACK_WORLD_POS: usize = 0x04dc_3790;
const RVA_WARP_DESC_CTOR: usize = 0x01ab_46f0;
const RVA_WARP_MGR_SET_WARP: usize = 0x01c0_f870;
const RVA_WARP_MGR_GET_STATE: usize = 0x04f8_62e0;
const RVA_LOAD_SCENE_ACTIVE_BYTE: usize = 0x09dd_7d4d;

const RVA_CAM_GET_RENDERED_FRAME: usize = 0x0520_bd90;
const RVA_CAM_CACHED_FOV_F32: usize = 0x0a02_cf88;
const RVA_CAM_GET_GAMEPLAY_HP: usize = 0x0422_d1b0;
const RVA_CAM_SET_GAMEPLAY_HP: usize = 0x0422_ccb0;

const RVA_CLOCK_HOURS_U32: usize = 0x0ab5_cdd0;
const RVA_CLOCK_MINUTES_U32: usize = 0x0ab5_cdd4;
const RVA_CLOCK_SECONDS_U32: usize = 0x0ab5_cdd8;
const RVA_CLOCK_PAUSED_U8: usize = 0x0800_4560;

const RVA_WEATHER_TYPES_CNT_U32: usize = 0x0ab4_5eb4;
const RVA_WEATHER_TYPES_PTR: usize = 0x0ab4_5eb8;
const RVA_WEATHER_PREV_IDX_I32: usize = 0x0ab4_6190;
const RVA_WEATHER_NEXT_IDX_I32: usize = 0x0ab4_6194;
const RVA_WEATHER_INTERP_F32: usize = 0x0ab4_6198;
const RVA_WEATHER_FORCE_IDX_I32: usize = 0x0ab4_61cc;
const RVA_WEATHER_FORCE_TYPE_NOW: usize = 0x0237_1e60;
const RVA_RAIN_OVERRIDE_F32: usize = 0x09e6_ffd0;

// Streaming settle thresholds (`一.2`):
// Require engine warp (`CWarpManager::GetState() == 0`) & `CNewLoadScene` (`g_LoadScene == 0`) idle
// AND 4 consecutive 0.50s intervals (2.0s continuous, after >=1.0s post-placement) with
// `ds_disk_inflight <= 2`, `ds_disk_reqs_per_sec <= 2000.0`, and `ds_disk_mib_per_sec <= 68.0`
// (separates active world/HD-mip streaming bursts of 110-350 MiB/s, 3500-7500 reqs/s & inflight=4..8
// from steady-state ambient 4-stream Bink TV/billboard/audio reads of 0-60 MiB/s & inflight=0..2).
const SETTLE_POLL_SEC: f64 = 0.50;
const SETTLE_MIN_POST_WARP_SEC: f64 = 1.0;
const SETTLE_QUIET_STREAK_NEEDED: u32 = 4; // 4 * 0.50s = 2.0s continuous settled streaming
const SETTLE_MAX_INFLIGHT: u64 = 2;
const SETTLE_MAX_REQS_PER_SEC: f64 = 2000.0;
const SETTLE_MAX_MIB_PER_SEC: f64 = 68.0;
const SETTLE_SAFETY_MAX_WAIT_SEC: f64 = 25.0;

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct WarpDesc {
    bytes: [u8; 0x80],
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Default)]
struct AlignedVec4([f32; 4]);

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct AlignedMat34([f32; 16]);

#[derive(Clone, Debug)]
struct TeleportPreset {
    name: String,
    x: f32,
    y: f32,
    z: f32,
    heading_deg: f32,
    ped_heading_deg: f32,
    pitch_deg: f32,
    fov_deg: f32,
    time_hm: Option<(u32, u32)>,
    time_raw: String,
    weather_idx: Option<i32>,
    weather_raw: String,
    snap_to_ground: u8,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct WorldSnapshot {
    pub ped_x: f32,
    pub ped_y: f32,
    pub ped_z: f32,
    pub ped_heading_deg: f32,
    pub cam_x: f32,
    pub cam_y: f32,
    pub cam_z: f32,
    pub cam_heading_deg: f32,
    pub cam_pitch_deg: f32,
    pub cam_fov_deg: f32,
    pub dir_heading_deg: f32,
    pub dir_pitch_deg: f32,
    pub clock_h: u32,
    pub clock_m: u32,
    pub clock_s: u32,
    pub clock_paused: u8,
    pub weather_prev: i32,
    pub weather_next: i32,
    pub weather_interp: f32,
    pub weather_hash: u32,
    pub warp_state: u8,
    pub load_scene_active: u8,
    pub switch_active: u8,
    pub gp_cam_active: u8,
    pub in_vehicle: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UserMarkWorldC {
    valid: u8,
    clock_paused: u8,
    warp_state: u8,
    load_scene_active: u8,
    switch_active: u8,
    gp_cam_active: u8,
    _pad: [u8; 2],
    ped_x: f32,
    ped_y: f32,
    ped_z: f32,
    ped_heading_deg: f32,
    cam_x: f32,
    cam_y: f32,
    cam_z: f32,
    cam_heading_deg: f32,
    cam_pitch_deg: f32,
    cam_fov_deg: f32,
    dir_heading_deg: f32,
    dir_pitch_deg: f32,
    clock_h: u32,
    clock_m: u32,
    clock_s: u32,
    weather_prev: i32,
    weather_next: i32,
    weather_interp: f32,
    weather_hash: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TpPhase {
    Disabled,
    WaitWorldReady,
    WaitEngineWarpDone,
    WaitStreamingSettle,
    Settled,
    Failed,
}

struct DiagTpController {
    print_pos: bool,
    spawn_logged: bool,
    last_print_t: Option<Instant>,
    preset: Option<TeleportPreset>,
    seq_queue: std::collections::VecDeque<TeleportPreset>,
    phase: TpPhase,
    issue_attempts: u32,
    frames_since_issue: u32,
    afk_reset_frames: u8,
    warp_done_at: Option<Instant>,
    warp_issued_at: Option<Instant>,
    last_ds_sample: Option<(Instant, u64, u64)>,
    quiet_streak: u32,
    settled_at: Option<Instant>,
    weather_switch: Option<(f64, i32)>,
}

static CTRL: OnceLock<Mutex<DiagTpController>> = OnceLock::new();
static TELEPORT_SETTLED: AtomicBool = AtomicBool::new(false);

/// Lock-free seqlock-protected snapshot of the most recent teleport / load preset so BlackBox
/// crash capture can read it safely at crash time with ZERO per-frame cost (updated ONLY on
/// discrete teleport phase transitions: Init / Issued / PlacementDone / Settled / Failed).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BlackboxTeleportState {
    pub has_teleport: u8,
    pub phase: u8, // 0=none, 1=wait_world_ready, 2=warping, 3=settling, 4=settled, 5=failed
    pub _pad: [u8; 2],
    pub preset_len: u32,
    pub target_x: f32,
    pub target_y: f32,
    pub target_z: f32,
    pub issued_age_ms: i64,  // -1 if not yet issued
    pub settled_age_ms: i64, // -1 if not yet settled
    pub preset_name: [u8; 64],
}

impl Default for BlackboxTeleportState {
    fn default() -> Self {
        Self {
            has_teleport: 0,
            phase: 0,
            _pad: [0; 2],
            preset_len: 0,
            target_x: 0.0,
            target_y: 0.0,
            target_z: 0.0,
            issued_age_ms: -1,
            settled_age_ms: -1,
            preset_name: [0; 64],
        }
    }
}

struct BbTpSlot {
    seq: AtomicU64,
    has_tp: bool,
    phase: u8,
    target: [f32; 3],
    issued_at_ms: i64,  // relative to TP_EPOCH_T0 (-1 if none)
    settled_at_ms: i64, // relative to TP_EPOCH_T0 (-1 if none)
    name_len: u32,
    name: [u8; 64],
}

struct BbTpCell(UnsafeCell<BbTpSlot>);
unsafe impl Sync for BbTpCell {}

static TP_EPOCH_T0: OnceLock<Instant> = OnceLock::new();
static BB_TP_STATE: BbTpCell = BbTpCell(UnsafeCell::new(BbTpSlot {
    seq: AtomicU64::new(0),
    has_tp: false,
    phase: 0,
    target: [0.0; 3],
    issued_at_ms: -1,
    settled_at_ms: -1,
    name_len: 0,
    name: [0; 64],
}));

#[inline]
fn tp_now_ms() -> i64 {
    TP_EPOCH_T0.get_or_init(Instant::now).elapsed().as_millis() as i64
}

fn bb_record_tp_transition(
    p: &TeleportPreset,
    phase: u8,
    mark_issued: bool,
    mark_settled: bool,
    clear_times: bool,
) {
    let now = tp_now_ms();
    unsafe {
        let slot = &mut *BB_TP_STATE.0.get();
        let s = slot.seq.load(Ordering::Relaxed);
        let odd = s.wrapping_add(1) | 1;
        slot.seq.store(odd, Ordering::Release);
        slot.has_tp = true;
        slot.phase = phase;
        slot.target = [p.x, p.y, p.z];
        if clear_times {
            slot.issued_at_ms = -1;
            slot.settled_at_ms = -1;
        }
        if mark_issued {
            slot.issued_at_ms = now;
            slot.settled_at_ms = -1;
        }
        if mark_settled {
            slot.settled_at_ms = now;
        }
        let nb = p.name.as_bytes();
        let n = nb.len().min(64);
        slot.name[..n].copy_from_slice(&nb[..n]);
        slot.name_len = n as u32;
        slot.seq.store(odd.wrapping_add(1), Ordering::Release);
    }
}

/// Read-only crash-time getter invoked by `gta6_native.dll` BlackBox (`GetProcAddress`).
/// Lock-free seqlock read: never blocks, never allocates.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_blackbox_teleport_state(out: *mut BlackboxTeleportState) -> u32 {
    if out.is_null() {
        return 0;
    }
    let now = TP_EPOCH_T0.get().map_or(0i64, |t0| t0.elapsed().as_millis() as i64);
    unsafe {
        let slot = &*BB_TP_STATE.0.get();
        for _ in 0..8 {
            let s1 = slot.seq.load(Ordering::Acquire);
            if (s1 & 1) != 0 {
                std::hint::spin_loop();
                continue;
            }
            let has_tp = slot.has_tp;
            let phase = slot.phase;
            let target = slot.target;
            let issued_at = slot.issued_at_ms;
            let settled_at = slot.settled_at_ms;
            let nlen = slot.name_len.min(64);
            let mut name = [0u8; 64];
            name[..nlen as usize].copy_from_slice(&slot.name[..nlen as usize]);
            let s2 = slot.seq.load(Ordering::Acquire);
            if s1 == s2 {
                *out = BlackboxTeleportState {
                    has_teleport: u8::from(has_tp),
                    phase,
                    _pad: [0; 2],
                    preset_len: nlen,
                    target_x: target[0],
                    target_y: target[1],
                    target_z: target[2],
                    issued_age_ms: if issued_at >= 0 {
                        now.saturating_sub(issued_at)
                    } else {
                        -1
                    },
                    settled_age_ms: if settled_at >= 0 {
                        now.saturating_sub(settled_at)
                    } else {
                        -1
                    },
                    preset_name: name,
                };
                return 1;
            }
        }
    }
    0
}

pub(crate) fn is_teleport_settled() -> bool {
    TELEPORT_SETTLED.load(Ordering::Acquire)
}

#[inline]
fn exe_base() -> usize {
    unsafe { GetModuleHandleW(std::ptr::null()) as usize }
}

#[inline]
fn deg_to_rad_wrapped(deg: f32) -> f32 {
    let mut d = deg % 360.0;
    if d > 180.0 {
        d -= 360.0;
    } else if d <= -180.0 {
        d += 360.0;
    }
    d.to_radians()
}

fn notify_native_teleport_settled() {
    type FnNotify = extern "C" fn();
    static FN: OnceLock<Option<FnNotify>> = OnceLock::new();
    let f_opt = *FN.get_or_init(|| unsafe {
        let mut name_w: Vec<u16> = "snap_native.dll\0".encode_utf16().collect();
        let h = GetModuleHandleW(name_w.as_mut_ptr());
        if h.is_null() {
            return None;
        }
        GetProcAddress(h, b"gta6_native_notify_teleport_settled\0".as_ptr())
            .map(|p| std::mem::transmute::<_, FnNotify>(p))
    });
    if let Some(f) = f_opt {
        f();
    }
}

fn publish_native_user_mark_world(s: &WorldSnapshot) {
    type FnPub = unsafe extern "C" fn(*const UserMarkWorldC);
    static FN: OnceLock<Option<FnPub>> = OnceLock::new();
    let f_opt = *FN.get_or_init(|| unsafe {
        let mut name_w: Vec<u16> = "snap_native.dll\0".encode_utf16().collect();
        let h = GetModuleHandleW(name_w.as_mut_ptr());
        if h.is_null() {
            return None;
        }
        GetProcAddress(h, b"gta6_native_mark_publish_world\0".as_ptr())
            .map(|p| std::mem::transmute::<_, FnPub>(p))
    });
    if let Some(f) = f_opt {
        let c = UserMarkWorldC {
            valid: 1,
            clock_paused: s.clock_paused,
            warp_state: s.warp_state,
            load_scene_active: s.load_scene_active,
            switch_active: s.switch_active,
            gp_cam_active: s.gp_cam_active,
            _pad: [0; 2],
            ped_x: s.ped_x,
            ped_y: s.ped_y,
            ped_z: s.ped_z,
            ped_heading_deg: s.ped_heading_deg,
            cam_x: s.cam_x,
            cam_y: s.cam_y,
            cam_z: s.cam_z,
            cam_heading_deg: s.cam_heading_deg,
            cam_pitch_deg: s.cam_pitch_deg,
            cam_fov_deg: s.cam_fov_deg,
            dir_heading_deg: s.dir_heading_deg,
            dir_pitch_deg: s.dir_pitch_deg,
            clock_h: s.clock_h,
            clock_m: s.clock_m,
            clock_s: s.clock_s,
            weather_prev: s.weather_prev,
            weather_next: s.weather_next,
            weather_interp: s.weather_interp,
            weather_hash: s.weather_hash,
        };
        unsafe { f(&c) };
    }
}

pub(crate) fn notify_native_teleport_settled_pub() {
    notify_native_teleport_settled();
}

pub(crate) fn is_teleport_configured() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_TELEPORT")
            .ok()
            .is_some_and(|s| !s.trim().is_empty() && s.trim() != "0")
    })
}

pub(crate) fn configured_teleport_name() -> Option<String> {
    std::env::var("GTA6_TELEPORT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s != "0")
}

pub(crate) fn read_world_snapshot_pub() -> Option<WorldSnapshot> {
    let base = exe_base();
    if base == 0 {
        return None;
    }
    unsafe { read_world_snapshot(base) }
}

pub(crate) fn apply_exact_clock_weather_cam_pub(
    clock: Option<(u32, u32, u32, u8)>,
    weather: Option<(i32, i32, f32)>,
    cam_hp_deg: Option<(f32, f32)>,
) {
    let base = exe_base();
    if base == 0 {
        return;
    }
    unsafe {
        if let Some((h, m, s, paused)) = clock {
            *((base + RVA_CLOCK_HOURS_U32) as *mut u32) = h;
            *((base + RVA_CLOCK_MINUTES_U32) as *mut u32) = m;
            *((base + RVA_CLOCK_SECONDS_U32) as *mut u32) = s;
            *((base + RVA_CLOCK_PAUSED_U8) as *mut u8) = paused;
        }
        if let Some((wp, wn, wi)) = weather {
            *((base + RVA_WEATHER_PREV_IDX_I32) as *mut i32) = wp;
            *((base + RVA_WEATHER_NEXT_IDX_I32) as *mut i32) = wn;
            *((base + RVA_WEATHER_INTERP_F32) as *mut f32) = wi;
        }
        if let Some((ch, cp)) = cam_hp_deg {
            apply_gameplay_camera_angles(base, ch, cp);
        }
    }
}

fn default_presets_path() -> PathBuf {
    if let Ok(p) = std::env::var("GTA6_TELEPORT_CONFIG") {
        let t = p.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    let assets = crate::pc_platform::assets_dir();
    if let Some(repo) = assets.parent() {
        let cand = repo.join("tools").join("routes").join("teleport_presets.tsv");
        if cand.is_file() {
            return cand;
        }
    }
    PathBuf::from(r"tools\routes\teleport_presets.tsv")
}

fn parse_time_hm(raw: &str) -> Option<(u32, u32)> {
    let s = raw.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("keep") || s == "-" {
        return None;
    }
    let (hs, ms) = s.split_once(':')?;
    let h = hs.trim().parse::<u32>().ok()?;
    let m = ms.trim().parse::<u32>().ok()?;
    (h < 24 && m < 60).then_some((h, m))
}

fn parse_weather_idx(raw: &str) -> Option<i32> {
    let s = raw.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("keep") || s == "-" {
        return None;
    }
    s.parse::<i32>().ok().filter(|&v| (0..128).contains(&v))
}

fn load_preset(target_name: &str) -> Result<TeleportPreset, String> {
    if let Some(rest) = target_name.strip_prefix("@raw:") {
        // Format: @raw:name:x:y:z:heading_deg:pitch_deg[:snap[:time[:weather[:ped_heading_deg]]]]
        let cols: Vec<&str> = rest.split(':').collect();
        if cols.len() < 6 {
            return Err(format!("invalid @raw teleport spec: {target_name}"));
        }
        let name = cols[0].trim().to_string();
        let x = cols[1].parse::<f32>().map_err(|e| e.to_string())?;
        let y = cols[2].parse::<f32>().map_err(|e| e.to_string())?;
        let z = cols[3].parse::<f32>().map_err(|e| e.to_string())?;
        let heading_deg = cols[4].parse::<f32>().map_err(|e| e.to_string())?;
        let pitch_deg = cols[5].parse::<f32>().map_err(|e| e.to_string())?;
        let snap_to_ground = cols
            .get(6)
            .and_then(|s| s.parse::<u8>().ok())
            .unwrap_or(0);
        // Note: time uses HH_MM in @raw (since ':' splits fields) or HH:MM in .tsv
        let time_raw = cols
            .get(7)
            .copied()
            .unwrap_or("keep")
            .replace('_', ":");
        let weather_raw = cols.get(8).copied().unwrap_or("keep").to_string();
        let ped_heading_deg = cols
            .get(9)
            .and_then(|s| s.parse::<f32>().ok())
            .unwrap_or(heading_deg);
        return Ok(TeleportPreset {
            name,
            x,
            y,
            z,
            heading_deg,
            ped_heading_deg,
            pitch_deg,
            fov_deg: 50.0,
            time_hm: parse_time_hm(&time_raw),
            time_raw,
            weather_idx: parse_weather_idx(&weather_raw),
            weather_raw,
            snap_to_ground,
        });
    }

    let path = default_presets_path();
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    for (lineno, line) in text.lines().enumerate() {
        let clean = line.split('#').next().unwrap_or("").trim();
        if clean.is_empty() {
            continue;
        }
        let cols: Vec<&str> = clean.split_whitespace().collect();
        if cols.first().is_some_and(|h| h.eq_ignore_ascii_case("name")) {
            continue;
        }
        if cols.len() < 9 {
            return Err(format!(
                "{}:{} expected >=9 columns (name x y z heading pitch fov time weather [snap]), got {}",
                path.display(),
                lineno + 1,
                cols.len()
            ));
        }
        if cols[0] == target_name {
            let x = cols[1].parse::<f32>().map_err(|e| e.to_string())?;
            let y = cols[2].parse::<f32>().map_err(|e| e.to_string())?;
            let z = cols[3].parse::<f32>().map_err(|e| e.to_string())?;
            let heading_deg = cols[4].parse::<f32>().map_err(|e| e.to_string())?;
            let pitch_deg = cols[5].parse::<f32>().map_err(|e| e.to_string())?;
            let fov_deg = cols[6].parse::<f32>().unwrap_or(50.0);
            let time_raw = cols[7].to_string();
            let weather_raw = cols[8].to_string();
            let snap_to_ground = cols
                .get(9)
                .and_then(|s| s.parse::<u8>().ok())
                .unwrap_or(0);
            let ped_heading_deg = cols
                .get(10)
                .and_then(|s| s.parse::<f32>().ok())
                .unwrap_or(heading_deg);
            return Ok(TeleportPreset {
                name: cols[0].to_string(),
                x,
                y,
                z,
                heading_deg,
                ped_heading_deg,
                pitch_deg,
                fov_deg,
                time_hm: parse_time_hm(&time_raw),
                time_raw,
                weather_idx: parse_weather_idx(&weather_raw),
                weather_raw,
                snap_to_ground,
            });
        }
    }
    Err(format!(
        "preset '{}' not found in {}",
        target_name,
        Path::new(&path).display()
    ))
}

unsafe fn read_world_snapshot(base: usize) -> Option<WorldSnapshot> {
    let ped = unsafe { *((base + RVA_LOCAL_PLAYER_PED_PTR) as *const *mut u8) };
    if (ped as usize) < 0x10000 {
        return None;
    }
    let unpack_pos: unsafe extern "C" fn(*const [f32; 4], *mut [f32; 4]) =
        unsafe { std::mem::transmute(base + RVA_UNPACK_WORLD_POS) };
    let mut packed = AlignedVec4([0.0; 4]);
    let mut flat = AlignedVec4([0.0; 4]);
    unsafe {
        std::ptr::copy_nonoverlapping(ped.add(0x70).cast::<f32>(), packed.0.as_mut_ptr(), 4);
        unpack_pos(&packed.0, &mut flat.0);
    }
    let ped_ry = unsafe { *(ped.add(0x44).cast::<f32>()) };
    let ped_fy = unsafe { *(ped.add(0x54).cast::<f32>()) };
    let ped_heading_deg = ped_ry.atan2(ped_fy).to_degrees();

    let get_cam_frame: unsafe extern "C" fn(*mut [f32; 16]) =
        unsafe { std::mem::transmute(base + RVA_CAM_GET_RENDERED_FRAME) };
    let mut cmat = AlignedMat34([0.0; 16]);
    unsafe { get_cam_frame(&mut cmat.0) };
    let c_fx = cmat.0[4];
    let c_fy = cmat.0[5];
    let c_fz = cmat.0[6];
    let cam_heading_deg = (-c_fx).atan2(c_fy).to_degrees();
    let cam_pitch_deg = c_fz.clamp(-1.0, 1.0).asin().to_degrees();
    let cam_fov_deg = unsafe { *((base + RVA_CAM_CACHED_FOV_F32) as *const f32) };

    let get_gp_hp: unsafe extern "C" fn(*mut f32, *mut f32) -> u8 =
        unsafe { std::mem::transmute(base + RVA_CAM_GET_GAMEPLAY_HP) };
    let (mut dir_h, mut dir_p) = (0.0f32, 0.0f32);
    let gp_cam_active = unsafe { get_gp_hp(&mut dir_h, &mut dir_p) };

    let clock_h = unsafe { *((base + RVA_CLOCK_HOURS_U32) as *const u32) };
    let clock_m = unsafe { *((base + RVA_CLOCK_MINUTES_U32) as *const u32) };
    let clock_s = unsafe { *((base + RVA_CLOCK_SECONDS_U32) as *const u32) };
    let clock_paused = unsafe { *((base + RVA_CLOCK_PAUSED_U8) as *const u8) };

    let weather_prev = unsafe { *((base + RVA_WEATHER_PREV_IDX_I32) as *const i32) };
    let weather_next = unsafe { *((base + RVA_WEATHER_NEXT_IDX_I32) as *const i32) };
    let weather_interp = unsafe { *((base + RVA_WEATHER_INTERP_F32) as *const f32) };
    let active_w_idx = if weather_interp > 0.5 {
        weather_next
    } else {
        weather_prev
    };
    let mut weather_hash = 0u32;
    let w_types_ptr = unsafe { *((base + RVA_WEATHER_TYPES_PTR) as *const usize) };
    let w_types_cnt = unsafe { *((base + RVA_WEATHER_TYPES_CNT_U32) as *const u32) } as i32;
    if w_types_ptr >= 0x10000
        && w_types_cnt > 0
        && w_types_cnt <= 256
        && (0..w_types_cnt).contains(&active_w_idx)
    {
        weather_hash =
            unsafe { *((w_types_ptr + (active_w_idx as usize) * 0x38) as *const u32) };
    }

    let get_warp_state: unsafe extern "C" fn() -> u8 =
        unsafe { std::mem::transmute(base + RVA_WARP_MGR_GET_STATE) };
    let is_switch_active: unsafe extern "C" fn() -> u8 =
        unsafe { std::mem::transmute(base + RVA_IS_PLAYER_SWITCH_ACTIVE) };
    let warp_state = unsafe { get_warp_state() };
    let load_scene_active = unsafe { *((base + RVA_LOAD_SCENE_ACTIVE_BYTE) as *const u8) };
    let switch_active = unsafe { is_switch_active() };
    let in_vehicle = u8::from(unsafe { crate::pc_kbm::is_local_ped_in_vehicle(base, ped as usize) });

    Some(WorldSnapshot {
        ped_x: flat.0[0],
        ped_y: flat.0[1],
        ped_z: flat.0[2],
        ped_heading_deg,
        cam_x: cmat.0[12],
        cam_y: cmat.0[13],
        cam_z: cmat.0[14],
        cam_heading_deg,
        cam_pitch_deg,
        cam_fov_deg,
        dir_heading_deg: dir_h.to_degrees(),
        dir_pitch_deg: dir_p.to_degrees(),
        clock_h,
        clock_m,
        clock_s,
        clock_paused,
        weather_prev,
        weather_next,
        weather_interp,
        weather_hash,
        warp_state,
        load_scene_active,
        switch_active,
        gp_cam_active,
        in_vehicle,
    })
}

unsafe fn apply_time_and_weather(base: usize, p: &TeleportPreset) {
    if let Some((hh, mm)) = p.time_hm {
        unsafe {
            *((base + RVA_CLOCK_HOURS_U32) as *mut u32) = hh;
            *((base + RVA_CLOCK_MINUTES_U32) as *mut u32) = mm;
            *((base + RVA_CLOCK_SECONDS_U32) as *mut u32) = 0;
            *((base + RVA_CLOCK_PAUSED_U8) as *mut u8) = 1;
        }
    }
    if let Some(w_idx) = p.weather_idx {
        unsafe {
            let cur_prev = *((base + RVA_WEATHER_PREV_IDX_I32) as *const i32);
            let cur_next = *((base + RVA_WEATHER_NEXT_IDX_I32) as *const i32);
            let cur_force = *((base + RVA_WEATHER_FORCE_IDX_I32) as *const i32);
            if cur_prev != w_idx || cur_next != w_idx || cur_force != w_idx {
                let force_now: unsafe extern "C" fn(u32, u32) =
                    std::mem::transmute(base + RVA_WEATHER_FORCE_TYPE_NOW);
                force_now(w_idx as u32, 3);
            }
            // Pin Rockstar's rain override (`0x09e6ffd0`) when forcing rain/storm presets (7,8,10,11,12),
            // otherwise release override (`-1.0`) so dry presets immediately stop rain.
            let rain_ov: f32 = match w_idx {
                7 => 0.4,
                8 => 0.6,
                10 => 1.0,
                11 => 0.8,
                12 => 0.2,
                _ => -1.0,
            };
            *((base + RVA_RAIN_OVERRIDE_F32) as *mut f32) = rain_ov;
        }
    }
}

pub(crate) unsafe fn apply_exact_clock_and_weather(
    base: usize,
    clock_hms: Option<[u32; 3]>,
    pause_clock: bool,
    weather_idx: i32,
    weather_prev: Option<i32>,
    weather_next: Option<i32>,
    weather_interp: Option<f32>,
) {
    if let Some([hh, mm, ss]) = clock_hms {
        unsafe {
            *((base + RVA_CLOCK_HOURS_U32) as *mut u32) = hh % 24;
            *((base + RVA_CLOCK_MINUTES_U32) as *mut u32) = mm % 60;
            *((base + RVA_CLOCK_SECONDS_U32) as *mut u32) = ss % 60;
            *((base + RVA_CLOCK_PAUSED_U8) as *mut u8) = u8::from(pause_clock);
        }
    }
    if (0..128).contains(&weather_idx) {
        unsafe {
            let cur_prev = *((base + RVA_WEATHER_PREV_IDX_I32) as *const i32);
            let cur_next = *((base + RVA_WEATHER_NEXT_IDX_I32) as *const i32);
            let cur_force = *((base + RVA_WEATHER_FORCE_IDX_I32) as *const i32);
            if cur_prev != weather_idx || cur_next != weather_idx || cur_force != weather_idx {
                let force_now: unsafe extern "C" fn(u32, u32) =
                    std::mem::transmute(base + RVA_WEATHER_FORCE_TYPE_NOW);
                force_now(weather_idx as u32, 3);
            }
            if let (Some(wp), Some(wn), Some(wi)) = (weather_prev, weather_next, weather_interp) {
                if (0..128).contains(&wp) && (0..128).contains(&wn) && wi.is_finite() {
                    *((base + RVA_WEATHER_PREV_IDX_I32) as *mut i32) = wp;
                    *((base + RVA_WEATHER_NEXT_IDX_I32) as *mut i32) = wn;
                    *((base + RVA_WEATHER_INTERP_F32) as *mut f32) = wi.clamp(0.0, 1.0);
                }
            }
        }
    }
}

pub(crate) unsafe fn apply_camera_angles_public(base: usize, heading_deg: f32, pitch_deg: f32) {
    unsafe { apply_gameplay_camera_angles(base, heading_deg, pitch_deg) };
}

pub(crate) unsafe fn issue_raw_warp(
    base: usize,
    x: f32,
    y: f32,
    z: f32,
    ped_heading_deg: f32,
    snap_to_ground: u8,
) -> bool {
    let p = TeleportPreset {
        name: "f9_replay_start".to_string(),
        x,
        y,
        z,
        heading_deg: ped_heading_deg,
        ped_heading_deg,
        pitch_deg: 0.0,
        fov_deg: 50.0,
        time_hm: None,
        time_raw: "keep".to_string(),
        weather_idx: None,
        weather_raw: "keep".to_string(),
        snap_to_ground,
    };
    unsafe { issue_engine_warp(base, &p) }
}

unsafe fn apply_gameplay_camera_angles(base: usize, heading_deg: f32, pitch_deg: f32) {
    let set_hp: unsafe extern "C" fn(f32, f32, f32, u32, u8) =
        unsafe { std::mem::transmute(base + RVA_CAM_SET_GAMEPLAY_HP) };
    let h_rad = deg_to_rad_wrapped(heading_deg);
    let p_rad = pitch_deg.clamp(-75.0, 75.0).to_radians();
    unsafe { set_hp(h_rad, p_rad, 0.0, 4, 1) };
}

unsafe fn issue_engine_warp(base: usize, p: &TeleportPreset) -> bool {
    let player_ped = unsafe { *((base + RVA_LOCAL_PLAYER_PED_PTR) as *const usize) };
    if player_ped < 0x10000 {
        return false;
    }
    let ctor: unsafe extern "C" fn(
        *mut WarpDesc,
        *const [f32; 4],
        *const [f32; 4],
        f32,
        u8,
        u8,
        f32,
    ) -> *mut WarpDesc = unsafe { std::mem::transmute(base + RVA_WARP_DESC_CTOR) };
    let set_warp: unsafe extern "C" fn(*const WarpDesc) -> u8 =
        unsafe { std::mem::transmute(base + RVA_WARP_MGR_SET_WARP) };

    let mut desc = WarpDesc { bytes: [0u8; 0x80] };
    let pos = AlignedVec4([p.x, p.y, p.z, 0.0]);
    let vel = AlignedVec4([0.0, 0.0, 0.0, 0.0]);
    let h_rad = deg_to_rad_wrapped(p.ped_heading_deg);
    unsafe {
        let _ = ctor(
            &mut desc,
            &pos.0,
            &vel.0,
            h_rad,
            0, // keep_vehicle = 0 (on-foot)
            p.snap_to_ground,
            -1.0, // auto distance-scaled scene load radius
        );
    }
    desc.bytes[0x35] = 0; // skip screen fade out
    desc.bytes[0x36] = 0; // skip screen fade callback
    desc.bytes[0x37] = 0; // do not freeze/hide player after warp
    desc.bytes[0x42] = p.snap_to_ground; // extended vertical ground probe if snap_to_ground=1
    desc.bytes[0x43] = p.snap_to_ground; // wait for exterior scene render readiness on outdoor warps
    desc.bytes[0x44] = 0; // bKeepTasks = 0 -> clears sitting/leaning spawn tasks
    desc.bytes[0x4e] = 1; // reset gameplay camera behind target heading
    unsafe { set_warp(&desc) != 0 }
}

fn init_controller() -> DiagTpController {
    let print_pos = std::env::var("GTA6_PRINT_POS").is_ok_and(|s| s.trim() == "1");
    let tp_var = std::env::var("GTA6_TELEPORT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s != "0");

    let mut seq_queue = std::collections::VecDeque::new();
    let (preset, phase) = match tp_var {
        Some(target) => {
            if let Some(seq_body) = target.strip_prefix("@seq:") {
                for item in seq_body.split(';') {
                    let t = item.trim();
                    if t.is_empty() {
                        continue;
                    }
                    if let Ok(p) = load_preset(t)
                        .or_else(|_| load_preset(&format!("@raw:{}", t.replace(',', ":"))))
                    {
                        seq_queue.push_back(p);
                    }
                }
                if let Some(first) = seq_queue.pop_front() {
                    pc_log!(
                        "[TELEPORT_INIT] loaded @seq ({} total stops), first='{}'",
                        seq_queue.len() + 1,
                        first.name
                    );
                    bb_record_tp_transition(&first, 1, false, false, true);
                    (Some(first), TpPhase::WaitWorldReady)
                } else {
                    pc_log!("[TELEPORT_ERROR] empty @seq specification");
                    (None, TpPhase::Failed)
                }
            } else {
                match load_preset(&target) {
                    Ok(p) => {
                        pc_log!(
                            "[TELEPORT_INIT] loaded preset '{}' -> target=({:.3}, {:.3}, {:.3}) heading={:.2}deg pitch={:.2}deg fov={:.1}deg time={} weather={} snap={}",
                            p.name,
                            p.x,
                            p.y,
                            p.z,
                            p.heading_deg,
                            p.pitch_deg,
                            p.fov_deg,
                            p.time_raw,
                            p.weather_raw,
                            p.snap_to_ground,
                        );
                        bb_record_tp_transition(&p, 1, false, false, true);
                        (Some(p), TpPhase::WaitWorldReady)
                    }
                    Err(e) => {
                        pc_log!("[TELEPORT_ERROR] {e}");
                        (None, TpPhase::Failed)
                    }
                }
            }
        }
        None => (None, TpPhase::Disabled),
    };

    let weather_switch = std::env::var("GTA6_DIAG_WEATHER_SWITCH").ok().and_then(|s| {
        let (sec_s, idx_s) = s.trim().split_once(':')?;
        let sec = sec_s.trim().parse::<f64>().ok()?;
        let idx = idx_s.trim().parse::<i32>().ok()?;
        (sec >= 0.0 && (0..256).contains(&idx)).then_some((sec, idx))
    });

    DiagTpController {
        print_pos,
        spawn_logged: false,
        last_print_t: None,
        preset,
        seq_queue,
        phase,
        issue_attempts: 0,
        frames_since_issue: 0,
        afk_reset_frames: 0,
        warp_done_at: None,
        warp_issued_at: None,
        last_ds_sample: None,
        quiet_streak: 0,
        settled_at: None,
        weather_switch,
    }
}

pub fn on_main_update_poll(gp: &mut PcGamepadState) {
    let anc_ms = native_anchor_elapsed_ms();
    if anc_ms < 250 {
        return;
    }
    let t_anc = (anc_ms as f64) / 1000.0;
    let base = exe_base();
    if base == 0 {
        return;
    }

    let mut st = CTRL.get_or_init(|| Mutex::new(init_controller())).lock();
    let Some(snap) = (unsafe { read_world_snapshot(base) }) else {
        return;
    };
    if crate::diag_f9_replay::is_active() {
        crate::diag_f9_replay::on_main_thread_tick(base, &snap, t_anc, gp);
        return;
    }
    if crate::pc_input::native_user_mark_enabled() {
        publish_native_user_mark_world(&snap);
        let active_weather = if snap.weather_interp > 0.5 && snap.weather_next >= 0 {
            snap.weather_next
        } else if snap.weather_prev >= 0 {
            snap.weather_prev
        } else {
            snap.weather_next
        };
        crate::diag_f9_repro::on_main_thread_tick(
            true,
            snap.clock_paused != 0,
            snap.warp_state,
            snap.load_scene_active != 0,
            snap.switch_active != 0,
            snap.gp_cam_active != 0,
            [snap.ped_x, snap.ped_y, snap.ped_z],
            snap.ped_heading_deg,
            snap.cam_heading_deg,
            snap.cam_pitch_deg,
            [snap.clock_h, snap.clock_m, snap.clock_s],
            active_weather,
            snap.weather_prev,
            snap.weather_next,
            snap.weather_interp,
            t_anc,
        );
    }

    // Log initial spawn coordinates once save-load switch transition completes (`一.4`).
    if !st.spawn_logged && t_anc >= 1.0 && snap.switch_active == 0 {
        st.spawn_logged = true;
        pc_log!(
            "[SPAWN_DETECT] t_anc={t_anc:.2}s ped=({:.3}, {:.3}, {:.3}, h={:.2}deg) cam=({:.3}, {:.3}, {:.3}, h={:.2}deg, p={:.2}deg, fov={:.2}deg) clock={:02}:{:02}:{:02}(paused={}) weather=({}->{}, t={:.2}, hash={:#010x})",
            snap.ped_x,
            snap.ped_y,
            snap.ped_z,
            snap.ped_heading_deg,
            snap.cam_x,
            snap.cam_y,
            snap.cam_z,
            snap.cam_heading_deg,
            snap.cam_pitch_deg,
            snap.cam_fov_deg,
            snap.clock_h,
            snap.clock_m,
            snap.clock_s,
            snap.clock_paused,
            snap.weather_prev,
            snap.weather_next,
            snap.weather_interp,
            snap.weather_hash,
        );
    }

    if st.print_pos && st.last_print_t.is_none_or(|t0| t0.elapsed().as_secs_f64() >= 1.0) {
        st.last_print_t = Some(Instant::now());
        let (ds_inf, ds_reqs, ds_bytes) = pc_storage::streaming_counters();
        pc_log!("{}", format_print_pos_line(t_anc, &snap, ds_inf, ds_reqs, ds_bytes));
    }

    let Some(preset) = st.preset.clone() else {
        return;
    };

    match st.phase {
        TpPhase::Disabled | TpPhase::Failed => {}
        TpPhase::WaitWorldReady => {
            // Wait until save-load camera swoop (`switch_active` & cam attached to ped) and initial wake-up post-FX finish (`t_anc >= 16.5s`).
            let cdx = snap.cam_x - snap.ped_x;
            let cdy = snap.cam_y - snap.ped_y;
            let cdz = snap.cam_z - snap.ped_z;
            let cam_dist = (cdx * cdx + cdy * cdy + cdz * cdz).sqrt();
            if t_anc < 16.5
                || (cam_dist > 15.0 && t_anc < 28.0)
                || snap.switch_active != 0
                || snap.warp_state != 0
                || snap.load_scene_active != 0
            {
                return;
            }
            *gp = PcGamepadState::default();
            unsafe { apply_time_and_weather(base, &preset) };
            let ok = unsafe { issue_engine_warp(base, &preset) };
            st.issue_attempts += 1;
            if ok {
                let (_, r0, b0) = pc_storage::streaming_counters();
                let now = Instant::now();
                st.warp_issued_at = Some(now);
                st.last_ds_sample = Some((now, r0, b0));
                st.frames_since_issue = 0;
                st.phase = TpPhase::WaitEngineWarpDone;
                bb_record_tp_transition(&preset, 2, true, false, false);
                pc_log!(
                    "[TELEPORT_ISSUED] preset='{}' t_anc={t_anc:.2}s from_ped=({:.2},{:.2},{:.2}) -> to=({:.3},{:.3},{:.3}, h={:.2}deg, p={:.2}deg)",
                    preset.name,
                    snap.ped_x,
                    snap.ped_y,
                    snap.ped_z,
                    preset.x,
                    preset.y,
                    preset.z,
                    preset.heading_deg,
                    preset.pitch_deg,
                );
            } else if st.issue_attempts >= 120 {
                st.phase = TpPhase::Failed;
                bb_record_tp_transition(&preset, 5, false, false, false);
                pc_log!(
                    "[TELEPORT_ERROR] CWarpManager::SetWarp rejected 120 times for preset '{}'",
                    preset.name
                );
            }
        }
        TpPhase::WaitEngineWarpDone => {
            *gp = PcGamepadState::default();
            st.frames_since_issue += 1;
            unsafe { apply_time_and_weather(base, &preset) };
            // Allow >= 4 update frames so `CWarpManager::Update` advances from queued state 1..6.
            if st.frames_since_issue >= 4 && snap.warp_state == 0 && snap.load_scene_active == 0 {
                unsafe {
                    apply_gameplay_camera_angles(base, preset.heading_deg, preset.pitch_deg);
                }
                let (_, r0, b0) = pc_storage::streaming_counters();
                let now = Instant::now();
                st.warp_done_at = Some(now);
                st.last_ds_sample = Some((now, r0, b0));
                st.quiet_streak = 0;
                st.afk_reset_frames = 2;
                st.phase = TpPhase::WaitStreamingSettle;
                bb_record_tp_transition(&preset, 3, false, false, false);
                pc_log!(
                    "[TELEPORT_PLACEMENT_DONE] preset='{}' t_anc={t_anc:.2}s ped=({:.3},{:.3},{:.3}, h={:.2}deg) — waiting for DirectStorage streaming to settle",
                    preset.name,
                    snap.ped_x,
                    snap.ped_y,
                    snap.ped_z,
                    snap.ped_heading_deg,
                );
            }
        }
        TpPhase::WaitStreamingSettle => {
            *gp = PcGamepadState::default();
            if st.afk_reset_frames > 0 {
                // Reset RAGE's 90-second AFK idle camera timer on placement while camera heading/pitch are locked.
                gp.right_thumb_x = 0.25;
                st.afk_reset_frames -= 1;
            }
            unsafe {
                apply_time_and_weather(base, &preset);
                apply_gameplay_camera_angles(base, preset.heading_deg, preset.pitch_deg);
            }
            if snap.warp_state != 0 || snap.load_scene_active != 0 {
                st.quiet_streak = 0;
                return;
            }
            let post_warp_s = st.warp_done_at.map_or(0.0, |t0| t0.elapsed().as_secs_f64());
            let Some((prev_t, prev_reqs, prev_bytes)) = st.last_ds_sample else {
                return;
            };
            let dt = prev_t.elapsed().as_secs_f64();
            if dt < SETTLE_POLL_SEC {
                return;
            }
            let (ds_inf, cur_reqs, cur_bytes) = pc_storage::streaming_counters();
            st.last_ds_sample = Some((Instant::now(), cur_reqs, cur_bytes));
            let d_reqs = cur_reqs.saturating_sub(prev_reqs);
            let d_bytes = cur_bytes.saturating_sub(prev_bytes);
            let reqs_per_sec = (d_reqs as f64) / dt;
            let mib_per_sec = (d_bytes as f64) / (1024.0 * 1024.0 * dt);

            if post_warp_s >= SETTLE_MIN_POST_WARP_SEC
                && ds_inf <= SETTLE_MAX_INFLIGHT
                && reqs_per_sec <= SETTLE_MAX_REQS_PER_SEC
                && mib_per_sec <= SETTLE_MAX_MIB_PER_SEC
            {
                st.quiet_streak += 1;
            } else {
                st.quiet_streak = 0;
            }

            let timed_out = post_warp_s >= SETTLE_SAFETY_MAX_WAIT_SEC;
            if st.quiet_streak >= SETTLE_QUIET_STREAK_NEEDED || timed_out {
                st.settled_at = Some(Instant::now());
                st.phase = TpPhase::Settled;
                TELEPORT_SETTLED.store(true, Ordering::Release);
                bb_record_tp_transition(&preset, 4, false, true, false);
                let total_warp_s = st
                    .warp_issued_at
                    .map_or(post_warp_s, |t0| t0.elapsed().as_secs_f64());
                pc_log!(
                    "[TELEPORT_SETTLED] preset='{}' timeout={} t_anc={t_anc:.2}s warp_wait={total_warp_s:.2}s post_place={post_warp_s:.2}s ds_last=(inf={ds_inf}, reqs_s={reqs_per_sec:.1}, mib_s={mib_per_sec:.3}) ped=({:.3}, {:.3}, {:.3}, h={:.2}deg) cam=({:.3}, {:.3}, {:.3}, h={:.2}deg, p={:.2}deg, fov={:.2}deg) clock={:02}:{:02}:{:02}(paused={}) weather=({}->{}, t={:.2}, hash={:#010x})",
                    preset.name,
                    timed_out,
                    snap.ped_x,
                    snap.ped_y,
                    snap.ped_z,
                    snap.ped_heading_deg,
                    snap.cam_x,
                    snap.cam_y,
                    snap.cam_z,
                    snap.cam_heading_deg,
                    snap.cam_pitch_deg,
                    snap.cam_fov_deg,
                    snap.clock_h,
                    snap.clock_m,
                    snap.clock_s,
                    snap.clock_paused,
                    snap.weather_prev,
                    snap.weather_next,
                    snap.weather_interp,
                    snap.weather_hash,
                );
                notify_native_teleport_settled();
            }
        }
        TpPhase::Settled => {
            if let Some((sw_sec, sw_idx)) = st.weather_switch {
                if let Some(t0) = st.settled_at {
                    let elapsed = t0.elapsed().as_secs_f64();
                    if elapsed >= sw_sec {
                        st.weather_switch = None;
                        if let Some(ref mut p_mut) = st.preset {
                            p_mut.weather_idx = Some(sw_idx);
                        }
                        unsafe {
                            let force_now: unsafe extern "C" fn(u32, u32) =
                                std::mem::transmute(base + RVA_WEATHER_FORCE_TYPE_NOW);
                            force_now(sw_idx as u32, 3);
                        }
                        pc_log!(
                            "[DIAG_WEATHER_SWITCH] t_settle={elapsed:.3}s t_anc={t_anc:.3}s weather_idx->{sw_idx}"
                        );
                    }
                }
            }
            // Keep time/weather pinned if preset requested fixed time/weather,
            // and keep camera steady for 1.5s post-settle if no controller input is active.
            if let Some(ref cur_preset) = st.preset {
                unsafe { apply_time_and_weather(base, cur_preset) };
            }
            let any_input = gp.buttons != 0
                || gp.left_trigger != 0.0
                || gp.right_trigger != 0.0
                || gp.left_thumb_x != 0.0
                || gp.left_thumb_y != 0.0
                || gp.right_thumb_x != 0.0
                || gp.right_thumb_y != 0.0;
            if !any_input
                && st
                    .settled_at
                    .is_some_and(|t0| t0.elapsed().as_secs_f64() <= 1.5)
            {
                unsafe {
                    apply_gameplay_camera_angles(base, preset.heading_deg, preset.pitch_deg);
                }
            }
            if !st.seq_queue.is_empty()
                && st
                    .settled_at
                    .is_some_and(|t0| t0.elapsed().as_secs_f64() >= 1.8)
            {
                if let Some(next_p) = st.seq_queue.pop_front() {
                    pc_log!("[TELEPORT_SEQ_NEXT] advancing to '{}'", next_p.name);
                    TELEPORT_SETTLED.store(false, Ordering::Release);
                    bb_record_tp_transition(&next_p, 1, false, false, true);
                    st.preset = Some(next_p);
                    st.issue_attempts = 0;
                    st.phase = TpPhase::WaitWorldReady;
                }
            }
        }
    }
}

fn format_print_pos_line(
    t_anc: f64,
    snap: &WorldSnapshot,
    ds_inf: u64,
    ds_reqs: u64,
    ds_bytes: u64,
) -> String {
    format!(
        "[PRINT_POS] t_anc={t_anc:.2}s sw={} ped=({:.3}, {:.3}, {:.3}, h={:.2}deg) cam=({:.3}, {:.3}, {:.3}, h={:.2}deg, p={:.2}deg, fov={:.2}deg, dir_hp=({:.2},{:.2})) clock={:02}:{:02}:{:02}(p={}) weather=({}->{}:{:.2}/{:#010x}) warp={} ls={} in_veh={} ds=(inf={ds_inf},reqs={ds_reqs},mib={:.1})",
        snap.switch_active,
        snap.ped_x,
        snap.ped_y,
        snap.ped_z,
        snap.ped_heading_deg,
        snap.cam_x,
        snap.cam_y,
        snap.cam_z,
        snap.cam_heading_deg,
        snap.cam_pitch_deg,
        snap.cam_fov_deg,
        snap.dir_heading_deg,
        snap.dir_pitch_deg,
        snap.clock_h,
        snap.clock_m,
        snap.clock_s,
        snap.clock_paused,
        snap.weather_prev,
        snap.weather_next,
        snap.weather_interp,
        snap.weather_hash,
        snap.warp_state,
        snap.load_scene_active,
        snap.in_vehicle,
        (ds_bytes as f64) / (1024.0 * 1024.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot(in_vehicle: u8) -> WorldSnapshot {
        WorldSnapshot {
            ped_x: -2428.05,
            ped_y: -5882.99,
            ped_z: 3.38,
            ped_heading_deg: -20.0,
            cam_x: -2430.0,
            cam_y: -5886.0,
            cam_z: 4.5,
            cam_heading_deg: -20.0,
            cam_pitch_deg: 0.0,
            cam_fov_deg: 50.0,
            dir_heading_deg: -20.0,
            dir_pitch_deg: 0.0,
            clock_h: 13,
            clock_m: 45,
            clock_s: 0,
            clock_paused: 1,
            weather_prev: 58,
            weather_next: 58,
            weather_interp: 1.0,
            weather_hash: 0xffc32da9,
            warp_state: 0,
            load_scene_active: 0,
            switch_active: 0,
            gp_cam_active: 1,
            in_vehicle,
        }
    }

    #[test]
    fn print_pos_includes_in_veh_and_preserves_legacy_fields() {
        let on_foot = format_print_pos_line(42.5, &sample_snapshot(0), 2, 1234, 64 * 1024 * 1024);
        assert!(on_foot.starts_with("[PRINT_POS] t_anc=42.50s sw=0 ped=("));
        assert!(on_foot.contains("warp=0 ls=0 in_veh=0 ds=(inf=2,reqs=1234,mib=64.0)"));

        let driving = format_print_pos_line(58.25, &sample_snapshot(1), 0, 5678, 128 * 1024 * 1024);
        assert!(driving.contains("warp=0 ls=0 in_veh=1 ds=(inf=0,reqs=5678,mib=128.0)"));
    }
}
