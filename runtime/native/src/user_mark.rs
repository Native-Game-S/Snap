//! Default-OFF In-Play Issue Mark & Instant Replay System (`GTA6_USER_MARK=1`).
//!
//! Pure Windows / D3D12 native platform & diagnostic service:
//! - Hardware D3D12 Video Processor (`RGBA8 -> NV12`) + D3D12 H.264 Main CQP Video Encoder
//!   (`ID3D12VideoDevice3`), completely off the 3D/Compute queues.
//! - Zero-copy `Arc<Vec<u8>>` compressed GOP ring buffer in RAM (>= 15 s, hard-capped <= 192 MiB).
//! - Pre-allocated >= 30 s per-frame telemetry ring buffer using ONLY existing engine/native counters.
//! - Non-blocking background writer thread: audio chime (`Beep`), exact lossless marked-frame `frame.png`,
//!   pure-Rust VFR `clip.mp4`, `frames_pts.tsv`, `telemetry_30s.tsv`, `teleport.txt`, `mark.json`.
//! - When OFF (`MARK_STATE == 1`): single relaxed `AtomicU8` load, 0 threads, 0 GPU allocations.

use parking_lot::Mutex;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::io::Write;
use std::mem::ManuallyDrop;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_BOX, D3D12_HEAP_TYPE_READBACK, D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
    D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_PRESENT, D3D12_TEXTURE_COPY_LOCATION,
    D3D12_TEXTURE_COPY_LOCATION_0, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
    D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, ID3D12Fence, ID3D12GraphicsCommandList,
    ID3D12Resource,
};
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleA;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

use crate::d3d12_video::{
    D3d12H264Encoder, DEFAULT_GOP_LEN, EncodedSlotPending, Mp4PacketRef, VIDEO_RING_SLOTS,
    compute_scaled_encode_dims, write_vfr_h264_mp4_refs,
};
use crate::{device, mem_support, present, safety};

unsafe extern "system" {
    fn Beep(dw_freq: u32, dw_duration: u32) -> i32;
    fn CreateEventW(
        lp_event_attributes: *const c_void,
        b_manual_reset: i32,
        b_initial_state: i32,
        lp_name: *const u16,
    ) -> *mut c_void;
}

const STATE_UNINIT: u8 = 0;
const STATE_OFF: u8 = 1;
const STATE_ON: u8 = 2;

const DEFAULT_MARK_VK: u32 = 0x78; // VK_F9
const DEFAULT_KEEP_SEC: f64 = 16.5; // ensures >= 15.0s after leading IDR alignment
const DEFAULT_MAX_ENC_HEIGHT: u32 = 720; // downscale replay video to <=720p while lossless frame.png stays native res
const DEFAULT_MAX_ENC_FPS: f64 = 30.0; // cap background replay cadence to 30 fps (cuts HW encode & copy load ~8x at 1440p60)
const AUTO_LOW_FPS_THRESHOLD_MS: f64 = 1000.0 / 35.0; // < 35 fps sustained in 3D triggers automatic GPU Pass Top capture
const AUTO_LOW_FPS_SUSTAIN_SEC: f64 = 8.0;
const AUTO_LOW_FPS_COOLDOWN_SEC: f64 = 120.0;
const AUTO_LOW_FPS_MAX_PER_SESSION: u32 = 2;
const MAX_VIDEO_RING_BYTES: usize = 160 * 1024 * 1024; // hard cap <= 160 MiB (keeps total extra RAM <= 256 MiB)
const TELEMETRY_RING_CAP: usize = 6144; // >= 30s even at 200 fps (~1.2 MiB)
const TELEMETRY_KEEP_SEC: f64 = 32.0; // >= 30.0s guaranteed
const TRIGGER_COOLDOWN_MS: u64 = 1200;

static MARK_STATE: AtomicU8 = AtomicU8::new(STATE_UNINIT);
static PENDING_TRIGGER: AtomicBool = AtomicBool::new(false);
static LAST_TRIGGER_MS: AtomicU64 = AtomicU64::new(0);
static MARK_SEQ: AtomicU32 = AtomicU32::new(0);
static INFLIGHT_MARKS: AtomicU32 = AtomicU32::new(0);
static DROPPED_ENC_3D_FRAMES: AtomicU64 = AtomicU64::new(0);
static DROPPED_ENC_BOOT_FRAMES: AtomicU64 = AtomicU64::new(0);
static ENCODED_ENC_FRAMES: AtomicU64 = AtomicU64::new(0);

/// C-ABI world snapshot published from `gta6_platform::diag_teleport` on RAGE's main update thread.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct UserMarkWorldC {
    pub valid: u8,
    pub clock_paused: u8,
    pub warp_state: u8,
    pub load_scene_active: u8,
    pub switch_active: u8,
    pub gp_cam_active: u8,
    pub _pad: [u8; 2],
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
    pub weather_prev: i32,
    pub weather_next: i32,
    pub weather_interp: f32,
    pub weather_hash: u32,
}

static LATEST_WORLD: Mutex<UserMarkWorldC> = Mutex::new(UserMarkWorldC {
    valid: 0,
    clock_paused: 0,
    warp_state: 0,
    load_scene_active: 0,
    switch_active: 0,
    gp_cam_active: 0,
    _pad: [0; 2],
    ped_x: 0.0,
    ped_y: 0.0,
    ped_z: 0.0,
    ped_heading_deg: 0.0,
    cam_x: 0.0,
    cam_y: 0.0,
    cam_z: 0.0,
    cam_heading_deg: 0.0,
    cam_pitch_deg: 0.0,
    cam_fov_deg: 50.0,
    dir_heading_deg: 0.0,
    dir_pitch_deg: 0.0,
    clock_h: 12,
    clock_m: 0,
    clock_s: 0,
    weather_prev: -1,
    weather_next: -1,
    weather_interp: 0.0,
    weather_hash: 0,
});

/// Lightweight per-frame counters drained once per frame from `stutter.rs` existing atomics.
#[derive(Clone, Copy, Default)]
pub struct MarkSubsysCounters {
    pub new_cooked: u64,
    pub new_img: u64,
    pub reup: u64,
    pub pso_fresh_cnt: u64,
    pub pso_fresh_us: u64,
    pub pso_disk_cnt: u64,
    pub pso_disk_us: u64,
    pub rt_rd_bytes: u64,
    pub bg_rd_bytes: u64,
    pub bg_dec_bytes: u64,
}

#[cold]
#[inline(never)]
fn init_enabled() -> bool {
    let on = std::env::var("GTA6_USER_MARK")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"))
        || std::env::var("GTA6_USER_MARK_DIR")
            .is_ok_and(|v| !v.trim().is_empty() && v.trim() != "0")
        || std::env::var("GTA6_USER_MARK_AUTO_SEC")
            .is_ok_and(|v| !v.trim().is_empty() && v.trim() != "0");
    MARK_STATE.store(if on { STATE_ON } else { STATE_OFF }, Ordering::Relaxed);
    on
}

#[inline(always)]
pub fn enabled() -> bool {
    match MARK_STATE.load(Ordering::Relaxed) {
        STATE_OFF => false,
        STATE_ON => true,
        _ => init_enabled(),
    }
}

