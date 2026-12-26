//! Default-OFF Diagnostic Input Recorder & Replayer (`GTA6_INPUT_RECORD`, `GTA6_INPUT_REPLAY`).
//!
//! Strictly opt-in via environment variables:
//!   - `GTA6_INPUT_RECORD=<path.g6in>`
//!       Records every game-read `PcGamepadState` (all 14 buttons + 6 continuous analog axes)
//!       and every active `ioKeyboard` RAGE key index (256-bit state) on each
//!       `CGameSkeleton::Update(2) -> ioPad::PollSlots` tick, plus companion trajectory
//!       `<path.g6in>.pos.tsv`.
//!   - `GTA6_INPUT_REPLAY=<path.g6in>`
//!       Replays a `.g6in` recording from the identical starting state (save snapshot + restored
//!       `START_CLOCK`, `START_WEATHER`, `START_CAM`), isolating host physical/script input once
//!       3D starts and writing replay trajectory to `GTA6_REPLAY_POS_OUT` (if set).
//!
//! Zero overhead when OFF: `mode_fast()` checks a single cached `AtomicU8` (`1 = Off`), so when
//! neither env var is set there are ZERO calls, ZERO mutexes, ZERO allocations, and ZERO I/O.
//!
//! Timebase: `sim_clamped_ms` — accumulates `min(wall_dt_ms, 100.0)` per `ioPad::PollSlots` tick
//! (matching RAGE's clamped-dt variable-timestep physics loop so replay stays time-aligned across
//! frame-rate differences without jumping forward across single-frame hitches). Replay linearly
//! interpolates continuous analog axes and OR-unions button masks across `(prev_t, cur_t]` so
//! short button taps are never dropped.

use parking_lot::Mutex;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::diag_teleport::{self, WorldSnapshot};
use crate::pc_input::{
    PcGamepadState, native_anchor_elapsed_ms, native_teleport_settled_elapsed_ms,
};
use crate::pc_log;

/// Mode cache: 0 = uninitialized, 1 = off, 2 = record, 3 = replay.
static MODE: AtomicU8 = AtomicU8::new(0);
static FLUSHED: AtomicBool = AtomicBool::new(false);

/// Lock-free 256-bit RAGE keyboard state bridge between `gta6_pc_kb_update` and `on_pad_poll`.
static LIVE_KB_MASK: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];
static REPLAY_KB_MASK: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];
static REPLAY_KB_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Lock-free live mouse delta & button bridge from `pc_kbm` for source-separated `.g6in` v2 recording.
static LIVE_MOUSE_DX: AtomicI64 = AtomicI64::new(0);
static LIVE_MOUSE_DY: AtomicI64 = AtomicI64::new(0);
static LIVE_MOUSE_BTNS: AtomicU8 = AtomicU8::new(0);

#[inline]
pub fn publish_live_mouse(dx: i64, dy: i64, btns: u8) {
    if mode_fast() != 2 {
        return;
    }
    if dx != 0 {
        LIVE_MOUSE_DX.fetch_add(dx, Ordering::Relaxed);
    }
    if dy != 0 {
        LIVE_MOUSE_DY.fetch_add(dy, Ordering::Relaxed);
    }
    LIVE_MOUSE_BTNS.store(btns, Ordering::Relaxed);
}

fn take_live_mouse() -> (i64, i64, u8) {
    let dx = LIVE_MOUSE_DX.swap(0, Ordering::Relaxed);
    let dy = LIVE_MOUSE_DY.swap(0, Ordering::Relaxed);
    let btns = LIVE_MOUSE_BTNS.load(Ordering::Relaxed);
    (dx, dy, btns)
}

