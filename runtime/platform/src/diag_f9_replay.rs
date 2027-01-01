//! Default-OFF F9 Repro Package Replayer (`--replay <mark_dir>` / `GTA6_REPLAY=<mark_dir>`).
//!
//! Pure Windows native diagnostic replayer (zero runtime forwarding/translation bridges, zero
//! overhead when OFF: single relaxed `AtomicU8` load, 0 threads, 0 allocations, 0 I/O):
//! - Preflight validation of `replay.json`, `input_trace.bin` (`G6IT` v1), `telemetry_30s.tsv`,
//!   and `save/slot.sav` + `save/slot.hdr` (plus optional `slot_at_mark.*`).
//! - Strict build/asset hash verification (`exe_blake3`, `rpf9_manifest_sha256`,
//!   `rt_geom_manifest_sha256`); refuses to force-replay on mismatch unless `--replay-allow-mismatch`.
//! - Isolated save staging (`<build>/temp/f9_replay_save_<pid>/SARC0000/`): NEVER reads/writes
//!   player save slots `SARC0000..SARC0015`.
//! - Native post-load placement restoration (`CWarpManager::SetWarp` with `warp_z = ped_z - 1.027`,
//!   `snap=0`, camera angles, `CClock`, `g_weather`, and 3 global `mthRandom` 64-bit states) with
//!   explicit placement-alignment residual measurement.
//! - Complete host input isolation (disables physical XInput, `GTA6_AUTO_SCRIPT`, and real Win32
//!   keyboard/mouse/focus events) and frame-indexed injection of `G6IT` v1 events + exact per-frame
//!   `dt` into RAGE's native `fwTimer::Update` (`0x022264d0`) via `sm_LastQpc` (`0x07446270`)
//!   right before `fwTimer::Update` (zero EXE patches!).
//! - Per-frame trajectory capture (`replay_trajectory.tsv`), first-divergence classification &
//!   root-cause attribution (`replay_report.json`), and coordinated video/keyframe PNG capture
//!   (`replay.mp4`, `frame_start.png`, `frame_mark.png`, `frame_diverge.png`) via `snap_native`.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

use crate::diag_f9_repro::{
    FOCUS_SUB_DEVICE_REMOVED, FOCUS_SUB_GAINED, FOCUS_SUB_LOST,
    INPUT_TRACE_HEADER_SIZE as G6IT_HEADER_SIZE, INPUT_TRACE_MAGIC as G6IT_MAGIC,
    INPUT_TRACE_RECORD_SIZE as G6IT_RECORD_SIZE, INPUT_TRACE_VERSION as G6IT_VERSION,
    InputTraceRecord, REC_KIND_FOCUS_DEVICE as KIND_FOCUS_DEVICE,
    REC_KIND_KEY_RAW as KIND_KEY_RAW, REC_KIND_KEY_WND as KIND_KEY_WND,
    REC_KIND_MOUSE_MAP_POS as KIND_MOUSE_MAP_POS, REC_KIND_MOUSE_RAW as KIND_MOUSE_RAW,
    REC_KIND_PAD_STATE as KIND_PAD_STATE, validate_rage_save_pair,
};
use crate::diag_teleport::WorldSnapshot;
use crate::pc_input::{PcGamepadState, native_anchor_elapsed_ms};
use crate::pc_kbm::query_qpc;
use crate::pc_log;
use crate::pc_storage;

// =============================================================================
// Verified RAGE v1.0.2.1 RVAs (game_scarlett_master.exe, ImageBase 0x140000000)
// =============================================================================

const RVA_GAME_TIMER_MS: usize = 0x0abb_ef40; // u32 g_GameTimer.time_ms
const RVA_GAME_TIMER_FRAME: usize = 0x0abb_ef44; // u32 g_GameTimer.frame_count
const RVA_GAME_TIMER_DT: usize = 0x0abb_ef4c; // f32 g_GameTimer.dt_sec
const RVA_SYS_TIMER_MS: usize = 0x0a94_3788; // u32 g_SystemTimer.time_ms
const RVA_TIME_SCALE: usize = 0x06df_5b80; // f32 g_TimeScale
const RVA_PAUSE_USER_FLAG: usize = 0x0abb_e2e0; // u8 sm_bUserPause
const RVA_PAUSE_SYS_FLAG: usize = 0x0abb_e2e1; // u8 sm_bSystemPause
const RVA_MTH_RNG_PRIMARY: usize = 0x06df_5b88; // u64 global gameplay mthRandom
const RVA_MTH_RNG_SECONDARY: usize = 0x0ab7_ef38; // u64 secondary engine mthRandom
const RVA_MTH_RNG_AMBIENT: usize = 0x0ab4_e7c0; // u64 weather/ambient mthRandom
const RVA_AUTOSAVE_DISABLED_BYTE: usize = 0x078b_27f1; // u8 ms_bAutosaveDisabled

/// Exact vertical offset applied by RAGE `CWarpManager::SetWarp` when `snap_to_ground == 0`:
/// `CPed.z = WarpDesc.pos.z + 1.027` (verified in `tools/routes/teleport_presets.tsv`).
pub const WARP_FLOOR_TO_PED_Z_OFFSET: f32 = 1.027;

// Streaming settle thresholds (matching `diag_teleport.rs`)
const SETTLE_POLL_SEC: f64 = 0.50;
const SETTLE_MIN_POST_WARP_SEC: f64 = 1.0;
const SETTLE_QUIET_STREAK_NEEDED: u32 = 4;
const SETTLE_MAX_INFLIGHT: u64 = 2;
const SETTLE_MAX_REQS_PER_SEC: f64 = 2000.0;
const SETTLE_MAX_MIB_PER_SEC: f64 = 68.0;
const SETTLE_SAFETY_MAX_WAIT_SEC: f64 = 25.0;

// Native command bitmask (`gta6_pc_f9_replay_poll_native_cmd`)
pub const NATIVE_CMD_ACTIVE: u32 = 1 << 0;
pub const NATIVE_CMD_ENCODE_VIDEO: u32 = 1 << 1;
pub const NATIVE_CMD_CAPTURE_PNG: u32 = 1 << 2;
pub const NATIVE_CMD_FLUSH_VIDEO: u32 = 1 << 3;

// Default divergence tolerances
#[derive(Clone, Copy, Debug)]
pub struct ReplayTolerances {
    pub ped_pos_m: f64,
    pub ped_heading_deg: f64,
    pub cam_heading_deg: f64,
    pub cam_pitch_deg: f64,
    pub clock_sec: i32,
    pub min_consecutive_steps: u32,
    pub instant_jump_m: f64,
    pub placement_pos_m: f64,
    pub placement_angle_deg: f64,
}

impl Default for ReplayTolerances {
    fn default() -> Self {
        Self {
            ped_pos_m: 0.50,
            ped_heading_deg: 10.0,
            cam_heading_deg: 10.0,
            cam_pitch_deg: 8.0,
            clock_sec: 2,
            min_consecutive_steps: 3,
            instant_jump_m: 2.0,
            placement_pos_m: 0.50,
            placement_angle_deg: 5.0,
        }
    }
}

// =============================================================================
// Enablement State & CLI / Env Configuration (Zero Overhead When OFF)
// =============================================================================

const STATE_UNINIT: u8 = 0;
const STATE_OFF: u8 = 1;
const STATE_ON: u8 = 2;

static REPLAY_STATE: AtomicU8 = AtomicU8::new(STATE_UNINIT);
static NEXT_DT_BITS: AtomicU32 = AtomicU32::new(0);
static NATIVE_FLUSH_DONE: AtomicBool = AtomicBool::new(false);
static NATIVE_FLUSH_STATS: AtomicU64 = AtomicU64::new(0); // packed [video_ok|start_ok|mark_ok|div_ok|extra_cnt]
static STAGED_SAVE_DIR: OnceLock<PathBuf> = OnceLock::new();
static RUNTIME: OnceLock<Mutex<ReplayRuntime>> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayDtMode {
    Recorded,
    Fixed60,
    Fixed30,
    Wall,
}

impl ReplayDtMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recorded => "recorded",
            Self::Fixed60 => "fixed60",
            Self::Fixed30 => "fixed30",
            Self::Wall => "wall",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "fixed60" | "60" | "60hz" => Self::Fixed60,
            "fixed30" | "30" | "30hz" => Self::Fixed30,
            "wall" | "realtime" | "off" => Self::Wall,
            _ => Self::Recorded,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplaySlotPref {
    Auto,
    PreWindow,
    AtMark,
}

impl ReplaySlotPref {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::PreWindow => "pre_window",
            Self::AtMark => "at_mark",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "at_mark" | "atmark" => Self::AtMark,
            "pre_window" | "prewindow" | "slot" => Self::PreWindow,
            _ => Self::Auto,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayCliConfig {
    pub mark_dir: PathBuf,
    pub out_dir: PathBuf,
    pub dt_mode: ReplayDtMode,
    pub slot_pref: ReplaySlotPref,
    pub allow_mismatch: bool,
    pub no_exit: bool,
    pub dump_png_every: u32,
}

#[inline(always)]
pub fn is_active() -> bool {
    match REPLAY_STATE.load(Ordering::Relaxed) {
        STATE_OFF => false,
        STATE_ON => true,
        _ => {
            // If queried before `early_init` (e.g. unit test), inspect CLI/env without starting runtime.
            parse_replay_config_from_process().is_some()
        }
    }
}

pub fn staged_save_dir() -> Option<&'static PathBuf> {
    STAGED_SAVE_DIR.get()
}

/// Returns the active replay `dt` in seconds (`> 0.0`) during `Phase::Replaying` when `dt_mode`
/// overrides `fwTimer` (for `pc_kbm` keyboard ramp consistency and `fwTimer` `sm_LastQpc` sync).
#[inline]
pub fn current_injected_dt_sec() -> Option<f32> {
    if REPLAY_STATE.load(Ordering::Relaxed) != STATE_ON {
        return None;
    }
    let bits = NEXT_DT_BITS.load(Ordering::Acquire);
    if bits == 0 {
        return None;
    }
    let v = f32::from_bits(bits);
    if v.is_finite() && v > 0.0 { Some(v) } else { None }
}

/// Parses `--replay` arguments from an arbitrary argument list + optional env lookup closure
/// (pure function so offline unit tests can test all CLI/env combinations deterministically).
pub fn parse_replay_args_with_env<I, F>(args: I, mut get_env: F) -> Option<ReplayCliConfig>
where
    I: IntoIterator<Item = String>,
    F: FnMut(&str) -> Option<String>,
{
    let mut mark_dir: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut dt_mode: Option<ReplayDtMode> = None;
    let mut slot_pref: Option<ReplaySlotPref> = None;
    let mut allow_mismatch = false;
    let mut no_exit = false;

    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let a = arg.trim();
        if a.eq_ignore_ascii_case("--replay") {
            if let Some(next) = it.next() {
                if !next.trim().is_empty() {
                    mark_dir = Some(PathBuf::from(next.trim()));
                }
            }
        } else if let Some(rest) = a
            .strip_prefix("--replay=")
            .or_else(|| a.strip_prefix("--REPLAY="))
        {
            if !rest.trim().is_empty() {
                mark_dir = Some(PathBuf::from(rest.trim()));
            }
        } else if a.eq_ignore_ascii_case("--replay-out") {
            if let Some(next) = it.next() {
                if !next.trim().is_empty() {
                    out_dir = Some(PathBuf::from(next.trim()));
                }
            }
        } else if let Some(rest) = a.strip_prefix("--replay-out=") {
            if !rest.trim().is_empty() {
                out_dir = Some(PathBuf::from(rest.trim()));
            }
        } else if a.eq_ignore_ascii_case("--replay-dt") {
            if let Some(next) = it.next() {
                dt_mode = Some(ReplayDtMode::parse(&next));
            }
        } else if let Some(rest) = a.strip_prefix("--replay-dt=") {
            dt_mode = Some(ReplayDtMode::parse(rest));
        } else if a.eq_ignore_ascii_case("--replay-slot") {
            if let Some(next) = it.next() {
                slot_pref = Some(ReplaySlotPref::parse(&next));
            }
        } else if let Some(rest) = a.strip_prefix("--replay-slot=") {
            slot_pref = Some(ReplaySlotPref::parse(rest));
        } else if a.eq_ignore_ascii_case("--replay-allow-mismatch") {
            allow_mismatch = true;
        } else if a.eq_ignore_ascii_case("--replay-no-exit") {
            no_exit = true;
        }
    }

    if mark_dir.is_none() {
        if let Some(v) = get_env("GTA6_REPLAY") {
            let t = v.trim();
            if !t.is_empty() && t != "0" && !t.eq_ignore_ascii_case("false") {
                if t == "1" || t.eq_ignore_ascii_case("true") {
                    if let Some(d) = get_env("GTA6_REPLAY_DIR") {
                        let dt = d.trim();
                        if !dt.is_empty() {
                            mark_dir = Some(PathBuf::from(dt));
                        }
                    }
                } else {
                    mark_dir = Some(PathBuf::from(t));
                }
            }
        } else if let Some(d) = get_env("GTA6_REPLAY_DIR") {
            let dt = d.trim();
            if !dt.is_empty() && dt != "0" {
                mark_dir = Some(PathBuf::from(dt));
            }
        }
    }

    let mark_dir = mark_dir?;
    if out_dir.is_none() {
        if let Some(v) = get_env("GTA6_REPLAY_OUT") {
            let t = v.trim();
            if !t.is_empty() {
                out_dir = Some(PathBuf::from(t));
            }
        }
    }
    let out_dir = out_dir.unwrap_or_else(|| mark_dir.join("replay_out"));

    let dt_mode = dt_mode.unwrap_or_else(|| {
        get_env("GTA6_REPLAY_DT_MODE")
            .map(|s| ReplayDtMode::parse(&s))
            .unwrap_or(ReplayDtMode::Recorded)
    });
    let slot_pref = slot_pref.unwrap_or_else(|| {
        get_env("GTA6_REPLAY_SLOT")
            .map(|s| ReplaySlotPref::parse(&s))
            .unwrap_or(ReplaySlotPref::Auto)
    });
    if !allow_mismatch {
        allow_mismatch = get_env("GTA6_REPLAY_ALLOW_MISMATCH")
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));
    }
    if !no_exit {
        no_exit = get_env("GTA6_REPLAY_NO_EXIT")
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));
    }
    let dump_png_every = get_env("GTA6_REPLAY_DUMP_PNG_EVERY")
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0);

    Some(ReplayCliConfig {
        mark_dir,
        out_dir,
        dt_mode,
        slot_pref,
        allow_mismatch,
        no_exit,
        dump_png_every,
    })
}

fn parse_replay_config_from_process() -> Option<ReplayCliConfig> {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|s: OsString| s.to_string_lossy().into_owned())
        .collect();
    parse_replay_args_with_env(args, |k| std::env::var(k).ok())
}

// =============================================================================
// Pure-Rust FIPS 180-4 SHA-256 (Zero External Dependencies, Matches rpf9_verify)
// =============================================================================

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

pub fn sha256_bytes_hex(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in padded.chunks_exact(64) {
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(out, "{word:08x}");
    }
    out
}

fn sha256_file_hex(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(sha256_bytes_hex(&bytes))
}

fn blake3_file_hex(path: &Path) -> Option<(u64, String)> {
    let mut f = File::open(path).ok()?;
    let sz = f.metadata().ok()?.len();
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some((sz, hasher.finalize().to_hex().to_string()))
}

// =============================================================================
// Zero-Dependency Strict JSON Parser (with Raw Span Tracking)
// =============================================================================

#[derive(Clone, Debug, PartialEq)]
pub enum JsonVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(Vec<(String, JsonVal)>),
}

impl JsonVal {
    pub fn get(&self, key: &str) -> Option<&JsonVal> {
        if let Self::Obj(pairs) = self {
            pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v)
        } else {
            None
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        if let Self::Str(s) = self {
            Some(s.as_str())
        } else {
            None
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        if let Self::Bool(b) = self {
            Some(*b)
        } else {
            None
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        if let Self::Num(n) = self {
            Some(*n)
        } else {
            None
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        self.as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map(|n| n.round() as u64)
    }

    pub fn as_i64(&self) -> Option<i64> {
        self.as_f64()
            .filter(|n| n.is_finite())
            .map(|n| n.round() as i64)
    }

    pub fn as_arr(&self) -> Option<&[JsonVal]> {
        if let Self::Arr(a) = self {
            Some(a.as_slice())
        } else {
            None
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_val(&mut self, depth: u32) -> Result<JsonVal, String> {
        if depth > 64 {
            return Err("json nesting too deep".into());
        }
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(format!("unexpected EOF at byte {}", self.pos));
        };
        match b {
            b'{' => self.parse_obj(depth + 1),
            b'[' => self.parse_arr(depth + 1),
            b'"' => self.parse_str().map(JsonVal::Str),
            b't' => self.expect_lit(b"true", JsonVal::Bool(true)),
            b'f' => self.expect_lit(b"false", JsonVal::Bool(false)),
            b'n' => self.expect_lit(b"null", JsonVal::Null),
            b'-' | b'0'..=b'9' => self.parse_num(),
            _ => Err(format!("unexpected byte 0x{b:02x} at {}", self.pos)),
        }
    }

    fn expect_lit(&mut self, lit: &[u8], val: JsonVal) -> Result<JsonVal, String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(format!("expected literal at {}", self.pos))
        }
    }

    fn parse_str(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err(format!("expected '\"' at {}", self.pos));
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    if self.pos >= self.bytes.len() {
                        return Err("unterminated string escape".into());
                    }
                    let esc = self.bytes[self.pos];
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\x08'),
                        b'f' => out.push('\x0c'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            if self.pos + 4 > self.bytes.len() {
                                return Err("short \\u escape".into());
                            }
                            let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
                                .map_err(|_| "invalid utf8 in \\u".to_string())?;
                            let code = u32::from_str_radix(hex, 16)
                                .map_err(|_| "invalid hex in \\u".to_string())?;
                            self.pos += 4;
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            }
                        }
                        _ => return Err(format!("invalid escape \\x{esc:02x}")),
                    }
                }
                c if c < 0x80 => out.push(c as char),
                _ => {
                    // Decode UTF-8 multi-byte character cleanly
                    let start = self.pos - 1;
                    let s = std::str::from_utf8(&self.bytes[start..])
                        .map_err(|_| format!("invalid utf8 at {start}"))?;
                    let ch = s.chars().next().ok_or("utf8 eof")?;
                    out.push(ch);
                    self.pos = start + ch.len_utf8();
                }
            }
        }
        Err("unterminated json string".into())
    }

    fn parse_num(&mut self) -> Result<JsonVal, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while self.pos < self.bytes.len()
            && matches!(
                self.bytes[self.pos],
                b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'
            )
        {
            self.pos += 1;
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid number utf8".to_string())?;
        let n = s
            .parse::<f64>()
            .map_err(|_| format!("invalid number '{s}' at {start}"))?;
        Ok(JsonVal::Num(n))
    }

    fn parse_arr(&mut self, depth: u32) -> Result<JsonVal, String> {
        self.pos += 1; // '['
        let mut out = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonVal::Arr(out));
        }
        loop {
            out.push(self.parse_val(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Arr(out));
                }
                _ => return Err(format!("expected ',' or ']' at {}", self.pos)),
            }
        }
    }

    fn parse_obj(&mut self, depth: u32) -> Result<JsonVal, String> {
        self.pos += 1; // '{'
        let mut out = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonVal::Obj(out));
        }
        loop {
            self.skip_ws();
            let k = self.parse_str()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("expected ':' after key '{k}' at {}", self.pos));
            }
            self.pos += 1;
            let v = self.parse_val(depth)?;
            out.push((k, v));
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Obj(out));
                }
                _ => return Err(format!("expected ',' or '}}' at {}", self.pos)),
            }
        }
    }
}