pub fn hotkey_vk() -> u32 {
    static VK: OnceLock<u32> = OnceLock::new();
    *VK.get_or_init(|| {
        if let Ok(s) = std::env::var("GTA6_USER_MARK_KEY") {
            let t = s.trim();
            if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                if let Ok(v) = u32::from_str_radix(hex, 16) {
                    if (1..255).contains(&v) {
                        return v;
                    }
                }
            } else if let Ok(v) = t.parse::<u32>() {
                if (1..255).contains(&v) {
                    return v;
                }
            }
        }
        DEFAULT_MARK_VK
    })
}

fn target_keep_sec() -> f64 {
    static SEC: OnceLock<f64> = OnceLock::new();
    *SEC.get_or_init(|| {
        std::env::var("GTA6_USER_MARK_SEC")
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|&v| (5.0..=45.0).contains(&v))
            .unwrap_or(DEFAULT_KEEP_SEC)
    })
}

fn configured_qp() -> (u32, u32) {
    static QP: OnceLock<(u32, u32)> = OnceLock::new();
    *QP.get_or_init(|| {
        if let Ok(s) = std::env::var("GTA6_USER_MARK_QP") {
            let parts: Vec<u32> = s
                .split(',')
                .filter_map(|p| p.trim().parse::<u32>().ok())
                .collect();
            if parts.len() == 2 && parts[0] <= 40 && parts[1] <= 40 {
                return (parts[0], parts[1]);
            }
            if parts.len() == 1 && parts[0] <= 40 {
                return (parts[0], parts[0]);
            }
        }
        (21, 23)
    })
}

fn mute_beep() -> bool {
    static M: OnceLock<bool> = OnceLock::new();
    *M.get_or_init(|| {
        std::env::var("GTA6_USER_MARK_MUTE")
            .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
    })
}

fn configured_max_enc_height() -> u32 {
    static H: OnceLock<u32> = OnceLock::new();
    *H.get_or_init(|| {
        std::env::var("GTA6_USER_MARK_MAX_HEIGHT")
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|&v| v == 0 || (360..=2160).contains(&v))
            .unwrap_or(DEFAULT_MAX_ENC_HEIGHT)
    })
}

fn configured_max_enc_fps() -> f64 {
    static F: OnceLock<f64> = OnceLock::new();
    *F.get_or_init(|| {
        std::env::var("GTA6_USER_MARK_MAX_FPS")
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|&v| v == 0.0 || (10.0..=120.0).contains(&v))
            .unwrap_or(DEFAULT_MAX_ENC_FPS)
    })
}

#[inline]
fn is_game_paused_fast() -> bool {
    static EXE_BASE: OnceLock<usize> = OnceLock::new();
    let base = *EXE_BASE.get_or_init(|| unsafe { GetModuleHandleA(std::ptr::null()) as usize });
    if base == 0 {
        return false;
    }
    let dt_game = unsafe { std::ptr::read_volatile((base + 0x0abb_ef40 + 0x0c) as *const f32) };
    dt_game <= 1e-5
}

pub fn session_dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let p = std::env::var("GTA6_USER_MARK_DIR")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != "0")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let ts = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                safety::build_dir()
                    .join("playtests")
                    .join(format!("session_{ts}"))
            });
        let _ = std::fs::create_dir_all(&p);
        p
    })
}

/// Called from `gta6_platform::diag_teleport` on RAGE's main update thread.
pub fn publish_world_snapshot(snap: UserMarkWorldC) {
    if !enabled() {
        return;
    }
    *LATEST_WORLD.lock() = snap;
}

/// Called from hotkey edge detector (`pc_input` / `WndProc`) or auto-trigger timer.
/// Debounced by `TRIGGER_COOLDOWN_MS` so holding/double-firing creates exactly one mark.
pub fn request_mark() -> bool {
    if !enabled() {
        return false;
    }
    let now = safety::elapsed_ms();
    let prev = LAST_TRIGGER_MS.load(Ordering::Relaxed);
    if prev != 0 && now.saturating_sub(prev) < TRIGGER_COOLDOWN_MS {
        return false;
    }
    if LAST_TRIGGER_MS
        .compare_exchange(prev, now, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return false;
    }
    PENDING_TRIGGER.store(true, Ordering::Release);
    true
}

// =============================================================================
// Auto-trigger parser (`GTA6_USER_MARK_AUTO_SEC`, for unattended verification)
// =============================================================================

struct AutoMarkTarget {
    after_settle: bool,
    sec: f64,
    fired: AtomicBool,
}

fn auto_targets() -> &'static [AutoMarkTarget] {
    static TARGETS: OnceLock<Box<[AutoMarkTarget]>> = OnceLock::new();
    TARGETS
        .get_or_init(|| {
            let mut out = Vec::new();
            if let Ok(raw) = std::env::var("GTA6_USER_MARK_AUTO_SEC") {
                for part in raw.split(',') {
                    let t = part.trim();
                    if t.is_empty() {
                        continue;
                    }
                    let (after_settle, num_s) = if let Some(s) = t.strip_prefix('^') {
                        (true, s.trim())
                    } else if let Some(s) = t.strip_prefix('@') {
                        (false, s.trim())
                    } else {
                        (false, t)
                    };
                    if let Ok(sec) = num_s.parse::<f64>() {
                        if sec >= 0.0 {
                            out.push(AutoMarkTarget {
                                after_settle,
                                sec,
                                fired: AtomicBool::new(false),
                            });
                        }
                    }
                }
            }
            out.into_boxed_slice()
        })
        .as_ref()
}

fn poll_auto_triggers() {
    let targets = auto_targets();
    if targets.is_empty() {
        return;
    }
    let t_anc = present::secs_since_world_anchor();
    let t_set = present::secs_since_teleport_settled();
    for tgt in targets {
        if tgt.fired.load(Ordering::Relaxed) {
            continue;
        }
        let cur = if tgt.after_settle { t_set } else { t_anc };
        if cur.is_some_and(|s| s >= tgt.sec) && !tgt.fired.swap(true, Ordering::AcqRel) {
            request_mark();
            break;
        }
    }
}

// =============================================================================
// Telemetry Ring & Zero-Copy Encoded Packet Ring
// =============================================================================

#[derive(Clone, Copy)]
struct TelemetryRow {
    frame: u64,
    wf_cur: u64,
    qpc_raw: u64,
    t_sec: f64,
    t_anc: f64,
    frame_ms: f64,
    mode: &'static str,
    sub: MarkSubsysCounters,
    draws_per_frame: u64,
    mesh_per_frame: u64,
    vram_mb: f32,
    commit_mb: f32,
    world: UserMarkWorldC,
}

#[derive(Clone)]
struct SharedPacket {
    frame: u64,
    wf_cur: u64,
    qpc_raw: u64,
    t_sec: f64,
    t_anc: f64,
    dt_ms: f64,
    is_idr: bool,
    annexb_vcl: Arc<Vec<u8>>,
}

struct MarkPngCapture {
    rb: ID3D12Resource,
    wait_main_fv: u64,
    w: u32,
    h: u32,
    pitch: usize,
}
unsafe impl Send for MarkPngCapture {}

struct MarkDumpRequest {
    mark_idx: u32,
    mark_dir: PathBuf,
    mark_frame: u64,
    mark_wf: u64,
    mark_qpc: u64,
    mark_t_sec: f64,
    mark_t_anc: f64,
    mark_mode: &'static str,
    mark_world: UserMarkWorldC,
    qpc_freq_hz: f64,
    telemetry: Vec<TelemetryRow>,
    png_cap: Option<MarkPngCapture>,
    mem_ledger: crate::mem_pressure::LiveMemLedgerSnapshot,
}