fn format_input_sources(gp: &PcGamepadState, kb_mask: [u64; 4], mdx: i64, mdy: i64, mbtns: u8) -> &'static str {
    let has_pad = gp.buttons != 0
        || gp.left_trigger != 0.0
        || gp.right_trigger != 0.0
        || gp.left_thumb_x != 0.0
        || gp.left_thumb_y != 0.0
        || gp.right_thumb_x != 0.0
        || gp.right_thumb_y != 0.0;
    let has_kb = kb_mask != [0; 4];
    let has_mouse = mdx != 0 || mdy != 0 || mbtns != 0;
    match (has_pad, has_kb, has_mouse) {
        (false, false, false) => "none",
        (true, false, false) => "pad",
        (false, true, false) => "keyboard",
        (false, false, true) => "mouse",
        (true, true, false) => "pad,keyboard",
        (true, false, true) => "pad,mouse",
        (false, true, true) => "keyboard,mouse",
        (true, true, true) => "pad,keyboard,mouse",
    }
}

const MAX_SIM_STEP_MS: f64 = 100.0;
const POS_INTERVAL_MS: f64 = 250.0;
const FLUSH_INTERVAL_SEC: f64 = 2.0;

#[inline]
pub fn mode_fast() -> u8 {
    let m = MODE.load(Ordering::Relaxed);
    if m != 0 {
        return m;
    }
    init_mode_slow()
}

#[cold]
fn init_mode_slow() -> u8 {
    let rec = std::env::var("GTA6_INPUT_RECORD")
        .ok()
        .is_some_and(|s| !s.trim().is_empty() && s.trim() != "0");
    let rep = std::env::var("GTA6_INPUT_REPLAY")
        .ok()
        .is_some_and(|s| !s.trim().is_empty() && s.trim() != "0");
    let m = if rep {
        3u8
    } else if rec {
        2u8
    } else {
        1u8
    };
    MODE.store(m, Ordering::Release);
    m
}

#[inline]
pub fn is_active() -> bool {
    mode_fast() > 1
}

#[inline]
pub fn is_replay_kb_active() -> bool {
    mode_fast() == 3 && REPLAY_KB_ACTIVE.load(Ordering::Acquire)
}

#[inline]
pub fn publish_live_kb_mask(mask: [u64; 4]) {
    if mode_fast() != 2 {
        return;
    }
    for i in 0..4 {
        LIVE_KB_MASK[i].store(mask[i], Ordering::Relaxed);
    }
}

#[inline]
pub fn read_replay_kb_mask() -> [u64; 4] {
    [
        REPLAY_KB_MASK[0].load(Ordering::Relaxed),
        REPLAY_KB_MASK[1].load(Ordering::Relaxed),
        REPLAY_KB_MASK[2].load(Ordering::Relaxed),
        REPLAY_KB_MASK[3].load(Ordering::Relaxed),
    ]
}

fn store_replay_kb_mask(mask: [u64; 4], active: bool) {
    for i in 0..4 {
        REPLAY_KB_MASK[i].store(mask[i], Ordering::Relaxed);
    }
    REPLAY_KB_ACTIVE.store(active, Ordering::Release);
}

fn read_live_kb_mask() -> [u64; 4] {
    [
        LIVE_KB_MASK[0].load(Ordering::Relaxed),
        LIVE_KB_MASK[1].load(Ordering::Relaxed),
        LIVE_KB_MASK[2].load(Ordering::Relaxed),
        LIVE_KB_MASK[3].load(Ordering::Relaxed),
    ]
}

fn format_kb_mask(mask: [u64; 4]) -> String {
    if mask == [0; 4] {
        return "-".to_string();
    }
    let mut parts: Vec<String> = Vec::new();
    for (w_idx, &word) in mask.iter().enumerate() {
        let mut w = word;
        while w != 0 {
            let bit = w.trailing_zeros() as usize;
            let key = w_idx * 64 + bit;
            parts.push(format!("{key:02x}"));
            w &= w - 1;
        }
    }
    if parts.is_empty() {
        "-".to_string()
    } else {
        parts.join(",")
    }
}

fn parse_kb_mask(s: &str) -> [u64; 4] {
    let t = s.trim();
    if t.is_empty() || t == "-" {
        return [0; 4];
    }
    let mut mask = [0u64; 4];
    for tok in t.split(',') {
        if let Ok(k) = usize::from_str_radix(tok.trim(), 16) {
            if k < 256 {
                mask[k / 64] |= 1u64 << (k % 64);
            }
        }
    }
    mask
}