pub fn parse_json(text: &str) -> Result<JsonVal, String> {
    let mut p = JsonParser::new(text);
    let v = p.parse_val(0)?;
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return Err(format!("trailing bytes after json at {}", p.pos));
    }
    Ok(v)
}

/// Extracts the verbatim raw JSON slice of a named top-level or nested object key (e.g.
/// `"pc_settings_v2"` or `"kbm_config"`) without re-serializing.
pub fn extract_raw_json_object<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("\"{key}\"");
    let mut search_from = 0usize;
    while let Some(rel) = text[search_from..].find(&pat) {
        let mut i = search_from + rel + pat.len();
        let bytes = text.as_bytes();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b':' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'{' {
                let start = i;
                let mut depth = 0i32;
                let mut in_str = false;
                let mut esc = false;
                while i < bytes.len() {
                    let b = bytes[i];
                    if in_str {
                        if esc {
                            esc = false;
                        } else if b == b'\\' {
                            esc = true;
                        } else if b == b'"' {
                            in_str = false;
                        }
                    } else if b == b'"' {
                        in_str = true;
                    } else if b == b'{' {
                        depth += 1;
                    } else if b == b'}' {
                        depth -= 1;
                        if depth == 0 {
                            return Some(&text[start..=i]);
                        }
                    }
                    i += 1;
                }
            }
        }
        search_from += rel + pat.len();
    }
    None
}

// =============================================================================
// F9 Bundle Structures & Parsers (`replay.json`, `input_trace.bin`, `telemetry_30s.tsv`)
// =============================================================================

#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct RecordedBuildInfo {
    pub version: String,
    pub exe_name: String,
    pub exe_size: u64,
    pub exe_blake3: String,
    pub native_dll_size: u64,
    pub platform_dll_size: u64,
    pub rpf9_manifest_sha256: Option<String>,
    pub rt_geom_manifest_sha256: Option<String>,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct RecordedSaveMeta {
    pub status: String,
    pub slot_role: String,
    pub slot_sav_path: PathBuf,
    pub slot_hdr_path: PathBuf,
    pub slot_sav_blake3: Option<String>,
    pub slot_hdr_blake3: Option<String>,
    pub at_mark_sav_path: Option<PathBuf>,
    pub at_mark_hdr_path: Option<PathBuf>,
    pub save_native_frame: u64,
    pub save_rage_game_frame: u32,
    pub save_rage_sys_frame: u32,
    pub save_qpc: u64,
    pub pre_window_sec: f64,
    pub autosave_disabled: bool,
    pub save_semantic_scope: String,
    pub save_ped_pos: [f32; 3],
    pub save_ped_heading_deg: f32,
    pub save_cam_heading_deg: f32,
    pub save_cam_pitch_deg: f32,
    pub save_clock_hms: Option<[u32; 3]>,
    pub save_weather_idx: i32,
    pub save_weather_prev: Option<i32>,
    pub save_weather_next: Option<i32>,
    pub save_weather_interp: Option<f32>,
    pub save_in_vehicle: bool,
    pub save_veh_type: i32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RecordedRngSeeds {
    pub primary: u64,
    pub secondary: u64,
    pub ambient: u64,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default)]