enum EncodeCmd {
    Frame {
        slot: usize,
        main_fv: u64,
        frame: u64,
        wf_cur: u64,
        qpc_raw: u64,
        t_sec: f64,
        t_anc: f64,
        dt_ms: f64,
    },
    TriggerMark(MarkDumpRequest),
    Shutdown,
}

struct WriteJob {
    req: MarkDumpRequest,
    video_width: u32,
    video_height: u32,
    sps_nal: Vec<u8>,
    pps_nal: Vec<u8>,
    packets: Vec<SharedPacket>,
    dropped_3d: u64,
    dropped_boot: u64,
    encoded_total: u64,
    video_ring_bytes: usize,
}

pub struct PreparedPresentMark {
    enc_slot: Option<usize>,
    mark_triggered: bool,
    png_cap: Option<MarkPngCapture>,
    pub(crate) did_transition_to_present: bool,
}

struct UserMarkRuntime {
    width: u32,
    height: u32,
    enc_width: u32,
    enc_height: u32,
    has_video_enc: bool,
    rgba_inputs: Option<[ID3D12Resource; VIDEO_RING_SLOTS]>,
    slot_busy: [Arc<AtomicBool>; VIDEO_RING_SLOTS],
    next_slot: usize,
    last_enc_t_sec: f64,

    // Precomputed footprint for on-demand marked-frame lossless PNG readback (0 steady-state RAM!)
    png_fp: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    png_rb_bytes: u64,

    enc_tx: std::sync::mpsc::Sender<EncodeCmd>,
    enc_join: Option<std::thread::JoinHandle<()>>,
    telemetry_ring: VecDeque<TelemetryRow>,
    cached_vram_mb: f32,
    cached_commit_mb: f32,
    last_mem_poll_frame: u64,

    // Rate-limited sustained low-FPS auto-capture state (zero overhead, max 2/session)
    lowfps_streak_sec: f64,
    lowfps_last_trigger_sec: f64,
    lowfps_captures_done: u32,
}
unsafe impl Send for UserMarkRuntime {}

static RUNTIME: OnceLock<Mutex<Option<UserMarkRuntime>>> = OnceLock::new();

fn infer_scene_mode(wf_cur: u64, mesh_per_frame: u64, world: &UserMarkWorldC) -> &'static str {
    if wf_cur == 0 {
        return "BOOT_MENU";
    }
    // Read RAGE main gameplay timer dt ([exe+0x0abbef40+0x0c]) safely via cached module base
    static EXE_BASE: OnceLock<usize> = OnceLock::new();
    let base = *EXE_BASE.get_or_init(|| unsafe { GetModuleHandleA(std::ptr::null()) as usize });
    let dt_game = if base != 0 {
        unsafe { std::ptr::read_volatile((base + 0x0abb_ef40 + 0x0c) as *const f32) }
    } else {
        0.016
    };
    if dt_game <= 1e-5 || (mesh_per_frame < 40 && world.clock_paused != 0) {
        return "PAUSE_MENU";
    }
    if world.valid != 0 && world.gp_cam_active == 0 && world.switch_active == 0 {
        return "CUTSCENE";
    }
    "3D_WORLD"
}

fn active_weather_idx(w: &UserMarkWorldC) -> i32 {
    if w.weather_interp > 0.5 && w.weather_next >= 0 {
        w.weather_next
    } else if w.weather_prev >= 0 {
        w.weather_prev
    } else {
        w.weather_next
    }
}

fn format_teleport_preset(mark_idx: u32, w: &UserMarkWorldC) -> String {
    if w.valid == 0 {
        return String::from("# world snapshot unavailable (boot/loading)");
    }
    // Ground-snapped exterior z offset (-0.5m from ped center probes cleanly onto road/floor)
    let ground_z = w.ped_z - 0.5;
    let weather_s = {
        let idx = active_weather_idx(w);
        if (0..128).contains(&idx) {
            idx.to_string()
        } else {
            "keep".to_string()
        }
    };
    // `diag_teleport::apply_gameplay_camera_angles` sets world-space `cam_heading_deg` and
    // `cam_pitch_deg` directly (confirmed identical to `[TELEPORT_SETTLED]` camera orientation).
    format!(
        "@raw:mark_{mark_idx:03}:{:.3}:{:.3}:{:.3}:{:.2}:{:.2}:1:{:02}_{:02}:{weather_s}:{:.2}",
        w.ped_x,
        w.ped_y,
        ground_z,
        w.cam_heading_deg,
        w.cam_pitch_deg,
        w.clock_h % 24,
        w.clock_m % 60,
        w.ped_heading_deg,
    )
}