fn or_kb_mask(a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    [a[0] | b[0], a[1] | b[1], a[2] | b[2], a[3] | b[3]]
}

#[derive(Clone, Copy)]
struct RecordedSample {
    t_ms: f64,
    buttons: u32,
    lt: f32,
    rt: f32,
    lx: f32,
    ly: f32,
    rx: f32,
    ry: f32,
    kb: [u64; 4],
}

#[derive(Clone, Default)]
struct RecordingHeader {
    start_teleport: String,
    start_cam_h_deg: Option<f32>,
    start_cam_p_deg: Option<f32>,
    start_clock: Option<(u32, u32, u32, u8)>,
    start_weather: Option<(i32, i32, f32)>,
}

struct PosLogger {
    path: PathBuf,
    writer: Option<BufWriter<File>>,
    next_interval_ms: f64,
    logged_10s: bool,
    logged_30s: bool,
    logged_60s: bool,
    rows: u64,
}

impl PosLogger {
    fn create(path: PathBuf) -> Self {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut writer = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .ok()
            .map(|f| BufWriter::with_capacity(64 * 1024, f));
        if let Some(ref mut w) = writer {
            let _ = writeln!(
                w,
                "sim_t_ms\twall_t_ms\ttick\tped_x\tped_y\tped_z\tped_h_deg\tcam_h_deg\tcam_p_deg"
            );
            let _ = w.flush();
        }
        Self {
            path,
            writer,
            next_interval_ms: 0.0,
            logged_10s: false,
            logged_30s: false,
            logged_60s: false,
            rows: 0,
        }
    }

    fn maybe_log(&mut self, sim_t_ms: f64, wall_t_ms: f64, tick: u64, snap: &WorldSnapshot, force: bool) {
        let mut hit = force || sim_t_ms >= self.next_interval_ms;
        if !self.logged_10s && sim_t_ms >= 10_000.0 {
            self.logged_10s = true;
            hit = true;
        }
        if !self.logged_30s && sim_t_ms >= 30_000.0 {
            self.logged_30s = true;
            hit = true;
        }
        if !self.logged_60s && sim_t_ms >= 60_000.0 {
            self.logged_60s = true;
            hit = true;
        }
        if !hit {
            return;
        }
        while self.next_interval_ms <= sim_t_ms {
            self.next_interval_ms += POS_INTERVAL_MS;
        }
        if let Some(ref mut w) = self.writer {
            let _ = writeln!(
                w,
                "{sim_t_ms:.3}\t{wall_t_ms:.3}\t{tick}\t{:.4}\t{:.4}\t{:.4}\t{:.3}\t{:.3}\t{:.3}",
                snap.ped_x,
                snap.ped_y,
                snap.ped_z,
                snap.ped_heading_deg,
                snap.cam_heading_deg,
                snap.cam_pitch_deg,
            );
            self.rows += 1;
        }
    }

    fn flush(&mut self, sync: bool) {
        if let Some(ref mut w) = self.writer {
            let _ = w.flush();
            if sync {
                let _ = w.get_ref().sync_data();
            }
        }
    }
}

struct RecorderState {
    path: PathBuf,
    writer: Option<BufWriter<File>>,
    pos: PosLogger,
    started: bool,
    start_instant: Option<Instant>,
    last_tick_instant: Option<Instant>,
    last_flush_instant: Option<Instant>,
    sim_t_ms: f64,
    tick: u64,
    last_snap: Option<WorldSnapshot>,
}

struct ReplayerState {
    path: PathBuf,
    header: RecordingHeader,
    samples: Vec<RecordedSample>,
    pos: Option<PosLogger>,
    started: bool,
    finished_logged: bool,
    start_instant: Option<Instant>,
    last_tick_instant: Option<Instant>,
    last_flush_instant: Option<Instant>,
    prev_sim_t_ms: f64,
    sim_t_ms: f64,
    tick: u64,
    cursor: usize,
    restore_frames_left: u8,
    last_snap: Option<WorldSnapshot>,
}

enum Engine {
    Record(RecorderState),
    Replay(ReplayerState),
}