pub struct RecordedDtRow {
    pub native_frame: u64,
    pub rage_game_frame: u32,
    pub rage_sys_frame: u32,
    pub qpc_raw: u64,
    pub wall_frame_ms: f64,
    pub game_dt_sec: f32,
    pub unpaused_dt_sec: f32,
    pub sys_dt_sec: f32,
    pub time_scale: f32,
    pub pause_flags: u8,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct RecordedTelRow {
    pub frame: u64,
    pub qpc_raw: u64,
    pub t_anc: f64,
    pub frame_ms: f64,
    pub mode: String,
    pub ped_pos: [f32; 3],
    pub ped_h: f32,
    pub cam_pos: [f32; 3],
    pub cam_h: f32,
    pub cam_p: f32,
    pub cam_fov: f32,
    pub clock_hms: Option<[u32; 3]>,
    pub weather_idx: i32,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct ParsedInputTrace {
    pub flags: u16,
    pub qpc_freq_hz: u64,
    pub window_start_qpc: u64,
    pub mark_qpc: u64,
    pub start_native_frame: u64,
    pub mark_native_frame: u64,
    pub start_rage_game_frame: u32,
    pub mark_rage_game_frame: u32,
    pub blake3_hex: String,
    pub records: Vec<InputTraceRecord>,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct LoadedF9Bundle {
    pub mark_dir: PathBuf,
    pub mark_index: u32,
    pub mode: String,
    pub qpc_freq_hz: f64,
    pub build: RecordedBuildInfo,
    pub start_native_frame: u64,
    pub mark_native_frame: u64,
    pub start_rage_game_frame: u32,
    pub mark_rage_game_frame: u32,
    pub window_span_sec: f64,
    pub save: RecordedSaveMeta,
    pub chosen_sav_path: PathBuf,
    pub chosen_hdr_path: PathBuf,
    pub chosen_slot_label: String,
    pub rng_at_save: Option<RecordedRngSeeds>,
    pub rng_at_mark: Option<RecordedRngSeeds>,
    pub pc_settings_raw_json: Option<String>,
    pub kbm_config_raw_json: Option<String>,
    pub dt_frames: Vec<RecordedDtRow>,
    pub input_trace: ParsedInputTrace,
    pub telemetry_by_frame: HashMap<u64, RecordedTelRow>,
    pub recorded_missing: Vec<String>,
}

fn parse_hex_u64(s: &str) -> Option<u64> {
    let t = s.trim();
    let hex = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    u64::from_str_radix(hex, 16).ok()
}

pub fn parse_hms_str(s: &str) -> Option<[u32; 3]> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    if parts.len() == 3 {
        let h = parts[0].parse::<u32>().ok()?;
        let m = parts[1].parse::<u32>().ok()?;
        let sec = parts[2].parse::<u32>().ok()?;
        if h < 24 && m < 60 && sec < 60 {
            return Some([h, m, sec]);
        }
    } else if parts.len() == 2 {
        let h = parts[0].parse::<u32>().ok()?;
        let m = parts[1].parse::<u32>().ok()?;
        if h < 24 && m < 60 {
            return Some([h, m, 0]);
        }
    }
    None
}

fn parse_rng_obj(obj: &JsonVal) -> Option<RecordedRngSeeds> {
    let p = obj.get("mth_primary_0x06df5b88")?.as_str().and_then(parse_hex_u64)?;
    let s = obj.get("mth_secondary_0x0ab7ef38")?.as_str().and_then(parse_hex_u64)?;
    let a = obj.get("mth_ambient_0x0ab4e7c0")?.as_str().and_then(parse_hex_u64)?;
    Some(RecordedRngSeeds {
        primary: p,
        secondary: s,
        ambient: a,
    })
}

pub fn parse_input_trace_bytes(bytes: &[u8]) -> Result<ParsedInputTrace, String> {
    if bytes.len() < G6IT_HEADER_SIZE {
        return Err(format!("input_trace.bin too small ({}B < 64B)", bytes.len()));
    }
    if &bytes[0..4] != &G6IT_MAGIC {
        return Err(format!("input_trace.bin bad magic: {:?}", &bytes[0..4]));
    }
    let ver = u16::from_le_bytes([bytes[4], bytes[5]]);
    let hsz = u16::from_le_bytes([bytes[6], bytes[7]]);
    let rsz = u16::from_le_bytes([bytes[8], bytes[9]]);
    let flags = u16::from_le_bytes([bytes[10], bytes[11]]);
    let count = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
    if ver != G6IT_VERSION || hsz as usize != G6IT_HEADER_SIZE || rsz as usize != G6IT_RECORD_SIZE {
        return Err(format!(
            "input_trace.bin unsupported header dims: ver={ver} hsz={hsz} rsz={rsz}"
        ));
    }
    let expected_len = G6IT_HEADER_SIZE + count * G6IT_RECORD_SIZE;
    if bytes.len() != expected_len {
        return Err(format!(
            "input_trace.bin size mismatch: {}B != expected {}B ({count} recs)",
            bytes.len(),
            expected_len
        ));
    }
    let rd_u64 = |off: usize| u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
    let rd_u32 = |off: usize| u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
    let rd_u16 = |off: usize| u16::from_le_bytes(bytes[off..off + 2].try_into().unwrap());

    let qpc_freq_hz = rd_u64(16);
    let window_start_qpc = rd_u64(24);
    let mark_qpc = rd_u64(32);
    let start_native_frame = rd_u64(40);
    let mark_native_frame = rd_u64(48);
    let start_rage_game_frame = rd_u32(56);
    let mark_rage_game_frame = rd_u32(60);

    let mut records = Vec::with_capacity(count);
    let mut prev_qpc = 0u64;
    for i in 0..count {
        let off = G6IT_HEADER_SIZE + i * G6IT_RECORD_SIZE;
        let qpc_raw = rd_u64(off);
        if i > 0 && qpc_raw < prev_qpc {
            return Err(format!(
                "input_trace.bin non-monotonic QPC at record {i}: {qpc_raw} < {prev_qpc}"
            ));
        }
        prev_qpc = qpc_raw;
        let mut data = [0u8; 16];
        data.copy_from_slice(&bytes[off + 32..off + 48]);
        records.push(InputTraceRecord {
            qpc_raw,
            native_frame: rd_u64(off + 8),
            rage_game_frame: rd_u32(off + 16),
            rage_sys_frame: rd_u32(off + 20),
            kind: bytes[off + 24],
            sub_flags: bytes[off + 25],
            aux_u16: rd_u16(off + 26),
            aux_u32: rd_u32(off + 28),
            data,
        });
    }

    let blake3_hex = blake3::hash(bytes).to_hex().to_string();
    Ok(ParsedInputTrace {
        flags,
        qpc_freq_hz,
        window_start_qpc,
        mark_qpc,
        start_native_frame,
        mark_native_frame,
        start_rage_game_frame,
        mark_rage_game_frame,
        blake3_hex,
        records,
    })
}

pub fn parse_telemetry_tsv(text: &str) -> HashMap<u64, RecordedTelRow> {
    let mut map = HashMap::new();
    let mut lines = text.lines();
    let Some(hdr_line) = lines.next() else {
        return map;
    };
    let cols: Vec<&str> = hdr_line.split('\t').collect();
    let idx_of = |name: &str| cols.iter().position(|&c| c.trim() == name);
    let (Some(i_fr), Some(i_qpc), Some(i_tanc), Some(i_fms), Some(i_mode)) = (
        idx_of("frame"),
        idx_of("qpc_raw"),
        idx_of("t_anc"),
        idx_of("frame_ms"),
        idx_of("mode"),
    ) else {
        return map;
    };
    let (Some(i_px), Some(i_py), Some(i_pz), Some(i_ph)) = (
        idx_of("ped_x"),
        idx_of("ped_y"),
        idx_of("ped_z"),
        idx_of("ped_h"),
    ) else {
        return map;
    };
    let (Some(i_cx), Some(i_cy), Some(i_cz), Some(i_ch), Some(i_cp)) = (
        idx_of("cam_x"),
        idx_of("cam_y"),
        idx_of("cam_z"),
        idx_of("cam_h"),
        idx_of("cam_p"),
    ) else {
        return map;
    };
    let i_fov = idx_of("cam_fov");
    let i_clk = idx_of("clock");
    let i_wth = idx_of("weather");

    for line in lines {
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() <= i_cp.max(i_ph) {
            continue;
        }
        let Ok(frame) = fields[i_fr].trim().parse::<u64>() else {
            continue;
        };
        let qpc_raw = fields[i_qpc].trim().parse::<u64>().unwrap_or(0);
        let t_anc = fields[i_tanc].trim().parse::<f64>().unwrap_or(0.0);
        let frame_ms = fields[i_fms].trim().parse::<f64>().unwrap_or(0.0);
        let mode = fields[i_mode].trim().to_string();
        let ped_pos = [
            fields[i_px].trim().parse::<f32>().unwrap_or(0.0),
            fields[i_py].trim().parse::<f32>().unwrap_or(0.0),
            fields[i_pz].trim().parse::<f32>().unwrap_or(0.0),
        ];
        let ped_h = fields[i_ph].trim().parse::<f32>().unwrap_or(0.0);
        let cam_pos = [
            fields[i_cx].trim().parse::<f32>().unwrap_or(0.0),
            fields[i_cy].trim().parse::<f32>().unwrap_or(0.0),
            fields[i_cz].trim().parse::<f32>().unwrap_or(0.0),
        ];
        let cam_h = fields[i_ch].trim().parse::<f32>().unwrap_or(0.0);
        let cam_p = fields[i_cp].trim().parse::<f32>().unwrap_or(0.0);
        let cam_fov = i_fov
            .and_then(|i| fields.get(i))
            .and_then(|s| s.trim().parse::<f32>().ok())
            .unwrap_or(50.0);
        let clock_hms = i_clk
            .and_then(|i| fields.get(i))
            .and_then(|s| parse_hms_str(s));
        let weather_idx = i_wth
            .and_then(|i| fields.get(i))
            .and_then(|s| s.trim().parse::<i32>().ok())
            .unwrap_or(-1);
        map.insert(
            frame,
            RecordedTelRow {
                frame,
                qpc_raw,
                t_anc,
                frame_ms,
                mode,
                ped_pos,
                ped_h,
                cam_pos,
                cam_h,
                cam_p,
                cam_fov,
                clock_hms,
                weather_idx,
            },
        );
    }
    map
}

pub fn load_f9_bundle(mark_dir: &Path, slot_pref: ReplaySlotPref) -> Result<LoadedF9Bundle, String> {
    let rj_path = mark_dir.join("replay.json");
    let rj_text = std::fs::read_to_string(&rj_path)
        .map_err(|e| format!("failed to read {}: {e}", rj_path.display()))?;
    let root = parse_json(&rj_text).map_err(|e| format!("invalid replay.json: {e}"))?;

    let schema_ver = root.get("schema_version").and_then(|v| v.as_u64()).unwrap_or(0);
    if schema_ver != 1 {
        return Err(format!("unsupported replay.json schema_version={schema_ver}"));
    }
    let mark_index = root.get("mark_index").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let mode = root
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("3D_WORLD")
        .to_string();
    let qpc_freq_hz = root
        .get("qpc_freq_hz")
        .and_then(|v| v.as_f64())
        .filter(|&f| f > 1.0)
        .unwrap_or(10_000_000.0);

    let b_obj = root.get("build").ok_or("missing replay.json.build")?;
    let build = RecordedBuildInfo {
        version: b_obj
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        exe_name: b_obj
            .get("exe_name")
            .and_then(|v| v.as_str())
            .unwrap_or("snap.exe")
            .to_string(),
        exe_size: b_obj.get("exe_size").and_then(|v| v.as_u64()).unwrap_or(0),
        exe_blake3: b_obj
            .get("exe_blake3")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        native_dll_size: b_obj
            .get("native_dll_size")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        platform_dll_size: b_obj
            .get("platform_dll_size")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        rpf9_manifest_sha256: b_obj
            .get("rpf9_manifest_sha256")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        rt_geom_manifest_sha256: b_obj
            .get("rt_geom_manifest_sha256")
            .and_then(|v| v.as_str())
            .map(str::to_string),
    };

    let w_obj = root.get("window").ok_or("missing replay.json.window")?;
    let start_native_frame = w_obj
        .get("start_native_frame")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let mark_native_frame = w_obj
        .get("mark_native_frame")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let start_rage_game_frame = w_obj
        .get("start_rage_game_frame")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let mark_rage_game_frame = w_obj
        .get("mark_rage_game_frame")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let window_span_sec = w_obj.get("span_sec").and_then(|v| v.as_f64()).unwrap_or(0.0);

    let s_obj = root.get("save").ok_or("missing replay.json.save")?;
    let slot_sav_rel = s_obj
        .get("slot_sav_path")
        .and_then(|v| v.as_str())
        .unwrap_or("save/slot.sav");
    let slot_hdr_rel = s_obj
        .get("slot_hdr_path")
        .and_then(|v| v.as_str())
        .unwrap_or("save/slot.hdr");
    let at_mark_sav_path = s_obj
        .get("at_mark_sav_path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| mark_dir.join(s));
    let at_mark_hdr_path = s_obj
        .get("at_mark_hdr_path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| mark_dir.join(s));
    let ped_pos_arr = s_obj.get("save_ped_pos").and_then(|v| v.as_arr());
    let save_ped_pos = if let Some(a) = ped_pos_arr {
        if a.len() == 3 {
            [
                a[0].as_f64().unwrap_or(0.0) as f32,
                a[1].as_f64().unwrap_or(0.0) as f32,
                a[2].as_f64().unwrap_or(0.0) as f32,
            ]
        } else {
            [0.0; 3]
        }
    } else {
        [0.0; 3]
    };

    let save = RecordedSaveMeta {
        status: s_obj
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("none")
            .to_string(),
        slot_role: s_obj
            .get("slot_role")
            .and_then(|v| v.as_str())
            .unwrap_or("none")
            .to_string(),
        slot_sav_path: mark_dir.join(slot_sav_rel),
        slot_hdr_path: mark_dir.join(slot_hdr_rel),
        slot_sav_blake3: s_obj
            .get("slot_sav_blake3")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        slot_hdr_blake3: s_obj
            .get("slot_hdr_blake3")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        at_mark_sav_path,
        at_mark_hdr_path,
        save_native_frame: s_obj
            .get("save_native_frame")
            .and_then(|v| v.as_u64())
            .unwrap_or(start_native_frame),
        save_rage_game_frame: s_obj
            .get("save_rage_game_frame")
            .and_then(|v| v.as_u64())
            .unwrap_or(start_rage_game_frame as u64) as u32,
        save_rage_sys_frame: s_obj
            .get("save_rage_sys_frame")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as u32,
        save_qpc: s_obj.get("save_qpc").and_then(|v| v.as_u64()).unwrap_or(0),
        pre_window_sec: s_obj
            .get("pre_window_sec")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        autosave_disabled: s_obj
            .get("autosave_disabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        save_semantic_scope: s_obj
            .get("save_semantic_scope")
            .and_then(|v| v.as_str())
            .unwrap_or("full_freeroam")
            .to_string(),
        save_ped_pos,
        save_ped_heading_deg: s_obj
            .get("save_ped_heading_deg")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0) as f32,
        save_cam_heading_deg: s_obj
            .get("save_cam_heading_deg")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0) as f32,
        save_cam_pitch_deg: s_obj
            .get("save_cam_pitch_deg")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0) as f32,
        save_clock_hms: s_obj
            .get("save_clock")
            .and_then(|v| v.as_str())
            .and_then(parse_hms_str),
        save_weather_idx: s_obj
            .get("save_weather_idx")
            .and_then(|v| v.as_i64())
            .unwrap_or(-1) as i32,
        save_weather_prev: s_obj
            .get("save_weather_prev")
            .and_then(|v| v.as_i64())
            .map(|x| x as i32),
        save_weather_next: s_obj
            .get("save_weather_next")
            .and_then(|v| v.as_i64())
            .map(|x| x as i32),
        save_weather_interp: s_obj
            .get("save_weather_interp")
            .and_then(|v| v.as_f64())
            .map(|x| x as f32),
        save_in_vehicle: s_obj
            .get("save_in_vehicle")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        save_veh_type: s_obj
            .get("save_veh_type")
            .and_then(|v| v.as_i64())
            .unwrap_or(-1) as i32,
    };

    // Select & validate save blob pair
    let (chosen_sav_path, chosen_hdr_path, chosen_slot_label, verify_primary_hash) = match slot_pref
    {
        ReplaySlotPref::AtMark => {
            if let (Some(sv), Some(hd)) = (&save.at_mark_sav_path, &save.at_mark_hdr_path) {
                if sv.is_file() && hd.is_file() {
                    (sv.clone(), hd.clone(), "slot_at_mark".to_string(), false)
                } else {
                    return Err("requested --replay-slot at_mark but slot_at_mark.sav/.hdr missing".into());
                }
            } else {
                return Err("requested --replay-slot at_mark but replay.json has no at_mark save".into());
            }
        }
        ReplaySlotPref::PreWindow | ReplaySlotPref::Auto => {
            if save.slot_sav_path.is_file() && save.slot_hdr_path.is_file() {
                (
                    save.slot_sav_path.clone(),
                    save.slot_hdr_path.clone(),
                    "slot".to_string(),
                    true,
                )
            } else if slot_pref == ReplaySlotPref::Auto {
                if let (Some(sv), Some(hd)) = (&save.at_mark_sav_path, &save.at_mark_hdr_path) {
                    if sv.is_file() && hd.is_file() {
                        (sv.clone(), hd.clone(), "slot_at_mark_fallback".to_string(), false)
                    } else {
                        return Err(format!(
                            "missing save snapshot ({} and slot_at_mark)",
                            save.slot_sav_path.display()
                        ));
                    }
                } else {
                    return Err(format!(
                        "missing save snapshot: {}",
                        save.slot_sav_path.display()
                    ));
                }
            } else {
                return Err(format!(
                    "missing pre-window save snapshot: {}",
                    save.slot_sav_path.display()
                ));
            }
        }
    };

    let sav_bytes = std::fs::read(&chosen_sav_path)
        .map_err(|e| format!("failed to read {}: {e}", chosen_sav_path.display()))?;
    let hdr_bytes = std::fs::read(&chosen_hdr_path)
        .map_err(|e| format!("failed to read {}: {e}", chosen_hdr_path.display()))?;
    if let Err(reason) = validate_rage_save_pair(&sav_bytes, &hdr_bytes) {
        return Err(format!(
            "save snapshot failed ASAV/v6 header validation ({reason}): {}",
            chosen_sav_path.display()
        ));
    }
    if verify_primary_hash {
        if let Some(ref want) = save.slot_sav_blake3 {
            let got = blake3::hash(&sav_bytes).to_hex().to_string();
            if !got.eq_ignore_ascii_case(want) {
                return Err(format!("slot.sav BLAKE3 mismatch: expected {want}, got {got}"));
            }
        }
        if let Some(ref want) = save.slot_hdr_blake3 {
            let got = blake3::hash(&hdr_bytes).to_hex().to_string();
            if !got.eq_ignore_ascii_case(want) {
                return Err(format!("slot.hdr BLAKE3 mismatch: expected {want}, got {got}"));
            }
        }
    }

    // Parse RNG seeds
    let rng_obj = root.get("rng_seeds");
    let rng_at_save = rng_obj.and_then(|r| r.get("at_save")).and_then(parse_rng_obj);
    let rng_at_mark = rng_obj.and_then(|r| r.get("at_mark")).and_then(parse_rng_obj);

    // Extract raw JSON objects for pc_settings_v2 and kbm_config
    let pc_settings_raw_json =
        extract_raw_json_object(&rj_text, "pc_settings_v2").map(str::to_string);
    let kbm_config_raw_json = extract_raw_json_object(&rj_text, "kbm_config").map(str::to_string);

    // Parse dt_frames
    let mut dt_frames = Vec::new();
    if let Some(arr) = root.get("dt_frames").and_then(|v| v.as_arr()) {
        dt_frames.reserve(arr.len());
        for row_v in arr {
            if let Some(cols) = row_v.as_arr() {
                if cols.len() >= 10 {
                    dt_frames.push(RecordedDtRow {
                        native_frame: cols[0].as_u64().unwrap_or(0),
                        rage_game_frame: cols[1].as_u64().unwrap_or(0) as u32,
                        rage_sys_frame: cols[2].as_u64().unwrap_or(0) as u32,
                        qpc_raw: cols[3].as_u64().unwrap_or(0),
                        wall_frame_ms: cols[4].as_f64().unwrap_or(16.667),
                        game_dt_sec: cols[5].as_f64().unwrap_or(0.016667) as f32,
                        unpaused_dt_sec: cols[6].as_f64().unwrap_or(0.016667) as f32,
                        sys_dt_sec: cols[7].as_f64().unwrap_or(0.016667) as f32,
                        time_scale: cols[8].as_f64().unwrap_or(1.0) as f32,
                        pause_flags: cols[9].as_u64().unwrap_or(0) as u8,
                    });
                }
            }
        }
    }

    // Parse input_trace.bin
    let trace_rel = root
        .get("input_trace")
        .and_then(|t| t.get("file"))
        .and_then(|v| v.as_str())
        .unwrap_or("input_trace.bin");
    let trace_path = mark_dir.join(trace_rel);
    let trace_bytes = std::fs::read(&trace_path)
        .map_err(|e| format!("failed to read {}: {e}", trace_path.display()))?;
    let input_trace = parse_input_trace_bytes(&trace_bytes)?;
    if let Some(want_b3) = root
        .get("input_trace")
        .and_then(|t| t.get("blake3"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        if !input_trace.blake3_hex.eq_ignore_ascii_case(want_b3) {
            return Err(format!(
                "input_trace.bin BLAKE3 mismatch: expected {want_b3}, got {}",
                input_trace.blake3_hex
            ));
        }
    }

    // Parse optional telemetry_30s.tsv
    let tel_path = mark_dir.join("telemetry_30s.tsv");
    let telemetry_by_frame = std::fs::read_to_string(&tel_path)
        .map(|t| parse_telemetry_tsv(&t))
        .unwrap_or_default();

    let mut recorded_missing = Vec::new();
    if let Some(arr) = root.get("missing").and_then(|v| v.as_arr()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                recorded_missing.push(s.to_string());
            }
        }
    }

    Ok(LoadedF9Bundle {
        mark_dir: mark_dir.to_path_buf(),
        mark_index,
        mode,
        qpc_freq_hz,
        build,
        start_native_frame,
        mark_native_frame,
        start_rage_game_frame,
        mark_rage_game_frame,
        window_span_sec,
        save,
        chosen_sav_path,
        chosen_hdr_path,
        chosen_slot_label,
        rng_at_save,
        rng_at_mark,
        pc_settings_raw_json,
        kbm_config_raw_json,
        dt_frames,
        input_trace,
        telemetry_by_frame,
        recorded_missing,
    })
}

// =============================================================================
// Build & Asset Hash Preflight Gate
// =============================================================================

#[derive(Clone, Debug)]
pub struct BuildCheckResult {
    pub matched: bool,
    pub allow_mismatch: bool,
    pub expected_exe_blake3: String,
    pub actual_exe_blake3: String,
    pub expected_rpf9_sha256: Option<String>,
    pub actual_rpf9_sha256: Option<String>,
    pub expected_rt_geom_sha256: Option<String>,
    pub actual_rt_geom_sha256: Option<String>,
    pub dll_size_changed: bool,
    pub mismatch_reasons: Vec<String>,
}

pub fn verify_build_and_assets(
    rec: &RecordedBuildInfo,
    exe_path: Option<&Path>,
    assets_dir: &Path,
    allow_mismatch: bool,
) -> BuildCheckResult {
    let mut mismatch_reasons = Vec::new();
    let (_, actual_exe_blake3) = exe_path
        .and_then(blake3_file_hex)
        .unwrap_or((0, String::new()));

    if !rec.exe_blake3.is_empty() && !actual_exe_blake3.eq_ignore_ascii_case(&rec.exe_blake3) {
        mismatch_reasons.push(format!(
            "exe_blake3 mismatch (expected={}, actual={})",
            rec.exe_blake3, actual_exe_blake3
        ));
    }

    let actual_rpf9_sha256 = sha256_file_hex(&assets_dir.join("pc_rpf9_signatures.tsv"));
    if let Some(ref want) = rec.rpf9_manifest_sha256 {
        if actual_rpf9_sha256
            .as_deref()
            .is_none_or(|got| !got.eq_ignore_ascii_case(want))
        {
            mismatch_reasons.push(format!(
                "rpf9_manifest_sha256 mismatch (expected={want}, actual={:?})",
                actual_rpf9_sha256
            ));
        }
    }

    let actual_rt_geom_sha256 = sha256_file_hex(&assets_dir.join("pc_rt_geom_signatures.tsv"));
    if let Some(ref want) = rec.rt_geom_manifest_sha256 {
        if actual_rt_geom_sha256
            .as_deref()
            .is_none_or(|got| !got.eq_ignore_ascii_case(want))
        {
            mismatch_reasons.push(format!(
                "rt_geom_manifest_sha256 mismatch (expected={want}, actual={:?})",
                actual_rt_geom_sha256
            ));
        }
    }

    let exe_dir = exe_path.and_then(|p| p.parent());
    let cur_nat_sz = exe_dir
        .and_then(|d| std::fs::metadata(d.join("snap_native.dll")).ok())
        .map_or(0, |m| m.len());
    let cur_plat_sz = exe_dir
        .and_then(|d| std::fs::metadata(d.join("snap_platform.dll")).ok())
        .map_or(0, |m| m.len());
    let dll_size_changed = (rec.native_dll_size != 0 && cur_nat_sz != 0 && cur_nat_sz != rec.native_dll_size)
        || (rec.platform_dll_size != 0 && cur_plat_sz != 0 && cur_plat_sz != rec.platform_dll_size);

    BuildCheckResult {
        matched: mismatch_reasons.is_empty(),
        allow_mismatch,
        expected_exe_blake3: rec.exe_blake3.clone(),
        actual_exe_blake3,
        expected_rpf9_sha256: rec.rpf9_manifest_sha256.clone(),
        actual_rpf9_sha256,
        expected_rt_geom_sha256: rec.rt_geom_manifest_sha256.clone(),
        actual_rt_geom_sha256,
        dll_size_changed,
        mismatch_reasons,
    }
}

// =============================================================================
// Deduplicated Per-Logic-Step Schedule & `fwTimer` `sm_LastQpc` Calculation
// =============================================================================

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct ReplayStep {
    pub step_idx: usize,
    pub recorded_rage_game_frame: u32,
    pub recorded_native_frame: u64,
    pub recorded_dt_sec: f32,
    pub recorded_time_scale: f32,
    pub recorded_pause_flags: u8,
    pub events: Vec<InputTraceRecord>,
    pub tel_ref: Option<RecordedTelRow>,
}

/// Builds a deduplicated logic-frame step schedule covering `[start_gf ..= mark_gf]` by merging
/// `dt_frames`, `input_trace.bin`, and `telemetry_30s.tsv`. Deduplicating by unique `rage_game_frame`
/// prevents intro swoop / Present-faster-than-logic intervals from inflating replayed game time.
pub fn build_replay_schedule(bundle: &LoadedF9Bundle) -> Vec<ReplayStep> {
    let start_gf = bundle.save.save_rage_game_frame.max(bundle.start_rage_game_frame);
    let end_gf = bundle
        .mark_rage_game_frame
        .max(bundle.input_trace.mark_rage_game_frame)
        .max(start_gf);

    let mut steps: Vec<ReplayStep> = Vec::new();
    let mut gf_to_idx: HashMap<u32, usize> = HashMap::new();

    for row in &bundle.dt_frames {
        if row.rage_game_frame < start_gf || row.rage_game_frame > end_gf {
            continue;
        }
        let dt_raw = if row.unpaused_dt_sec > 0.0001 {
            row.unpaused_dt_sec
        } else if row.game_dt_sec > 0.0001 {
            row.game_dt_sec
        } else if row.wall_frame_ms > 0.1 {
            (row.wall_frame_ms / 1000.0) as f32
        } else {
            1.0 / 60.0
        }
        .clamp(1.0 / 3000.0, 1.0 / 15.0);

        if let Some(&idx) = gf_to_idx.get(&row.rage_game_frame) {
            // Multiple Presents on the same logic frame: refresh telemetry to latest Present
            if let Some(tel) = bundle.telemetry_by_frame.get(&row.native_frame) {
                steps[idx].tel_ref = Some(tel.clone());
                steps[idx].recorded_native_frame = row.native_frame;
            }
        } else {
            let idx = steps.len();
            gf_to_idx.insert(row.rage_game_frame, idx);
            let tel_ref = bundle.telemetry_by_frame.get(&row.native_frame).cloned();
            steps.push(ReplayStep {
                step_idx: idx,
                recorded_rage_game_frame: row.rage_game_frame,
                recorded_native_frame: row.native_frame,
                recorded_dt_sec: dt_raw,
                recorded_time_scale: if row.time_scale > 0.0 { row.time_scale } else { 1.0 },
                recorded_pause_flags: row.pause_flags,
                events: Vec::new(),
                tel_ref,
            });
        }
    }

    if steps.is_empty() {
        let count = end_gf.saturating_sub(start_gf).min(3600) as usize + 1;
        for i in 0..count {
            let gf = start_gf.wrapping_add(i as u32);
            gf_to_idx.insert(gf, i);
            steps.push(ReplayStep {
                step_idx: i,
                recorded_rage_game_frame: gf,
                recorded_native_frame: bundle.start_native_frame.saturating_add(i as u64),
                recorded_dt_sec: 1.0 / 60.0,
                recorded_time_scale: 1.0,
                recorded_pause_flags: 0,
                events: Vec::new(),
                tel_ref: None,
            });
        }
    }

    // Bucket all input trace records into their exact logic step (preserving intra-frame order)
    for rec in &bundle.input_trace.records {
        let target_idx = if rec.rage_game_frame <= steps[0].recorded_rage_game_frame {
            0
        } else if let Some(&idx) = gf_to_idx.get(&rec.rage_game_frame) {
            idx
        } else {
            match steps.binary_search_by_key(&rec.rage_game_frame, |s| s.recorded_rage_game_frame) {
                Ok(idx) => idx,
                Err(ins) => ins.min(steps.len() - 1),
            }
        };
        steps[target_idx].events.push(*rec);
    }

    steps
}

/// Computes the exact `sm_LastQpc` (`[exe + 0x07446270]`) value to write immediately before
/// `fwTimer::Update` (`0x022264d0`) so `(cur_qpc - sm_LastQpc) * qpc_to_sec == desired_dt_sec`.
#[inline]
pub fn compute_forced_last_qpc(cur_qpc: u64, desired_dt_sec: f32, qpc_to_sec: f32) -> Option<u64> {
    if !desired_dt_sec.is_finite()
        || !qpc_to_sec.is_finite()
        || desired_dt_sec <= 0.0
        || qpc_to_sec <= 0.0
    {
        return None;
    }
    let clamped = desired_dt_sec.clamp(1.0 / 3000.0, 1.0 / 15.0) as f64;
    let ticks = (clamped / (qpc_to_sec as f64)).round().max(1.0) as u64;
    Some(cur_qpc.wrapping_sub(ticks))
}

#[inline]
pub fn effective_step_dt(mode: ReplayDtMode, recorded_dt_sec: f32) -> Option<f32> {
    match mode {
        ReplayDtMode::Recorded => Some(recorded_dt_sec.clamp(1.0 / 3000.0, 1.0 / 15.0)),
        ReplayDtMode::Fixed60 => Some(1.0 / 60.0),
        ReplayDtMode::Fixed30 => Some(1.0 / 30.0),
        ReplayDtMode::Wall => None,
    }
}

/// Decodes a `KIND_PAD_STATE` `InputTraceRecord` back into a `PcGamepadState` (lossless vs XInput).
pub fn decode_pad_record(rec: &InputTraceRecord) -> PcGamepadState {
    let lx_q = i16::from_le_bytes([rec.data[0], rec.data[1]]);
    let ly_q = i16::from_le_bytes([rec.data[2], rec.data[3]]);
    let rx_q = i16::from_le_bytes([rec.data[4], rec.data[5]]);
    let ry_q = i16::from_le_bytes([rec.data[6], rec.data[7]]);
    let lt_q = u16::from_le_bytes([rec.data[8], rec.data[9]]);
    let rt_q = u16::from_le_bytes([rec.data[10], rec.data[11]]);
    PcGamepadState {
        buttons: rec.aux_u32,
        left_trigger: (lt_q as f32 / 65535.0).clamp(0.0, 1.0),
        right_trigger: (rt_q as f32 / 65535.0).clamp(0.0, 1.0),
        left_thumb_x: (lx_q as f32 / 32767.0).clamp(-1.0, 1.0),
        left_thumb_y: (ly_q as f32 / 32767.0).clamp(-1.0, 1.0),
        right_thumb_x: (rx_q as f32 / 32767.0).clamp(-1.0, 1.0),
        right_thumb_y: (ry_q as f32 / 32767.0).clamp(-1.0, 1.0),
    }
}

// =============================================================================
// Placement Alignment & Per-Frame Trajectory Comparator (Pure Rust, Unit-Tested)
// =============================================================================

#[inline]
pub fn angle_diff_deg(a: f32, b: f32) -> f64 {
    let mut d = ((a - b) as f64) % 360.0;
    if d > 180.0 {
        d -= 360.0;
    } else if d < -180.0 {
        d += 360.0;
    }
    d.abs()
}

#[inline]
pub fn pos_dist_m(a: [f32; 3], b: [f32; 3]) -> f64 {
    let dx = (a[0] - b[0]) as f64;
    let dy = (a[1] - b[1]) as f64;
    let dz = (a[2] - b[2]) as f64;
    (dx * dx + dy * dy + dz * dz).sqrt()
}

#[inline]
pub fn clock_diff_sec(a: [u32; 3], b: [u32; 3]) -> i32 {
    let sa = (a[0] % 24) as i32 * 3600 + (a[1] % 60) as i32 * 60 + (a[2] % 60) as i32;
    let sb = (b[0] % 24) as i32 * 3600 + (b[1] % 60) as i32 * 60 + (b[2] % 60) as i32;
    let mut d = (sa - sb).abs();
    if d > 43200 {
        d = 86400 - d;
    }
    d
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct LiveTrajectorySample {
    pub replay_native_frame: u64,
    pub replay_rage_game_frame: u32,
    pub anim_sim_elapsed_ms: u32,
    pub game_dt_sec: f32,
    pub time_scale: f32,
    pub pause_flags: u8,
    pub mode: String,
    pub ped_pos: [f32; 3],
    pub ped_heading_deg: f32,
    pub cam_pos: [f32; 3],
    pub cam_heading_deg: f32,
    pub cam_pitch_deg: f32,
    pub cam_fov_deg: f32,
    pub clock_hms: [u32; 3],
    pub weather_idx: i32,
    pub in_vehicle: bool,
    pub veh_type: i32,
    pub autosave_disabled: bool,
    pub scripted_scene_id: u32,
    pub cutscene_active: bool,
}

#[derive(Clone, Debug)]
pub struct PlacementAlignment {
    pub attempted: bool,
    pub aligned: bool,
    pub ped_pos_err_m: f64,
    pub ped_heading_err_deg: f64,
    pub cam_heading_err_deg: f64,
    pub cam_pitch_err_deg: f64,
    pub clock_err_sec: i32,
    pub weather_match: bool,
    pub vehicle_missing: bool,
    pub recorded_pos: [f32; 3],
    pub replay_pos: [f32; 3],
    pub recorded_clock: String,
    pub replay_clock: String,
}

pub fn evaluate_placement_alignment(
    save: &RecordedSaveMeta,
    live: &LiveTrajectorySample,
    tol: &ReplayTolerances,
) -> PlacementAlignment {
    let ped_pos_err_m = pos_dist_m(save.save_ped_pos, live.ped_pos);
    let ped_heading_err_deg = angle_diff_deg(save.save_ped_heading_deg, live.ped_heading_deg);
    let cam_heading_err_deg = angle_diff_deg(save.save_cam_heading_deg, live.cam_heading_deg);
    let cam_pitch_err_deg = ((save.save_cam_pitch_deg - live.cam_pitch_deg) as f64).abs();
    let clock_err_sec = save
        .save_clock_hms
        .map_or(0, |rec_c| clock_diff_sec(rec_c, live.clock_hms));
    let weather_match = save.save_weather_idx < 0 || save.save_weather_idx == live.weather_idx;
    let vehicle_missing = save.save_in_vehicle && !live.in_vehicle;

    let aligned = ped_pos_err_m <= tol.placement_pos_m
        && ped_heading_err_deg <= tol.placement_angle_deg
        && cam_heading_err_deg <= tol.placement_angle_deg
        && cam_pitch_err_deg <= tol.placement_angle_deg
        && clock_err_sec <= tol.clock_sec
        && weather_match;

    let rec_clk_s = save
        .save_clock_hms
        .map(|c| format!("{:02}:{:02}:{:02}", c[0], c[1], c[2]))
        .unwrap_or_else(|| "unknown".to_string());
    let rep_clk_s = format!(
        "{:02}:{:02}:{:02}",
        live.clock_hms[0], live.clock_hms[1], live.clock_hms[2]
    );

    PlacementAlignment {
        attempted: true,
        aligned,
        ped_pos_err_m,
        ped_heading_err_deg,
        cam_heading_err_deg,
        cam_pitch_err_deg,
        clock_err_sec,
        weather_match,
        vehicle_missing,
        recorded_pos: save.save_ped_pos,
        replay_pos: live.ped_pos,
        recorded_clock: rec_clk_s,
        replay_clock: rep_clk_s,
    }
}

#[derive(Clone, Debug)]
pub struct DivergenceEvent {
    pub step_idx: usize,
    pub recorded_native_frame: u64,
    pub recorded_rage_game_frame: u32,
    pub replay_native_frame: u64,
    pub replay_rage_game_frame: u32,
    pub t_since_start_sec: f64,
    pub metric: String,
    pub recorded_value: String,
    pub replay_value: String,
    pub delta: String,
    pub probable_cause: String,
}

#[derive(Clone, Debug)]
pub struct TrajectoryComparator {
    pub tol: ReplayTolerances,
    pub save_semantic_scope: String,
    pub autosave_disabled: bool,
    pub placement_pos_err_m: f64,
    pub vehicle_missing: bool,
    pub compared_steps: usize,
    pub max_ped_pos_err_m: f64,
    pub sum_sq_ped_pos_err: f64,
    pub end_ped_pos_err_m: f64,
    pub max_ped_heading_err_deg: f64,
    pub max_cam_heading_err_deg: f64,
    pub max_cam_pitch_err_deg: f64,
    pub max_clock_err_sec: i32,
    pub recorded_dt_sum_sec: f64,
    pub replay_dt_sum_sec: f64,
    consecutive_fail_streak: u32,
    pending_first_fail: Option<DivergenceEvent>,
    pub first_divergence: Option<DivergenceEvent>,
}

impl TrajectoryComparator {
    pub fn new(
        tol: ReplayTolerances,
        save_semantic_scope: String,
        autosave_disabled: bool,
        placement_pos_err_m: f64,
        vehicle_missing: bool,
    ) -> Self {
        Self {
            tol,
            save_semantic_scope,
            autosave_disabled,
            placement_pos_err_m,
            vehicle_missing,
            compared_steps: 0,
            max_ped_pos_err_m: 0.0,
            sum_sq_ped_pos_err: 0.0,
            end_ped_pos_err_m: 0.0,
            max_ped_heading_err_deg: 0.0,
            max_cam_heading_err_deg: 0.0,
            max_cam_pitch_err_deg: 0.0,
            max_clock_err_sec: 0,
            recorded_dt_sum_sec: 0.0,
            replay_dt_sum_sec: 0.0,
            consecutive_fail_streak: 0,
            pending_first_fail: None,
            first_divergence: None,
        }
    }

    pub fn rms_ped_pos_err_m(&self) -> f64 {
        if self.compared_steps == 0 {
            0.0
        } else {
            (self.sum_sq_ped_pos_err / self.compared_steps as f64).sqrt()
        }
    }

    fn classify_cause(&self, step_idx: usize, metric: &str, clock_err: i32) -> String {
        if self.save_semantic_scope != "full_freeroam" || self.autosave_disabled {
            return "mission_or_cutscene_checkpoint_only_scope".to_string();
        }
        if self.vehicle_missing {
            return "vehicle_state_mismatch".to_string();
        }
        if step_idx <= 2 && self.placement_pos_err_m > self.tol.placement_pos_m {
            return "initial_placement_offset".to_string();
        }
        if metric == "mode" {
            return "mode_transition_mismatch".to_string();
        }
        if metric == "clock"
            || clock_err > self.tol.clock_sec
            || (self.recorded_dt_sum_sec - self.replay_dt_sum_sec).abs() > 0.25
        {
            return "clock_or_dt_drift".to_string();
        }
        "async_streaming_or_physics_nondeterminism".to_string()
    }

    /// Evaluates a single replay step against its recorded reference. Returns `Some(&DivergenceEvent)`
    /// on the exact step where `first_divergence` locks in (useful to trigger `frame_diverge.png`).
    pub fn push_step(
        &mut self,
        step: &ReplayStep,
        live: &LiveTrajectorySample,
    ) -> Option<DivergenceEvent> {
        self.recorded_dt_sum_sec += step.recorded_dt_sec as f64;
        self.replay_dt_sum_sec += live.game_dt_sec as f64;

        let Some(ref tel) = step.tel_ref else {
            return None;
        };
        self.compared_steps += 1;

        let pos_err = pos_dist_m(tel.ped_pos, live.ped_pos);
        let ped_h_err = angle_diff_deg(tel.ped_h, live.ped_heading_deg);
        let cam_h_err = angle_diff_deg(tel.cam_h, live.cam_heading_deg);
        let cam_p_err = ((tel.cam_p - live.cam_pitch_deg) as f64).abs();
        let clk_err = tel
            .clock_hms
            .map_or(0, |rc| clock_diff_sec(rc, live.clock_hms));
        let weather_bad = tel.weather_idx >= 0 && live.weather_idx >= 0 && tel.weather_idx != live.weather_idx;
        let mode_bad = !tel.mode.is_empty() && !live.mode.is_empty() && tel.mode != live.mode;

        if pos_err > self.max_ped_pos_err_m {
            self.max_ped_pos_err_m = pos_err;
        }
        self.sum_sq_ped_pos_err += pos_err * pos_err;
        self.end_ped_pos_err_m = pos_err;
        if ped_h_err > self.max_ped_heading_err_deg {
            self.max_ped_heading_err_deg = ped_h_err;
        }
        if cam_h_err > self.max_cam_heading_err_deg {
            self.max_cam_heading_err_deg = cam_h_err;
        }
        if cam_p_err > self.max_cam_pitch_err_deg {
            self.max_cam_pitch_err_deg = cam_p_err;
        }
        if clk_err > self.max_clock_err_sec {
            self.max_clock_err_sec = clk_err;
        }

        if self.first_divergence.is_some() {
            return None;
        }

        let fail_detail: Option<(&str, String, String, String, bool)> = if mode_bad {
            Some((
                "mode",
                tel.mode.clone(),
                live.mode.clone(),
                format!("{}->{}", tel.mode, live.mode),
                true,
            ))
        } else if pos_err > self.tol.ped_pos_m {
            Some((
                "ped_pos",
                format!(
                    "[{:.3},{:.3},{:.3}]",
                    tel.ped_pos[0], tel.ped_pos[1], tel.ped_pos[2]
                ),
                format!(
                    "[{:.3},{:.3},{:.3}]",
                    live.ped_pos[0], live.ped_pos[1], live.ped_pos[2]
                ),
                format!("{pos_err:.3}m"),
                pos_err >= self.tol.instant_jump_m,
            ))
        } else if ped_h_err > self.tol.ped_heading_deg {
            Some((
                "ped_heading_deg",
                format!("{:.2}", tel.ped_h),
                format!("{:.2}", live.ped_heading_deg),
                format!("{ped_h_err:.2}deg"),
                false,
            ))
        } else if cam_h_err > self.tol.cam_heading_deg {
            Some((
                "cam_heading_deg",
                format!("{:.2}", tel.cam_h),
                format!("{:.2}", live.cam_heading_deg),
                format!("{cam_h_err:.2}deg"),
                false,
            ))
        } else if cam_p_err > self.tol.cam_pitch_deg {
            Some((
                "cam_pitch_deg",
                format!("{:.2}", tel.cam_p),
                format!("{:.2}", live.cam_pitch_deg),
                format!("{cam_p_err:.2}deg"),
                false,
            ))
        } else if clk_err > self.tol.clock_sec {
            let rc = tel.clock_hms.unwrap_or([0, 0, 0]);
            Some((
                "clock",
                format!("{:02}:{:02}:{:02}", rc[0], rc[1], rc[2]),
                format!(
                    "{:02}:{:02}:{:02}",
                    live.clock_hms[0], live.clock_hms[1], live.clock_hms[2]
                ),
                format!("{clk_err}s"),
                false,
            ))
        } else if weather_bad {
            Some((
                "weather_idx",
                tel.weather_idx.to_string(),
                live.weather_idx.to_string(),
                format!("{}->{}", tel.weather_idx, live.weather_idx),
                false,
            ))
        } else {
            None
        };

        if let Some((metric, rec_v, rep_v, delta, immediate)) = fail_detail {
            self.consecutive_fail_streak += 1;
            if self.pending_first_fail.is_none() {
                let cause = self.classify_cause(step.step_idx, metric, clk_err);
                self.pending_first_fail = Some(DivergenceEvent {
                    step_idx: step.step_idx,
                    recorded_native_frame: step.recorded_native_frame,
                    recorded_rage_game_frame: step.recorded_rage_game_frame,
                    replay_native_frame: live.replay_native_frame,
                    replay_rage_game_frame: live.replay_rage_game_frame,
                    t_since_start_sec: self.replay_dt_sum_sec,
                    metric: metric.to_string(),
                    recorded_value: rec_v,
                    replay_value: rep_v,
                    delta,
                    probable_cause: cause,
                });
            }
            if immediate || self.consecutive_fail_streak >= self.tol.min_consecutive_steps {
                let ev = self.pending_first_fail.take().unwrap();
                self.first_divergence = Some(ev.clone());
                return Some(ev);
            }
        } else {
            self.consecutive_fail_streak = 0;
            self.pending_first_fail = None;
        }
        None
    }

    pub fn verdict(&self, placement_ok: bool) -> &'static str {
        if !placement_ok {
            return "placement_failed";
        }
        match &self.first_divergence {
            None => "reproduced",
            Some(_) if self.save_semantic_scope != "full_freeroam" || self.autosave_disabled => {
                "checkpoint_only_diverged"
            }
            Some(_) => "diverged",
        }
    }
}

// =============================================================================
// Replay Report Serialization (`replay_report.json`)
// =============================================================================

#[derive(Clone, Debug, Default)]
pub struct ReplayArtifacts {
    pub trajectory_tsv: Option<String>,
    pub video_mp4: Option<String>,
    pub frame_start_png: Option<String>,
    pub frame_mark_png: Option<String>,
    pub frame_diverge_png: Option<String>,
    pub extra_png_count: u32,
}

#[derive(Clone, Debug)]
pub struct ReplayReport {
    pub verdict: String,
    pub error_detail: Option<String>,
    pub mark_dir: String,
    pub out_dir: String,
    pub slot_used: String,
    pub save_semantic_scope: String,
    pub autosave_disabled: bool,
    pub dt_mode: String,
    pub network_offline_enforced: bool,
    pub build_check: Option<BuildCheckResult>,
    pub placement: Option<PlacementAlignment>,
    pub tolerances: ReplayTolerances,
    pub total_steps: usize,
    pub completed_steps: usize,
    pub compared_steps: usize,
    pub max_ped_pos_err_m: f64,
    pub rms_ped_pos_err_m: f64,
    pub end_ped_pos_err_m: f64,
    pub max_ped_heading_err_deg: f64,
    pub max_cam_heading_err_deg: f64,
    pub max_cam_pitch_err_deg: f64,
    pub max_clock_err_sec: i32,
    pub recorded_dt_sum_sec: f64,
    pub replay_dt_sum_sec: f64,
    pub events_injected_total: u64,
    pub events_kbm: u64,
    pub events_pad: u64,
    pub first_divergence: Option<DivergenceEvent>,
    pub artifacts: ReplayArtifacts,
    pub missing: Vec<String>,
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn json_opt_str(o: &Option<String>) -> String {
    match o {
        Some(s) => format!("\"{}\"", json_escape(s)),
        None => "null".to_string(),
    }
}

pub fn serialize_replay_report_json(r: &ReplayReport) -> String {
    let build_json = match &r.build_check {
        Some(bc) => {
            let reasons: String = bc
                .mismatch_reasons
                .iter()
                .map(|s| format!("\"{}\"", json_escape(s)))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "{{\"matched\":{},\"allow_mismatch\":{},\"expected_exe_blake3\":\"{}\",\"actual_exe_blake3\":\"{}\",\"expected_rpf9_sha256\":{},\"actual_rpf9_sha256\":{},\"expected_rt_geom_sha256\":{},\"actual_rt_geom_sha256\":{},\"dll_size_changed\":{},\"mismatch_reasons\":[{}]}}",
                bc.matched,
                bc.allow_mismatch,
                json_escape(&bc.expected_exe_blake3),
                json_escape(&bc.actual_exe_blake3),
                json_opt_str(&bc.expected_rpf9_sha256),
                json_opt_str(&bc.actual_rpf9_sha256),
                json_opt_str(&bc.expected_rt_geom_sha256),
                json_opt_str(&bc.actual_rt_geom_sha256),
                bc.dll_size_changed,
                reasons,
            )
        }
        None => "null".to_string(),
    };