fn writer_thread_main(rx: std::sync::mpsc::Receiver<WriteJob>, main_fence: ID3D12Fence) {
    let ev_raw = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
    let ev = HANDLE(ev_raw);

    while let Ok(job) = rx.recv() {
        // 1. Instant audio confirmation (zero visual overlay!)
        if !mute_beep() {
            unsafe {
                let _ = Beep(1175, 65);
                let _ = Beep(1760, 100);
            }
        }

        let t0 = Instant::now();
        let req = job.req;
        let _ = std::fs::create_dir_all(&req.mark_dir);

        // 2. Write exact lossless marked-frame PNG (waiting on main_fence off render thread)
        let mut png_ok = false;
        if let Some(cap) = req.png_cap {
            unsafe {
                if !ev.0.is_null() && main_fence.GetCompletedValue() < cap.wait_main_fv {
                    if main_fence.SetEventOnCompletion(cap.wait_main_fv, ev).is_ok() {
                        WaitForSingleObject(ev.0, 5000);
                    }
                }
                let mut ptr: *mut c_void = std::ptr::null_mut();
                if cap.rb.Map(0, None, Some(&mut ptr)).is_ok() && !ptr.is_null() {
                    let slice = std::slice::from_raw_parts(ptr as *const u8, cap.pitch * cap.h as usize);
                    let png_bytes = present::encode_rgba_to_png_bytes(slice, cap.w, cap.h, cap.pitch);
                    cap.rb.Unmap(0, None);
                    if let Some(bytes) = png_bytes {
                        png_ok = std::fs::write(req.mark_dir.join("frame.png"), &bytes).is_ok();
                    }
                }
                // `cap` (including on-demand readback buffer) drops immediately here, releasing 14 MiB RAM.
            }
        }

        // 3. Mux pure-Rust VFR MP4 + write frames_pts.tsv
        let mut mp4_bytes = 0u64;
        let clip_frames = job.packets.len();
        let clip_span_sec = if job.packets.len() >= 2 {
            let dq = job
                .packets
                .last()
                .unwrap()
                .qpc_raw
                .saturating_sub(job.packets.first().unwrap().qpc_raw);
            dq as f64 / req.qpc_freq_hz.max(1.0)
        } else {
            0.0
        };
        let mut clip_gaps = 0u64;
        let max_fps = configured_max_enc_fps();
        let max_expected_dt = if max_fps > 0.0 {
            (2.4 / max_fps).max(0.120)
        } else {
            0.0
        };
        for w in job.packets.windows(2) {
            if w[1].frame != w[0].frame.saturating_add(1) {
                if max_fps <= 0.0 {
                    clip_gaps += w[1].frame.saturating_sub(w[0].frame + 1).max(1);
                } else {
                    // Under intentional VFR cadence capping (e.g. 30 fps) or menu skip, only flag
                    // unexpected time gaps inside continuous 3D play when encoder slots dropped.
                    let dt_sec = w[1].qpc_raw.saturating_sub(w[0].qpc_raw) as f64
                        / req.qpc_freq_hz.max(1.0);
                    let both_3d = w[0].wf_cur > 0 && w[1].wf_cur > 0;
                    if both_3d && dt_sec > max_expected_dt && job.dropped_3d > 0 {
                        clip_gaps += 1;
                    }
                }
            }
        }
        if !job.packets.is_empty() && !job.sps_nal.is_empty() {
            let pkt_refs: Vec<Mp4PacketRef<'_>> = job
                .packets
                .iter()
                .map(|p| Mp4PacketRef {
                    qpc_raw: p.qpc_raw,
                    is_idr: p.is_idr,
                    annexb_vcl: p.annexb_vcl.as_slice(),
                })
                .collect();
            match write_vfr_h264_mp4_refs(
                &req.mark_dir.join("clip.mp4"),
                job.video_width,
                job.video_height,
                &job.sps_nal,
                &job.pps_nal,
                &pkt_refs,
                req.qpc_freq_hz,
            ) {
                Ok(n) => mp4_bytes = n,
                Err(e) => safety::log_line(&format!(
                    "USER_MARK #{}: write_vfr_h264_mp4 failed: {e}",
                    req.mark_idx
                )),
            }
            if let Ok(f) = std::fs::File::create(req.mark_dir.join("frames_pts.tsv")) {
                let mut bw = std::io::BufWriter::new(f);
                let _ = writeln!(
                    bw,
                    "clip_idx\tframe\twf\tqpc_raw\tt_sec\tt_anc\tdt_ms\tkeyframe\tbytes"
                );
                for (i, p) in job.packets.iter().enumerate() {
                    let _ = writeln!(
                        bw,
                        "{i}\t{}\t{}\t{}\t{:.4}\t{:.4}\t{:.3}\t{}\t{}",
                        p.frame,
                        p.wf_cur,
                        p.qpc_raw,
                        p.t_sec,
                        p.t_anc,
                        p.dt_ms,
                        u8::from(p.is_idr),
                        p.annexb_vcl.len()
                    );
                }
            }
        }

        // 4. Write >= 30s telemetry_30s.tsv
        let tel_span_sec = if req.telemetry.len() >= 2 {
            req.telemetry.last().unwrap().t_sec - req.telemetry.first().unwrap().t_sec
        } else {
            0.0
        };
        if let Ok(f) = std::fs::File::create(req.mark_dir.join("telemetry_30s.tsv")) {
            let mut bw = std::io::BufWriter::with_capacity(128 * 1024, f);
            let _ = writeln!(
                bw,
                "frame\twf\tqpc_raw\tt_sec\tt_anc\tframe_ms\tmode\tpso_fresh_cnt\tpso_fresh_ms\tpso_disk_cnt\tpso_disk_ms\tnew_cooked\tnew_img\treup\trt_rd_kb\tbg_rd_kb\tbg_dec_kb\tdraws\tmesh\tped_x\tped_y\tped_z\tped_h\tcam_x\tcam_y\tcam_z\tcam_h\tcam_p\tcam_fov\tclock\tweather\tvram_mb\tcommit_mb"
            );
            for r in &req.telemetry {
                let w = &r.world;
                let _ = writeln!(
                    bw,
                    "{}\t{}\t{}\t{:.4}\t{:.4}\t{:.3}\t{}\t{}\t{:.3}\t{}\t{:.3}\t{}\t{}\t{}\t{:.1}\t{:.1}\t{:.1}\t{}\t{}\t{:.3}\t{:.3}\t{:.3}\t{:.2}\t{:.3}\t{:.3}\t{:.3}\t{:.2}\t{:.2}\t{:.2}\t{:02}:{:02}:{:02}\t{}\t{:.1}\t{:.1}",
                    r.frame,
                    r.wf_cur,
                    r.qpc_raw,
                    r.t_sec,
                    r.t_anc,
                    r.frame_ms,
                    r.mode,
                    r.sub.pso_fresh_cnt,
                    r.sub.pso_fresh_us as f64 / 1000.0,
                    r.sub.pso_disk_cnt,
                    r.sub.pso_disk_us as f64 / 1000.0,
                    r.sub.new_cooked,
                    r.sub.new_img,
                    r.sub.reup,
                    r.sub.rt_rd_bytes as f64 / 1024.0,
                    r.sub.bg_rd_bytes as f64 / 1024.0,
                    r.sub.bg_dec_bytes as f64 / 1024.0,
                    r.draws_per_frame,
                    r.mesh_per_frame,
                    w.ped_x,
                    w.ped_y,
                    w.ped_z,
                    w.ped_heading_deg,
                    w.cam_x,
                    w.cam_y,
                    w.cam_z,
                    w.cam_heading_deg,
                    w.cam_pitch_deg,
                    w.cam_fov_deg,
                    w.clock_h % 24,
                    w.clock_m % 60,
                    w.clock_s % 60,
                    active_weather_idx(w),
                    r.vram_mb,
                    r.commit_mb,
                );
            }
        }

        // 5. Write teleport.txt, mem_ledger.txt, and mark.json (with embedded mem_vram_ledger)
        let tp_line = format_teleport_preset(req.mark_idx, &req.mark_world);
        let _ = std::fs::write(req.mark_dir.join("teleport.txt"), format!("{tp_line}\n"));
        let ledger_txt = crate::mem_pressure::format_ledger_text(&req.mem_ledger);
        let _ = std::fs::write(req.mark_dir.join("mem_ledger.txt"), ledger_txt);
        let ledger_json = crate::mem_pressure::format_ledger_json_object(&req.mem_ledger);

        let w = &req.mark_world;
        let json = format!(
            "{{\n  \"mark_index\": {},\n  \"frame\": {},\n  \"wf\": {},\n  \"qpc_raw\": {},\n  \"qpc_freq_hz\": {:.0},\n  \"t_sec\": {:.4},\n  \"t_anc\": {:.4},\n  \"mode\": \"{}\",\n  \"resolution\": [{} , {}],\n  \"codec\": \"h264_d3d12_main_cqp\",\n  \"clip_frames\": {},\n  \"clip_span_sec\": {:.3},\n  \"clip_mp4_bytes\": {},\n  \"clip_gaps\": {},\n  \"png_ok\": {},\n  \"telemetry_rows\": {},\n  \"telemetry_span_sec\": {:.3},\n  \"video_ring_bytes\": {},\n  \"encoded_total\": {},\n  \"dropped_3d\": {},\n  \"dropped_boot\": {},\n  \"teleport\": \"{}\",\n  \"mem_vram_ledger\": {},\n  \"world\": {{\n    \"valid\": {},\n    \"ped\": [{:.3}, {:.3}, {:.3}],\n    \"ped_heading_deg\": {:.2},\n    \"cam\": [{:.3}, {:.3}, {:.3}],\n    \"cam_heading_deg\": {:.2},\n    \"cam_pitch_deg\": {:.2},\n    \"cam_fov_deg\": {:.2},\n    \"clock\": \"{:02}:{:02}:{:02}\",\n    \"clock_paused\": {},\n    \"weather_prev\": {},\n    \"weather_next\": {},\n    \"weather_interp\": {:.3},\n    \"weather_hash\": \"{:#010x}\"\n  }}\n}}\n",
            req.mark_idx,
            req.mark_frame,
            req.mark_wf,
            req.mark_qpc,
            req.qpc_freq_hz,
            req.mark_t_sec,
            req.mark_t_anc,
            req.mark_mode,
            job.video_width,
            job.video_height,
            clip_frames,
            clip_span_sec,
            mp4_bytes,
            clip_gaps,
            png_ok,
            req.telemetry.len(),
            tel_span_sec,
            job.video_ring_bytes,
            job.encoded_total,
            job.dropped_3d,
            job.dropped_boot,
            tp_line.replace('\\', "\\\\").replace('"', "\\\""),
            ledger_json,
            w.valid != 0,
            w.ped_x,
            w.ped_y,
            w.ped_z,
            w.ped_heading_deg,
            w.cam_x,
            w.cam_y,
            w.cam_z,
            w.cam_heading_deg,
            w.cam_pitch_deg,
            w.cam_fov_deg,
            w.clock_h % 24,
            w.clock_m % 60,
            w.clock_s % 60,
            w.clock_paused,
            w.weather_prev,
            w.weather_next,
            w.weather_interp,
            w.weather_hash,
        );
        let _ = std::fs::write(req.mark_dir.join("mark.json"), json);

        safety::log_line(&format!(
            "[USER_MARK_SAVED] #{} dir={} png_ok={} clip=({}f/{:.2}s/{:.2}MiB/gaps={}) tel=({}f/{:.2}s) ring={:.1}MiB dropped_3d={} dropped_boot={} write_ms={:.1}",
            req.mark_idx,
            req.mark_dir.display(),
            png_ok,
            clip_frames,
            clip_span_sec,
            mp4_bytes as f64 / (1024.0 * 1024.0),
            clip_gaps,
            req.telemetry.len(),
            tel_span_sec,
            job.video_ring_bytes as f64 / (1024.0 * 1024.0),
            job.dropped_3d,
            job.dropped_boot,
            t0.elapsed().as_secs_f64() * 1000.0,
        ));
        INFLIGHT_MARKS.fetch_sub(1, Ordering::AcqRel);
    }

    if !ev.0.is_null() {
        unsafe {
            let _ = CloseHandle(ev.0);
        }
    }
}