static STATE: OnceLock<Mutex<Option<Engine>>> = OnceLock::new();

fn spawn_ready_check(snap: &WorldSnapshot, t_anc: f64, has_tp: bool) -> bool {
    if has_tp {
        return native_teleport_settled_elapsed_ms() >= 0;
    }
    if t_anc < 1.5 || snap.switch_active != 0 || snap.warp_state != 0 || snap.load_scene_active != 0 {
        return false;
    }
    let dx = snap.cam_x - snap.ped_x;
    let dy = snap.cam_y - snap.ped_y;
    let dz = snap.cam_z - snap.ped_z;
    let cam_dist = (dx * dx + dy * dy + dz * dz).sqrt();
    // Save-load sky-to-house swoop starts ~40m away and drops to ~3-6m once gameplay control attaches.
    cam_dist < 12.0 || t_anc >= 16.5
}

fn companion_pos_path(rec_path: &Path) -> PathBuf {
    let mut s = rec_path.as_os_str().to_os_string();
    s.push(".pos.tsv");
    PathBuf::from(s)
}

fn load_recording_file(path: &Path) -> Result<(RecordingHeader, Vec<RecordedSample>), String> {
    let f = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let reader = BufReader::new(f);
    let mut hdr = RecordingHeader::default();
    let mut samples = Vec::with_capacity(4096);
    for line_res in reader.lines() {
        let line = line_res.map_err(|e| e.to_string())?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('#') {
            let toks: Vec<&str> = rest.split_whitespace().collect();
            if toks.is_empty() {
                continue;
            }
            match toks[0] {
                "START_TELEPORT" if toks.len() >= 2 => {
                    hdr.start_teleport = toks[1].to_string();
                }
                "START_POS" if toks.len() >= 7 => {
                    if let (Ok(ch), Ok(cp)) = (toks[5].parse::<f32>(), toks[6].parse::<f32>()) {
                        hdr.start_cam_h_deg = Some(ch);
                        hdr.start_cam_p_deg = Some(cp);
                    }
                }
                "START_CLOCK" if toks.len() >= 5 => {
                    if let (Ok(h), Ok(m), Ok(s), Ok(p)) = (
                        toks[1].parse::<u32>(),
                        toks[2].parse::<u32>(),
                        toks[3].parse::<u32>(),
                        toks[4].parse::<u8>(),
                    ) {
                        hdr.start_clock = Some((h, m, s, p));
                    }
                }
                "START_WEATHER" if toks.len() >= 4 => {
                    if let (Ok(wp), Ok(wn), Ok(wi)) = (
                        toks[1].parse::<i32>(),
                        toks[2].parse::<i32>(),
                        toks[3].parse::<f32>(),
                    ) {
                        hdr.start_weather = Some((wp, wn, wi));
                    }
                }
                _ => {}
            }
            continue;
        }
        let cols: Vec<&str> = trimmed.split('\t').collect();
        if cols.len() < 10 {
            continue;
        }
        let Ok(t_ms) = cols[0].parse::<f64>() else {
            continue;
        };
        let btn_str = cols[2].trim_start_matches("0x").trim_start_matches("0X");
        let buttons = u32::from_str_radix(btn_str, 16).unwrap_or(0);
        let lt = cols[3].parse::<f32>().unwrap_or(0.0);
        let rt = cols[4].parse::<f32>().unwrap_or(0.0);
        let lx = cols[5].parse::<f32>().unwrap_or(0.0);
        let ly = cols[6].parse::<f32>().unwrap_or(0.0);
        let rx = cols[7].parse::<f32>().unwrap_or(0.0);
        let ry = cols[8].parse::<f32>().unwrap_or(0.0);
        let kb = parse_kb_mask(cols[9]);
        samples.push(RecordedSample {
            t_ms,
            buttons,
            lt,
            rt,
            lx,
            ly,
            rx,
            ry,
            kb,
        });
    }
    if samples.is_empty() {
        return Err(format!("recording {} has 0 samples", path.display()));
    }
    Ok((hdr, samples))
}