    let place_json = match &r.placement {
        Some(p) => format!(
            "{{\"attempted\":{},\"aligned\":{},\"ped_pos_err_m\":{:.4},\"ped_heading_err_deg\":{:.2},\"cam_heading_err_deg\":{:.2},\"cam_pitch_err_deg\":{:.2},\"clock_err_sec\":{},\"weather_match\":{},\"vehicle_missing\":{},\"recorded_pos\":[{:.3},{:.3},{:.3}],\"replay_pos\":[{:.3},{:.3},{:.3}],\"recorded_clock\":\"{}\",\"replay_clock\":\"{}\"}}",
            p.attempted,
            p.aligned,
            p.ped_pos_err_m,
            p.ped_heading_err_deg,
            p.cam_heading_err_deg,
            p.cam_pitch_err_deg,
            p.clock_err_sec,
            p.weather_match,
            p.vehicle_missing,
            p.recorded_pos[0],
            p.recorded_pos[1],
            p.recorded_pos[2],
            p.replay_pos[0],
            p.replay_pos[1],
            p.replay_pos[2],
            json_escape(&p.recorded_clock),
            json_escape(&p.replay_clock),
        ),
        None => "null".to_string(),
    };

    let div_json = match &r.first_divergence {
        Some(d) => format!(
            "{{\"step_idx\":{},\"recorded_native_frame\":{},\"recorded_rage_game_frame\":{},\"replay_native_frame\":{},\"replay_rage_game_frame\":{},\"t_since_start_sec\":{:.3},\"metric\":\"{}\",\"recorded_value\":\"{}\",\"replay_value\":\"{}\",\"delta\":\"{}\",\"probable_cause\":\"{}\"}}",
            d.step_idx,
            d.recorded_native_frame,
            d.recorded_rage_game_frame,
            d.replay_native_frame,
            d.replay_rage_game_frame,
            d.t_since_start_sec,
            json_escape(&d.metric),
            json_escape(&d.recorded_value),
            json_escape(&d.replay_value),
            json_escape(&d.delta),
            json_escape(&d.probable_cause),
        ),
        None => "null".to_string(),
    };