fn encode_thread_main(
    rx: std::sync::mpsc::Receiver<EncodeCmd>,
    writer_tx: std::sync::mpsc::Sender<WriteJob>,
    mut encoder: Option<D3d12H264Encoder>,
    main_fence: ID3D12Fence,
    slot_busy: [Arc<AtomicBool>; VIDEO_RING_SLOTS],
    width: u32,
    height: u32,
) {
    let keep_sec = target_keep_sec();
    let mut pending: VecDeque<EncodedSlotPending> = VecDeque::with_capacity(VIDEO_RING_SLOTS);
    let mut ring: VecDeque<SharedPacket> = VecDeque::with_capacity(2048);
    let mut ring_bytes: usize = 0;
    let mut enc_err_logged = false;

    let drain_one = |enc: &D3d12H264Encoder,
                     pending: &mut VecDeque<EncodedSlotPending>,
                     ring: &mut VecDeque<SharedPacket>,
                     ring_bytes: &mut usize,
                     enc_err_logged: &mut bool| {
        if let Some(p) = pending.pop_front() {
            let slot = p.slot;
            match enc.collect_encoded(&p) {
                Ok(pkt) => {
                    let sz = pkt.annexb_vcl.len();
                    *ring_bytes += sz;
                    ring.push_back(SharedPacket {
                        frame: pkt.frame,
                        wf_cur: pkt.wf_cur,
                        qpc_raw: pkt.qpc_raw,
                        t_sec: pkt.t_sec,
                        t_anc: pkt.t_anc,
                        dt_ms: pkt.dt_ms,
                        is_idr: pkt.is_idr,
                        annexb_vcl: Arc::new(pkt.annexb_vcl),
                    });
                    ENCODED_ENC_FRAMES.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => {
                    if !*enc_err_logged {
                        *enc_err_logged = true;
                        safety::log_line(&format!("USER_MARK: collect_encoded error: {e}"));
                    }
                }
            }
            slot_busy[slot].store(false, Ordering::Release);

            // Evict oldest complete GOP(s) while keeping >= keep_sec AND <= MAX_VIDEO_RING_BYTES
            loop {
                if ring.len() < 2 {
                    break;
                }
                // Find the next IDR after index 0
                let next_idr = ring.iter().enumerate().skip(1).find(|(_, x)| x.is_idr).map(|(i, _)| i);
                let Some(cut) = next_idr else { break };
                let last_t = ring.back().unwrap().t_sec;
                let after_cut_span = last_t - ring[cut].t_sec;
                let over_time = after_cut_span >= keep_sec + 1.0;
                let over_mem = *ring_bytes > MAX_VIDEO_RING_BYTES;
                if over_time || over_mem {
                    for _ in 0..cut {
                        if let Some(old) = ring.pop_front() {
                            *ring_bytes = ring_bytes.saturating_sub(old.annexb_vcl.len());
                        }
                    }
                } else {
                    break;
                }
            }
        }
    };

    loop {
        let cmd = if pending.is_empty() {
            match rx.recv() {
                Ok(c) => c,
                Err(_) => break,
            }
        } else {
            match rx.try_recv() {
                Ok(c) => c,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    // Eagerly drain the oldest in-flight encode slot (~2.4 ms on HW) so slot_busy
                    // clears well before the next Present arrives, preventing false slot-busy drops.
                    if let Some(ref enc) = encoder {
                        drain_one(enc, &mut pending, &mut ring, &mut ring_bytes, &mut enc_err_logged);
                    } else {
                        pending.clear();
                    }
                    continue;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            }
        };
        match cmd {
            EncodeCmd::Frame {
                slot,
                main_fv,
                frame,
                wf_cur,
                qpc_raw,
                t_sec,
                t_anc,
                dt_ms,
            } => {
                if let Some(ref mut enc) = encoder {
                    // Keep at most (VIDEO_RING_SLOTS - 1) in flight so slot reuse never collides
                    while pending.len() >= VIDEO_RING_SLOTS - 1 {
                        drain_one(enc, &mut pending, &mut ring, &mut ring_bytes, &mut enc_err_logged);
                    }
                    match enc.submit_slot(
                        slot,
                        Some((&main_fence, main_fv)),
                        frame,
                        wf_cur,
                        qpc_raw,
                        t_sec,
                        t_anc,
                        dt_ms,
                    ) {
                        Ok(p) => pending.push_back(p),
                        Err(e) => {
                            slot_busy[slot].store(false, Ordering::Release);
                            if !enc_err_logged {
                                enc_err_logged = true;
                                safety::log_line(&format!("USER_MARK: submit_slot error: {e}"));
                            }
                        }
                    }
                } else {
                    slot_busy[slot].store(false, Ordering::Release);
                }
            }
            EncodeCmd::TriggerMark(req) => {
                // Drain all pending encodes up to and including the marked frame!
                if let Some(ref enc) = encoder {
                    while !pending.is_empty() {
                        drain_one(enc, &mut pending, &mut ring, &mut ring_bytes, &mut enc_err_logged);
                    }
                }
                // Snapshot compressed GOP packets (zero-copy Arc::clone!) starting from latest IDR >= 15s back
                let mut snap_pkts: Vec<SharedPacket> = Vec::new();
                if let Some(last) = ring.back() {
                    let want_start_t = last.t_sec - keep_sec;
                    let mut start_idx = 0usize;
                    for (i, p) in ring.iter().enumerate() {
                        if p.is_idr && p.t_sec <= want_start_t {
                            start_idx = i;
                        }
                    }
                    // Ensure clip starts on an IDR
                    if !ring[start_idx].is_idr {
                        if let Some(first_idr) = ring.iter().position(|p| p.is_idr) {
                            start_idx = first_idr;
                        }
                    }
                    snap_pkts.reserve(ring.len().saturating_sub(start_idx));
                    for p in ring.iter().skip(start_idx) {
                        snap_pkts.push(p.clone());
                    }
                }
                let (sps, pps) = encoder
                    .as_ref()
                    .map(|e| (e.sps_nal.clone(), e.pps_nal.clone()))
                    .unwrap_or_default();
                let _ = writer_tx.send(WriteJob {
                    req,
                    video_width: width,
                    video_height: height,
                    sps_nal: sps,
                    pps_nal: pps,
                    packets: snap_pkts,
                    dropped_3d: DROPPED_ENC_3D_FRAMES.load(Ordering::Relaxed),
                    dropped_boot: DROPPED_ENC_BOOT_FRAMES.load(Ordering::Relaxed),
                    encoded_total: ENCODED_ENC_FRAMES.load(Ordering::Relaxed),
                    video_ring_bytes: ring_bytes,
                });
            }
            EncodeCmd::Shutdown => {
                if let Some(ref enc) = encoder {
                    while !pending.is_empty() {
                        drain_one(enc, &mut pending, &mut ring, &mut ring_bytes, &mut enc_err_logged);
                    }
                }
                break;
            }
        }
    }
    drop(writer_tx);
}

#[cold]
fn init_runtime(g: &device::NativeGpu, width: u32, height: u32) -> UserMarkRuntime {
    let sdir = session_dir();
    let (qp_i, qp_p) = configured_qp();
    let max_h = configured_max_enc_height();
    let max_fps = configured_max_enc_fps();
    let (enc_width, enc_height) = compute_scaled_encode_dims(width, height, max_h);
    let gop_len = if max_fps > 0.0 {
        (max_fps.round() as u32 * 2).clamp(30, DEFAULT_GOP_LEN)
    } else {
        DEFAULT_GOP_LEN
    };
    let enc_res = if safety::adapter_is_warp() {
        Err("WARP adapter has no hardware D3D12 Video Encoder".to_string())
    } else {
        D3d12H264Encoder::new_scaled(
            &g.device, width, height, enc_width, enc_height, qp_i, qp_p, gop_len,
        )
    };

    let (has_video_enc, rgba_inputs, encoder_opt) = match enc_res {
        Ok(enc) => {
            safety::log_line(&format!(
                "USER_MARK: initialized native D3D12 H.264 replay encoder (src={width}x{height} -> enc={enc_width}x{enc_height} max_fps={max_fps:.0} Main CQP={qp_i}/{qp_p} gop={gop_len} cabac={} dpb_arr={} vram={:.1}MiB rb_ram={:.1}MiB ring_cap={}MiB key=VK_{:#x} session={})",
                enc.cabac,
                enc.dpb_is_array,
                enc.vram_bytes as f64 / (1024.0 * 1024.0),
                enc.readback_ram_bytes as f64 / (1024.0 * 1024.0),
                MAX_VIDEO_RING_BYTES / (1024 * 1024),
                hotkey_vk(),
                sdir.display(),
            ));
            let arr: [ID3D12Resource; VIDEO_RING_SLOTS] =
                std::array::from_fn(|i| enc.rgba_inputs[i].clone());
            (true, Some(arr), Some(enc))
        }
        Err(reason) => {
            safety::log_line(&format!(
                "USER_MARK: running telemetry+PNG mode without HW video encoder ({reason}) | key=VK_{:#x} session={}",
                hotkey_vk(),
                sdir.display(),
            ));
            (false, None, None)
        }
    };

    // Single readback buffer for exact marked-frame lossless PNG
    let tdesc = windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC {
        Dimension: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: width as u64,
        Height: height,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: windows::Win32::Graphics::Direct3D12::D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let mut png_fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let mut png_bytes = 0u64;
    unsafe {
        g.device.GetCopyableFootprints(
            &tdesc,
            0,
            1,
            0,
            Some(&mut png_fp),
            None,
            None,
            Some(&mut png_bytes),
        );
    }
    let slot_busy: [Arc<AtomicBool>; VIDEO_RING_SLOTS] =
        std::array::from_fn(|_| Arc::new(AtomicBool::new(false)));
    let slot_busy_bg: [Arc<AtomicBool>; VIDEO_RING_SLOTS] =
        std::array::from_fn(|i| slot_busy[i].clone());

    let (writer_tx, writer_rx) = std::sync::mpsc::channel::<WriteJob>();
    let main_f_w = g.main_fence.clone();
    let _ = std::thread::Builder::new()
        .name("gta6-mark-writer".into())
        .spawn(move || writer_thread_main(writer_rx, main_f_w));

    let (enc_tx, enc_rx) = std::sync::mpsc::channel::<EncodeCmd>();
    let main_f_e = g.main_fence.clone();
    let enc_join = std::thread::Builder::new()
        .name("gta6-mark-encode".into())
        .spawn(move || {
            encode_thread_main(
                enc_rx,
                writer_tx,
                encoder_opt,
                main_f_e,
                slot_busy_bg,
                enc_width,
                enc_height,
            )
        })
        .ok();

    UserMarkRuntime {
        width,
        height,
        enc_width,
        enc_height,
        has_video_enc,
        rgba_inputs,
        slot_busy,
        next_slot: 0,
        last_enc_t_sec: -1.0,
        png_fp,
        png_rb_bytes: png_bytes,
        enc_tx,
        enc_join,
        telemetry_ring: VecDeque::with_capacity(TELEMETRY_RING_CAP),
        cached_vram_mb: 0.0,
        cached_commit_mb: 0.0,
        last_mem_poll_frame: 0,
        lowfps_streak_sec: 0.0,
        lowfps_last_trigger_sec: -1000.0,
        lowfps_captures_done: 0,
    }
}

/// Piggybacks a single on-VRAM `CopyResource(rgba_slot, backbuffer)` (and optional marked-frame
/// PNG `CopyTextureRegion`) onto `present.rs`'s existing `pres_cl` right before transitioning
/// `dst_backbuffer` to `PRESENT`. Uses `present::push_transition_barrier` consistently (zero
/// Enhanced+Legacy barrier mixing on `pres_cl`, and avoids a redundant `-> PRESENT -> COPY_SOURCE`
/// round-trip on captured frames).
pub fn prepare_present_copy(
    g: &device::NativeGpu,
    plist: &ID3D12GraphicsCommandList,
    dst_backbuffer: &ID3D12Resource,
    dst_cur_state: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES,
    dst_cur_lay: i32,
    width: u32,
    height: u32,
    wf_cur: u64,
) -> Option<PreparedPresentMark> {
    if !enabled() || width < 64 || height < 64 {
        return None;
    }
    poll_auto_triggers();

    let mtx = RUNTIME.get_or_init(|| Mutex::new(None));
    let mut guard = mtx.lock();
    if let Some(existing) = guard.as_mut() {
        if existing.width != width || existing.height != height {
            safety::log_line(&format!(
                "USER_MARK: resolution changed {}x{} -> {}x{}, reinitializing replay encoder",
                existing.width, existing.height, width, height
            ));
            let _ = existing.enc_tx.send(EncodeCmd::Shutdown);
            if let Some(j) = existing.enc_join.take() {
                let _ = j.join();
            }
            *guard = None;
        }
    }
    if guard.is_none() {
        *guard = Some(init_runtime(g, width, height));
    }
    let rt = guard.as_mut()?;

    let mark_triggered = PENDING_TRIGGER.swap(false, Ordering::AcqRel);
    let dims_ok = rt.width == width && rt.height == height;

    // 1. Pick a free video input slot (non-blocking!), skipping BOOT/PAUSE menus and capping
    //    cadence to `configured_max_enc_fps()` (default 30 fps) to cut GPU copy + HW encode
    //    bandwidth ~8x at 1440p. Always force-encode on `mark_triggered` so the marked frame is
    //    guaranteed present in `clip.mp4`.
    let mut enc_slot = None;
    let now_t_sec = safety::elapsed_ms() as f64 / 1000.0;
    let max_fps = configured_max_enc_fps();
    let in_active_3d = wf_cur > 0 && !is_game_paused_fast();
    let cadence_ok = if max_fps <= 0.0 || rt.last_enc_t_sec < 0.0 {
        true
    } else {
        let min_dt = (1.0 / max_fps) - 0.002;
        (now_t_sec - rt.last_enc_t_sec) >= min_dt
    };
    let should_encode = mark_triggered || (in_active_3d && cadence_ok);
    if rt.has_video_enc && dims_ok && should_encode {
        let cand = rt.next_slot;
        if !rt.slot_busy[cand].load(Ordering::Acquire) {
            rt.slot_busy[cand].store(true, Ordering::Release);
            rt.next_slot = (cand + 1) % VIDEO_RING_SLOTS;
            rt.last_enc_t_sec = now_t_sec;
            enc_slot = Some(cand);
        } else if wf_cur > 0 {
            DROPPED_ENC_3D_FRAMES.fetch_add(1, Ordering::Relaxed);
        } else {
            DROPPED_ENC_BOOT_FRAMES.fetch_add(1, Ordering::Relaxed);
        }
    }

    // 2. If marked on this frame, allocate exact-frame PNG readback buffer on demand (freed on write complete)
    let mut png_cap = None;
    if mark_triggered && dims_ok && rt.png_rb_bytes > 0 {
        if let Some(rb) = mem_support::create_buffer_raw(
            &g.device,
            rt.png_rb_bytes,
            D3D12_HEAP_TYPE_READBACK,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        ) {
            png_cap = Some(MarkPngCapture {
                rb,
                wait_main_fv: 0,
                w: width,
                h: height,
                pitch: rt.png_fp.Footprint.RowPitch as usize,
            });
        }
    }

    if enc_slot.is_none() && png_cap.is_none() && !mark_triggered {
        return None;
    }

    // Record copies inside `pres_cl` directly from `(dst_cur_state, dst_cur_lay)` to `COPY_SOURCE`,
    // then transition straight to `PRESENT` using `present::push_transition_barrier` so Enhanced
    // Barriers and Legacy barriers are never mixed on the same command list.
    let mut did_transition_to_present = false;
    if enc_slot.is_some() || png_cap.is_some() {
        crate::present::push_transition_barrier(
            plist,
            dst_backbuffer,
            dst_cur_state,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            dst_cur_lay,
            7,
        );
        if let (Some(s), Some(rgba_arr)) = (enc_slot, &rt.rgba_inputs) {
            crate::present::push_transition_barrier(
                plist,
                &rgba_arr[s],
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_DEST,
                0,
                8,
            );
        }
        unsafe {
            if let (Some(s), Some(rgba_arr)) = (enc_slot, &rt.rgba_inputs) {
                plist.CopyResource(&rgba_arr[s], dst_backbuffer);
            }
            if let Some(ref cap) = png_cap {
                let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: ManuallyDrop::new(Some(cap.rb.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: rt.png_fp,
                    },
                };
                let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: ManuallyDrop::new(Some(dst_backbuffer.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                let bx = D3D12_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: width,
                    bottom: height,
                    back: 1,
                };
                plist.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, Some(&bx));
                ManuallyDrop::drop(&mut { dst_loc }.pResource);
                ManuallyDrop::drop(&mut { src_loc }.pResource);
            }
        }
        if let (Some(s), Some(rgba_arr)) = (enc_slot, &rt.rgba_inputs) {
            crate::present::push_transition_barrier(
                plist,
                &rgba_arr[s],
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_COMMON,
                8,
                0,
            );
        }
        crate::present::push_transition_barrier(
            plist,
            dst_backbuffer,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_PRESENT,
            7,
            0,
        );
        did_transition_to_present = true;
    }

    Some(PreparedPresentMark {
        enc_slot,
        mark_triggered,
        png_cap,
        did_transition_to_present,
    })
}

/// Called once per frame after `Present` completes and `stutter` drains per-frame atomics.
pub fn on_frame_presented(
    frame: u64,
    wf_cur: u64,
    qpc_raw: u64,
    qpc_freq_hz: f64,
    t_anc: f64,
    frame_ms: f64,
    main_fv: u64,
    draws_per_frame: u64,
    mesh_per_frame: u64,
    sub: MarkSubsysCounters,
    prep: Option<PreparedPresentMark>,
) {
    if !enabled() {
        return;
    }
    let Some(mtx) = RUNTIME.get() else {
        return;
    };
    let mut guard = mtx.lock();
    let Some(rt) = guard.as_mut() else {
        return;
    };

    let t_sec = safety::elapsed_ms() as f64 / 1000.0;
    let world = *LATEST_WORLD.lock();
    let mode = infer_scene_mode(wf_cur, mesh_per_frame, &world);

    // Refresh cached process/VRAM MB cheaply once every 30 frames (~0.3s)
    if frame == 1 || frame.saturating_sub(rt.last_mem_poll_frame) >= 30 {
        rt.last_mem_poll_frame = frame;
        let (_ws, _pws, cm, _pcm) = safety::process_memory_mib();
        rt.cached_commit_mb = cm as f32;
        if let Some(g) = device::try_gpu() {
            let mut vmi = windows::Win32::Graphics::Dxgi::DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            if unsafe {
                g.adapter.QueryVideoMemoryInfo(
                    0,
                    windows::Win32::Graphics::Dxgi::DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
                    &mut vmi,
                )
            }
            .is_ok()
            {
                rt.cached_vram_mb = (vmi.CurrentUsage as f64 / (1024.0 * 1024.0)) as f32;
            }
        }
    }

    // 1. Push into >= 30s pre-allocated telemetry ring (0 heap alloc after warm-up)
    if rt.telemetry_ring.len() >= TELEMETRY_RING_CAP {
        rt.telemetry_ring.pop_front();
    }
    rt.telemetry_ring.push_back(TelemetryRow {
        frame,
        wf_cur,
        qpc_raw,
        t_sec,
        t_anc,
        frame_ms,
        mode,
        sub,
        draws_per_frame,
        mesh_per_frame,
        vram_mb: rt.cached_vram_mb,
        commit_mb: rt.cached_commit_mb,
        world,
    });
    while rt.telemetry_ring.len() > 2
        && (t_sec - rt.telemetry_ring.front().unwrap().t_sec) > TELEMETRY_KEEP_SEC + 2.0
    {
        rt.telemetry_ring.pop_front();
    }

    // 2. Dispatch async video encode job for this frame
    let (mut mark_triggered, mut png_cap) = (false, None);
    if let Some(mut p) = prep {
        if let Some(slot) = p.enc_slot {
            if rt
                .enc_tx
                .send(EncodeCmd::Frame {
                    slot,
                    main_fv,
                    frame,
                    wf_cur,
                    qpc_raw,
                    t_sec,
                    t_anc,
                    dt_ms: frame_ms,
                })
                .is_err()
            {
                rt.slot_busy[slot].store(false, Ordering::Release);
            }
        }
        mark_triggered = p.mark_triggered;
        if let Some(ref mut c) = p.png_cap {
            c.wait_main_fv = main_fv;
        }
        png_cap = p.png_cap;
    }

    // 3. If mark triggered on this frame, emit log marker & dispatch non-blocking background dump
    if mark_triggered {
        let idx = MARK_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        let mark_dir = session_dir().join(format!("mark_{idx:03}_t{:.1}s_f{frame}", t_sec));
        let pass_top_path = mark_dir.join("gpu_pass_top.txt");
        safety::log_line(&format!(
            "[USER_MARK] #{idx} frame={frame} wf={wf_cur} t_sec={t_sec:.3} t_anc={t_anc:.3} qpc={qpc_raw} mode={mode} pos=({:.2},{:.2},{:.2}) cam=({:.1},{:.1}) clock={:02}:{:02} weather={} dir={}",
            world.ped_x,
            world.ped_y,
            world.ped_z,
            world.cam_heading_deg,
            world.cam_pitch_deg,
            world.clock_h % 24,
            world.clock_m % 60,
            active_weather_idx(&world),
            mark_dir.display(),
        ));
        let tel_snap: Vec<TelemetryRow> = rt.telemetry_ring.iter().copied().collect();
        let mem_ledger = crate::mem_pressure::live_snapshot();
        INFLIGHT_MARKS.fetch_add(1, Ordering::AcqRel);
        let req = MarkDumpRequest {
            mark_idx: idx,
            mark_dir,
            mark_frame: frame,
            mark_wf: wf_cur,
            mark_qpc: qpc_raw,
            mark_t_sec: t_sec,
            mark_t_anc: t_anc,
            mark_mode: mode,
            mark_world: world,
            qpc_freq_hz,
            telemetry: tel_snap,
            png_cap,
            mem_ledger,
        };
        if rt.enc_tx.send(EncodeCmd::TriggerMark(req)).is_err() {
            INFLIGHT_MARKS.fetch_sub(1, Ordering::AcqRel);
        }
        // Automatically capture a 3.0 s hardware GPU Pass Top + sensor snapshot into the mark dir
        // with zero idle overhead outside this short burst.
        crate::profile::trigger_ondemand_pass_capture(pass_top_path, "F9_USER_MARK", 3.0);
    }

    // 4. Rate-limited sustained low-FPS auto-capture (<35 fps continuously for >=8s in 3D_WORLD,
    //    max 2 per session, >=120s cooldown) so GPU-bound slowdowns carry Pass Top + sensor data
    //    automatically in the feedback zip without requiring any player env vars.
    if mode == "3D_WORLD"
        && t_anc >= 20.0
        && frame_ms.is_finite()
        && frame_ms > 0.0
        && frame_ms < 500.0
        && rt.lowfps_captures_done < AUTO_LOW_FPS_MAX_PER_SESSION
    {
        if frame_ms >= AUTO_LOW_FPS_THRESHOLD_MS {
            rt.lowfps_streak_sec += frame_ms / 1000.0;
            if rt.lowfps_streak_sec >= AUTO_LOW_FPS_SUSTAIN_SEC
                && (t_sec - rt.lowfps_last_trigger_sec) >= AUTO_LOW_FPS_COOLDOWN_SEC
            {
                let next_n = rt.lowfps_captures_done + 1;
                let out_path = session_dir().join(format!(
                    "auto_lowfps_{next_n:02}_t{:.0}s_gpu_pass_top.txt",
                    t_sec
                ));
                if crate::profile::trigger_ondemand_pass_capture(
                    out_path,
                    "AUTO_LOW_FPS",
                    3.0,
                ) {
                    rt.lowfps_captures_done = next_n;
                    rt.lowfps_last_trigger_sec = t_sec;
                    rt.lowfps_streak_sec = 0.0;
                }
            }
        } else {
            rt.lowfps_streak_sec = (rt.lowfps_streak_sec - (frame_ms / 1000.0) * 2.0).max(0.0);
        }
    } else if mode != "3D_WORLD" {
        rt.lowfps_streak_sec = 0.0;
    }
}

/// Waits cleanly (up to 6 s) on game exit so any in-flight background mark finishes flushing to disk.
pub fn flush_on_exit(reason: &str) {
    if !enabled() {
        return;
    }
    if let Some(mtx) = RUNTIME.get() {
        let join = {
            let mut g = mtx.lock();
            if let Some(rt) = g.as_mut() {
                let _ = rt.enc_tx.send(EncodeCmd::Shutdown);
                rt.enc_join.take()
            } else {
                None
            }
        };
        if let Some(j) = join {
            let _ = j.join();
        }
    }
    let t0 = Instant::now();
    while INFLIGHT_MARKS.load(Ordering::Acquire) > 0 && t0.elapsed().as_secs_f64() < 6.0 {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    safety::log_line(&format!(
        "USER_MARK_SUMMARY [{reason}]: marks={} encoded={} dropped_3d={} dropped_boot={} inflight={} session={}",
        MARK_SEQ.load(Ordering::Relaxed),
        ENCODED_ENC_FRAMES.load(Ordering::Relaxed),
        DROPPED_ENC_3D_FRAMES.load(Ordering::Relaxed),
        DROPPED_ENC_BOOT_FRAMES.load(Ordering::Relaxed),
        INFLIGHT_MARKS.load(Ordering::Relaxed),
        session_dir().display(),
    ));
}

#[cfg(test)]
pub fn format_mark_teleport_for_test(idx: u32, w: &UserMarkWorldC) -> String {
    format_teleport_preset(idx, w)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teleport_preset_roundtrip_format() {
        let w = UserMarkWorldC {
            valid: 1,
            gp_cam_active: 1,
            ped_x: -649.6,
            ped_y: -195.0,
            ped_z: 3.38,
            ped_heading_deg: 178.0,
            cam_heading_deg: 175.5,
            cam_pitch_deg: -2.25,
            dir_heading_deg: 175.5,
            dir_pitch_deg: -2.25,
            clock_h: 13,
            clock_m: 45,
            weather_prev: 58,
            weather_next: 58,
            weather_interp: 0.0,
            ..Default::default()
        };
        let s = format_mark_teleport_for_test(1, &w);
        assert_eq!(s, "@raw:mark_001:-649.600:-195.000:2.880:175.50:-2.25:1:13_45:58:178.00");
    }
}