fn init_engine() -> Option<Engine> {
    match mode_fast() {
        2 => {
            let raw = std::env::var("GTA6_INPUT_RECORD").ok()?;
            let path = PathBuf::from(raw.trim());
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let pos_path = companion_pos_path(&path);
            pc_log!(
                "[INPUT_REC] armed -> file='{}' pos='{}' (waiting for 3D SPAWN_READY)",
                path.display(),
                pos_path.display()
            );
            Some(Engine::Record(RecorderState {
                path,
                writer: None,
                pos: PosLogger::create(pos_path),
                started: false,
                start_instant: None,
                last_tick_instant: None,
                last_flush_instant: None,
                sim_t_ms: 0.0,
                tick: 0,
                last_snap: None,
            }))
        }
        3 => {
            let raw = std::env::var("GTA6_INPUT_REPLAY").ok()?;
            let path = PathBuf::from(raw.trim());
            match load_recording_file(&path) {
                Ok((header, samples)) => {
                    let dur_s = samples.last().map_or(0.0, |s| s.t_ms / 1000.0);
                    let pos_out = std::env::var("GTA6_REPLAY_POS_OUT")
                        .ok()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from);
                    pc_log!(
                        "[INPUT_REPLAY] loaded '{}' ({} samples, dur={:.2}s, tp='{}', clock={:?}, weather={:?}, pos_out={:?})",
                        path.display(),
                        samples.len(),
                        dur_s,
                        header.start_teleport,
                        header.start_clock,
                        header.start_weather,
                        pos_out,
                    );
                    Some(Engine::Replay(ReplayerState {
                        path,
                        header,
                        samples,
                        pos: pos_out.map(PosLogger::create),
                        started: false,
                        finished_logged: false,
                        start_instant: None,
                        last_tick_instant: None,
                        last_flush_instant: None,
                        prev_sim_t_ms: -1.0,
                        sim_t_ms: 0.0,
                        tick: 0,
                        cursor: 0,
                        restore_frames_left: 0,
                        last_snap: None,
                    }))
                }
                Err(e) => {
                    pc_log!("[INPUT_REPLAY] ERROR: {e}");
                    None
                }
            }
        }
        _ => None,
    }
}