    let missing_json: String = r
        .missing
        .iter()
        .map(|s| format!("\"{}\"", json_escape(s)))
        .collect::<Vec<_>>()
        .join(", ");

    format!(
        "{{\n  \"schema_version\": 1,\n  \"verdict\": \"{}\",\n  \"error_detail\": {},\n  \"mark_dir\": \"{}\",\n  \"out_dir\": \"{}\",\n  \"slot_used\": \"{}\",\n  \"save_semantic_scope\": \"{}\",\n  \"autosave_disabled\": {},\n  \"dt_mode\": \"{}\",\n  \"network_offline_enforced\": {},\n  \"build_check\": {},\n  \"placement_alignment\": {},\n  \"tolerances\": {{\"ped_pos_m\":{:.2},\"ped_heading_deg\":{:.1},\"cam_heading_deg\":{:.1},\"cam_pitch_deg\":{:.1},\"clock_sec\":{},\"min_consecutive_steps\":{},\"placement_pos_m\":{:.2},\"placement_angle_deg\":{:.1}}},\n  \"summary\": {{\"total_steps\":{},\"completed_steps\":{},\"compared_steps\":{},\"max_ped_pos_err_m\":{:.4},\"rms_ped_pos_err_m\":{:.4},\"end_ped_pos_err_m\":{:.4},\"max_ped_heading_err_deg\":{:.2},\"max_cam_heading_err_deg\":{:.2},\"max_cam_pitch_err_deg\":{:.2},\"max_clock_err_sec\":{},\"recorded_dt_sum_sec\":{:.4},\"replay_dt_sum_sec\":{:.4},\"events_injected_total\":{},\"events_kbm\":{},\"events_pad\":{}}},\n  \"first_divergence\": {},\n  \"artifacts\": {{\"trajectory_tsv\":{},\"video_mp4\":{},\"frame_start_png\":{},\"frame_mark_png\":{},\"frame_diverge_png\":{},\"extra_png_count\":{}}},\n  \"missing\": [{}]\n}}\n",
        json_escape(&r.verdict),
        json_opt_str(&r.error_detail),
        json_escape(&r.mark_dir),
        json_escape(&r.out_dir),
        json_escape(&r.slot_used),
        json_escape(&r.save_semantic_scope),
        r.autosave_disabled,
        json_escape(&r.dt_mode),
        r.network_offline_enforced,
        build_json,
        place_json,
        r.tolerances.ped_pos_m,
        r.tolerances.ped_heading_deg,
        r.tolerances.cam_heading_deg,
        r.tolerances.cam_pitch_deg,
        r.tolerances.clock_sec,
        r.tolerances.min_consecutive_steps,
        r.tolerances.placement_pos_m,
        r.tolerances.placement_angle_deg,
        r.total_steps,
        r.completed_steps,
        r.compared_steps,
        r.max_ped_pos_err_m,
        r.rms_ped_pos_err_m,
        r.end_ped_pos_err_m,
        r.max_ped_heading_err_deg,
        r.max_cam_heading_err_deg,
        r.max_cam_pitch_err_deg,
        r.max_clock_err_sec,
        r.recorded_dt_sum_sec,
        r.replay_dt_sum_sec,
        r.events_injected_total,
        r.events_kbm,
        r.events_pad,
        div_json,
        json_opt_str(&r.artifacts.trajectory_tsv),
        json_opt_str(&r.artifacts.video_mp4),
        json_opt_str(&r.artifacts.frame_start_png),
        json_opt_str(&r.artifacts.frame_mark_png),
        json_opt_str(&r.artifacts.frame_diverge_png),
        r.artifacts.extra_png_count,
        missing_json,
    )
}

// =============================================================================
// Isolated Save Dir Staging & Live Engine Runtime State Machine
// =============================================================================

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for ent in std::fs::read_dir(src)? {
        let ent = ent?;
        let sp = ent.path();
        let dp = dst.join(ent.file_name());
        if sp.is_dir() {
            copy_dir_recursive(&sp, &dp)?;
        } else if sp.is_file() {
            std::fs::copy(&sp, &dp)?;
        }
    }
    Ok(())
}