fn eval_replay_sample(
    samples: &[RecordedSample],
    cursor: &mut usize,
    prev_t: f64,
    cur_t: f64,
) -> (PcGamepadState, [u64; 4], bool) {
    let last_t = samples.last().map_or(0.0, |s| s.t_ms);
    if cur_t > last_t {
        return (PcGamepadState::default(), [0; 4], true);
    }

    // Advance cursor so samples[cursor].t_ms <= cur_t < samples[cursor + 1].t_ms (when possible).
    let mut btn_union = 0u32;
    let mut kb_union = [0u64; 4];
    let mut saw_in_window = false;

    // Collect any samples in (prev_t, cur_t] to preserve short button taps.
    let mut scan = *cursor;
    while scan < samples.len() && samples[scan].t_ms <= cur_t {
        if samples[scan].t_ms > prev_t {
            btn_union |= samples[scan].buttons;
            kb_union = or_kb_mask(kb_union, samples[scan].kb);
            saw_in_window = true;
        }
        *cursor = scan;
        scan += 1;
    }

    let i0 = (*cursor).min(samples.len() - 1);
    let i1 = (i0 + 1).min(samples.len() - 1);
    let s0 = samples[i0];
    let s1 = samples[i1];

    let alpha = if i1 > i0 && s1.t_ms > s0.t_ms {
        ((cur_t - s0.t_ms) / (s1.t_ms - s0.t_ms)).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let lerp = |a: f32, b: f32| a + (b - a) * alpha;

    if !saw_in_window {
        btn_union = s0.buttons;
        kb_union = s0.kb;
    }

    let gp = PcGamepadState {
        buttons: btn_union,
        left_trigger: lerp(s0.lt, s1.lt),
        right_trigger: lerp(s0.rt, s1.rt),
        left_thumb_x: lerp(s0.lx, s1.lx),
        left_thumb_y: lerp(s0.ly, s1.ly),
        right_thumb_x: lerp(s0.rx, s1.rx),
        right_thumb_y: lerp(s0.ry, s1.ry),
    };
    (gp, kb_union, false)
}

/// Called from `pc_input::gta6_pc_pad_poll_state` AFTER `diag_teleport::on_main_update_poll`.
pub fn on_pad_poll(gp: &mut PcGamepadState) {
    if !is_active() || FLUSHED.load(Ordering::Relaxed) {
        return;
    }
    let anc_ms = native_anchor_elapsed_ms();
    if anc_ms < 0 {
        // Still on title menu / loading screen: allow menu navigation (manual or menuBootChords).
        return;
    }
    let t_anc = (anc_ms as f64) / 1000.0;
    let Some(snap) = diag_teleport::read_world_snapshot_pub() else {
        return;
    };
    let has_tp = diag_teleport::is_teleport_configured();

    let mut guard = STATE.get_or_init(|| Mutex::new(init_engine())).lock();
    let Some(engine) = guard.as_mut() else {
        return;
    };

    match engine {
        Engine::Record(rec) => {
            rec.last_snap = Some(snap);
            if !rec.started {
                if !spawn_ready_check(&snap, t_anc, has_tp) {
                    return;
                }
                let f = match OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&rec.path)
                {
                    Ok(f) => f,
                    Err(e) => {
                        pc_log!("[INPUT_REC] ERROR creating '{}': {e}", rec.path.display());
                        return;
                    }
                };
                let mut w = BufWriter::with_capacity(128 * 1024, f);
                let tp_name = diag_teleport::configured_teleport_name()
                    .unwrap_or_else(|| "none".to_string());
                let _ = writeln!(w, "# G6IN v2");
                let _ = writeln!(w, "# TIMEBASE sim_clamped_ms max_step_ms=100");
                let _ = writeln!(w, "# START_TELEPORT {tp_name}");
                let _ = writeln!(
                    w,
                    "# START_POS {:.4} {:.4} {:.4} {:.3} {:.3} {:.3}",
                    snap.ped_x,
                    snap.ped_y,
                    snap.ped_z,
                    snap.ped_heading_deg,
                    snap.cam_heading_deg,
                    snap.cam_pitch_deg
                );
                let _ = writeln!(
                    w,
                    "# START_CLOCK {} {} {} {}",
                    snap.clock_h, snap.clock_m, snap.clock_s, snap.clock_paused
                );
                let _ = writeln!(
                    w,
                    "# START_WEATHER {} {} {:.4}",
                    snap.weather_prev, snap.weather_next, snap.weather_interp
                );
                let _ = writeln!(w, "# COLUMNS t_ms tick buttons lt rt lx ly rx ry kb_hex mouse_dx mouse_dy mouse_btns source");
                let _ = w.flush();
                rec.writer = Some(w);
                rec.started = true;
                let now = Instant::now();
                rec.start_instant = Some(now);
                rec.last_tick_instant = Some(now);
                rec.last_flush_instant = Some(now);
                rec.sim_t_ms = 0.0;
                rec.tick = 0;
                if !has_tp {
                    diag_teleport::notify_native_teleport_settled_pub();
                }
                pc_log!(
                    "[INPUT_REC] STARTED -> '{}' t_anc={t_anc:.2}s tp='{tp_name}' ped=({:.3},{:.3},{:.3},h={:.2}) cam=(h={:.2},p={:.2}) clock={:02}:{:02}:{:02}(p={}) weather=({}->{}:{:.2})",
                    rec.path.display(),
                    snap.ped_x,
                    snap.ped_y,
                    snap.ped_z,
                    snap.ped_heading_deg,
                    snap.cam_heading_deg,
                    snap.cam_pitch_deg,
                    snap.clock_h,
                    snap.clock_m,
                    snap.clock_s,
                    snap.clock_paused,
                    snap.weather_prev,
                    snap.weather_next,
                    snap.weather_interp
                );
            } else {
                let now = Instant::now();
                let dt_ms = rec
                    .last_tick_instant
                    .map_or(0.0, |t0| now.duration_since(t0).as_secs_f64() * 1000.0);
                rec.last_tick_instant = Some(now);
                rec.sim_t_ms += dt_ms.min(MAX_SIM_STEP_MS);
                rec.tick += 1;
            }

            let wall_ms = rec
                .start_instant
                .map_or(0.0, |t0| t0.elapsed().as_secs_f64() * 1000.0);
            let kb_mask = read_live_kb_mask();
            let kb_str = format_kb_mask(kb_mask);
            let (mdx, mdy, mbtns) = take_live_mouse();
            let src_tag = format_input_sources(gp, kb_mask, mdx, mdy, mbtns);
            if let Some(ref mut w) = rec.writer {
                let _ = writeln!(
                    w,
                    "{:.3}\t{}\t0x{:x}\t{:.6}\t{:.6}\t{:.6}\t{:.6}\t{:.6}\t{:.6}\t{}\t{}\t{}\t0x{:x}\t{}",
                    rec.sim_t_ms,
                    rec.tick,
                    gp.buttons,
                    gp.left_trigger,
                    gp.right_trigger,
                    gp.left_thumb_x,
                    gp.left_thumb_y,
                    gp.right_thumb_x,
                    gp.right_thumb_y,
                    kb_str,
                    mdx,
                    mdy,
                    mbtns,
                    src_tag
                );
            }
            rec.pos.maybe_log(rec.sim_t_ms, wall_ms, rec.tick, &snap, false);

            if rec
                .last_flush_instant
                .is_none_or(|t0| t0.elapsed().as_secs_f64() >= FLUSH_INTERVAL_SEC)
            {
                rec.last_flush_instant = Some(Instant::now());
                if let Some(ref mut w) = rec.writer {
                    let _ = w.flush();
                }
                rec.pos.flush(false);
            }
        }
        Engine::Replay(rep) => {
            rep.last_snap = Some(snap);
            if !rep.started {
                // Once in 3D before SPAWN_READY, isolate any stray host/boot-script input.
                *gp = PcGamepadState::default();
                store_replay_kb_mask([0; 4], true);
                if !spawn_ready_check(&snap, t_anc, has_tp) {
                    return;
                }
                rep.started = true;
                let now = Instant::now();
                rep.start_instant = Some(now);
                rep.last_tick_instant = Some(now);
                rep.last_flush_instant = Some(now);
                rep.prev_sim_t_ms = -1.0;
                rep.sim_t_ms = 0.0;
                rep.tick = 0;
                rep.cursor = 0;
                rep.restore_frames_left = 3;

                // Restore exact clock, weather, and initial camera orientation from recording header.
                diag_teleport::apply_exact_clock_weather_cam_pub(
                    rep.header.start_clock,
                    rep.header.start_weather,
                    rep.header.start_cam_h_deg.zip(rep.header.start_cam_p_deg),
                );
                if !has_tp {
                    diag_teleport::notify_native_teleport_settled_pub();
                }
                pc_log!(
                    "[INPUT_REPLAY] STARTED <- '{}' t_anc={t_anc:.2}s ped=({:.3},{:.3},{:.3},h={:.2}) clock={:?} weather={:?}",
                    rep.path.display(),
                    snap.ped_x,
                    snap.ped_y,
                    snap.ped_z,
                    snap.ped_heading_deg,
                    rep.header.start_clock,
                    rep.header.start_weather,
                );
            } else {
                let now = Instant::now();
                let dt_ms = rep
                    .last_tick_instant
                    .map_or(0.0, |t0| now.duration_since(t0).as_secs_f64() * 1000.0);
                rep.last_tick_instant = Some(now);
                rep.prev_sim_t_ms = rep.sim_t_ms;
                rep.sim_t_ms += dt_ms.min(MAX_SIM_STEP_MS);
                rep.tick += 1;

                if rep.restore_frames_left > 0 {
                    rep.restore_frames_left -= 1;
                    diag_teleport::apply_exact_clock_weather_cam_pub(
                        rep.header.start_clock,
                        rep.header.start_weather,
                        None,
                    );
                }
            }

            let (out_gp, out_kb, done) = eval_replay_sample(
                &rep.samples,
                &mut rep.cursor,
                rep.prev_sim_t_ms,
                rep.sim_t_ms,
            );
            *gp = out_gp;
            store_replay_kb_mask(out_kb, true);

            let wall_ms = rep
                .start_instant
                .map_or(0.0, |t0| t0.elapsed().as_secs_f64() * 1000.0);
            if let Some(ref mut pl) = rep.pos {
                pl.maybe_log(rep.sim_t_ms, wall_ms, rep.tick, &snap, false);
                if rep
                    .last_flush_instant
                    .is_none_or(|t0| t0.elapsed().as_secs_f64() >= FLUSH_INTERVAL_SEC)
                {
                    rep.last_flush_instant = Some(Instant::now());
                    pl.flush(false);
                }
            }
            if done && !rep.finished_logged {
                rep.finished_logged = true;
                pc_log!(
                    "[INPUT_REPLAY] FINISHED playback of '{}' at sim_t={:.2}s wall_t={:.2}s ticks={}",
                    rep.path.display(),
                    rep.sim_t_ms / 1000.0,
                    wall_ms / 1000.0,
                    rep.tick
                );
                if let Some(ref mut pl) = rep.pos {
                    pl.maybe_log(rep.sim_t_ms, wall_ms, rep.tick, &snap, true);
                    pl.flush(true);
                }
            }
        }
    }
}