pub fn stage_isolated_save_dir(
    temp_root: &Path,
    source_profile_root: Option<&Path>,
    sav_src: &Path,
    hdr_src: &Path,
) -> Result<PathBuf, String> {
    let pid = std::process::id();
    let dir = temp_root.join(format!("f9_replay_save_{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    let slot_dir = dir.join("SARC0000");
    std::fs::create_dir_all(&slot_dir)
        .map_err(|e| format!("failed to create {}: {e}", slot_dir.display()))?;

    if let Some(src_root) = source_profile_root {
        for keep in ["SettingsProfileSettings", "Player"] {
            let hashed = crate::pc_xgameruntime::gs_7952_container_folder_name(keep);
            let p_hashed = src_root.join(&hashed);
            if p_hashed.is_dir() {
                let _ = copy_dir_recursive(&p_hashed, &dir.join(&hashed));
                continue;
            }
            let p = src_root.join(keep);
            if p.is_dir() {
                let _ = copy_dir_recursive(&p, &dir.join(keep));
            }
        }
    }
    std::fs::copy(sav_src, slot_dir.join("Save Game Data"))
        .map_err(|e| format!("failed to stage slot.sav: {e}"))?;
    std::fs::copy(hdr_src, slot_dir.join("Save Game Header"))
        .map_err(|e| format!("failed to stage slot.hdr: {e}"))?;
    let _ = std::fs::write(slot_dir.join(".display_name"), "F9 Replay Snapshot");
    Ok(dir)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplayPhase {
    WaitWorldReady,
    WaitEngineWarpDone,
    WaitStreamingSettle,
    Replaying,
    WaitingNativeFlush,
    Completed,
}

struct ReplayRuntime {
    cfg: ReplayCliConfig,
    bundle: LoadedF9Bundle,
    build_check: BuildCheckResult,
    steps: Vec<ReplayStep>,
    phase: ReplayPhase,
    t0: Instant,
    issue_attempts: u32,
    frames_since_issue: u32,
    warp_issued_at: Option<Instant>,
    warp_done_at: Option<Instant>,
    last_ds_sample: Option<(Instant, u64, u64)>,
    quiet_streak: u32,
    placement: Option<PlacementAlignment>,
    comparator: Option<TrajectoryComparator>,
    step_cursor: usize,
    last_replay_gf: Option<u32>,
    start_game_time_ms: u32,
    active_pad: PcGamepadState,
    events_injected_total: u64,
    events_kbm: u64,
    events_pad: u64,
    pending_png_tags: std::collections::VecDeque<String>,
    flush_video_requested: bool,
    flush_started_at: Option<Instant>,
    traj_writer: Option<BufWriter<File>>,
    missing: Vec<String>,
    report_written: bool,
}

#[inline]
fn native_present_frame() -> u64 {
    type FnFrame = extern "C" fn() -> u64;
    static FN: OnceLock<Option<FnFrame>> = OnceLock::new();
    let f_opt = *FN.get_or_init(|| unsafe {
        let mut name_w: Vec<u16> = "snap_native.dll\0".encode_utf16().collect();
        let h = GetModuleHandleW(name_w.as_mut_ptr());
        if h.is_null() {
            return None;
        }
        windows_sys::Win32::System::LibraryLoader::GetProcAddress(
            h,
            b"gta6_native_mark_current_frame\0".as_ptr(),
        )
        .map(|p| std::mem::transmute::<_, FnFrame>(p))
    });
    f_opt.map_or(0, |f| f())
}

unsafe fn restore_rng_seeds(base: usize, seeds: &RecordedRngSeeds) {
    if base == 0 {
        return;
    }
    unsafe {
        std::ptr::write_volatile((base + RVA_MTH_RNG_PRIMARY) as *mut u64, seeds.primary);
        std::ptr::write_volatile((base + RVA_MTH_RNG_SECONDARY) as *mut u64, seeds.secondary);
        std::ptr::write_volatile((base + RVA_MTH_RNG_AMBIENT) as *mut u64, seeds.ambient);
    }
}

fn write_early_error_report(
    cfg: &ReplayCliConfig,
    verdict: &str,
    detail: String,
    build_check: Option<BuildCheckResult>,
) {
    let _ = std::fs::create_dir_all(&cfg.out_dir);
    let rep = ReplayReport {
        verdict: verdict.to_string(),
        error_detail: Some(detail),
        mark_dir: cfg.mark_dir.display().to_string(),
        out_dir: cfg.out_dir.display().to_string(),
        slot_used: cfg.slot_pref.as_str().to_string(),
        save_semantic_scope: "unknown".to_string(),
        autosave_disabled: false,
        dt_mode: cfg.dt_mode.as_str().to_string(),
        network_offline_enforced: true,
        build_check,
        placement: None,
        tolerances: ReplayTolerances::default(),
        total_steps: 0,
        completed_steps: 0,
        compared_steps: 0,
        max_ped_pos_err_m: 0.0,
        rms_ped_pos_err_m: 0.0,
        end_ped_pos_err_m: 0.0,
        max_ped_heading_err_deg: 0.0,
        max_cam_heading_err_deg: 0.0,
        max_cam_pitch_err_deg: 0.0,
        max_clock_err_sec: 0,
        recorded_dt_sum_sec: 0.0,
        replay_dt_sum_sec: 0.0,
        events_injected_total: 0,
        events_kbm: 0,
        events_pad: 0,
        first_divergence: None,
        artifacts: ReplayArtifacts::default(),
        missing: Vec::new(),
    };
    let json = serialize_replay_report_json(&rep);
    let _ = std::fs::write(cfg.out_dir.join("replay_report.json"), json);
}

/// Called once from `pc_platform::gta6_pc_early_init` BEFORE CRT startup, save provider init,
/// or D3D12 init. When `--replay` / `GTA6_REPLAY` is absent, caches `STATE_OFF` and returns immediately.
pub fn early_init() {
    let Some(cfg) = parse_replay_config_from_process() else {
        REPLAY_STATE.store(STATE_OFF, Ordering::Release);
        return;
    };

    pc_log!(
        "[F9_REPLAY_INIT] mark_dir='{}' out_dir='{}' dt_mode={} slot={} allow_mismatch={}",
        cfg.mark_dir.display(),
        cfg.out_dir.display(),
        cfg.dt_mode.as_str(),
        cfg.slot_pref.as_str(),
        cfg.allow_mismatch,
    );

    let bundle = match load_f9_bundle(&cfg.mark_dir, cfg.slot_pref) {
        Ok(b) => b,
        Err(e) => {
            pc_log!("[F9_REPLAY_ERROR] invalid bundle: {e}");
            write_early_error_report(&cfg, "invalid_bundle", e, None);
            if !cfg.no_exit {
                unsafe { TerminateProcess(GetCurrentProcess(), 3) };
            }
            REPLAY_STATE.store(STATE_OFF, Ordering::Release);
            return;
        }
    };

    let exe_path = std::env::current_exe().ok();
    let assets_dir = crate::pc_platform::assets_dir();
    let build_check = verify_build_and_assets(
        &bundle.build,
        exe_path.as_deref(),
        &assets_dir,
        cfg.allow_mismatch,
    );
    if !build_check.matched && !cfg.allow_mismatch {
        let msg = build_check.mismatch_reasons.join("; ");
        pc_log!("[F9_REPLAY_ERROR] REFUSING replay due to build/asset mismatch: {msg}");
        write_early_error_report(&cfg, "build_or_asset_mismatch", msg, Some(build_check.clone()));
        unsafe { TerminateProcess(GetCurrentProcess(), 3) };
        return;
    }
    if build_check.dll_size_changed {
        pc_log!(
            "[F9_REPLAY_INIT] NOTE: diagnostic DLL size changed vs recording (EXE + RPF9 + RT-geom hashes verified identical)"
        );
    }

    // Stage isolated save dir (NEVER touches player saves SARC0000..SARC0015)
    let normal_save_root = crate::pc_xgameruntime::gs_root_dir();
    let temp_root = crate::pc_platform::build_dir().join("temp");
    match stage_isolated_save_dir(
        &temp_root,
        Some(&normal_save_root),
        &bundle.chosen_sav_path,
        &bundle.chosen_hdr_path,
    ) {
        Ok(staged) => {
            pc_log!(
                "[F9_REPLAY_INIT] staged isolated save root '{}' from '{}' (player saves untouched)",
                staged.display(),
                bundle.chosen_sav_path.display()
            );
            // Write recorded pc_settings_v2 into staged dir and point GTA6_SETTINGS_PATH there
            // (without touching user's real %LOCALAPPDATA%/Snap/settings.json).
            if std::env::var("GTA6_SETTINGS_PATH")
                .ok()
                .is_none_or(|s| s.trim().is_empty())
            {
                if let Some(ref raw_settings) = bundle.pc_settings_raw_json {
                    let spath = staged.join("replay_settings_v2.json");
                    if std::fs::write(&spath, raw_settings).is_ok() {
                        unsafe { std::env::set_var("GTA6_SETTINGS_PATH", &spath) };
                        pc_log!(
                            "[F9_REPLAY_INIT] staged recorded pc_settings_v2 -> {}",
                            spath.display()
                        );
                    }
                }
            }
            let _ = STAGED_SAVE_DIR.set(staged);
        }
        Err(e) => {
            pc_log!("[F9_REPLAY_ERROR] failed to stage save dir: {e}");
            write_early_error_report(&cfg, "invalid_bundle", e, Some(build_check.clone()));
            unsafe { TerminateProcess(GetCurrentProcess(), 3) };
            return;
        }
    }

    // Apply recorded kbm_config strictly in-memory so mouse sensitivity & keybinds match recording
    if let Some(ref raw_kbm) = bundle.kbm_config_raw_json {
        let mut parsed = crate::pc_kbm_config::KbmConfig::defaults();
        if crate::pc_kbm_config::parse_config_json(raw_kbm, &mut parsed).is_ok() {
            *crate::pc_kbm_config::live_config().write() = parsed;
            crate::pc_kbm_config::bump_config_generation();
            pc_log!("[F9_REPLAY_INIT] loaded recorded kbm_config into memory");
        }
    }

    let _ = std::fs::create_dir_all(&cfg.out_dir);
    let traj_path = cfg.out_dir.join("replay_trajectory.tsv");
    let mut traj_writer = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&traj_path)
        .ok()
        .map(|f| BufWriter::with_capacity(64 * 1024, f));
    if let Some(ref mut w) = traj_writer {
        let _ = writeln!(
            w,
            "step\trec_nf\trec_gf\trep_nf\trep_gf\tanim_sim_ms\tgame_dt\tmode\tped_x\tped_y\tped_z\tped_h\tcam_h\tcam_p\tclock\tweather\tin_veh\tveh_type\tautosave_dis\tscene_id\tcutscene\trec_ped_x\trec_ped_y\trec_ped_z\tpos_err_m\tcam_h_err_deg"
        );
        let _ = w.flush();
    }

    let steps = build_replay_schedule(&bundle);
    let mut missing = bundle.recorded_missing.clone();
    if bundle.rng_at_save.is_none() {
        if !missing.iter().any(|m| m == "rng_seeds_at_save") {
            missing.push("rng_seeds_at_save".to_string());
        }
    }
    pc_log!(
        "[F9_REPLAY_INIT] schedule ready: steps={} trace_recs={} tel_rows={} scope={} autosave_dis={} slot={} save_pos=({:.3},{:.3},{:.3})",
        steps.len(),
        bundle.input_trace.records.len(),
        bundle.telemetry_by_frame.len(),
        bundle.save.save_semantic_scope,
        bundle.save.autosave_disabled,
        bundle.chosen_slot_label,
        bundle.save.save_ped_pos[0],
        bundle.save.save_ped_pos[1],
        bundle.save.save_ped_pos[2],
    );

    let _ = RUNTIME.set(Mutex::new(ReplayRuntime {
        cfg,
        bundle,
        build_check,
        steps,
        phase: ReplayPhase::WaitWorldReady,
        t0: Instant::now(),
        issue_attempts: 0,
        frames_since_issue: 0,
        warp_issued_at: None,
        warp_done_at: None,
        last_ds_sample: None,
        quiet_streak: 0,
        placement: None,
        comparator: None,
        step_cursor: 0,
        last_replay_gf: None,
        start_game_time_ms: 0,
        active_pad: PcGamepadState::default(),
        events_injected_total: 0,
        events_kbm: 0,
        events_pad: 0,
        pending_png_tags: std::collections::VecDeque::new(),
        flush_video_requested: false,
        flush_started_at: None,
        traj_writer,
        missing,
        report_written: false,
    }));
    REPLAY_STATE.store(STATE_ON, Ordering::Release);
}

/// Returns pad state for `pc_input::poll_xinput_pad` / `gta6_pc_pad_poll_state` when `--replay` is active.
/// Automatically advances the boot title menu (`wf == 0`) with zero manual interaction, holds neutral
/// during placement/streaming settle, and emits recorded `PAD_STATE` during `Phase::Replaying`.
pub fn poll_replay_pad_state() -> (PcGamepadState, bool) {
    let Some(mtx) = RUNTIME.get() else {
        return (PcGamepadState::default(), false);
    };
    let anc_ms = native_anchor_elapsed_ms();
    let rt = mtx.lock();
    if anc_ms < 0 {
        // Still in boot/title menu: pulse A every 3s starting at 10s (matching unattended boot)
        let ms = rt.t0.elapsed().as_millis() as u64;
        if ms >= 10_000 && ((ms - 10_000) % 3000) < 250 {
            let mut gp = PcGamepadState::default();
            gp.buttons = 0x4; // A
            return (gp, true);
        }
        return (PcGamepadState::default(), false);
    }
    match rt.phase {
        ReplayPhase::Replaying => (rt.active_pad, true),
        _ => (PcGamepadState::default(), false),
    }
}

fn inject_single_event(rec: &InputTraceRecord, active_pad: &mut PcGamepadState) -> (u64, u64) {
    let qpc = query_qpc();
    match rec.kind {
        KIND_KEY_WND => {
            let vk = rec.aux_u16 as usize;
            let scan_code = (rec.aux_u32 & 0xFFFF) as u16;
            let lparam_lo = u32::from_le_bytes([rec.data[0], rec.data[1], rec.data[2], rec.data[3]]);
            let msg_id = u32::from_le_bytes([rec.data[4], rec.data[5], rec.data[6], rec.data[7]]);
            let pressed = (rec.sub_flags & 1) != 0;
            let is_e0 = (rec.sub_flags & 2) != 0;
            let is_repeat = (rec.sub_flags & 8) != 0;
            let is_sys = (rec.sub_flags & 16) != 0;
            let msg = if msg_id != 0 {
                msg_id
            } else if is_sys {
                if pressed { 0x0104 } else { 0x0105 }
            } else if pressed {
                0x0100
            } else {
                0x0101
            };
            let lparam = if lparam_lo != 0 {
                lparam_lo as isize
            } else {
                (((scan_code as usize) & 0xFF) << 16
                    | if is_e0 { 1usize << 24 } else { 0 }
                    | if is_repeat { 1usize << 30 } else { 0 }) as isize
            };
            crate::pc_kbm::replay_inject_key_wnd(msg, vk, lparam, qpc);
            (1, 0)
        }
        KIND_KEY_RAW => {
            let vk = rec.aux_u16;
            let make_code = (rec.aux_u32 & 0xFFFF) as u16;
            let raw_flags = ((rec.aux_u32 >> 16) & 0xFFFF) as u16;
            crate::pc_kbm::replay_inject_key_raw(make_code, raw_flags, vk, qpc);
            (1, 0)
        }
        KIND_MOUSE_RAW => {
            let dx = i32::from_le_bytes([rec.data[0], rec.data[1], rec.data[2], rec.data[3]]);
            let dy = i32::from_le_bytes([rec.data[4], rec.data[5], rec.data[6], rec.data[7]]);
            let wheel = i16::from_le_bytes([rec.data[8], rec.data[9]]);
            let hwheel = i16::from_le_bytes([rec.data[10], rec.data[11]]);
            let us_flags = u16::from_le_bytes([rec.data[12], rec.data[13]]);
            let button_flags = rec.aux_u16;
            let button_data = if wheel != 0 {
                wheel as u16
            } else if hwheel != 0 {
                hwheel as u16
            } else {
                0
            };
            crate::pc_kbm::replay_inject_mouse_raw(
                us_flags,
                button_flags,
                button_data,
                dx,
                dy,
                qpc,
            );
            (1, 0)
        }
        KIND_MOUSE_MAP_POS => {
            let norm_x = f32::from_le_bytes([rec.data[0], rec.data[1], rec.data[2], rec.data[3]]);
            let norm_y = f32::from_le_bytes([rec.data[4], rec.data[5], rec.data[6], rec.data[7]]);
            let cx = i32::from_le_bytes([rec.data[8], rec.data[9], rec.data[10], rec.data[11]]);
            let cy = i32::from_le_bytes([rec.data[12], rec.data[13], rec.data[14], rec.data[15]]);
            crate::pc_kbm::replay_inject_mouse_map_pos(norm_x, norm_y, cx, cy);
            (1, 0)
        }
        KIND_PAD_STATE => {
            *active_pad = decode_pad_record(rec);
            (0, 1)
        }
        KIND_FOCUS_DEVICE => {
            let dev_lo = u64::from_le_bytes(rec.data[0..8].try_into().unwrap()) as usize;
            match rec.sub_flags {
                FOCUS_SUB_LOST => crate::pc_kbm::replay_inject_focus_lost(),
                FOCUS_SUB_GAINED => crate::pc_kbm::replay_inject_focus_gained(),
                FOCUS_SUB_DEVICE_REMOVED => crate::pc_kbm::replay_inject_device_removed(dev_lo),
                _ => {}
            }
            (1, 0)
        }
        _ => (0, 0),
    }
}

fn sample_live_trajectory(
    base: usize,
    snap: &WorldSnapshot,
    start_game_time_ms: u32,
) -> LiveTrajectorySample {
    let (gf, g_ms, g_dt, ts, pflags, autosave_dis) = if base != 0 {
        unsafe {
            let gf = std::ptr::read_volatile((base + RVA_GAME_TIMER_FRAME) as *const u32);
            let gm = std::ptr::read_volatile((base + RVA_GAME_TIMER_MS) as *const u32);
            let _sm = std::ptr::read_volatile((base + RVA_SYS_TIMER_MS) as *const u32);
            let dt = std::ptr::read_volatile((base + RVA_GAME_TIMER_DT) as *const f32);
            let ts = std::ptr::read_volatile((base + RVA_TIME_SCALE) as *const f32);
            let pu = std::ptr::read_volatile((base + RVA_PAUSE_USER_FLAG) as *const u8) & 1;
            let ps = std::ptr::read_volatile((base + RVA_PAUSE_SYS_FLAG) as *const u8) & 1;
            let ad = std::ptr::read_volatile((base + RVA_AUTOSAVE_DISABLED_BYTE) as *const u8) != 0;
            (gf, gm, dt, ts, pu | (ps << 1), ad)
        }
    } else {
        (0, 0, 1.0 / 60.0, 1.0, 0, false)
    };
    let (in_vehicle, veh_type, scripted_scene_id, cutscene_skip) = if base != 0 {
        unsafe { crate::pc_kbm::probe_vehicle_and_script_state(base) }
    } else {
        (false, -1, 0, false)
    };
    let cutscene_active = cutscene_skip || (snap.gp_cam_active == 0 && snap.switch_active == 0);
    let mode = if g_dt <= 1e-5 || (pflags != 0 && snap.clock_paused != 0) {
        "PAUSE_MENU"
    } else if cutscene_active {
        "CUTSCENE"
    } else {
        "3D_WORLD"
    };
    let active_w = if snap.weather_interp > 0.5 && snap.weather_next >= 0 {
        snap.weather_next
    } else if snap.weather_prev >= 0 {
        snap.weather_prev
    } else {
        snap.weather_next
    };
    LiveTrajectorySample {
        replay_native_frame: native_present_frame(),
        replay_rage_game_frame: gf,
        anim_sim_elapsed_ms: g_ms.wrapping_sub(start_game_time_ms),
        game_dt_sec: g_dt,
        time_scale: ts,
        pause_flags: pflags,
        mode: mode.to_string(),
        ped_pos: [snap.ped_x, snap.ped_y, snap.ped_z],
        ped_heading_deg: snap.ped_heading_deg,
        cam_pos: [snap.cam_x, snap.cam_y, snap.cam_z],
        cam_heading_deg: snap.cam_heading_deg,
        cam_pitch_deg: snap.cam_pitch_deg,
        cam_fov_deg: snap.cam_fov_deg,
        clock_hms: [snap.clock_h % 24, snap.clock_m % 60, snap.clock_s % 60],
        weather_idx: active_w,
        in_vehicle,
        veh_type,
        autosave_disabled: autosave_dis,
        scripted_scene_id,
        cutscene_active,
    }
}

fn finalize_and_write_report(rt: &mut ReplayRuntime) -> u32 {
    if rt.report_written {
        return 0;
    }
    rt.report_written = true;
    NEXT_DT_BITS.store(0, Ordering::Release);
    if let Some(ref mut w) = rt.traj_writer {
        let _ = w.flush();
    }

    let packed = NATIVE_FLUSH_STATS.load(Ordering::Acquire);
    let video_ok = (packed & 1) != 0;
    let start_png_ok = (packed & 2) != 0;
    let mark_png_ok = (packed & 4) != 0;
    let diverge_png_ok = (packed & 8) != 0;
    let extra_png_count = ((packed >> 16) & 0xFFFF) as u32;

    let placement_ok = rt.placement.as_ref().is_some_and(|p| p.aligned);
    let (verdict, cmp_summary) = if let Some(ref cmp) = rt.comparator {
        (
            cmp.verdict(placement_ok).to_string(),
            (
                cmp.compared_steps,
                cmp.max_ped_pos_err_m,
                cmp.rms_ped_pos_err_m(),
                cmp.end_ped_pos_err_m,
                cmp.max_ped_heading_err_deg,
                cmp.max_cam_heading_err_deg,
                cmp.max_cam_pitch_err_deg,
                cmp.max_clock_err_sec,
                cmp.recorded_dt_sum_sec,
                cmp.replay_dt_sum_sec,
                cmp.first_divergence.clone(),
            ),
        )
    } else {
        (
            "placement_failed".to_string(),
            (0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0, 0.0, 0.0, None),
        )
    };

    let artifacts = ReplayArtifacts {
        trajectory_tsv: Some("replay_trajectory.tsv".to_string()),
        video_mp4: video_ok.then(|| "replay.mp4".to_string()),
        frame_start_png: start_png_ok.then(|| "frame_start.png".to_string()),
        frame_mark_png: mark_png_ok.then(|| "frame_mark.png".to_string()),
        frame_diverge_png: diverge_png_ok.then(|| "frame_diverge.png".to_string()),
        extra_png_count,
    };

    let rep = ReplayReport {
        verdict: verdict.clone(),
        error_detail: None,
        mark_dir: rt.cfg.mark_dir.display().to_string(),
        out_dir: rt.cfg.out_dir.display().to_string(),
        slot_used: rt.bundle.chosen_slot_label.clone(),
        save_semantic_scope: rt.bundle.save.save_semantic_scope.clone(),
        autosave_disabled: rt.bundle.save.autosave_disabled,
        dt_mode: rt.cfg.dt_mode.as_str().to_string(),
        network_offline_enforced: true,
        build_check: Some(rt.build_check.clone()),
        placement: rt.placement.clone(),
        tolerances: ReplayTolerances::default(),
        total_steps: rt.steps.len(),
        completed_steps: rt.step_cursor,
        compared_steps: cmp_summary.0,
        max_ped_pos_err_m: cmp_summary.1,
        rms_ped_pos_err_m: cmp_summary.2,
        end_ped_pos_err_m: cmp_summary.3,
        max_ped_heading_err_deg: cmp_summary.4,
        max_cam_heading_err_deg: cmp_summary.5,
        max_cam_pitch_err_deg: cmp_summary.6,
        max_clock_err_sec: cmp_summary.7,
        recorded_dt_sum_sec: cmp_summary.8,
        replay_dt_sum_sec: cmp_summary.9,
        events_injected_total: rt.events_injected_total,
        events_kbm: rt.events_kbm,
        events_pad: rt.events_pad,
        first_divergence: cmp_summary.10.clone(),
        artifacts,
        missing: rt.missing.clone(),
    };
    let report_path = rt.cfg.out_dir.join("replay_report.json");
    let json = serialize_replay_report_json(&rep);
    let _ = std::fs::write(&report_path, json);

    // Clean up temporary isolated save staging directory
    if let Some(staged) = STAGED_SAVE_DIR.get() {
        let _ = std::fs::remove_dir_all(staged);
    }

    pc_log!(
        "[F9_REPLAY_DONE] verdict={verdict} steps={}/{} compared={} max_pos_err={:.3}m rms={:.3}m end_err={:.3}m max_cam_h={:.2}deg events={} (kbm={},pad={}) first_diverge={:?} report={}",
        rt.step_cursor,
        rt.steps.len(),
        cmp_summary.0,
        cmp_summary.1,
        cmp_summary.2,
        cmp_summary.3,
        cmp_summary.5,
        rt.events_injected_total,
        rt.events_kbm,
        rt.events_pad,
        cmp_summary.10.as_ref().map(|d| (&d.step_idx, &d.metric, &d.delta, &d.probable_cause)),
        report_path.display(),
    );

    if verdict == "reproduced" { 0 } else { 2 }
}

/// Main-thread driver invoked once per RAGE `CGameSkeleton::Update(2)` tick from
/// `diag_teleport::on_main_update_poll` when `--replay` / `GTA6_REPLAY` is active.
pub fn on_main_thread_tick(base: usize, snap: &WorldSnapshot, t_anc: f64, gp: &mut PcGamepadState) {
    if REPLAY_STATE.load(Ordering::Relaxed) != STATE_ON {
        return;
    }
    let Some(mtx) = RUNTIME.get() else {
        return;
    };
    let mut exit_code_opt: Option<u32> = None;
    {
        let mut rt = mtx.lock();
        match rt.phase {
            ReplayPhase::WaitWorldReady => {
                *gp = PcGamepadState::default();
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
                let save = rt.bundle.save.clone();
                unsafe {
                    crate::diag_teleport::apply_exact_clock_and_weather(
                        base,
                        save.save_clock_hms,
                        true,
                        save.save_weather_idx,
                        save.save_weather_prev,
                        save.save_weather_next,
                        save.save_weather_interp,
                    );
                }
                // `CWarpManager::SetWarp` with `snap=0` places `CPed.z = warp_z + 1.027`
                let warp_z = save.save_ped_pos[2] - WARP_FLOOR_TO_PED_Z_OFFSET;
                let ok = unsafe {
                    crate::diag_teleport::issue_raw_warp(
                        base,
                        save.save_ped_pos[0],
                        save.save_ped_pos[1],
                        warp_z,
                        save.save_ped_heading_deg,
                        0,
                    )
                };
                rt.issue_attempts += 1;
                if ok {
                    let (_, r0, b0) = pc_storage::streaming_counters();
                    let now = Instant::now();
                    rt.warp_issued_at = Some(now);
                    rt.last_ds_sample = Some((now, r0, b0));
                    rt.frames_since_issue = 0;
                    rt.phase = ReplayPhase::WaitEngineWarpDone;
                    pc_log!(
                        "[F9_REPLAY_WARP] issued placement warp to ({:.3},{:.3},{:.3}) floor_z={:.3} ped_h={:.2} cam=({:.2},{:.2})",
                        save.save_ped_pos[0],
                        save.save_ped_pos[1],
                        save.save_ped_pos[2],
                        warp_z,
                        save.save_ped_heading_deg,
                        save.save_cam_heading_deg,
                        save.save_cam_pitch_deg,
                    );
                } else if rt.issue_attempts >= 120 {
                    pc_log!("[F9_REPLAY_ERROR] CWarpManager::SetWarp rejected 120 times");
                    rt.phase = ReplayPhase::Completed;
                    let rc = finalize_and_write_report(&mut rt);
                    if !rt.cfg.no_exit {
                        exit_code_opt = Some(rc);
                    }
                }
            }
            ReplayPhase::WaitEngineWarpDone => {
                *gp = PcGamepadState::default();
                rt.frames_since_issue += 1;
                let save = rt.bundle.save.clone();
                unsafe {
                    crate::diag_teleport::apply_exact_clock_and_weather(
                        base,
                        save.save_clock_hms,
                        true,
                        save.save_weather_idx,
                        save.save_weather_prev,
                        save.save_weather_next,
                        save.save_weather_interp,
                    );
                }
                if rt.frames_since_issue >= 4 && snap.warp_state == 0 && snap.load_scene_active == 0
                {
                    unsafe {
                        crate::diag_teleport::apply_camera_angles_public(
                            base,
                            save.save_cam_heading_deg,
                            save.save_cam_pitch_deg,
                        );
                    }
                    let (_, r0, b0) = pc_storage::streaming_counters();
                    let now = Instant::now();
                    rt.warp_done_at = Some(now);
                    rt.last_ds_sample = Some((now, r0, b0));
                    rt.quiet_streak = 0;
                    rt.phase = ReplayPhase::WaitStreamingSettle;
                    pc_log!(
                        "[F9_REPLAY_WARP] placement done ped=({:.3},{:.3},{:.3},h={:.2}) — waiting for DirectStorage settle",
                        snap.ped_x,
                        snap.ped_y,
                        snap.ped_z,
                        snap.ped_heading_deg,
                    );
                }
            }
            ReplayPhase::WaitStreamingSettle => {
                *gp = PcGamepadState::default();
                let save = rt.bundle.save.clone();
                unsafe {
                    crate::diag_teleport::apply_exact_clock_and_weather(
                        base,
                        save.save_clock_hms,
                        true,
                        save.save_weather_idx,
                        save.save_weather_prev,
                        save.save_weather_next,
                        save.save_weather_interp,
                    );
                    crate::diag_teleport::apply_camera_angles_public(
                        base,
                        save.save_cam_heading_deg,
                        save.save_cam_pitch_deg,
                    );
                }
                if snap.warp_state != 0 || snap.load_scene_active != 0 {
                    rt.quiet_streak = 0;
                    return;
                }
                let post_warp_s = rt.warp_done_at.map_or(0.0, |t0| t0.elapsed().as_secs_f64());
                let Some((prev_t, prev_reqs, prev_bytes)) = rt.last_ds_sample else {
                    return;
                };
                let dt = prev_t.elapsed().as_secs_f64();
                if dt < SETTLE_POLL_SEC {
                    return;
                }
                let (ds_inf, cur_reqs, cur_bytes) = pc_storage::streaming_counters();
                rt.last_ds_sample = Some((Instant::now(), cur_reqs, cur_bytes));
                let reqs_s = (cur_reqs.saturating_sub(prev_reqs) as f64) / dt;
                let mib_s = (cur_bytes.saturating_sub(prev_bytes) as f64) / (1024.0 * 1024.0 * dt);
                if post_warp_s >= SETTLE_MIN_POST_WARP_SEC
                    && ds_inf <= SETTLE_MAX_INFLIGHT
                    && reqs_s <= SETTLE_MAX_REQS_PER_SEC
                    && mib_s <= SETTLE_MAX_MIB_PER_SEC
                {
                    rt.quiet_streak += 1;
                } else {
                    rt.quiet_streak = 0;
                }
                if rt.quiet_streak >= SETTLE_QUIET_STREAK_NEEDED
                    || post_warp_s >= SETTLE_SAFETY_MAX_WAIT_SEC
                {
                    // Final exact state snap right before Step 0: unpause CClock + restore 3 global mthRandom seeds!
                    unsafe {
                        crate::diag_teleport::apply_exact_clock_and_weather(
                            base,
                            save.save_clock_hms,
                            false, // unpause world clock so time progresses during replay
                            save.save_weather_idx,
                            save.save_weather_prev,
                            save.save_weather_next,
                            save.save_weather_interp,
                        );
                        crate::diag_teleport::apply_camera_angles_public(
                            base,
                            save.save_cam_heading_deg,
                            save.save_cam_pitch_deg,
                        );
                        if let Some(ref seeds) = rt.bundle.rng_at_save {
                            restore_rng_seeds(base, seeds);
                        }
                    }
                    let start_ms =
                        unsafe { std::ptr::read_volatile((base + RVA_GAME_TIMER_MS) as *const u32) };
                    rt.start_game_time_ms = start_ms;

                    let live0 = sample_live_trajectory(base, snap, start_ms);
                    let tol = ReplayTolerances::default();
                    let align = evaluate_placement_alignment(&rt.bundle.save, &live0, &tol);
                    if align.vehicle_missing
                        && !rt
                            .missing
                            .iter()
                            .any(|m| m == "vehicle_not_restored_after_safehouse_spawn")
                    {
                        rt.missing
                            .push("vehicle_not_restored_after_safehouse_spawn".to_string());
                    }
                    pc_log!(
                        "[F9_REPLAY_SETTLED] aligned={} pos_err={:.3}m ped_h_err={:.2}deg cam_h_err={:.2}deg cam_p_err={:.2}deg clk_err={}s weather_match={} veh_missing={} -> starting {} steps",
                        align.aligned,
                        align.ped_pos_err_m,
                        align.ped_heading_err_deg,
                        align.cam_heading_err_deg,
                        align.cam_pitch_err_deg,
                        align.clock_err_sec,
                        align.weather_match,
                        align.vehicle_missing,
                        rt.steps.len(),
                    );
                    rt.comparator = Some(TrajectoryComparator::new(
                        tol,
                        rt.bundle.save.save_semantic_scope.clone(),
                        rt.bundle.save.autosave_disabled,
                        align.ped_pos_err_m,
                        align.vehicle_missing,
                    ));
                    rt.placement = Some(align);
                    crate::pc_kbm::replay_reset_collector_focus_gained();
                    rt.pending_png_tags.push_back("frame_start.png".to_string());
                    rt.step_cursor = 0;
                    rt.last_replay_gf = None;
                    rt.phase = ReplayPhase::Replaying;
                }
            }
            ReplayPhase::Replaying => {
                let cur_gf =
                    unsafe { std::ptr::read_volatile((base + RVA_GAME_TIMER_FRAME) as *const u32) };
                if rt.last_replay_gf == Some(cur_gf) {
                    *gp = rt.active_pad;
                    return;
                }
                rt.last_replay_gf = Some(cur_gf);

                if rt.step_cursor >= rt.steps.len() {
                    // Finished all recorded steps!
                    NEXT_DT_BITS.store(0, Ordering::Release);
                    rt.active_pad = PcGamepadState::default();
                    *gp = PcGamepadState::default();
                    crate::pc_kbm::replay_inject_focus_lost();
                    rt.pending_png_tags.push_back("frame_mark.png".to_string());
                    rt.flush_video_requested = true;
                    rt.flush_started_at = Some(Instant::now());
                    rt.phase = ReplayPhase::WaitingNativeFlush;
                    return;
                }

                let step = rt.steps[rt.step_cursor].clone();
                // 1. Sample live state & compare against recorded reference BEFORE advancing inputs for next frame
                let live = sample_live_trajectory(base, snap, rt.start_game_time_ms);
                let mut newly_diverged = false;
                if let Some(ref mut cmp) = rt.comparator {
                    if let Some(ev) = cmp.push_step(&step, &live) {
                        newly_diverged = true;
                        pc_log!(
                            "[F9_REPLAY_DIVERGE] step={} rec_nf={} rep_nf={} metric={} delta={} cause={}",
                            ev.step_idx,
                            ev.recorded_native_frame,
                            ev.replay_native_frame,
                            ev.metric,
                            ev.delta,
                            ev.probable_cause,
                        );
                    }
                }
                if newly_diverged {
                    rt.pending_png_tags.push_back("frame_diverge.png".to_string());
                } else if rt.cfg.dump_png_every > 0
                    && (step.step_idx as u32) % rt.cfg.dump_png_every == 0
                    && step.step_idx > 0
                {
                    rt.pending_png_tags
                        .push_back(format!("frame_{:06}.png", step.step_idx));
                }

                // Write trajectory row
                if let Some(ref mut w) = rt.traj_writer {
                    let (rpx, rpy, rpz, perr, cherr) = match &step.tel_ref {
                        Some(t) => (
                            t.ped_pos[0],
                            t.ped_pos[1],
                            t.ped_pos[2],
                            pos_dist_m(t.ped_pos, live.ped_pos),
                            angle_diff_deg(t.cam_h, live.cam_heading_deg),
                        ),
                        None => (0.0, 0.0, 0.0, -1.0, -1.0),
                    };
                    let _ = writeln!(
                        w,
                        "{}\t{}\t{}\t{}\t{}\t{}\t{:.6}\t{}\t{:.3}\t{:.3}\t{:.3}\t{:.2}\t{:.2}\t{:.2}\t{:02}:{:02}:{:02}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.3}\t{:.3}\t{:.3}\t{:.4}\t{:.2}",
                        step.step_idx,
                        step.recorded_native_frame,
                        step.recorded_rage_game_frame,
                        live.replay_native_frame,
                        live.replay_rage_game_frame,
                        live.anim_sim_elapsed_ms,
                        live.game_dt_sec,
                        live.mode,
                        live.ped_pos[0],
                        live.ped_pos[1],
                        live.ped_pos[2],
                        live.ped_heading_deg,
                        live.cam_heading_deg,
                        live.cam_pitch_deg,
                        live.clock_hms[0],
                        live.clock_hms[1],
                        live.clock_hms[2],
                        live.weather_idx,
                        u8::from(live.in_vehicle),
                        live.veh_type,
                        u8::from(live.autosave_disabled),
                        live.scripted_scene_id,
                        u8::from(live.cutscene_active),
                        rpx,
                        rpy,
                        rpz,
                        perr,
                        cherr,
                    );
                }

                // 2. Inject all recorded input events belonging to this step
                for ev in &step.events {
                    let (kbm_n, pad_n) = inject_single_event(ev, &mut rt.active_pad);
                    rt.events_kbm += kbm_n;
                    rt.events_pad += pad_n;
                    rt.events_injected_total += kbm_n + pad_n;
                }
                *gp = rt.active_pad;

                // 3. Publish next step's desired `dt` for `gta6_native_diag_main_sync` -> `fwTimer::Update`
                if let Some(dt_f32) = effective_step_dt(rt.cfg.dt_mode, step.recorded_dt_sec) {
                    NEXT_DT_BITS.store(dt_f32.to_bits(), Ordering::Release);
                } else {
                    NEXT_DT_BITS.store(0, Ordering::Release);
                }

                rt.step_cursor += 1;
            }
            ReplayPhase::WaitingNativeFlush => {
                *gp = PcGamepadState::default();
                let waited = rt
                    .flush_started_at
                    .map_or(0.0, |t0| t0.elapsed().as_secs_f64());
                if NATIVE_FLUSH_DONE.load(Ordering::Acquire) || waited >= 6.0 {
                    rt.phase = ReplayPhase::Completed;
                    let rc = finalize_and_write_report(&mut rt);
                    if !rt.cfg.no_exit {
                        exit_code_opt = Some(rc);
                    }
                }
            }
            ReplayPhase::Completed => {
                *gp = PcGamepadState::default();
            }
        }
    }

    if let Some(rc) = exit_code_opt {
        std::thread::sleep(Duration::from_millis(120));
        unsafe { TerminateProcess(GetCurrentProcess(), rc) };
    }
}

// =============================================================================
// Cross-DLL C-ABI Exports (Consumed by `snap_native.dll`)
// =============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn gta6_pc_f9_replay_active() -> u32 {
    u32::from(is_active())
}

/// Returns the next replay step's desired `dt_sec` (`> 0.0`) when `Replaying` in
/// `recorded`/`fixed60`/`fixed30` mode, or `0.0` when inactive / `wall` mode.
#[unsafe(no_mangle)]
pub extern "C" fn gta6_pc_f9_replay_poll_dt_f32() -> f32 {
    current_injected_dt_sec().unwrap_or(0.0)
}

/// Polled once per Present frame by `snap_native::user_mark` when replay is active.
/// Writes `<replay_out>` directory and any queued PNG filename tag, returning `NATIVE_CMD_*` bits.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_f9_replay_poll_native_cmd(
    out_dir_buf: *mut u8,
    out_dir_cap: usize,
    out_dir_len: *mut usize,
    out_png_tag_buf: *mut u8,
    out_png_tag_cap: usize,
    out_png_tag_len: *mut usize,
) -> u32 {
    if !out_dir_len.is_null() {
        unsafe { *out_dir_len = 0 };
    }
    if !out_png_tag_len.is_null() {
        unsafe { *out_png_tag_len = 0 };
    }
    if REPLAY_STATE.load(Ordering::Relaxed) != STATE_ON {
        return 0;
    }
    let Some(mtx) = RUNTIME.get() else {
        return 0;
    };
    let mut rt = mtx.lock();
    let mut flags = NATIVE_CMD_ACTIVE;

    let dir_str = rt.cfg.out_dir.to_string_lossy();
    let dir_b = dir_str.as_bytes();
    if !out_dir_buf.is_null() && out_dir_cap >= dir_b.len() {
        unsafe { std::ptr::copy_nonoverlapping(dir_b.as_ptr(), out_dir_buf, dir_b.len()) };
        if !out_dir_len.is_null() {
            unsafe { *out_dir_len = dir_b.len() };
        }
    }

    if rt.phase == ReplayPhase::Replaying {
        flags |= NATIVE_CMD_ENCODE_VIDEO;
    }
    if let Some(tag) = rt.pending_png_tags.pop_front() {
        let tb = tag.as_bytes();
        if !out_png_tag_buf.is_null() && out_png_tag_cap >= tb.len() {
            unsafe { std::ptr::copy_nonoverlapping(tb.as_ptr(), out_png_tag_buf, tb.len()) };
            if !out_png_tag_len.is_null() {
                unsafe { *out_png_tag_len = tb.len() };
            }
            flags |= NATIVE_CMD_CAPTURE_PNG;
        }
    }
    if rt.flush_video_requested && rt.pending_png_tags.is_empty() {
        rt.flush_video_requested = false;
        flags |= NATIVE_CMD_FLUSH_VIDEO;
    }
    flags
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_pc_f9_replay_notify_native_flushed(
    video_ok: u32,
    start_png_ok: u32,
    mark_png_ok: u32,
    diverge_png_ok: u32,
    extra_png_count: u32,
) {
    let packed = (u64::from(video_ok != 0))
        | (u64::from(start_png_ok != 0) << 1)
        | (u64::from(mark_png_ok != 0) << 2)
        | (u64::from(diverge_png_ok != 0) << 3)
        | ((u64::from(extra_png_count & 0xFFFF)) << 16);
    NATIVE_FLUSH_STATS.store(packed, Ordering::Release);
    NATIVE_FLUSH_DONE.store(true, Ordering::Release);
}

// =============================================================================
// Offline Unit Tests (Zero GPU, Zero Game Process)
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diag_f9_repro::{encode_input_trace_bin, InputTraceHeader, InputTraceRecord};
    use crate::pc_kbm::KbmCollector;

    fn make_valid_save_pair(payload_byte: u8) -> (Vec<u8>, Vec<u8>) {
        let mut sav = vec![payload_byte; 512];
        sav[0..4].copy_from_slice(b"ASAV");
        let mut hdr = vec![0u8; 296];
        hdr[0..4].copy_from_slice(&6u32.to_le_bytes());
        hdr[4..8].copy_from_slice(&(sav.len() as u32).to_le_bytes());
        (sav, hdr)
    }

    fn make_synthetic_bundle(
        dir: &Path,
        exe_b3: &str,
        rpf9_sha: &str,
        rt_sha: &str,
        scope: &str,
        autosave_disabled: bool,
    ) {
        let save_dir = dir.join("save");
        std::fs::create_dir_all(&save_dir).unwrap();
        let (sav, hdr) = make_valid_save_pair(0x5A);
        let sav_b3 = blake3::hash(&sav).to_hex().to_string();
        let hdr_b3 = blake3::hash(&hdr).to_hex().to_string();
        std::fs::write(save_dir.join("slot.sav"), &sav).unwrap();
        std::fs::write(save_dir.join("slot.hdr"), &hdr).unwrap();

        // Build input trace with all 6 record kinds
        let mut pad_data = [0u8; 16];
        pad_data[2..4].copy_from_slice(&(29490i16).to_le_bytes()); // ly ~= 0.90
        pad_data[4..6].copy_from_slice(&(11468i16).to_le_bytes()); // rx ~= 0.35
        pad_data[8..10].copy_from_slice(&32768u16.to_le_bytes()); // lt ~= 0.50
        let mut mouse_data = [0u8; 16];
        mouse_data[0..4].copy_from_slice(&42i32.to_le_bytes()); // dx=42
        mouse_data[4..8].copy_from_slice(&(-12i32).to_le_bytes()); // dy=-12
        mouse_data[8..10].copy_from_slice(&120i16.to_le_bytes()); // wheel=+120
        let mut map_data = [0u8; 16];
        map_data[0..4].copy_from_slice(&0.5f32.to_le_bytes());
        map_data[4..8].copy_from_slice(&0.25f32.to_le_bytes());
        map_data[8..12].copy_from_slice(&640i32.to_le_bytes());
        map_data[12..16].copy_from_slice(&360i32.to_le_bytes());
        let mut wnd_data = [0u8; 16];
        wnd_data[0..4].copy_from_slice(&(0x0011_0001u32).to_le_bytes()); // scan 0x11 ('W')
        wnd_data[4..8].copy_from_slice(&(0x0100u32).to_le_bytes()); // WM_KEYDOWN

        let recs = vec![
            InputTraceRecord {
                qpc_raw: 1_000_000,
                native_frame: 100,
                rage_game_frame: 500,
                rage_sys_frame: 500,
                kind: KIND_KEY_WND,
                sub_flags: 1,
                aux_u16: b'W' as u16,
                aux_u32: 0x11,
                data: wnd_data,
            },
            InputTraceRecord {
                qpc_raw: 1_016_667,
                native_frame: 101,
                rage_game_frame: 501,
                rage_sys_frame: 501,
                kind: KIND_KEY_RAW,
                sub_flags: 1,
                aux_u16: 0xA0, // LSHIFT
                aux_u32: 0x2A,
                data: [0; 16],
            },
            InputTraceRecord {
                qpc_raw: 1_033_333,
                native_frame: 102,
                rage_game_frame: 502,
                rage_sys_frame: 502,
                kind: KIND_MOUSE_RAW,
                sub_flags: 0,
                aux_u16: 0x0401, // LMB down + wheel
                aux_u32: 0,
                data: mouse_data,
            },
            InputTraceRecord {
                qpc_raw: 1_050_000,
                native_frame: 103,
                rage_game_frame: 503,
                rage_sys_frame: 503,
                kind: KIND_MOUSE_MAP_POS,
                sub_flags: 0,
                aux_u16: 0,
                aux_u32: 0,
                data: map_data,
            },
            InputTraceRecord {
                qpc_raw: 1_066_667,
                native_frame: 104,
                rage_game_frame: 504,
                rage_sys_frame: 504,
                kind: KIND_PAD_STATE,
                sub_flags: 1,
                aux_u16: 0,
                aux_u32: 0x4, // A
                data: pad_data,
            },
            InputTraceRecord {
                qpc_raw: 1_083_333,
                native_frame: 105,
                rage_game_frame: 505,
                rage_sys_frame: 505,
                kind: KIND_FOCUS_DEVICE,
                sub_flags: FOCUS_SUB_LOST,
                aux_u16: 0,
                aux_u32: 0,
                data: [0; 16],
            },
        ];
        let trace_hdr = InputTraceHeader {
            version: G6IT_VERSION,
            header_size: G6IT_HEADER_SIZE as u16,
            record_size: G6IT_RECORD_SIZE as u16,
            flags: 0x6,
            record_count: recs.len() as u32,
            qpc_freq_hz: 10_000_000,
            window_start_qpc: 1_000_000,
            mark_qpc: 1_100_000,
            start_native_frame: 100,
            mark_native_frame: 106,
            start_rage_game_frame: 500,
            mark_rage_game_frame: 505,
        };
        let trace_bin = encode_input_trace_bin(&trace_hdr, &recs);
        let trace_b3 = blake3::hash(&trace_bin).to_hex().to_string();
        std::fs::write(dir.join("input_trace.bin"), &trace_bin).unwrap();

        // Include a duplicate rage_game_frame (501 appears on nf 101 & 1010) to test dedup!
        let rj = format!(
            r#"{{
  "schema_version": 1,
  "mark_index": 7,
  "created_unix_sec": 1798450000,
  "mode": "3D_WORLD",
  "qpc_freq_hz": 10000000,
  "build": {{
    "version": "0.1.3",
    "exe_name": "snap.exe",
    "exe_size": 1234,
    "exe_blake3": "{exe_b3}",
    "native_dll_size": 5000,
    "platform_dll_size": 4000,
    "rpf9_manifest_sha256": "{rpf9_sha}",
    "rt_geom_manifest_sha256": "{rt_sha}"
  }},
  "window": {{
    "start_native_frame": 100,
    "mark_native_frame": 105,
    "start_rage_game_frame": 500,
    "mark_rage_game_frame": 505,
    "start_qpc": 1000000,
    "mark_qpc": 1100000,
    "span_sec": 0.100
  }},
  "save": {{
    "status": "ok",
    "slot_role": "pre_window",
    "slot_sav_path": "save/slot.sav",
    "slot_sav_blake3": "{sav_b3}",
    "slot_hdr_path": "save/slot.hdr",
    "slot_hdr_blake3": "{hdr_b3}",
    "save_native_frame": 100,
    "save_rage_game_frame": 500,
    "save_rage_sys_frame": 500,
    "save_qpc": 1000000,
    "pre_window_sec": 16.0,
    "autosave_disabled": {autosave_disabled},
    "save_semantic_scope": "{scope}",
    "save_ped_pos": [10.0, 20.0, 5.0],
    "save_ped_heading_deg": 45.0,
    "save_cam_heading_deg": 45.0,
    "save_cam_pitch_deg": -5.0,
    "save_clock": "14:22:00",
    "save_weather_idx": 58
  }},
  "input_trace": {{
    "ok": true,
    "file": "input_trace.bin",
    "blake3": "{trace_b3}"
  }},
  "rng_seeds": {{
    "at_save": {{
      "mth_primary_0x06df5b88": "0x0123456789abcdef",
      "mth_secondary_0x0ab7ef38": "0xfedcba9876543210",
      "mth_ambient_0x0ab4e7c0": "0x0011223344556677"
    }},
    "at_mark": {{
      "mth_primary_0x06df5b88": "0x1111111111111111",
      "mth_secondary_0x0ab7ef38": "0x2222222222222222",
      "mth_ambient_0x0ab4e7c0": "0x3333333333333333"
    }}
  }},
  "settings": {{
    "display_resolution": [2560, 1440],
    "is_warp": false,
    "pc_settings_v2": {{"schema_version": 2, "display": {{"width": 2560, "height": 1440}}}},
    "kbm_config": {{"schema_version": 1, "sens_walk": 1.25}}
  }},
  "dt_frames": [
    [100,500,500,1000000,16.6,0.0166,0.0166,0.0166,1.0,0],
    [101,501,501,1016667,16.7,0.0167,0.0167,0.0167,1.0,0],
    [1010,501,501,1020000,3.3,0.0167,0.0167,0.0167,1.0,0],
    [102,502,502,1033333,16.6,0.0166,0.0166,0.0166,1.0,0],
    [103,503,503,1050000,16.8,0.0168,0.0168,0.0168,1.0,0],
    [104,504,504,1066667,16.5,0.0165,0.0165,0.0165,1.0,0],
    [105,505,505,1083333,16.9,0.0169,0.0169,0.0169,1.0,0]
  ],
  "missing": ["thread_local_mth_random_and_crt_rand"]
}}"#
        );
        std::fs::write(dir.join("replay.json"), rj).unwrap();

        let mut tel = String::from(
            "frame\twf\tqpc_raw\tt_sec\tt_anc\tframe_ms\tmode\tped_x\tped_y\tped_z\tped_h\tcam_x\tcam_y\tcam_z\tcam_h\tcam_p\tcam_fov\tclock\tweather\n",
        );
        for i in 0..6u64 {
            let x = 10.0 + i as f32 * 0.2;
            tel.push_str(&format!(
                "{}\t{}\t{}\t10.0\t5.0\t16.6\t3D_WORLD\t{:.3}\t20.000\t5.000\t45.00\t8.0\t18.0\t6.0\t45.00\t-5.00\t50.0\t14:22:00\t58\n",
                100 + i,
                1 + i,
                1_000_000 + i * 16_667,
                x,
            ));
        }
        std::fs::write(dir.join("telemetry_30s.tsv"), tel).unwrap();
    }

    #[test]
    fn cli_and_env_parsing_defaults_off_and_overrides() {
        assert!(parse_replay_args_with_env(Vec::<String>::new(), |_| None).is_none());

        let cfg = parse_replay_args_with_env(
            vec![
                "--replay".into(),
                "C:\\marks\\m1".into(),
                "--replay-dt=fixed60".into(),
                "--replay-slot".into(),
                "at_mark".into(),
                "--replay-allow-mismatch".into(),
                "--replay-no-exit".into(),
            ],
            |_| None,
        )
        .expect("should parse cli");
        assert_eq!(cfg.mark_dir, PathBuf::from("C:\\marks\\m1"));
        assert_eq!(cfg.out_dir, PathBuf::from("C:\\marks\\m1\\replay_out"));
        assert_eq!(cfg.dt_mode, ReplayDtMode::Fixed60);
        assert_eq!(cfg.slot_pref, ReplaySlotPref::AtMark);
        assert!(cfg.allow_mismatch);
        assert!(cfg.no_exit);

        let cfg_env = parse_replay_args_with_env(Vec::<String>::new(), |k| match k {
            "GTA6_REPLAY" => Some("D:\\bundle".into()),
            "GTA6_REPLAY_OUT" => Some("D:\\custom_out".into()),
            "GTA6_REPLAY_DT_MODE" => Some("fixed30".into()),
            _ => None,
        })
        .expect("should parse env");
        assert_eq!(cfg_env.mark_dir, PathBuf::from("D:\\bundle"));
        assert_eq!(cfg_env.out_dir, PathBuf::from("D:\\custom_out"));
        assert_eq!(cfg_env.dt_mode, ReplayDtMode::Fixed30);
        assert!(!cfg_env.allow_mismatch);
    }

    #[test]
    fn bundle_load_dedup_hash_gate_and_event_injection() {
        let tmp = std::env::temp_dir().join(format!("gta6_f9_replay_ut_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let bundle_dir = tmp.join("mark_007");
        let assets_dir = tmp.join("assets");
        std::fs::create_dir_all(&bundle_dir).unwrap();
        std::fs::create_dir_all(&assets_dir).unwrap();

        let fake_exe = tmp.join("snap.exe");
        std::fs::write(&fake_exe, b"FAKE_EXE_BYTES_FOR_UNIT_TEST").unwrap();
        let (_, exe_b3) = blake3_file_hex(&fake_exe).unwrap();

        std::fs::write(assets_dir.join("pc_rpf9_signatures.tsv"), b"rpf9_v1").unwrap();
        std::fs::write(assets_dir.join("pc_rt_geom_signatures.tsv"), b"rt_v1").unwrap();
        let rpf9_sha = sha256_bytes_hex(b"rpf9_v1");
        let rt_sha = sha256_bytes_hex(b"rt_v1");

        make_synthetic_bundle(&bundle_dir, &exe_b3, &rpf9_sha, &rt_sha, "full_freeroam", false);

        let bundle = load_f9_bundle(&bundle_dir, ReplaySlotPref::Auto).expect("load bundle");
        assert_eq!(bundle.mark_index, 7);
        assert_eq!(bundle.rng_at_save.unwrap().primary, 0x0123_4567_89ab_cdef);
        assert!(bundle.pc_settings_raw_json.as_deref().unwrap().contains("2560"));
        assert!(bundle.kbm_config_raw_json.as_deref().unwrap().contains("1.25"));

        // Verify build/asset hash gate passes on match and rejects on tampered assets
        let ok_chk = verify_build_and_assets(&bundle.build, Some(&fake_exe), &assets_dir, false);
        assert!(ok_chk.matched, "reasons={:?}", ok_chk.mismatch_reasons);

        std::fs::write(assets_dir.join("pc_rpf9_signatures.tsv"), b"rpf9_CHANGED").unwrap();
        let bad_chk = verify_build_and_assets(&bundle.build, Some(&fake_exe), &assets_dir, false);
        assert!(!bad_chk.matched);
        assert!(bad_chk.mismatch_reasons[0].contains("rpf9_manifest_sha256"));

        // Verify dedup: 7 raw dt_frames with duplicate gf=501 -> 6 unique logic steps (500..=505)
        let steps = build_replay_schedule(&bundle);
        assert_eq!(steps.len(), 6);
        assert_eq!(steps[0].recorded_rage_game_frame, 500);
        assert_eq!(steps[5].recorded_rage_game_frame, 505);
        assert_eq!(steps[0].events.len(), 1); // KEY_WND
        assert_eq!(steps[4].events.len(), 1); // PAD_STATE

        // Verify decoded pad record
        let pad = decode_pad_record(&steps[4].events[0]);
        assert_eq!(pad.buttons, 0x4);
        assert!((pad.left_thumb_y - 0.90).abs() < 0.002);
        assert!((pad.right_thumb_x - 0.35).abs() < 0.002);
        assert!((pad.left_trigger - 0.50).abs() < 0.002);

        // Verify KbmCollector accepts replayed WND key, RAW key, MOUSE_RAW, and FOCUS_LOST cleanly
        let mut col = KbmCollector::new();
        col.has_focus = true;
        assert!(col.push_wnd_key_message(0x0100, b'W' as usize, 0x0011_0001, 1000, None).is_some());
        assert!(col.kb_held[b'W' as usize]);
        col.push_mouse_packet(0xDEAD_7E57, 0, 0x0401, 120, 42, -12, 0, 0, 1010);
        assert_eq!(col.mouse_rel_dx, 42);
        assert_eq!(col.mouse_rel_dy, -12);
        assert_eq!(col.mouse_wheel, 120);
        col.on_focus_lost();
        assert!(!col.kb_held[b'W' as usize]);
        assert_eq!(col.mouse_rel_dx, 0);

        // Verify isolated save staging does not mutate source save
        let staged = stage_isolated_save_dir(
            &tmp,
            None,
            &bundle.chosen_sav_path,
            &bundle.chosen_hdr_path,
        )
        .expect("stage save");
        assert!(staged.join("SARC0000").join("Save Game Data").is_file());
        assert!(staged.join("SARC0000").join("Save Game Header").is_file());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn dt_qpc_math_and_trajectory_divergence_classification() {
        // Verify sm_LastQpc math reproduces desired_dt_sec within < 0.0001 ms
        let freq = 10_000_000.0f64;
        let qpc_to_sec = (1.0 / freq) as f32;
        let cur_qpc = 5_000_000_000u64;
        let want_dt = 0.016_667f32;
        let last_qpc = compute_forced_last_qpc(cur_qpc, want_dt, qpc_to_sec).unwrap();
        let computed_dt = ((cur_qpc - last_qpc) as f32) * qpc_to_sec;
        assert!((computed_dt - want_dt).abs() < 1e-6);

        let tol = ReplayTolerances::default();
        let make_step = |idx: usize, x: f32| ReplayStep {
            step_idx: idx,
            recorded_rage_game_frame: 500 + idx as u32,
            recorded_native_frame: 100 + idx as u64,
            recorded_dt_sec: 1.0 / 60.0,
            recorded_time_scale: 1.0,
            recorded_pause_flags: 0,
            events: Vec::new(),
            tel_ref: Some(RecordedTelRow {
                frame: 100 + idx as u64,
                qpc_raw: 1_000_000 + idx as u64 * 16_667,
                t_anc: 10.0,
                frame_ms: 16.667,
                mode: "3D_WORLD".into(),
                ped_pos: [x, 20.0, 5.0],
                ped_h: 45.0,
                cam_pos: [x - 2.0, 18.0, 6.0],
                cam_h: 45.0,
                cam_p: -5.0,
                cam_fov: 50.0,
                clock_hms: Some([14, 22, 0]),
                weather_idx: 58,
            }),
        };
        let make_live = |idx: usize, x: f32| LiveTrajectorySample {
            replay_native_frame: 2000 + idx as u64,
            replay_rage_game_frame: 900 + idx as u32,
            anim_sim_elapsed_ms: idx as u32 * 16,
            game_dt_sec: 1.0 / 60.0,
            time_scale: 1.0,
            pause_flags: 0,
            mode: "3D_WORLD".into(),
            ped_pos: [x, 20.0, 5.0],
            ped_heading_deg: 45.0,
            cam_pos: [x - 2.0, 18.0, 6.0],
            cam_heading_deg: 45.0,
            cam_pitch_deg: -5.0,
            cam_fov_deg: 50.0,
            clock_hms: [14, 22, 0],
            weather_idx: 58,
            in_vehicle: false,
            veh_type: -1,
            autosave_disabled: false,
            scripted_scene_id: 0,
            cutscene_active: false,
        };

        // Case A: Exact reproduction -> verdict="reproduced", 0 divergence
        let mut cmp_ok = TrajectoryComparator::new(tol, "full_freeroam".into(), false, 0.02, false);
        for i in 0..10 {
            let x = 10.0 + i as f32 * 0.1;
            assert!(cmp_ok.push_step(&make_step(i, x), &make_live(i, x + 0.05)).is_none());
        }
        assert_eq!(cmp_ok.verdict(true), "reproduced");
        assert!(cmp_ok.first_divergence.is_none());

        // Case B: Drift starting at step 4 (sustained >= 3 frames) -> exact first_divergence at step 4
        let mut cmp_div = TrajectoryComparator::new(tol, "full_freeroam".into(), false, 0.02, false);
        for i in 0..10 {
            let x = 10.0 + i as f32 * 0.1;
            let drift = if i >= 4 { 0.85 } else { 0.02 };
            let _ = cmp_div.push_step(&make_step(i, x), &make_live(i, x + drift));
        }
        assert_eq!(cmp_div.verdict(true), "diverged");
        let fd = cmp_div.first_divergence.as_ref().expect("should record divergence");
        assert_eq!(fd.step_idx, 4);
        assert_eq!(fd.metric, "ped_pos");
        assert_eq!(fd.probable_cause, "async_streaming_or_physics_nondeterminism");

        // Case C: Mission checkpoint-only bundle -> honest checkpoint_only_diverged attribution
        let mut cmp_mis = TrajectoryComparator::new(
            tol,
            "mission_or_cutscene_checkpoint_only".into(),
            true,
            0.0,
            false,
        );
        let _ = cmp_mis.push_step(&make_step(0, 10.0), &make_live(0, 15.0)); // >2m instant jump
        assert_eq!(cmp_mis.verdict(true), "checkpoint_only_diverged");
        assert_eq!(
            cmp_mis.first_divergence.as_ref().unwrap().probable_cause,
            "mission_or_cutscene_checkpoint_only_scope"
        );

        // Verify replay_report.json roundtrips cleanly through our strict JSON parser
        let rep = ReplayReport {
            verdict: cmp_div.verdict(true).into(),
            error_detail: None,
            mark_dir: "D:\\m1".into(),
            out_dir: "D:\\m1\\replay_out".into(),
            slot_used: "slot".into(),
            save_semantic_scope: "full_freeroam".into(),
            autosave_disabled: false,
            dt_mode: "recorded".into(),
            network_offline_enforced: true,
            build_check: None,
            placement: None,
            tolerances: tol,
            total_steps: 10,
            completed_steps: 10,
            compared_steps: cmp_div.compared_steps,
            max_ped_pos_err_m: cmp_div.max_ped_pos_err_m,
            rms_ped_pos_err_m: cmp_div.rms_ped_pos_err_m(),
            end_ped_pos_err_m: cmp_div.end_ped_pos_err_m,
            max_ped_heading_err_deg: cmp_div.max_ped_heading_err_deg,
            max_cam_heading_err_deg: cmp_div.max_cam_heading_err_deg,
            max_cam_pitch_err_deg: cmp_div.max_cam_pitch_err_deg,
            max_clock_err_sec: cmp_div.max_clock_err_sec,
            recorded_dt_sum_sec: cmp_div.recorded_dt_sum_sec,
            replay_dt_sum_sec: cmp_div.replay_dt_sum_sec,
            events_injected_total: 42,
            events_kbm: 12,
            events_pad: 30,
            first_divergence: cmp_div.first_divergence.clone(),
            artifacts: ReplayArtifacts {
                trajectory_tsv: Some("replay_trajectory.tsv".into()),
                video_mp4: Some("replay.mp4".into()),
                frame_start_png: Some("frame_start.png".into()),
                frame_mark_png: Some("frame_mark.png".into()),
                frame_diverge_png: Some("frame_diverge.png".into()),
                extra_png_count: 0,
            },
            missing: vec!["thread_local_mth_random_and_crt_rand".into()],
        };
        let text = serialize_replay_report_json(&rep);
        let parsed = parse_json(&text).expect("replay_report.json must be valid JSON");
        assert_eq!(parsed.get("verdict").and_then(|v| v.as_str()), Some("diverged"));
        assert_eq!(
            parsed
                .get("first_divergence")
                .and_then(|d| d.get("step_idx"))
                .and_then(|v| v.as_u64()),
            Some(4)
        );
    }

    #[test]
    fn real_round1_f9_v3_bundle_loads_if_present() {
        let real_mark = Path::new(
            r"<workspace-root>\build\runs\f9repro_verify\f9_v3_run1_capture\user_marks\mark_003_t94.6s_f27104",
        );
        if !real_mark.join("replay.json").is_file() {
            return;
        }
        let b = load_f9_bundle(real_mark, ReplaySlotPref::Auto)
            .expect("real Round-1 f9_v3 mark_003 must load cleanly");
        assert_eq!(b.mark_index, 3);
        assert_eq!(b.input_trace.records.len(), 620);
        assert!(!b.telemetry_by_frame.is_empty());
        let steps = build_replay_schedule(&b);
        assert!(steps.len() >= 1500, "expected >=1500 logic steps, got {}", steps.len());
        let total_ev: usize = steps.iter().map(|s| s.events.len()).sum();
        assert_eq!(total_ev, 620);

        // Also exercise real build + asset hash preflight against read-only <workspace-root>\assets if present.
        // Note: `pc_rpf9_signatures.tsv` may advance on disk over time after Round-1 capture, so verify
        // well-formed 64-hex hashes and consistent `matched == mismatch_reasons.is_empty()` semantics.
        let assets_dir = Path::new(r"<workspace-root>\assets");
        let exe_file = assets_dir.join("snap.exe");
        if exe_file.is_file() {
            let chk = verify_build_and_assets(&b.build, Some(&exe_file), assets_dir, false);
            assert_eq!(chk.actual_exe_blake3.len(), 64);
            assert_eq!(chk.actual_rpf9_sha256.as_deref().map(str::len), Some(64));
            assert_eq!(chk.actual_rt_geom_sha256.as_deref().map(str::len), Some(64));
            assert_eq!(chk.matched, chk.mismatch_reasons.is_empty());
        }

        // Verify placement alignment & full-schedule dry-run comparator over real recorded telemetry
        let tol = ReplayTolerances::default();
        let start_live = LiveTrajectorySample {
            replay_native_frame: 1000,
            replay_rage_game_frame: 1000,
            anim_sim_elapsed_ms: 0,
            game_dt_sec: 1.0 / 60.0,
            time_scale: 1.0,
            pause_flags: 0,
            mode: "3D_WORLD".into(),
            ped_pos: b.save.save_ped_pos,
            ped_heading_deg: b.save.save_ped_heading_deg,
            cam_pos: [0.0; 3],
            cam_heading_deg: b.save.save_cam_heading_deg,
            cam_pitch_deg: b.save.save_cam_pitch_deg,
            cam_fov_deg: 50.0,
            clock_hms: b.save.save_clock_hms.unwrap_or([14, 22, 58]),
            weather_idx: b.save.save_weather_idx,
            in_vehicle: false,
            veh_type: -1,
            autosave_disabled: false,
            scripted_scene_id: 0,
            cutscene_active: false,
        };
        let align = evaluate_placement_alignment(&b.save, &start_live, &tol);
        assert!(align.aligned);
        assert!(align.ped_pos_err_m < 1e-6);
        assert_eq!(align.clock_err_sec, 0);

        let mut cmp = TrajectoryComparator::new(
            tol,
            b.save.save_semantic_scope.clone(),
            b.save.autosave_disabled,
            align.ped_pos_err_m,
            align.vehicle_missing,
        );
        for s in &steps {
            if let Some(ref tel) = s.tel_ref {
                let sample = LiveTrajectorySample {
                    replay_native_frame: s.recorded_native_frame,
                    replay_rage_game_frame: s.recorded_rage_game_frame,
                    anim_sim_elapsed_ms: (s.step_idx as u32) * 16,
                    game_dt_sec: s.recorded_dt_sec,
                    time_scale: 1.0,
                    pause_flags: 0,
                    mode: tel.mode.clone(),
                    ped_pos: tel.ped_pos,
                    ped_heading_deg: tel.ped_h,
                    cam_pos: tel.cam_pos,
                    cam_heading_deg: tel.cam_h,
                    cam_pitch_deg: tel.cam_p,
                    cam_fov_deg: tel.cam_fov,
                    clock_hms: tel.clock_hms.unwrap_or([14, 22, 58]),
                    weather_idx: tel.weather_idx,
                    in_vehicle: false,
                    veh_type: -1,
                    autosave_disabled: false,
                    scripted_scene_id: 0,
                    cutscene_active: false,
                };
                assert!(cmp.push_step(s, &sample).is_none());
            }
        }
        assert_eq!(cmp.verdict(true), "reproduced");
        assert!(cmp.compared_steps >= 1500);
        assert!(cmp.max_ped_pos_err_m < 1e-6);
    }
}