/// Exported clean-exit hook called by `gta6_native.dll` BEFORE `TerminateProcess`
/// (in `WM_DESTROY`, `SETTLE_AUTO_EXIT`, `ANCHOR_AUTO_EXIT`, and `WATCHDOG_MAX_SECONDS`).
#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_input_flush_on_exit(reason_code: u32) {
    crate::pc_kbm::flush_diag_on_exit(reason_code);
    if !is_active() {
        return;
    }
    if FLUSHED.swap(true, Ordering::SeqCst) {
        return;
    }
    let Some(lock) = STATE.get() else {
        return;
    };
    let Some(mut guard) = lock.try_lock_for(Duration::from_millis(500)) else {
        pc_log!("[INPUT_REC] flush_on_exit(reason={reason_code}) timed out acquiring lock");
        return;
    };
    let Some(engine) = guard.as_mut() else {
        return;
    };
    match engine {
        Engine::Record(rec) => {
            let wall_ms = rec
                .start_instant
                .map_or(0.0, |t0| t0.elapsed().as_secs_f64() * 1000.0);
            if rec.started {
                if let Some(snap) = rec.last_snap {
                    rec.pos.maybe_log(rec.sim_t_ms, wall_ms, rec.tick, &snap, true);
                }
            }
            if let Some(ref mut w) = rec.writer {
                let _ = w.flush();
                let _ = w.get_ref().sync_data();
            }
            rec.pos.flush(true);
            pc_log!(
                "[INPUT_REC] FLUSHED_ON_EXIT(reason={reason_code}): file='{}' pos='{}' ticks={} sim_t={:.2}s wall_t={:.2}s pos_rows={}",
                rec.path.display(),
                rec.pos.path.display(),
                rec.tick,
                rec.sim_t_ms / 1000.0,
                wall_ms / 1000.0,
                rec.pos.rows
            );
        }
        Engine::Replay(rep) => {
            let wall_ms = rep
                .start_instant
                .map_or(0.0, |t0| t0.elapsed().as_secs_f64() * 1000.0);
            if let Some(ref mut pl) = rep.pos {
                if rep.started {
                    if let Some(snap) = rep.last_snap {
                        pl.maybe_log(rep.sim_t_ms, wall_ms, rep.tick, &snap, true);
                    }
                }
                pl.flush(true);
                pc_log!(
                    "[INPUT_REPLAY] FLUSHED_ON_EXIT(reason={reason_code}): pos='{}' ticks={} sim_t={:.2}s wall_t={:.2}s pos_rows={}",
                    pl.path.display(),
                    rep.tick,
                    rep.sim_t_ms / 1000.0,
                    wall_ms / 1000.0,
                    pl.rows
                );
            }
        }
    }
}
