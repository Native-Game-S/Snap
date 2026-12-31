//! Default-OFF Deterministic Performance Benchmark Director (Benchmark v2 / Route 1A).
//!
//! Reference design: `docs/native/BENCHMARK_V2_1A_DESIGN.md`.
//!
//! Strictly opt-in via environment variables (or future Stage 4 in-game/launcher UI API):
//!   - `GTA6_BENCH_SCENE=<scene_id_or_path>` : Load `tools/routes/bench_v2/<scene>.json` (or explicit path)
//!   - `GTA6_BENCH_INTENSITY=low|normal|heavy|extreme` : Actor density preset (default `normal`)
//!   - `GTA6_BENCH_TRAFFIC_N=<u32>` : Optional explicit override for active traffic vehicle count
//!   - `GTA6_BENCH_PED_N=<u32>` : Optional explicit override for active sidewalk pedestrian count
//!   - `GTA6_BENCH_AUTO_EXIT=1` : Cleanly exit process after teardown summary
//!   - `GTA6_BENCH_DUMP_MODELS=1` : One-shot diagnostic dump of `CModelInfo` vehicle/ped hashes & bboxes
//!   - `GTA6_BENCH_PROBE_ROAD=<x0,y0,x1,y1,steps>` : One-shot ground-Z (`0x00fdba70`) sampler along a road segment
//!
//! Default-OFF fast path:
//!   Patched at `0x022a2374` (`call 0x051f20f0` = `scrThread::Tick`). When no benchmark env var
//!   (and no Stage 4 UI trigger) is active, `BENCH_STATE` caches `1 (Off)` on the first tick,
//!   reducing every subsequent frame to a single relaxed atomic load (~0.5 ns) after forwarding
//!   directly to original `scrThread::Tick (0x051f20f0)`. Zero allocations, zero threads, zero
//!   bridge/hooks on the default path.

use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::Instant;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;

use crate::diag_teleport;
use crate::pc_input::native_anchor_elapsed_ms;
use crate::pc_log;
use crate::pc_storage;

// =============================================================================
// Verified RAGE9 v1.0.2.1 RVAs (`game_scarlett_master.exe`, base `0x140000000`)
// =============================================================================

// Main-loop script tick & script global lock
const RVA_SCR_THREAD_TICK: usize = 0x051f_20f0;
const RVA_SCRIPT_MUTEX_OBJ: usize = 0x0aad_44e0;
const RVA_RAGE_LOCK: usize = 0x0000_4b40;
const RVA_RAGE_UNLOCK: usize = 0x04d9_dab0;

// World-ready, warp, clock, weather, rain, camera (shared with `diag_teleport`)
const RVA_LOCAL_PLAYER_PED_PTR: usize = 0x0ab5_6e38;
const RVA_IS_PLAYER_SWITCH_ACTIVE: usize = 0x051e_d070;
const RVA_UNPACK_WORLD_POS: usize = 0x04dc_3790;
const RVA_WARP_DESC_CTOR: usize = 0x01ab_46f0;
const RVA_WARP_MGR_SET_WARP: usize = 0x01c0_f870;
const RVA_WARP_MGR_GET_STATE: usize = 0x04f8_62e0;
const RVA_LOAD_SCENE_ACTIVE_BYTE: usize = 0x09dd_7d4d;
const RVA_CAM_SET_GAMEPLAY_HP: usize = 0x0422_ccb0;
const RVA_CLOCK_HOURS_U32: usize = 0x0ab5_cdd0;
const RVA_CLOCK_MINUTES_U32: usize = 0x0ab5_cdd4;
const RVA_CLOCK_SECONDS_U32: usize = 0x0ab5_cdd8;
const RVA_CLOCK_PAUSED_U8: usize = 0x0800_4560;
const RVA_WEATHER_PREV_IDX_I32: usize = 0x0ab4_6190;
const RVA_WEATHER_NEXT_IDX_I32: usize = 0x0ab4_6194;
const RVA_WEATHER_FORCE_IDX_I32: usize = 0x0ab4_61cc;
const RVA_WEATHER_FORCE_TYPE_NOW: usize = 0x0237_1e60;
const RVA_RAIN_OVERRIDE_F32: usize = 0x09e6_ffd0;

// Ambient population suppression (`CPedPopulation` + `CVehiclePopulation`)
const RVA_PED_DENSITY_PRIMARY: usize = 0x06d3_1b54;
const RVA_PED_DENSITY_SECONDARY: usize = 0x06d3_1b58;
const RVA_PED_CAT_COUNT: usize = 0x0927_401c;
const RVA_PED_CAT_BASE: usize = 0x0927_4020;
const RVA_POP_ROAD_SLOT_0: usize = 0x06dd_5880;
const RVA_POP_ROAD_SLOT_1: usize = 0x06dd_5884;
const RVA_POP_ROAD_SLOT_2: usize = 0x06dd_5888;
const RVA_POP_ROAD_SLOT_3: usize = 0x06dd_588c;
const RVA_POP_ROAD_SLOT_5: usize = 0x06dd_5894;
const RVA_VEH_DENSITY_THIS_FRAME: usize = 0x0a4a_7d14;
const RVA_VEH_RANDOM_THIS_FRAME: usize = 0x0a4a_7d18;
const RVA_VEH_AMBIENT_CAP: usize = 0x0a4a_7d1c;
const RVA_VEH_PARKED_THIS_FRAME: usize = 0x0a4a_7d20;
const RVA_VEH_PARKED_CAP: usize = 0x0a4a_7d24;

// CModelInfo lookup, hash table, streaming request/poll, ground Z
const RVA_MODEL_HASH_TABLE_BASE: usize = 0x076d_5cd0; // stride 0x58/bucket
const RVA_MODEL_HASH_BUCKET_CNT: usize = 0x076d_5cd4;
const RVA_GET_MODEL_ID_FROM_HASH: usize = 0x000b_f810;
const RVA_GET_MODEL_INFO_BY_ID: usize = 0x04e9_29d0;
const RVA_STREAMING_REQUEST_MODEL: usize = 0x0448_2280;
const RVA_STREAMING_HAS_MODEL_LOADED: usize = 0x0448_2590;
const RVA_GROUND_Z_PROBE: usize = 0x00fd_ba70;

// Direct C++ entity spawning (zero script-fiber TLS dependency)
const RVA_VEH_CREATE_DIRECT: usize = 0x04ab_e250; // fn(desc, cbs, out_status) -> req_id
const RVA_PED_PARAMS_CTOR: usize = 0x009a_c2e0; // fn(params, &model_id, &mat34) -> params
const RVA_PED_CREATE_MGR: usize = 0x00c4_ff40; // fn(cb_ok, cb_cancel, cb_chk, params, prio, zeros32) -> req_id

// Entity pools & deletion (zero script-thread dependency)
const RVA_VEH_POOL_PTR: usize = 0x0abb_e8c8;
const RVA_PED_POOL_PTR: usize = 0x0abb_6918;
const RVA_VEH_PRE_DELETE: usize = 0x00b8_2db0; // fn(veh_ptr)
const RVA_VEH_QUEUE_DELETE: usize = 0x009e_a7e0; // fn(veh_ptr, flag) -> u8
const RVA_PED_DELETE: usize = 0x01a2_3380; // fn(ped_ptr) -> u8

// Handle conversion & validation
const RVA_ENTITY_PTR_TO_H128: usize = 0x002a_6520; // fn(ent, out_h128, mode=2)
const RVA_H128_TO_ENTITY: usize = 0x007b_a630;
const RVA_H128_TO_VEHICLE: usize = 0x00d3_5050;
const RVA_H128_TO_PED: usize = 0x0526_e340;

// Entity / Vehicle / Ped / Player control impls
const RVA_TASK_WARP_PED_INTO_VEHICLE: usize = 0x0214_5ef0; // fn(&ped_h128, &veh_h128, seat: i32)
const RVA_SET_ENTITY_COORDS: usize = 0x01b7_4350; // fn(&h128, &Vec4, heading_rad, clear, b2, f32)
const RVA_SET_ENTITY_HEADING: usize = 0x03c2_7550; // fn(&h128, heading_rad)
const RVA_SET_ENTITY_VELOCITY: usize = 0x05da_a7e0; // fn(&h128, &Vec4)
const RVA_SET_ENTITY_INVINCIBLE_A: usize = 0x03c2_7c50; // fn(&h128, bool)
const RVA_SET_ENTITY_INVINCIBLE_B: usize = 0x03c2_77b0; // fn(&h128, bool)
const RVA_SET_VEH_FORWARD_SPEED: usize = 0x0213_b820; // fn(&veh_h128, speed_mps, flag)
const RVA_SET_VEH_ENGINE_ON: usize = 0x01b8_a940; // fn(veh_ptr, on, instant, unk_f32, no_auto)
const RVA_SET_VEH_LIGHTS: usize = 0x058e_0240; // fn(veh_ptr, mode: i32) (2 = force ON)
const RVA_TASK_PED_GO_COORD: usize = 0x04bf_cf50; // fn(&ped_h128, &Vec4, speed, f1, f2)
const RVA_PLAYER_SUPPRESS_WANTED: usize = 0x0451_5dc0; // fn(player_idx) -> [CWanted+0x14] |= 0x10
const RVA_PLAYER_CLEAR_WANTED_TGT: usize = 0x0451_b6c0; // fn(player_idx) -> 0x05b77270
const RVA_SET_MAX_WANTED_LEVEL: usize = 0x05f1_8440; // fn(max_stars: i32) -> [0x0a94b7a8]+0x138

const MODEL_TYPE_VEHICLE: u8 = 5;
const MODEL_TYPE_PED: u8 = 6;
const MAX_SPAWN_SLOTS: usize = 160;
const SETTLE_POLL_SEC: f64 = 0.50;
const SETTLE_MIN_POST_WARP_SEC: f64 = 1.0;
const SETTLE_QUIET_STREAK_NEEDED: u32 = 4;
const SETTLE_MAX_INFLIGHT: u64 = 2;
const SETTLE_MAX_REQS_PER_SEC: f64 = 2000.0;
const SETTLE_MAX_MIB_PER_SEC: f64 = 68.0;
const SETTLE_SAFETY_MAX_WAIT_SEC: f64 = 18.0;
const MODEL_LOAD_TIMEOUT_SEC: f64 = 2.0;
const SPAWN_WAIT_TIMEOUT_SEC: f64 = 10.0;
const POST_SPAWN_SETTLE_SEC: f64 = 1.5;
const HERO_SEAT_MAX_WAIT_SEC: f64 = 4.5;

// =============================================================================
// Minimal Zero-Dependency JSON Parser (for `tools/routes/bench_v2/*.json`)
// =============================================================================

#[derive(Clone, Debug, PartialEq)]
enum JsonVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(BTreeMap<String, JsonVal>),
}

impl JsonVal {
    fn as_obj(&self) -> Option<&BTreeMap<String, JsonVal>> {
        match self {
            JsonVal::Obj(m) => Some(m),
            _ => None,
        }
    }
    fn as_arr(&self) -> Option<&[JsonVal]> {
        match self {
            JsonVal::Arr(v) => Some(v),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            JsonVal::Str(s) => Some(s),
            _ => None,
        }
    }
    fn as_f64(&self) -> Option<f64> {
        match self {
            JsonVal::Num(n) => Some(*n),
            _ => None,
        }
    }
    fn as_bool(&self) -> Option<bool> {
        match self {
            JsonVal::Bool(b) => Some(*b),
            _ => None,
        }
    }
    fn get(&self, key: &str) -> Option<&JsonVal> {
        self.as_obj()?.get(key)
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            bytes: src.as_bytes(),
            pos: 0,
        }
    }
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                b'/' if self.pos + 1 < self.bytes.len() && self.bytes[self.pos + 1] == b'/' => {
                    self.pos += 2;
                    while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                        self.pos += 1;
                    }
                }
                _ => break,
            }
        }
    }
    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }
    fn expect(&mut self, ch: u8) -> Result<(), String> {
        self.skip_ws();
        match self.bytes.get(self.pos).copied() {
            Some(b) if b == ch => {
                self.pos += 1;
                Ok(())
            }
            other => Err(format!(
                "json: expected '{}' at {}, got {:?}",
                ch as char, self.pos, other
            )),
        }
    }
    fn parse_val(&mut self) -> Result<JsonVal, String> {
        match self.peek() {
            Some(b'{') => self.parse_obj(),
            Some(b'[') => self.parse_arr(),
            Some(b'"') => self.parse_str().map(JsonVal::Str),
            Some(b't') => self.parse_lit(b"true", JsonVal::Bool(true)),
            Some(b'f') => self.parse_lit(b"false", JsonVal::Bool(false)),
            Some(b'n') => self.parse_lit(b"null", JsonVal::Null),
            Some(b'-') | Some(b'0'..=b'9') => self.parse_num(),
            other => Err(format!("json: unexpected byte {:?} at {}", other, self.pos)),
        }
    }
    fn parse_lit(&mut self, lit: &[u8], val: JsonVal) -> Result<JsonVal, String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(format!("json: invalid literal at {}", self.pos))
        }
    }
    fn parse_str(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            if b == b'"' {
                return Ok(out);
            }
            if b == b'\\' {
                if self.pos >= self.bytes.len() {
                    return Err("json: truncated escape".into());
                }
                let esc = self.bytes[self.pos];
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        if self.pos + 4 > self.bytes.len() {
                            return Err("json: truncated \\u".into());
                        }
                        let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
                            .map_err(|_| "json: bad \\u utf8")?;
                        let code = u32::from_str_radix(hex, 16)
                            .map_err(|_| "json: bad \\u hex")?;
                        self.pos += 4;
                        if let Some(c) = char::from_u32(code) {
                            out.push(c);
                        }
                    }
                    _ => out.push(esc as char),
                }
            } else if b < 0x80 {
                out.push(b as char);
            } else {
                // Multi-byte UTF-8 passthrough
                let start = self.pos - 1;
                while self.pos < self.bytes.len() && (self.bytes[self.pos] & 0xC0) == 0x80 {
                    self.pos += 1;
                }
                let s = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|_| "json: invalid utf8")?;
                out.push_str(s);
            }
        }
        Err("json: unterminated string".into())
    }
    fn parse_num(&mut self) -> Result<JsonVal, String> {
        let start = self.pos;
        if self.pos < self.bytes.len() && self.bytes[self.pos] == b'-' {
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
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| "json: num utf8")?;
        let n = s
            .parse::<f64>()
            .map_err(|e| format!("json: bad number '{s}': {e}"))?;
        Ok(JsonVal::Num(n))
    }
    fn parse_arr(&mut self) -> Result<JsonVal, String> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonVal::Arr(items));
        }
        loop {
            items.push(self.parse_val()?);
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    if self.peek() == Some(b']') {
                        self.pos += 1;
                        return Ok(JsonVal::Arr(items));
                    }
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Arr(items));
                }
                other => {
                    return Err(format!(
                        "json: expected ',' or ']' at {}, got {:?}",
                        self.pos, other
                    ));
                }
            }
        }
    }
    fn parse_obj(&mut self) -> Result<JsonVal, String> {
        self.expect(b'{')?;
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonVal::Obj(map));
        }
        loop {
            let k = self.parse_str()?;
            self.expect(b':')?;
            let v = self.parse_val()?;
            map.insert(k, v);
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    if self.peek() == Some(b'}') {
                        self.pos += 1;
                        return Ok(JsonVal::Obj(map));
                    }
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Obj(map));
                }
                other => {
                    return Err(format!(
                        "json: expected ',' or '}}' at {}, got {:?}",
                        self.pos, other
                    ));
                }
            }
        }
    }
}

fn parse_json(src: &str) -> Result<JsonVal, String> {
    let mut p = JsonParser::new(src);
    let v = p.parse_val()?;
    if p.peek().is_some() {
        return Err(format!("json: trailing characters at {}", p.pos));
    }
    Ok(v)
}

// =============================================================================
// Scene Schema, Intensity Presets & Deterministic Wall-Clock Spline Sampler
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntensityPreset {
    Low,
    Normal,
    Heavy,
    Extreme,
}

impl IntensityPreset {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" => Self::Low,
            "heavy" => Self::Heavy,
            "extreme" => Self::Extreme,
            _ => Self::Normal,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
            Self::Heavy => "heavy",
            Self::Extreme => "extreme",
        }
    }
    pub fn default_counts(self) -> (usize, usize) {
        match self {
            Self::Low => (10, 15),
            Self::Normal => (22, 32),
            Self::Heavy => (36, 55),
            Self::Extreme => (50, 80),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Waypoint {
    pub t: f64,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub yaw_deg: f32,
    pub speed_mps: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SampledPose {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub yaw_deg: f32,
    pub speed_mps: f32,
    pub vx: f32,
    pub vy: f32,
    pub vz: f32,
}

#[derive(Clone, Debug)]
pub struct VehicleActorDef {
    pub model: String,
    pub colors: Vec<u32>,
    pub lights_on: bool,
    pub waypoints: Vec<Waypoint>,
}

#[derive(Clone, Debug)]
pub struct PedActorDef {
    pub model: String,
    pub start: [f32; 3],
    pub end: [f32; 3],
    pub speed_mps: f32,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub struct CameraDef {
    pub follow_heading_offset_deg: f32,
    pub pitch_deg: f32,
    pub fov_deg: f32,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct BenchScene {
    pub scene_id: String,
    pub description: String,
    pub duration_sec: f64,
    pub time_hm: Option<(u32, u32)>,
    pub weather_idx: Option<i32>,
    pub rain_override: f32,
    pub camera: CameraDef,
    pub hero: VehicleActorDef,
    pub traffic_pool: Vec<VehicleActorDef>,
    pub ped_pool: Vec<PedActorDef>,
}

#[inline]
pub fn wrap_deg_signed(mut deg: f32) -> f32 {
    deg %= 360.0;
    if deg > 180.0 {
        deg -= 360.0;
    } else if deg <= -180.0 {
        deg += 360.0;
    }
    deg
}

#[inline]
pub fn lerp_angle_deg(a: f32, b: f32, u: f32) -> f32 {
    let diff = wrap_deg_signed(b - a);
    wrap_deg_signed(a + diff * u)
}

/// Sample a deterministic piecewise-linear ground-snapped trajectory at wall-clock `t`.
pub fn sample_waypoints(wps: &[Waypoint], t: f64) -> SampledPose {
    if wps.is_empty() {
        return SampledPose {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            yaw_deg: 0.0,
            speed_mps: 0.0,
            vx: 0.0,
            vy: 0.0,
            vz: 0.0,
        };
    }
    if wps.len() == 1 || t <= wps[0].t {
        let w = wps[0];
        let rad = wrap_deg_signed(w.yaw_deg).to_radians();
        return SampledPose {
            x: w.x,
            y: w.y,
            z: w.z,
            yaw_deg: wrap_deg_signed(w.yaw_deg),
            speed_mps: w.speed_mps,
            vx: -rad.sin() * w.speed_mps,
            vy: rad.cos() * w.speed_mps,
            vz: 0.0,
        };
    }
    let last = wps[wps.len() - 1];
    if t >= last.t {
        let rad = wrap_deg_signed(last.yaw_deg).to_radians();
        return SampledPose {
            x: last.x,
            y: last.y,
            z: last.z,
            yaw_deg: wrap_deg_signed(last.yaw_deg),
            speed_mps: last.speed_mps,
            vx: -rad.sin() * last.speed_mps,
            vy: rad.cos() * last.speed_mps,
            vz: 0.0,
        };
    }
    let mut lo = 0usize;
    let mut hi = wps.len() - 1;
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        if wps[mid].t <= t {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let a = wps[lo];
    let b = wps[hi];
    let dt = (b.t - a.t).max(1e-6);
    let u = ((t - a.t) / dt).clamp(0.0, 1.0) as f32;
    let x = a.x + (b.x - a.x) * u;
    let y = a.y + (b.y - a.y) * u;
    let z = a.z + (b.z - a.z) * u;
    let yaw_deg = lerp_angle_deg(a.yaw_deg, b.yaw_deg, u);
    let speed_mps = a.speed_mps + (b.speed_mps - a.speed_mps) * u;
    let vx = (b.x - a.x) / (dt as f32);
    let vy = (b.y - a.y) / (dt as f32);
    let vz = (b.z - a.z) / (dt as f32);
    SampledPose {
        x,
        y,
        z,
        yaw_deg,
        speed_mps,
        vx,
        vy,
        vz,
    }
}

/// Ping-pong sidewalk trajectory for deterministic pedestrian motion at wall-clock `t`.
pub fn sample_ped_pingpong(def: &PedActorDef, t: f64) -> ([f32; 3], f32, [f32; 3]) {
    let dx = def.end[0] - def.start[0];
    let dy = def.end[1] - def.start[1];
    let dz = def.end[2] - def.start[2];
    let dist = (dx * dx + dy * dy).sqrt().max(0.25);
    let speed = def.speed_mps.clamp(0.4, 4.0);
    let leg_sec = (dist / speed) as f64;
    let cycle = 2.0 * leg_sec;
    let phase = if cycle > 0.0 { t % cycle } else { 0.0 };
    let (u, fwd) = if phase <= leg_sec {
        ((phase / leg_sec) as f32, true)
    } else {
        ((1.0 - (phase - leg_sec) / leg_sec) as f32, false)
    };
    let pos = [
        def.start[0] + dx * u,
        def.start[1] + dy * u,
        def.start[2] + dz * u,
    ];
    let (dir_x, dir_y) = if fwd { (dx, dy) } else { (-dx, -dy) };
    let yaw_deg = (-dir_x).atan2(dir_y).to_degrees();
    let target = if fwd { def.end } else { def.start };
    (pos, wrap_deg_signed(yaw_deg), target)
}

fn parse_waypoint(v: &JsonVal) -> Result<Waypoint, String> {
    let t = v
        .get("t")
        .and_then(JsonVal::as_f64)
        .ok_or("waypoint missing 't'")?;
    let x = v
        .get("x")
        .and_then(JsonVal::as_f64)
        .ok_or("waypoint missing 'x'")? as f32;
    let y = v
        .get("y")
        .and_then(JsonVal::as_f64)
        .ok_or("waypoint missing 'y'")? as f32;
    let z = v.get("z").and_then(JsonVal::as_f64).unwrap_or(-200.0) as f32;
    let yaw_deg = v.get("yaw_deg").and_then(JsonVal::as_f64).unwrap_or(0.0) as f32;
    let speed_mps = v
        .get("speed_mps")
        .and_then(JsonVal::as_f64)
        .unwrap_or(12.0) as f32;
    Ok(Waypoint {
        t,
        x,
        y,
        z,
        yaw_deg,
        speed_mps,
    })
}

fn parse_vehicle_def(v: &JsonVal) -> Result<VehicleActorDef, String> {
    let model = v
        .get("model")
        .and_then(JsonVal::as_str)
        .unwrap_or("@auto_veh:0")
        .to_string();
    let colors = v
        .get("colors")
        .and_then(JsonVal::as_arr)
        .map(|arr| {
            arr.iter()
                .filter_map(JsonVal::as_f64)
                .map(|n| n as u32)
                .take(7)
                .collect()
        })
        .unwrap_or_default();
    let lights_on = v
        .get("lights_on")
        .and_then(JsonVal::as_bool)
        .unwrap_or(true);
    let mut waypoints = Vec::new();
    if let Some(arr) = v.get("waypoints").and_then(JsonVal::as_arr) {
        for item in arr {
            waypoints.push(parse_waypoint(item)?);
        }
    }
    if waypoints.is_empty() {
        return Err(format!("vehicle '{model}' has empty waypoints"));
    }
    waypoints.sort_by(|a, b| a.t.total_cmp(&b.t));
    Ok(VehicleActorDef {
        model,
        colors,
        lights_on,
        waypoints,
    })
}

fn parse_vec3(v: &JsonVal) -> Option<[f32; 3]> {
    let arr = v.as_arr()?;
    if arr.len() < 3 {
        return None;
    }
    Some([
        arr[0].as_f64()? as f32,
        arr[1].as_f64()? as f32,
        arr[2].as_f64()? as f32,
    ])
}

fn parse_ped_def(v: &JsonVal) -> Result<PedActorDef, String> {
    let model = v
        .get("model")
        .and_then(JsonVal::as_str)
        .unwrap_or("@auto_ped:0")
        .to_string();
    let start = v
        .get("start")
        .and_then(parse_vec3)
        .ok_or("ped missing 'start' [x,y,z]")?;
    let end = v.get("end").and_then(parse_vec3).unwrap_or(start);
    let speed_mps = v.get("speed").and_then(JsonVal::as_f64).unwrap_or(1.35) as f32;
    Ok(PedActorDef {
        model,
        start,
        end,
        speed_mps,
    })
}

pub fn parse_scene_json(src: &str) -> Result<BenchScene, String> {
    let root = parse_json(src)?;
    let scene_id = root
        .get("scene_id")
        .and_then(JsonVal::as_str)
        .unwrap_or("unnamed_scene")
        .to_string();
    let description = root
        .get("description")
        .and_then(JsonVal::as_str)
        .unwrap_or("")
        .to_string();
    let duration_sec = root
        .get("duration_sec")
        .and_then(JsonVal::as_f64)
        .unwrap_or(30.0)
        .clamp(3.0, 300.0);
    let time_hm = root.get("time_hm").and_then(JsonVal::as_arr).and_then(|a| {
        if a.len() >= 2 {
            Some((a[0].as_f64()? as u32 % 24, a[1].as_f64()? as u32 % 60))
        } else {
            None
        }
    });
    let weather_idx = root
        .get("weather_idx")
        .and_then(JsonVal::as_f64)
        .map(|n| n as i32);
    let rain_override = root
        .get("rain_override")
        .and_then(JsonVal::as_f64)
        .unwrap_or(-1.0) as f32;
    let cam_obj = root.get("camera");
    let camera = CameraDef {
        follow_heading_offset_deg: cam_obj
            .and_then(|c| c.get("follow_heading_offset_deg"))
            .and_then(JsonVal::as_f64)
            .unwrap_or(0.0) as f32,
        pitch_deg: cam_obj
            .and_then(|c| c.get("pitch_deg"))
            .and_then(JsonVal::as_f64)
            .unwrap_or(-8.0) as f32,
        fov_deg: cam_obj
            .and_then(|c| c.get("fov_deg"))
            .and_then(JsonVal::as_f64)
            .unwrap_or(55.0) as f32,
    };
    let hero = parse_vehicle_def(root.get("hero").ok_or("scene missing 'hero'")?)?;
    let mut traffic_pool = Vec::new();
    if let Some(arr) = root.get("traffic_pool").and_then(JsonVal::as_arr) {
        for item in arr {
            traffic_pool.push(parse_vehicle_def(item)?);
        }
    }
    let mut ped_pool = Vec::new();
    if let Some(arr) = root.get("ped_pool").and_then(JsonVal::as_arr) {
        for item in arr {
            ped_pool.push(parse_ped_def(item)?);
        }
    }
    Ok(BenchScene {
        scene_id,
        description,
        duration_sec,
        time_hm,
        weather_idx,
        rain_override,
        camera,
        hero,
        traffic_pool,
        ped_pool,
    })
}

pub fn resolve_actor_counts(
    intensity: IntensityPreset,
    traffic_override: Option<usize>,
    ped_override: Option<usize>,
    traffic_pool_len: usize,
    ped_pool_len: usize,
) -> (usize, usize) {
    let (def_t, def_p) = intensity.default_counts();
    let n_t = traffic_override.unwrap_or(def_t).min(traffic_pool_len);
    let n_p = ped_override.unwrap_or(def_p).min(ped_pool_len);
    (n_t, n_p)
}

// =============================================================================
// RAGE9 Low-Level Structures, Functors & Safe Wrappers
// =============================================================================

#[repr(C, align(16))]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct EntityHandle128 {
    lo: u64,
    hi: u64,
}

impl EntityHandle128 {
    #[inline]
    fn is_valid(self) -> bool {
        self.lo != 0
    }
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Default)]
struct AlignedVec4([f32; 4]);

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct WarpDesc {
    bytes: [u8; 0x80],
}

/// 32-byte `rage::atFunctor` matching `0x029fbb30` / `0x01978cc0` / `0x00c4ff40`.
#[repr(C)]
#[derive(Clone, Copy)]
struct RageFunctor {
    ctx: *mut c_void,
    invoke_fn: *const c_void,
    copy_fn: *const c_void,
    dtor_fn: *const c_void,
}

/// 128-byte callback bundle passed to `0x04abe250` (`VehicleCreate`).
#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct SpawnCallbackBundle {
    on_created: RageFunctor,
    on_cancelled: RageFunctor,
    on_check: RageFunctor,
    reserved_zeros: [u8; 0x20],
}

/// 192-byte `VehicleCreateDesc` (`0xc0` bytes) matching `0x029fbb8c..0x029fbc29`.
#[repr(C, align(16))]
struct VehicleCreateDesc {
    bytes: [u8; 0xc0],
}

impl VehicleCreateDesc {
    fn init(
        &mut self,
        model_hash: u64,
        pos: [f32; 3],
        heading_rad: f32,
        colors: &[u32],
    ) {
        self.bytes.fill(0);
        unsafe {
            let p = self.bytes.as_mut_ptr();
            // +0x00: model_hash (with +0x46=0, +0x47=0 -> direct u64 hash)
            *(p.add(0x00) as *mut u64) = model_hash;
            // +0x18: 0xffffffff_00000000 (from 0x029fbbc3)
            *(p.add(0x18) as *mut u64) = 0xffff_ffff_0000_0000u64;
            // +0x20: Vec4 pos
            *(p.add(0x20) as *mut [f32; 4]) = [pos[0], pos[1], pos[2], 0.0];
            // +0x30: heading_rad
            *(p.add(0x30) as *mut f32) = heading_rad;
            // +0x38: 0x0101 (from 0x029fbbde)
            *(p.add(0x38) as *mut u32) = 0x0101;
            // +0x3c: -1i32 / 0u32 (from 0x029fbbd9)
            *(p.add(0x3c) as *mut u64) = 0x0000_0000_ffff_ffffu64;
            // +0x48: 1 (from 0x029fbbec)
            *p.add(0x48) = 1;
            // +0x50: [0x0615a510] = (0.0f32, 3.0f32)
            *(p.add(0x50) as *mut u64) = 0x4040_0000_0000_0000u64;
            // +0x60: capacity=9, +0x64: color_count, +0x68: ptr to inline colors at +0x70
            let cnt = colors.len().min(7);
            *(p.add(0x60) as *mut u32) = 9;
            *(p.add(0x64) as *mut u32) = cnt as u32;
            let color_buf = p.add(0x70) as *mut u32;
            *(p.add(0x68) as *mut *mut u32) = color_buf;
            for (i, &c) in colors.iter().take(7).enumerate() {
                *color_buf.add(i) = c;
            }
            // +0xb4: -1i32, +0xb8: 0.0f32 (from 0x029fbc19)
            *(p.add(0xb4) as *mut u64) = 0x0000_0000_ffff_ffffu64;
        }
    }
}

/// 384-byte `CPedCreateParams` (`0x180` bytes) initialized via `0x009ac2e0`.
#[repr(C, align(16))]
struct PedCreateParams {
    bytes: [u8; 0x180],
}

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Mat34 {
    rows: [[f32; 4]; 4],
}

impl Mat34 {
    fn from_pos_yaw(pos: [f32; 3], yaw_rad: f32) -> Self {
        let (s, c) = yaw_rad.sin_cos();
        Self {
            rows: [
                [c, s, 0.0, 0.0],
                [-s, c, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [pos[0], pos[1], pos[2], 0.0],
            ],
        }
    }
}

// =============================================================================
// Global Spawn Completion Table (Callback -> Director Handoff)
// =============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Empty,
    Pending,
    Spawned,
    Cancelled,
}

#[derive(Clone, Copy)]
struct SpawnSlot {
    state: SlotState,
    req_id: u32,
    entity_ptr: usize,
    h128: EntityHandle128,
}

impl Default for SpawnSlot {
    fn default() -> Self {
        Self {
            state: SlotState::Empty,
            req_id: 0,
            entity_ptr: 0,
            h128: EntityHandle128::default(),
        }
    }
}

static EXE_BASE_CACHE: AtomicU64 = AtomicU64::new(0);
static BENCH_STATE: AtomicU8 = AtomicU8::new(0); // 0=uninit, 1=off, 2=active
static SPAWN_SLOTS: OnceLock<Mutex<[SpawnSlot; MAX_SPAWN_SLOTS]>> = OnceLock::new();

#[inline]
fn exe_base() -> usize {
    let cached = EXE_BASE_CACHE.load(Ordering::Relaxed);
    if cached != 0 {
        return cached as usize;
    }
    let b = unsafe { GetModuleHandleW(std::ptr::null()) as usize };
    if b != 0 {
        EXE_BASE_CACHE.store(b as u64, Ordering::Relaxed);
    }
    b
}

fn spawn_slots() -> &'static Mutex<[SpawnSlot; MAX_SPAWN_SLOTS]> {
    SPAWN_SLOTS.get_or_init(|| Mutex::new([SpawnSlot::default(); MAX_SPAWN_SLOTS]))
}

unsafe extern "C" fn functor_copy_u64(dst: *mut c_void, src: *const c_void) {
    if !dst.is_null() && !src.is_null() {
        unsafe {
            *(dst as *mut u64) = *(src as *const u64);
        }
    }
}

unsafe extern "C" fn functor_dtor_nop(_ptr: *mut c_void) {}

unsafe extern "C" fn functor_check_always_ok(_ctx: *mut c_void) -> u8 {
    1
}

unsafe extern "C" fn functor_on_entity_created(
    ctx: *mut c_void,
    req_id: u32,
    entity_ptr: *mut c_void,
) {
    if ctx.is_null() {
        return;
    }
    let slot_idx = unsafe { *(ctx as *const u64) } as usize;
    if slot_idx >= MAX_SPAWN_SLOTS {
        return;
    }
    let mut h128 = EntityHandle128::default();
    if !entity_ptr.is_null() {
        let base = exe_base();
        if base != 0 {
            let ptr_to_h128: unsafe extern "C" fn(*mut c_void, *mut EntityHandle128, u32) =
                unsafe { std::mem::transmute(base + RVA_ENTITY_PTR_TO_H128) };
            unsafe { ptr_to_h128(entity_ptr, &mut h128, 2) };
        }
    }
    let mut slots = spawn_slots().lock();
    slots[slot_idx] = SpawnSlot {
        state: if !entity_ptr.is_null() && h128.is_valid() {
            SlotState::Spawned
        } else {
            SlotState::Cancelled
        },
        req_id,
        entity_ptr: entity_ptr as usize,
        h128,
    };
}

unsafe extern "C" fn functor_on_entity_cancelled(ctx: *mut c_void, req_id: u32) {
    if ctx.is_null() {
        return;
    }
    let slot_idx = unsafe { *(ctx as *const u64) } as usize;
    if slot_idx >= MAX_SPAWN_SLOTS {
        return;
    }
    let mut slots = spawn_slots().lock();
    slots[slot_idx].state = SlotState::Cancelled;
    slots[slot_idx].req_id = req_id;
}

fn build_spawn_callbacks(slot_id_storage: &mut u64) -> SpawnCallbackBundle {
    let ctx = (slot_id_storage as *mut u64) as *mut c_void;
    SpawnCallbackBundle {
        on_created: RageFunctor {
            ctx,
            invoke_fn: functor_on_entity_created as *const c_void,
            copy_fn: functor_copy_u64 as *const c_void,
            dtor_fn: functor_dtor_nop as *const c_void,
        },
        on_cancelled: RageFunctor {
            ctx,
            invoke_fn: functor_on_entity_cancelled as *const c_void,
            copy_fn: functor_copy_u64 as *const c_void,
            dtor_fn: functor_dtor_nop as *const c_void,
        },
        on_check: RageFunctor {
            ctx,
            invoke_fn: functor_check_always_ok as *const c_void,
            copy_fn: functor_copy_u64 as *const c_void,
            dtor_fn: functor_dtor_nop as *const c_void,
        },
        reserved_zeros: [0u8; 0x20],
    }
}

// =============================================================================
// RAGE9 Hashing & CModelInfo Catalog Inspection
// =============================================================================

pub fn joaat32(s: &str) -> u32 {
    let mut hash: u32 = 0;
    for b in s.bytes() {
        let c = b.to_ascii_lowercase() as u32;
        hash = hash.wrapping_add(c);
        hash = hash.wrapping_add(hash << 10);
        hash ^= hash >> 6;
    }
    hash = hash.wrapping_add(hash << 3);
    hash ^= hash >> 11;
    hash = hash.wrapping_add(hash << 15);
    hash
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
struct CatalogModel {
    hash: u64,
    model_id: u32,
    model_type: u8,
    size: [f32; 3],
    min_z: f32,
}

unsafe fn lookup_model_hash(base: usize, hash: u64) -> Option<(u32, *const u8, u8)> {
    if hash == 0 {
        return None;
    }
    let get_id: unsafe extern "C" fn(u64, *mut u32, u8) -> *const u8 =
        unsafe { std::mem::transmute(base + RVA_GET_MODEL_ID_FROM_HASH) };
    let mut id: u32 = 0x3fffff;
    let info = unsafe { get_id(hash, &mut id, 0) };
    if info.is_null() || (id & 0x3fffff) == 0x3fffff {
        return None;
    }
    let mtype = unsafe { *info.add(0x99) & 7 };
    Some((id, info, mtype))
}

/// Enumerate all registered models in `CModelInfo` hash table (`0x076d5cd0` / `0x076d5cd4`).
unsafe fn enumerate_model_catalog(base: usize, wanted_type: u8) -> Vec<CatalogModel> {
    let bucket_cnt = unsafe { *((base + RVA_MODEL_HASH_BUCKET_CNT) as *const u32) } as usize;
    if bucket_cnt == 0 || bucket_cnt > 1_000_000 {
        return Vec::new();
    }
    let table_base = base + RVA_MODEL_HASH_TABLE_BASE;
    let get_info: unsafe extern "C" fn(u32) -> *const u8 =
        unsafe { std::mem::transmute(base + RVA_GET_MODEL_INFO_BY_ID) };
    let mut out = Vec::new();
    for bi in 0..bucket_cnt {
        let bucket = table_base + bi * 0x58;
        let count = unsafe { *((bucket + 0x0c) as *const u32) } as usize;
        if count == 0 || count > 65536 {
            continue;
        }
        let hashes_ptr = unsafe { *((bucket + 0x10) as *const *const u64) };
        let ids_ptr = unsafe { *((bucket + 0x20) as *const *const u32) };
        if (hashes_ptr as usize) < 0x10000 || (ids_ptr as usize) < 0x10000 {
            continue;
        }
        for i in 0..count {
            let hash = unsafe { *hashes_ptr.add(i) };
            let model_id = unsafe { *ids_ptr.add(i) };
            if hash == 0 || (model_id & 0x3fffff) == 0x3fffff {
                continue;
            }
            let info = unsafe { get_info(model_id) };
            if (info as usize) < 0x10000 {
                continue;
            }
            let mtype = unsafe { *info.add(0x99) & 7 };
            if mtype != wanted_type {
                continue;
            }
            let bmin = unsafe { *(info.add(0x30) as *const [f32; 3]) };
            let bmax = unsafe { *(info.add(0x40) as *const [f32; 3]) };
            let size = [
                (bmax[0] - bmin[0]).abs(),
                (bmax[1] - bmin[1]).abs(),
                (bmax[2] - bmin[2]).abs(),
            ];
            out.push(CatalogModel {
                hash,
                model_id,
                model_type: mtype,
                size,
                min_z: bmin[2],
            });
        }
    }
    out.sort_by_key(|m| m.hash);
    out.dedup_by_key(|m| m.hash);
    out
}

fn filter_street_vehicles(all: &[CatalogModel]) -> Vec<CatalogModel> {
    let mut v: Vec<CatalogModel> = all
        .iter()
        .copied()
        .filter(|m| {
            m.size[0] >= 1.55
                && m.size[0] <= 2.65
                && m.size[1] >= 3.30
                && m.size[1] <= 6.40
                && m.size[2] >= 1.05
                && m.size[2] <= 2.55
        })
        .collect();
    if v.is_empty() {
        v = all.to_vec();
    }
    v
}

fn filter_civilian_peds(all: &[CatalogModel]) -> Vec<CatalogModel> {
    let mut v: Vec<CatalogModel> = all
        .iter()
        .copied()
        .filter(|m| {
            m.size[0] >= 0.30
                && m.size[0] <= 1.50
                && m.size[1] >= 0.25
                && m.size[1] <= 1.50
                && m.size[2] >= 1.45
                && m.size[2] <= 2.15
        })
        .collect();
    if v.is_empty() {
        v = all.to_vec();
    }
    v
}

unsafe fn resolve_model_spec(
    base: usize,
    spec: &str,
    expected_type: u8,
    street_vehs: &[CatalogModel],
    civ_peds: &[CatalogModel],
) -> Option<(u64, u32)> {
    let s = spec.trim();
    if let Some(idx_str) = s.strip_prefix("@auto_veh:") {
        if expected_type == MODEL_TYPE_VEHICLE && !street_vehs.is_empty() {
            let idx = idx_str.parse::<usize>().unwrap_or(0) % street_vehs.len();
            let m = street_vehs[idx];
            return Some((m.hash, m.model_id));
        }
    }
    if let Some(idx_str) = s.strip_prefix("@auto_ped:") {
        if expected_type == MODEL_TYPE_PED && !civ_peds.is_empty() {
            let idx = idx_str.parse::<usize>().unwrap_or(0) % civ_peds.len();
            let m = civ_peds[idx];
            return Some((m.hash, m.model_id));
        }
    }
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        if let Ok(h) = u64::from_str_radix(hex, 16) {
            if let Some((id, _, mt)) = unsafe { lookup_model_hash(base, h) } {
                if mt == expected_type {
                    return Some((h, id));
                }
            }
        }
        return None;
    }
    let j32 = joaat32(s) as u64;
    if let Some((id, _, mt)) = unsafe { lookup_model_hash(base, j32) } {
        if mt == expected_type {
            return Some((j32, id));
        }
    }
    // Fallback: deterministic auto-pick so an unverified name never crashes a run
    let fallback_idx = (j32 as usize) % 1024;
    if expected_type == MODEL_TYPE_VEHICLE && !street_vehs.is_empty() {
        let m = street_vehs[fallback_idx % street_vehs.len()];
        pc_log!(
            "[BENCH_V2_MODEL] '{}' (joaat={:#010x}) not found as vehicle -> fallback hash={:#018x} id={}",
            s,
            j32,
            m.hash,
            m.model_id
        );
        return Some((m.hash, m.model_id));
    }
    if expected_type == MODEL_TYPE_PED && !civ_peds.is_empty() {
        let m = civ_peds[fallback_idx % civ_peds.len()];
        pc_log!(
            "[BENCH_V2_MODEL] '{}' (joaat={:#010x}) not found as ped -> fallback hash={:#018x} id={}",
            s,
            j32,
            m.hash,
            m.model_id
        );
        return Some((m.hash, m.model_id));
    }
    None
}

unsafe fn dump_model_catalog_diag(base: usize) {
    let vehs = unsafe { enumerate_model_catalog(base, MODEL_TYPE_VEHICLE) };
    let peds = unsafe { enumerate_model_catalog(base, MODEL_TYPE_PED) };
    let street_v = filter_street_vehicles(&vehs);
    let civ_p = filter_civilian_peds(&peds);
    pc_log!(
        "[BENCH_V2_MODELS] total_veh={} street_veh={} total_ped={} civ_ped={}",
        vehs.len(),
        street_v.len(),
        peds.len(),
        civ_p.len()
    );
    // Test known GTA VI / GTA V candidate names against CModelInfo
    const VEH_CANDS: &[&str] = &[
        "tempesta", "clarion", "dignity", "bus2", "coach", "flatdeck", "airbus", "rentalbus",
        "comet2", "banshee", "cheetah", "infernus", "elegy", "dominator", "gauntlet", "sultan",
        "buffalo", "futo", "blista", "primo", "emperor", "premier", "washington", "stanier",
        "cavalcade", "granger", "baller", "landstalker", "mesa", "sandking", "bison", "bobcatxl",
        "speedo", "rumpo", "pony", "burrito", "taxi", "police", "police2", "police3", "ambulance",
        "firetruk", "mule", "benson", "phantom", "hauler", "packer", "faggio", "pcj", "sanchez",
        "bati", "carbonrs", "hakuchou", "ruiner", "phoenix", "sabregt", "buccaneer", "vigero",
        "dukes", "stallion", "tampa", "coquette", "feltzer2", "ninef", "rapidgt", "surano",
        "jester", "massacro", "turismor", "zentorno", "adder", "entityxf", "t20", "osiris",
        "penumbra", "schafter2", "tailgater", "oracle", "sentinel", "zion", "felon", "jackal",
    ];
    let mut matched_v = Vec::new();
    for &name in VEH_CANDS {
        let h = joaat32(name) as u64;
        if let Some((id, _, mt)) = unsafe { lookup_model_hash(base, h) } {
            if mt == MODEL_TYPE_VEHICLE {
                matched_v.push(format!("{name}({h:#010x},id={id})"));
            }
        }
    }
    pc_log!(
        "[BENCH_V2_MODELS] matched_named_vehs({}): {}",
        matched_v.len(),
        matched_v.join(", ")
    );
    for (i, m) in street_v.iter().take(40).enumerate() {
        pc_log!(
            "[BENCH_V2_VEH_CAT] #{i:02} hash={:#018x} id={} size=({:.2},{:.2},{:.2}) min_z={:.2}",
            m.hash,
            m.model_id,
            m.size[0],
            m.size[1],
            m.size[2],
            m.min_z
        );
    }
    for (i, m) in civ_p.iter().take(40).enumerate() {
        pc_log!(
            "[BENCH_V2_PED_CAT] #{i:02} hash={:#018x} id={} size=({:.2},{:.2},{:.2}) min_z={:.2}",
            m.hash,
            m.model_id,
            m.size[0],
            m.size[1],
            m.size[2],
            m.min_z
        );
    }
}

// =============================================================================
// Engine Action Helpers (Population, Warp, Spawn, Control, Clear, Teardown)
// =============================================================================

struct ScriptLockGuard {
    base: usize,
}

impl ScriptLockGuard {
    unsafe fn acquire(base: usize) -> Self {
        let lock_fn: unsafe extern "C" fn(*mut c_void) =
            unsafe { std::mem::transmute(base + RVA_RAGE_LOCK) };
        unsafe { lock_fn((base + RVA_SCRIPT_MUTEX_OBJ) as *mut c_void) };
        Self { base }
    }
}

impl Drop for ScriptLockGuard {
    fn drop(&mut self) {
        let unlock_fn: unsafe extern "C" fn(*mut c_void) =
            unsafe { std::mem::transmute(self.base + RVA_RAGE_UNLOCK) };
        unsafe { unlock_fn((self.base + RVA_SCRIPT_MUTEX_OBJ) as *mut c_void) };
    }
}

unsafe fn set_population_density(base: usize, val: f32) {
    unsafe {
        *((base + RVA_PED_DENSITY_PRIMARY) as *mut f32) = val;
        *((base + RVA_PED_DENSITY_SECONDARY) as *mut f32) = val;
        let cnt = (*((base + RVA_PED_CAT_COUNT) as *const u32) as usize).min(16);
        let cats = (base + RVA_PED_CAT_BASE) as *mut f32;
        for i in 0..cnt {
            *cats.add(i) = val;
        }
        *((base + RVA_POP_ROAD_SLOT_0) as *mut f32) = val;
        *((base + RVA_POP_ROAD_SLOT_1) as *mut f32) = val;
        *((base + RVA_POP_ROAD_SLOT_2) as *mut f32) = val;
        *((base + RVA_POP_ROAD_SLOT_3) as *mut f32) = val;
        *((base + RVA_POP_ROAD_SLOT_5) as *mut f32) = val;

        *((base + RVA_VEH_DENSITY_THIS_FRAME) as *mut f32) = val;
        *((base + RVA_VEH_RANDOM_THIS_FRAME) as *mut f32) = val;
        *((base + RVA_VEH_AMBIENT_CAP) as *mut f32) = val;
        *((base + RVA_VEH_PARKED_THIS_FRAME) as *mut f32) = val;
        *((base + RVA_VEH_PARKED_CAP) as *mut f32) = val;
    }
}

unsafe fn apply_scene_environment(base: usize, scene: &BenchScene) {
    unsafe {
        if let Some((hh, mm)) = scene.time_hm {
            *((base + RVA_CLOCK_HOURS_U32) as *mut u32) = hh;
            *((base + RVA_CLOCK_MINUTES_U32) as *mut u32) = mm;
            *((base + RVA_CLOCK_SECONDS_U32) as *mut u32) = 0;
            *((base + RVA_CLOCK_PAUSED_U8) as *mut u8) = 1;
        }
        if let Some(w_idx) = scene.weather_idx {
            let cur_prev = *((base + RVA_WEATHER_PREV_IDX_I32) as *const i32);
            let cur_next = *((base + RVA_WEATHER_NEXT_IDX_I32) as *const i32);
            let cur_force = *((base + RVA_WEATHER_FORCE_IDX_I32) as *const i32);
            if cur_prev != w_idx || cur_next != w_idx || cur_force != w_idx {
                let force_now: unsafe extern "C" fn(u32, u32) =
                    std::mem::transmute(base + RVA_WEATHER_FORCE_TYPE_NOW);
                force_now(w_idx as u32, 3);
            }
        }
        *((base + RVA_RAIN_OVERRIDE_F32) as *mut f32) = scene.rain_override;
    }
}

unsafe fn suppress_wanted(base: usize) {
    unsafe {
        let sup: unsafe extern "C" fn(u32) =
            std::mem::transmute(base + RVA_PLAYER_SUPPRESS_WANTED);
        let clr: unsafe extern "C" fn(u32) =
            std::mem::transmute(base + RVA_PLAYER_CLEAR_WANTED_TGT);
        let maxw: unsafe extern "C" fn(i32) =
            std::mem::transmute(base + RVA_SET_MAX_WANTED_LEVEL);
        maxw(0);
        sup(0);
        clr(0);
    }
}

unsafe fn issue_warp(base: usize, x: f32, y: f32, z: f32, heading_deg: f32) -> bool {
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
    let pos = AlignedVec4([x, y, z, 0.0]);
    let vel = AlignedVec4([0.0; 4]);
    let h_rad = wrap_deg_signed(heading_deg).to_radians();
    let snap = u8::from(z <= -100.0);
    unsafe {
        let _ = ctor(&mut desc, &pos.0, &vel.0, h_rad, 0, snap, -1.0);
        desc.bytes[0x35] = 0;
        desc.bytes[0x36] = 0;
        desc.bytes[0x37] = 0;
        desc.bytes[0x42] = snap;
        desc.bytes[0x43] = 1;
        desc.bytes[0x44] = 0;
        desc.bytes[0x4e] = 1;
        set_warp(&desc) != 0
    }
}

unsafe fn probe_ground_z(base: usize, x: f32, y: f32) -> f32 {
    let gz: unsafe extern "C" fn(f32, f32) -> f32 =
        unsafe { std::mem::transmute(base + RVA_GROUND_Z_PROBE) };
    unsafe { gz(x, y) }
}

unsafe fn request_model(base: usize, hash: u64) {
    let _g = unsafe { ScriptLockGuard::acquire(base) };
    let req: unsafe extern "C" fn(u64) =
        unsafe { std::mem::transmute(base + RVA_STREAMING_REQUEST_MODEL) };
    unsafe { req(hash) };
}

unsafe fn has_model_loaded(base: usize, hash: u64) -> bool {
    let _g = unsafe { ScriptLockGuard::acquire(base) };
    let has: unsafe extern "C" fn(u64) -> u8 =
        unsafe { std::mem::transmute(base + RVA_STREAMING_HAS_MODEL_LOADED) };
    unsafe { has(hash) != 0 }
}

unsafe fn pool_counts(base: usize) -> (u32, u32) {
    let v_pool = unsafe { *((base + RVA_VEH_POOL_PTR) as *const usize) };
    let p_pool = unsafe { *((base + RVA_PED_POOL_PTR) as *const usize) };
    let v_cnt = if v_pool >= 0x10000 {
        unsafe { *((v_pool + 0x10) as *const u32) }
    } else {
        0
    };
    let p_cnt = if p_pool >= 0x10000 {
        unsafe { *((p_pool + 0x10) as *const u32) }
    } else {
        0
    };
    (v_cnt, p_cnt)
}

/// Clear all ambient vehicles and non-player pedestrians currently in the engine pools,
/// excluding any pointers in `keep_vehs` / `keep_peds`.
unsafe fn clear_ambient_entities(
    base: usize,
    keep_vehs: &[usize],
    keep_peds: &[usize],
) -> (usize, usize) {
    let local_ped = unsafe { *((base + RVA_LOCAL_PLAYER_PED_PTR) as *const usize) };
    let mut cleared_v = 0usize;
    let mut cleared_p = 0usize;

    // 1. Vehicles (`CVehicle::_ms_pPool`)
    let v_pool = unsafe { *((base + RVA_VEH_POOL_PTR) as *const usize) };
    if v_pool >= 0x10000 {
        let items = unsafe { *(v_pool as *const usize) };
        let stride = unsafe { *((v_pool + 0x08) as *const u32) } as usize;
        let cap = unsafe { *((v_pool + 0x0c) as *const u32) } as usize;
        let flags = unsafe { *((v_pool + 0x28) as *const *const u32) };
        let active_mask = unsafe { *((v_pool + 0x30) as *const u32) };
        if items >= 0x10000 && stride >= 0x100 && cap > 0 && cap <= 4096 && (flags as usize) >= 0x10000
        {
            let pre_del: unsafe extern "C" fn(*mut c_void) =
                unsafe { std::mem::transmute(base + RVA_VEH_PRE_DELETE) };
            let q_del: unsafe extern "C" fn(*mut c_void, u8) -> u8 =
                unsafe { std::mem::transmute(base + RVA_VEH_QUEUE_DELETE) };
            for i in 0..cap {
                let fl = unsafe { *flags.add(i) };
                if (fl & active_mask) == active_mask {
                    let ent = items + i * stride;
                    if !keep_vehs.contains(&ent) {
                        unsafe {
                            pre_del(ent as *mut c_void);
                            q_del(ent as *mut c_void, 0);
                        }
                        cleared_v += 1;
                    }
                }
            }
        }
    }

    // 2. Peds (`CPed::_ms_pPool`)
    let p_pool = unsafe { *((base + RVA_PED_POOL_PTR) as *const usize) };
    if p_pool >= 0x10000 {
        let items = unsafe { *(p_pool as *const usize) };
        let stride = unsafe { *((p_pool + 0x08) as *const u32) } as usize;
        let cap = unsafe { *((p_pool + 0x0c) as *const u32) } as usize;
        let flags = unsafe { *((p_pool + 0x28) as *const *const u32) };
        let active_mask = unsafe { *((p_pool + 0x30) as *const u32) };
        if items >= 0x10000 && stride >= 0x100 && cap > 0 && cap <= 4096 && (flags as usize) >= 0x10000
        {
            let del_ped: unsafe extern "C" fn(*mut c_void) -> u8 =
                unsafe { std::mem::transmute(base + RVA_PED_DELETE) };
            for i in 0..cap {
                let fl = unsafe { *flags.add(i) };
                if (fl & active_mask) == active_mask {
                    let ent = items + i * stride;
                    if ent != local_ped && !keep_peds.contains(&ent) {
                        unsafe { del_ped(ent as *mut c_void) };
                        cleared_p += 1;
                    }
                }
            }
        }
    }

    (cleared_v, cleared_p)
}

unsafe fn spawn_vehicle_direct(
    base: usize,
    slot_idx: usize,
    model_hash: u64,
    pos: [f32; 3],
    yaw_deg: f32,
    colors: &[u32],
) -> bool {
    if slot_idx >= MAX_SPAWN_SLOTS {
        return false;
    }
    {
        let mut slots = spawn_slots().lock();
        slots[slot_idx] = SpawnSlot {
            state: SlotState::Pending,
            req_id: 0,
            entity_ptr: 0,
            h128: EntityHandle128::default(),
        };
    }
    let mut desc = VehicleCreateDesc { bytes: [0u8; 0xc0] };
    desc.init(model_hash, pos, wrap_deg_signed(yaw_deg).to_radians(), colors);
    let mut slot_payload = slot_idx as u64;
    let cbs = build_spawn_callbacks(&mut slot_payload);
    let mut status: u32 = 0;

    let create_fn: unsafe extern "C" fn(
        *mut VehicleCreateDesc,
        *const SpawnCallbackBundle,
        *mut u32,
    ) -> u32 = unsafe { std::mem::transmute(base + RVA_VEH_CREATE_DIRECT) };
    let req_id = unsafe { create_fn(&mut desc, &cbs, &mut status) };
    if status != 5 || req_id == u32::MAX {
        let mut slots = spawn_slots().lock();
        slots[slot_idx].state = SlotState::Cancelled;
        pc_log!(
            "[BENCH_V2_SPAWN_ERR] vehicle slot={} hash={:#018x} status={} req_id={}",
            slot_idx,
            model_hash,
            status,
            req_id
        );
        return false;
    }
    true
}

unsafe fn spawn_ped_direct(
    base: usize,
    slot_idx: usize,
    model_id: u32,
    pos: [f32; 3],
    yaw_deg: f32,
) -> bool {
    if slot_idx >= MAX_SPAWN_SLOTS {
        return false;
    }
    {
        let mut slots = spawn_slots().lock();
        slots[slot_idx] = SpawnSlot {
            state: SlotState::Pending,
            req_id: 0,
            entity_ptr: 0,
            h128: EntityHandle128::default(),
        };
    }
    let mut z = pos[2];
    if z <= -100.0 {
        z = unsafe { probe_ground_z(base, pos[0], pos[1]) };
    }
    let mat = Mat34::from_pos_yaw([pos[0], pos[1], z], wrap_deg_signed(yaw_deg).to_radians());
    let mut params = PedCreateParams { bytes: [0u8; 0x180] };
    let ctor: unsafe extern "C" fn(*mut PedCreateParams, *const u32, *const Mat34) -> *mut PedCreateParams =
        unsafe { std::mem::transmute(base + RVA_PED_PARAMS_CTOR) };
    unsafe {
        let _ = ctor(&mut params, &model_id, &mat);
        let p = params.bytes.as_mut_ptr();
        // Exact default fields from `0x04befc20` lines 122..132 (`0x04bf0083..0x04bf00b3`)
        *(p.add(0x00) as *mut u16) = 1;
        *(p.add(0x04) as *mut u32) = 7;
        *p.add(0x08) = 6;
        *(p.add(0x61) as *mut u32) = 0x0101_0101;
        *p.add(0x6d) = 1;
        *p.add(0x73) = 1;
    }

    let mut slot_payload = slot_idx as u64;
    let cbs = build_spawn_callbacks(&mut slot_payload);
    let zeros = [0u8; 0x20];
    let ped_mgr: unsafe extern "C" fn(
        *const RageFunctor,
        *const RageFunctor,
        *const RageFunctor,
        *const PedCreateParams,
        u16,
        *const u8,
    ) -> u32 = unsafe { std::mem::transmute(base + RVA_PED_CREATE_MGR) };
    let req_id = unsafe {
        ped_mgr(
            &cbs.on_created,
            &cbs.on_cancelled,
            &cbs.on_check,
            &params,
            1u16,
            zeros.as_ptr(),
        )
    };
    if req_id == u32::MAX {
        let mut slots = spawn_slots().lock();
        slots[slot_idx].state = SlotState::Cancelled;
        pc_log!(
            "[BENCH_V2_SPAWN_ERR] ped slot={} model_id={} req_id=-1",
            slot_idx,
            model_id
        );
        return false;
    }
    true
}

unsafe fn configure_vehicle_spawned(
    base: usize,
    veh_ptr: usize,
    h128: EntityHandle128,
    lights_on: bool,
) {
    let _g = unsafe { ScriptLockGuard::acquire(base) };
    let inv_a: unsafe extern "C" fn(*const EntityHandle128, u8) =
        unsafe { std::mem::transmute(base + RVA_SET_ENTITY_INVINCIBLE_A) };
    let inv_b: unsafe extern "C" fn(*const EntityHandle128, u8) =
        unsafe { std::mem::transmute(base + RVA_SET_ENTITY_INVINCIBLE_B) };
    let eng_fn: unsafe extern "C" fn(*mut c_void, u8, u8, f32, u8) =
        unsafe { std::mem::transmute(base + RVA_SET_VEH_ENGINE_ON) };
    let light_fn: unsafe extern "C" fn(*mut c_void, i32) =
        unsafe { std::mem::transmute(base + RVA_SET_VEH_LIGHTS) };
    unsafe {
        inv_a(&h128, 1);
        inv_b(&h128, 1);
        eng_fn(veh_ptr as *mut c_void, 1, 1, -1.0, 0);
        light_fn(veh_ptr as *mut c_void, if lights_on { 2 } else { 1 });
    }
}

unsafe fn entity_ptr_to_h128(base: usize, ent_ptr: usize) -> EntityHandle128 {
    let mut h128 = EntityHandle128::default();
    if ent_ptr >= 0x10000 {
        let ptr_to_h128: unsafe extern "C" fn(*mut c_void, *mut EntityHandle128, u32) =
            unsafe { std::mem::transmute(base + RVA_ENTITY_PTR_TO_H128) };
        unsafe { ptr_to_h128(ent_ptr as *mut c_void, &mut h128, 2) };
    }
    h128
}

unsafe fn set_local_player_invincible(base: usize, invincible: bool) {
    let local_ped = unsafe { *((base + RVA_LOCAL_PLAYER_PED_PTR) as *const usize) };
    if local_ped < 0x10000 {
        return;
    }
    let h128 = unsafe { entity_ptr_to_h128(base, local_ped) };
    if !h128.is_valid() {
        return;
    }
    let _g = unsafe { ScriptLockGuard::acquire(base) };
    let inv_a: unsafe extern "C" fn(*const EntityHandle128, u8) =
        unsafe { std::mem::transmute(base + RVA_SET_ENTITY_INVINCIBLE_A) };
    unsafe { inv_a(&h128, u8::from(invincible)) };
}

unsafe fn is_local_player_seated(base: usize) -> bool {
    let local_ped = unsafe { *((base + RVA_LOCAL_PLAYER_PED_PTR) as *const usize) };
    if local_ped < 0x10000 {
        return false;
    }
    unsafe { crate::pc_kbm::is_local_ped_in_vehicle(base, local_ped) }
}

unsafe fn seat_local_player_in_vehicle(base: usize, veh_h128: EntityHandle128) -> bool {
    let local_ped = unsafe { *((base + RVA_LOCAL_PLAYER_PED_PTR) as *const usize) };
    if local_ped < 0x10000 || !veh_h128.is_valid() {
        return false;
    }
    if unsafe { crate::pc_kbm::is_local_ped_in_vehicle(base, local_ped) } {
        return true;
    }
    let ped_h128 = unsafe { entity_ptr_to_h128(base, local_ped) };
    if !ped_h128.is_valid() {
        return false;
    }
    let _g = unsafe { ScriptLockGuard::acquire(base) };
    let warp_into_veh: unsafe extern "C" fn(*const EntityHandle128, *const EntityHandle128, i32) =
        unsafe { std::mem::transmute(base + RVA_TASK_WARP_PED_INTO_VEHICLE) };
    unsafe { warp_into_veh(&ped_h128, &veh_h128, -1) };
    unsafe { crate::pc_kbm::is_local_ped_in_vehicle(base, local_ped) }
}

#[inline]
fn stationary_pose(p: SampledPose) -> SampledPose {
    SampledPose {
        speed_mps: 0.0,
        vx: 0.0,
        vy: 0.0,
        vz: 0.0,
        ..p
    }
}

unsafe fn drive_vehicle_pose(
    base: usize,
    h128: EntityHandle128,
    pose: SampledPose,
    lights_on: bool,
) {
    if !h128.is_valid() {
        return;
    }
    let _g = unsafe { ScriptLockGuard::acquire(base) };
    let h2v: unsafe extern "C" fn(*const EntityHandle128) -> *mut c_void =
        unsafe { std::mem::transmute(base + RVA_H128_TO_VEHICLE) };
    let veh = unsafe { h2v(&h128) };
    if veh.is_null() {
        return;
    }
    let set_coords: unsafe extern "C" fn(*const EntityHandle128, *const [f32; 4], f32, u8, u8, f32) =
        unsafe { std::mem::transmute(base + RVA_SET_ENTITY_COORDS) };
    let set_heading: unsafe extern "C" fn(*const EntityHandle128, f32) =
        unsafe { std::mem::transmute(base + RVA_SET_ENTITY_HEADING) };
    let set_vel: unsafe extern "C" fn(*const EntityHandle128, *const [f32; 4]) =
        unsafe { std::mem::transmute(base + RVA_SET_ENTITY_VELOCITY) };
    let set_fwd: unsafe extern "C" fn(*const EntityHandle128, f32, u8) =
        unsafe { std::mem::transmute(base + RVA_SET_VEH_FORWARD_SPEED) };
    let light_fn: unsafe extern "C" fn(*mut c_void, i32) =
        unsafe { std::mem::transmute(base + RVA_SET_VEH_LIGHTS) };

    let pos = AlignedVec4([pose.x, pose.y, pose.z, 0.0]);
    let vel = AlignedVec4([pose.vx, pose.vy, pose.vz, 0.0]);
    let h_rad = wrap_deg_signed(pose.yaw_deg).to_radians();
    unsafe {
        set_coords(&h128, &pos.0, h_rad, 0, 0, 0.0);
        set_heading(&h128, h_rad);
        set_vel(&h128, &vel.0);
        set_fwd(&h128, pose.speed_mps, 0);
        light_fn(veh, if lights_on { 2 } else { 1 });
    }
}

unsafe fn drive_ped_step(
    base: usize,
    h128: EntityHandle128,
    pos: [f32; 3],
    yaw_deg: f32,
    target: [f32; 3],
    speed: f32,
    reissue_task: bool,
) {
    if !h128.is_valid() {
        return;
    }
    let _g = unsafe { ScriptLockGuard::acquire(base) };
    let h2p: unsafe extern "C" fn(*const EntityHandle128) -> *mut c_void =
        unsafe { std::mem::transmute(base + RVA_H128_TO_PED) };
    if unsafe { h2p(&h128) }.is_null() {
        return;
    }
    if reissue_task {
        let task_fn: unsafe extern "C" fn(*const EntityHandle128, *const [f32; 4], f32, f32, f32) =
            unsafe { std::mem::transmute(base + RVA_TASK_PED_GO_COORD) };
        let tgt = AlignedVec4([target[0], target[1], target[2], 0.0]);
        unsafe { task_fn(&h128, &tgt.0, speed, 0.0, 0.0) };
    }
    // Only correct position when the ped drifts > 1.2 m off its deterministic corridor so
    // `TASK_PED_GO_COORD` drives full skeletal walking animation (dynamic skinned BLAS).
    let needs_snap = match unsafe { read_entity_world_pos(base, h128) } {
        Some(cur) => {
            let dx = cur[0] - pos[0];
            let dy = cur[1] - pos[1];
            let dz = cur[2] - pos[2];
            (dx * dx + dy * dy) > 1.44 || dz.abs() > 1.5
        }
        None => false,
    };
    if needs_snap {
        let set_coords: unsafe extern "C" fn(*const EntityHandle128, *const [f32; 4], f32, u8, u8, f32) =
            unsafe { std::mem::transmute(base + RVA_SET_ENTITY_COORDS) };
        let p4 = AlignedVec4([pos[0], pos[1], pos[2], 0.0]);
        let h_rad = wrap_deg_signed(yaw_deg).to_radians();
        unsafe { set_coords(&h128, &p4.0, h_rad, 0, 0, 0.0) };
    }
}

unsafe fn read_entity_world_pos(base: usize, h128: EntityHandle128) -> Option<[f32; 3]> {
    if !h128.is_valid() {
        return None;
    }
    let h2e: unsafe extern "C" fn(*const EntityHandle128) -> *const u8 =
        unsafe { std::mem::transmute(base + RVA_H128_TO_ENTITY) };
    let ent = unsafe { h2e(&h128) };
    if ent.is_null() {
        return None;
    }
    let unpack: unsafe extern "C" fn(*const [f32; 4], *mut [f32; 4]) =
        unsafe { std::mem::transmute(base + RVA_UNPACK_WORLD_POS) };
    let mut packed = AlignedVec4::default();
    let mut flat = AlignedVec4::default();
    unsafe {
        std::ptr::copy_nonoverlapping(ent.add(0x70).cast::<f32>(), packed.0.as_mut_ptr(), 4);
        unpack(&packed.0, &mut flat.0);
    }
    Some([flat.0[0], flat.0[1], flat.0[2]])
}

unsafe fn delete_spawned_vehicle(base: usize, h128: EntityHandle128) {
    if !h128.is_valid() {
        return;
    }
    let h2v: unsafe extern "C" fn(*const EntityHandle128) -> *mut c_void =
        unsafe { std::mem::transmute(base + RVA_H128_TO_VEHICLE) };
    let veh = unsafe { h2v(&h128) };
    if veh.is_null() {
        return;
    }
    let pre_del: unsafe extern "C" fn(*mut c_void) =
        unsafe { std::mem::transmute(base + RVA_VEH_PRE_DELETE) };
    let q_del: unsafe extern "C" fn(*mut c_void, u8) -> u8 =
        unsafe { std::mem::transmute(base + RVA_VEH_QUEUE_DELETE) };
    unsafe {
        pre_del(veh);
        q_del(veh, 0);
    }
}

unsafe fn delete_spawned_ped(base: usize, h128: EntityHandle128) {
    if !h128.is_valid() {
        return;
    }
    let h2p: unsafe extern "C" fn(*const EntityHandle128) -> *mut c_void =
        unsafe { std::mem::transmute(base + RVA_H128_TO_PED) };
    let ped = unsafe { h2p(&h128) };
    if ped.is_null() {
        return;
    }
    let del_ped: unsafe extern "C" fn(*mut c_void) -> u8 =
        unsafe { std::mem::transmute(base + RVA_PED_DELETE) };
    unsafe { del_ped(ped) };
}

unsafe fn apply_follow_camera(base: usize, yaw_deg: f32, cam: CameraDef) {
    let set_hp: unsafe extern "C" fn(f32, f32, f32, u32, u8) =
        unsafe { std::mem::transmute(base + RVA_CAM_SET_GAMEPLAY_HP) };
    let h_rad = wrap_deg_signed(yaw_deg + cam.follow_heading_offset_deg).to_radians();
    let p_rad = cam.pitch_deg.clamp(-75.0, 75.0).to_radians();
    unsafe { set_hp(h_rad, p_rad, 0.0, 4, 1) };
}

// =============================================================================
// BenchDirector State Machine
// =============================================================================

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BenchPhase {
    WaitWorldReady,
    IssueWarp,
    WaitWarpAndSettle,
    RequestModels,
    ClearWait,
    ClearAndSpawnHero,
    SpawnActors,
    PostSpawnSettle,
    Running,
    TeardownWait,
    Done,
}

struct ActiveTraffic {
    def: VehicleActorDef,
    model_hash: u64,
    slot_idx: usize,
    spawn_issued: bool,
    configured: bool,
    h128: EntityHandle128,
}

#[allow(dead_code)]
struct ActivePed {
    def: PedActorDef,
    model_hash: u64,
    model_id: u32,
    slot_idx: usize,
    spawn_issued: bool,
    configured: bool,
    h128: EntityHandle128,
    last_task_leg: i32,
}

struct RoadProbeSpec {
    name: String,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    steps: usize,
}

struct BenchDirector {
    dump_models: bool,
    dump_models_done: bool,
    road_probes: Vec<RoadProbeSpec>,
    road_probe_idx: usize,
    scene: Option<BenchScene>,
    intensity: IntensityPreset,
    auto_exit: bool,
    phase: BenchPhase,
    warp_issued_at: Option<Instant>,
    warp_done_at: Option<Instant>,
    last_ds_sample: Option<(Instant, u64, u64)>,
    quiet_streak: u32,
    models_requested_at: Option<Instant>,
    distinct_model_hashes: Vec<u64>,
    hero_model_hash: u64,
    hero_slot_idx: usize,
    hero_h128: EntityHandle128,
    hero_ptr: usize,
    hero_seated: bool,
    traffic: Vec<ActiveTraffic>,
    peds: Vec<ActivePed>,
    keep_veh_ptrs: Vec<usize>,
    keep_ped_ptrs: Vec<usize>,
    spawn_started_at: Option<Instant>,
    post_spawn_at: Option<Instant>,
    run_started_at: Option<Instant>,
    checkpoints_logged: [bool; 3],
    clear_wait_ticks: u32,
    seat_retry_ticks: u32,
    teardown_ticks: u32,
    pool_before_spawn: (u32, u32),
    tick_counter: u64,
}

static DIRECTOR: OnceLock<Mutex<BenchDirector>> = OnceLock::new();

fn resolve_scene_path(raw: &str) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_file() {
        return p;
    }
    let name = if raw.ends_with(".json") {
        raw.to_string()
    } else {
        format!("{raw}.json")
    };
    let assets = crate::pc_platform::assets_dir();
    for root in [
        assets.parent().map(Path::to_path_buf),
        assets.parent().and_then(Path::parent).map(Path::to_path_buf),
        std::env::var("GTA6_BUILD_DIR")
            .ok()
            .and_then(|b| PathBuf::from(b).parent().map(Path::to_path_buf)),
    ]
    .into_iter()
    .flatten()
    {
        let cand = root.join("tools").join("routes").join("bench_v2").join(&name);
        if cand.is_file() {
            return cand;
        }
    }
    Path::new(r"tools\routes\bench_v2").join(&name)
}

fn parse_road_probes_env() -> Vec<RoadProbeSpec> {
    let Ok(raw) = std::env::var("GTA6_BENCH_PROBE_ROAD") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (idx, seg) in raw.split(';').enumerate() {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        let (name, coords) = match seg.split_once(':') {
            Some((n, rest)) => (n.trim().to_string(), rest),
            None => (format!("seg{idx}"), seg),
        };
        let parts: Vec<&str> = coords.trim().split(',').collect();
        if parts.len() < 4 {
            continue;
        }
        let (Ok(x0), Ok(y0), Ok(x1), Ok(y1)) = (
            parts[0].trim().parse::<f32>(),
            parts[1].trim().parse::<f32>(),
            parts[2].trim().parse::<f32>(),
            parts[3].trim().parse::<f32>(),
        ) else {
            continue;
        };
        let steps = parts
            .get(4)
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(20)
            .clamp(2, 200);
        out.push(RoadProbeSpec {
            name,
            x0,
            y0,
            x1,
            y1,
            steps,
        });
    }
    out
}

fn init_director() -> BenchDirector {
    let dump_models = std::env::var("GTA6_BENCH_DUMP_MODELS")
        .ok()
        .is_some_and(|s| s.trim() == "1");
    let road_probes = parse_road_probes_env();
    let intensity = std::env::var("GTA6_BENCH_INTENSITY")
        .ok()
        .map(|s| IntensityPreset::parse(&s))
        .unwrap_or(IntensityPreset::Normal);
    let auto_exit = std::env::var("GTA6_BENCH_AUTO_EXIT")
        .ok()
        .is_some_and(|s| s.trim() == "1");
    let dur_override = std::env::var("GTA6_BENCH_DURATION_SEC")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .map(|d| d.clamp(3.0, 300.0));

    let scene = std::env::var("GTA6_BENCH_SCENE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s != "0")
        .and_then(|spec| {
            let path = resolve_scene_path(&spec);
            match std::fs::read_to_string(&path) {
                Ok(text) => match parse_scene_json(&text) {
                    Ok(mut sc) => {
                        if let Some(d_ov) = dur_override {
                            sc.duration_sec = d_ov;
                        }
                        pc_log!(
                            "[BENCH_V2_INIT] scene='{}' path='{}' duration={:.1}s intensity={} pool_veh={} pool_ped={}",
                            sc.scene_id,
                            path.display(),
                            sc.duration_sec,
                            intensity.as_str(),
                            sc.traffic_pool.len(),
                            sc.ped_pool.len()
                        );
                        Some(sc)
                    }
                    Err(e) => {
                        pc_log!("[BENCH_V2_ERROR] failed to parse {}: {e}", path.display());
                        None
                    }
                },
                Err(e) => {
                    pc_log!("[BENCH_V2_ERROR] failed to read {}: {e}", path.display());
                    None
                }
            }
        });

    BenchDirector {
        dump_models,
        dump_models_done: false,
        road_probes,
        road_probe_idx: 0,
        scene,
        intensity,
        auto_exit,
        phase: BenchPhase::WaitWorldReady,
        warp_issued_at: None,
        warp_done_at: None,
        last_ds_sample: None,
        quiet_streak: 0,
        models_requested_at: None,
        distinct_model_hashes: Vec::new(),
        hero_model_hash: 0,
        hero_slot_idx: 0,
        hero_h128: EntityHandle128::default(),
        hero_ptr: 0,
        hero_seated: false,
        traffic: Vec::new(),
        peds: Vec::new(),
        keep_veh_ptrs: Vec::new(),
        keep_ped_ptrs: Vec::new(),
        spawn_started_at: None,
        post_spawn_at: None,
        run_started_at: None,
        checkpoints_logged: [false; 3],
        clear_wait_ticks: 0,
        seat_retry_ticks: 0,
        teardown_ticks: 0,
        pool_before_spawn: (0, 0),
        tick_counter: 0,
    }
}

fn director_tick(base: usize) {
    let anc_ms = native_anchor_elapsed_ms();
    if anc_ms < 500 {
        return;
    }
    let mut d = DIRECTOR.get_or_init(|| Mutex::new(init_director())).lock();
    d.tick_counter += 1;

    // One-shot CModelInfo catalog dump (runs as soon as 3D anchor is live)
    if d.dump_models && !d.dump_models_done && anc_ms >= 2000 {
        d.dump_models_done = true;
        unsafe { dump_model_catalog_diag(base) };
        if d.scene.is_none() && d.road_probes.is_empty() {
            d.phase = BenchPhase::Done;
            if d.auto_exit {
                unsafe { windows_sys::Win32::System::Threading::ExitProcess(0) };
            }
            return;
        }
    }

    // Standalone multi-segment road-probe mode (warps to midpoint of each segment, settles,
    // and samples centerline + left/right lane & sidewalk GroundZ via `0x00fdba70`)
    if d.scene.is_none() {
        if d.road_probe_idx < d.road_probes.len() {
            let (name, x0, y0, x1, y1, steps) = {
                let rp = &d.road_probes[d.road_probe_idx];
                (rp.name.clone(), rp.x0, rp.y0, rp.x1, rp.y1, rp.steps)
            };
            match d.phase {
                BenchPhase::WaitWorldReady => {
                    let is_sw: unsafe extern "C" fn() -> u8 =
                        unsafe { std::mem::transmute(base + RVA_IS_PLAYER_SWITCH_ACTIVE) };
                    if anc_ms >= 15000 && unsafe { is_sw() } == 0 {
                        let xm = 0.5 * (x0 + x1);
                        let ym = 0.5 * (y0 + y1);
                        let yaw = (-(x1 - x0)).atan2(y1 - y0).to_degrees();
                        if unsafe { issue_warp(base, xm, ym, -200.0, yaw) } {
                            d.warp_issued_at = Some(Instant::now());
                            d.phase = BenchPhase::WaitWarpAndSettle;
                            pc_log!("[BENCH_ROAD_PROBE] seg='{name}' warped to mid=({xm:.2},{ym:.2})");
                        }
                    }
                }
                BenchPhase::WaitWarpAndSettle => {
                    let get_ws: unsafe extern "C" fn() -> u8 =
                        unsafe { std::mem::transmute(base + RVA_WARP_MGR_GET_STATE) };
                    let ls = unsafe { *((base + RVA_LOAD_SCENE_ACTIVE_BYTE) as *const u8) };
                    if unsafe { get_ws() } == 0
                        && ls == 0
                        && d.warp_issued_at
                            .is_some_and(|t| t.elapsed().as_secs_f64() >= 3.0)
                    {
                        let dx = x1 - x0;
                        let dy = y1 - y0;
                        let len = (dx * dx + dy * dy).sqrt().max(1.0);
                        // Right-hand unit normal (+right when facing (dx, dy))
                        let rx = dy / len;
                        let ry = -dx / len;
                        for i in 0..=steps {
                            let u = (i as f32) / (steps as f32);
                            let x = x0 + dx * u;
                            let y = y0 + dy * u;
                            let gz_c = unsafe { probe_ground_z(base, x, y) };
                            let gz_l4 = unsafe { probe_ground_z(base, x - rx * 3.5, y - ry * 3.5) };
                            let gz_r4 = unsafe { probe_ground_z(base, x + rx * 3.5, y + ry * 3.5) };
                            let gz_l8 = unsafe { probe_ground_z(base, x - rx * 7.5, y - ry * 7.5) };
                            let gz_r8 = unsafe { probe_ground_z(base, x + rx * 7.5, y + ry * 7.5) };
                            pc_log!(
                                "[BENCH_ROAD_PROBE] seg={name} step={i:03}/{steps:03} x={x:.2} y={y:.2} gz={gz_c:.3} l3.5={gz_l4:.3} r3.5={gz_r4:.3} l7.5={gz_l8:.3} r7.5={gz_r8:.3}"
                            );
                        }
                        d.road_probe_idx += 1;
                        if d.road_probe_idx < d.road_probes.len() {
                            d.phase = BenchPhase::WaitWorldReady;
                        } else {
                            d.phase = BenchPhase::Done;
                            pc_log!("[BENCH_ROAD_PROBE] ALL_DONE count={}", d.road_probes.len());
                            if d.auto_exit {
                                unsafe { windows_sys::Win32::System::Threading::ExitProcess(0) };
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        return;
    }

    let scene = match d.scene.clone() {
        Some(s) => s,
        None => return,
    };

    // Always suppress ambient traffic/peds, wanted & protect local player until teardown finishes
    if !matches!(d.phase, BenchPhase::Done) {
        unsafe {
            set_population_density(base, 0.0);
            apply_scene_environment(base, &scene);
            suppress_wanted(base);
            if !matches!(d.phase, BenchPhase::WaitWorldReady) {
                set_local_player_invincible(base, true);
            }
        }
    }

    match d.phase {
        BenchPhase::WaitWorldReady => {
            let local_ped = unsafe { *((base + RVA_LOCAL_PLAYER_PED_PTR) as *const usize) };
            let is_sw: unsafe extern "C" fn() -> u8 =
                unsafe { std::mem::transmute(base + RVA_IS_PLAYER_SWITCH_ACTIVE) };
            if local_ped >= 0x10000 && anc_ms >= 16500 && unsafe { is_sw() } == 0 {
                d.phase = BenchPhase::IssueWarp;
            }
        }

        BenchPhase::IssueWarp => {
            let w0 = scene.hero.waypoints[0];
            if unsafe { issue_warp(base, w0.x, w0.y, w0.z, w0.yaw_deg) } {
                d.warp_issued_at = Some(Instant::now());
                d.warp_done_at = None;
                d.last_ds_sample = None;
                d.quiet_streak = 0;
                d.phase = BenchPhase::WaitWarpAndSettle;
                pc_log!(
                    "[BENCH_V2_WARP] scene='{}' target=({:.2},{:.2},{:.2}) yaw={:.1}deg",
                    scene.scene_id,
                    w0.x,
                    w0.y,
                    w0.z,
                    w0.yaw_deg
                );
            }
        }

        BenchPhase::WaitWarpAndSettle => {
            let get_ws: unsafe extern "C" fn() -> u8 =
                unsafe { std::mem::transmute(base + RVA_WARP_MGR_GET_STATE) };
            let ls = unsafe { *((base + RVA_LOAD_SCENE_ACTIVE_BYTE) as *const u8) };
            let ws = unsafe { get_ws() };
            if ws != 0 || ls != 0 {
                return;
            }
            let done_at = *d.warp_done_at.get_or_insert_with(Instant::now);
            let post_sec = done_at.elapsed().as_secs_f64();
            if post_sec < SETTLE_MIN_POST_WARP_SEC {
                return;
            }
            let now = Instant::now();
            let (inf, reqs, bytes) = pc_storage::streaming_counters();
            let settled = if post_sec >= SETTLE_SAFETY_MAX_WAIT_SEC {
                pc_log!("[BENCH_V2_SETTLE] warp streaming settle cap reached ({post_sec:.1}s)");
                true
            } else if let Some((prev_t, prev_r, prev_b)) = d.last_ds_sample {
                let dt = now.duration_since(prev_t).as_secs_f64();
                if dt >= SETTLE_POLL_SEC {
                    let rps = (reqs.saturating_sub(prev_r) as f64) / dt;
                    let mibs = (bytes.saturating_sub(prev_b) as f64) / (dt * 1_048_576.0);
                    d.last_ds_sample = Some((now, reqs, bytes));
                    if inf <= SETTLE_MAX_INFLIGHT
                        && rps <= SETTLE_MAX_REQS_PER_SEC
                        && mibs <= SETTLE_MAX_MIB_PER_SEC
                    {
                        d.quiet_streak += 1;
                    } else {
                        d.quiet_streak = 0;
                    }
                    d.quiet_streak >= SETTLE_QUIET_STREAK_NEEDED
                } else {
                    false
                }
            } else {
                d.last_ds_sample = Some((now, reqs, bytes));
                false
            };

            if settled {
                // Resolve all model specs against live CModelInfo catalog and request streaming!
                let all_vehs = unsafe { enumerate_model_catalog(base, MODEL_TYPE_VEHICLE) };
                let all_peds = unsafe { enumerate_model_catalog(base, MODEL_TYPE_PED) };
                let street_vehs = filter_street_vehicles(&all_vehs);
                let civ_peds = filter_civilian_peds(&all_peds);

                let traffic_ov = std::env::var("GTA6_BENCH_TRAFFIC_N")
                    .ok()
                    .and_then(|s| s.trim().parse::<usize>().ok());
                let ped_ov = std::env::var("GTA6_BENCH_PED_N")
                    .ok()
                    .and_then(|s| s.trim().parse::<usize>().ok());
                let (n_traffic, n_ped) = resolve_actor_counts(
                    d.intensity,
                    traffic_ov,
                    ped_ov,
                    scene.traffic_pool.len(),
                    scene.ped_pool.len(),
                );

                let Some((hero_hash, _)) = (unsafe {
                    resolve_model_spec(
                        base,
                        &scene.hero.model,
                        MODEL_TYPE_VEHICLE,
                        &street_vehs,
                        &civ_peds,
                    )
                }) else {
                    pc_log!("[BENCH_V2_ERROR] unable to resolve any hero vehicle model");
                    d.phase = BenchPhase::Done;
                    return;
                };
                d.hero_model_hash = hero_hash;
                d.hero_slot_idx = 0;

                let mut distinct = Vec::new();
                distinct.push(hero_hash);
                let mut next_slot = 1usize;

                d.traffic.clear();
                for tdef in scene.traffic_pool.iter().take(n_traffic) {
                    if next_slot >= MAX_SPAWN_SLOTS {
                        break;
                    }
                    if let Some((mh, _)) = unsafe {
                        resolve_model_spec(
                            base,
                            &tdef.model,
                            MODEL_TYPE_VEHICLE,
                            &street_vehs,
                            &civ_peds,
                        )
                    } {
                        if !distinct.contains(&mh) {
                            distinct.push(mh);
                        }
                        d.traffic.push(ActiveTraffic {
                            def: tdef.clone(),
                            model_hash: mh,
                            slot_idx: next_slot,
                            spawn_issued: false,
                            configured: false,
                            h128: EntityHandle128::default(),
                        });
                        next_slot += 1;
                    }
                }

                d.peds.clear();
                for pdef in scene.ped_pool.iter().take(n_ped) {
                    if next_slot >= MAX_SPAWN_SLOTS {
                        break;
                    }
                    if let Some((mh, mid)) = unsafe {
                        resolve_model_spec(
                            base,
                            &pdef.model,
                            MODEL_TYPE_PED,
                            &street_vehs,
                            &civ_peds,
                        )
                    } {
                        if !distinct.contains(&mh) {
                            distinct.push(mh);
                        }
                        d.peds.push(ActivePed {
                            def: pdef.clone(),
                            model_hash: mh,
                            model_id: mid,
                            slot_idx: next_slot,
                            spawn_issued: false,
                            configured: false,
                            h128: EntityHandle128::default(),
                            last_task_leg: -1,
                        });
                        next_slot += 1;
                    }
                }

                for &mh in &distinct {
                    unsafe { request_model(base, mh) };
                }
                d.distinct_model_hashes = distinct;
                d.models_requested_at = Some(Instant::now());
                d.phase = BenchPhase::RequestModels;
                pc_log!(
                    "[BENCH_V2_MODELS_REQ] scene='{}' intensity={} hero={:#018x} traffic={} peds={} distinct_models={}",
                    scene.scene_id,
                    d.intensity.as_str(),
                    d.hero_model_hash,
                    d.traffic.len(),
                    d.peds.len(),
                    d.distinct_model_hashes.len()
                );
            }
        }

        BenchPhase::RequestModels => {
            let mut loaded = 0usize;
            for &mh in &d.distinct_model_hashes {
                if unsafe { has_model_loaded(base, mh) } {
                    loaded += 1;
                } else {
                    unsafe { request_model(base, mh) };
                }
            }
            let elapsed = d
                .models_requested_at
                .map_or(0.0, |t| t.elapsed().as_secs_f64());
            if loaded == d.distinct_model_hashes.len() || elapsed >= MODEL_LOAD_TIMEOUT_SEC {
                pc_log!(
                    "[BENCH_V2_MODELS_READY] loaded={}/{} elapsed={:.2}s",
                    loaded,
                    d.distinct_model_hashes.len(),
                    elapsed
                );
                let before = unsafe { pool_counts(base) };
                let (cv, cp) = unsafe { clear_ambient_entities(base, &[], &[]) };
                pc_log!(
                    "[BENCH_V2_CLEAR] cleared_veh={} cleared_ped={} pool_before=({},{})",
                    cv,
                    cp,
                    before.0,
                    before.1
                );
                d.clear_wait_ticks = 0;
                d.phase = BenchPhase::ClearWait;
            }
        }

        BenchPhase::ClearWait => {
            d.clear_wait_ticks += 1;
            if d.clear_wait_ticks < 4 {
                return;
            }
            d.pool_before_spawn = unsafe { pool_counts(base) };
            // Spawn hero vehicle at waypoint 0
            let w0 = scene.hero.waypoints[0];
            let z0 = if w0.z <= -100.0 {
                unsafe { probe_ground_z(base, w0.x, w0.y) }
            } else {
                w0.z
            };
            let ok = unsafe {
                spawn_vehicle_direct(
                    base,
                    d.hero_slot_idx,
                    d.hero_model_hash,
                    [w0.x, w0.y, z0],
                    w0.yaw_deg,
                    &scene.hero.colors,
                )
            };
            d.spawn_started_at = Some(Instant::now());
            d.seat_retry_ticks = 0;
            d.phase = if ok {
                BenchPhase::ClearAndSpawnHero
            } else {
                BenchPhase::Done
            };
        }

        BenchPhase::ClearAndSpawnHero => {
            let slot = spawn_slots().lock()[d.hero_slot_idx];
            match slot.state {
                SlotState::Spawned => {
                    d.hero_h128 = slot.h128;
                    d.hero_ptr = slot.entity_ptr;
                    unsafe {
                        configure_vehicle_spawned(
                            base,
                            d.hero_ptr,
                            d.hero_h128,
                            scene.hero.lights_on,
                        );
                        d.hero_seated = seat_local_player_in_vehicle(base, d.hero_h128);
                        apply_follow_camera(base, scene.hero.waypoints[0].yaw_deg, scene.camera);
                    }
                    pc_log!(
                        "[BENCH_V2_HERO_READY] ptr={:#x} h128=({:#x},{:#x}) seated={}",
                        d.hero_ptr,
                        d.hero_h128.lo,
                        d.hero_h128.hi,
                        d.hero_seated
                    );
                    d.spawn_started_at = Some(Instant::now());
                    d.phase = BenchPhase::SpawnActors;
                }
                SlotState::Cancelled => {
                    pc_log!("[BENCH_V2_ERROR] hero vehicle spawn cancelled");
                    d.phase = BenchPhase::Done;
                }
                _ => {
                    if d.spawn_started_at
                        .is_some_and(|t| t.elapsed().as_secs_f64() >= SPAWN_WAIT_TIMEOUT_SEC)
                    {
                        pc_log!("[BENCH_V2_ERROR] hero vehicle spawn timeout");
                        d.phase = BenchPhase::Done;
                    }
                }
            }
        }

        BenchPhase::SpawnActors => {
            // Issue traffic & ped spawns in throttled batches (4 veh + 6 ped per tick)
            let mut veh_budget = 4usize;
            for tr in &mut d.traffic {
                if !tr.spawn_issued && veh_budget > 0 {
                    tr.spawn_issued = true;
                    veh_budget -= 1;
                    let w0 = tr.def.waypoints[0];
                    let z0 = if w0.z <= -100.0 {
                        unsafe { probe_ground_z(base, w0.x, w0.y) }
                    } else {
                        w0.z
                    };
                    unsafe {
                        let _ = spawn_vehicle_direct(
                            base,
                            tr.slot_idx,
                            tr.model_hash,
                            [w0.x, w0.y, z0],
                            w0.yaw_deg,
                            &tr.def.colors,
                        );
                    }
                }
            }

            let mut ped_budget = 6usize;
            for pd in &mut d.peds {
                if !pd.spawn_issued && ped_budget > 0 {
                    pd.spawn_issued = true;
                    ped_budget -= 1;
                    let (p0, yaw0, _) = sample_ped_pingpong(&pd.def, 0.0);
                    unsafe {
                        let _ = spawn_ped_direct(base, pd.slot_idx, pd.model_id, p0, yaw0);
                    }
                }
            }

            // Collect completed callbacks & configure each newly spawned actor
            let mut pending = 0usize;
            let mut spawned_v = 0usize;
            let mut spawned_p = 0usize;
            let slots_copy = *spawn_slots().lock();

            for tr in &mut d.traffic {
                let s = slots_copy[tr.slot_idx];
                match s.state {
                    SlotState::Spawned => {
                        spawned_v += 1;
                        if !tr.configured {
                            tr.configured = true;
                            tr.h128 = s.h128;
                            unsafe {
                                configure_vehicle_spawned(
                                    base,
                                    s.entity_ptr,
                                    s.h128,
                                    tr.def.lights_on,
                                );
                            }
                        }
                    }
                    SlotState::Pending | SlotState::Empty => pending += 1,
                    SlotState::Cancelled => {}
                }
            }

            for pd in &mut d.peds {
                let s = slots_copy[pd.slot_idx];
                match s.state {
                    SlotState::Spawned => {
                        spawned_p += 1;
                        if !pd.configured {
                            pd.configured = true;
                            pd.h128 = s.h128;
                            let (p0, yaw0, tgt0) = sample_ped_pingpong(&pd.def, 0.0);
                            unsafe {
                                let _g = ScriptLockGuard::acquire(base);
                                let inv_a: unsafe extern "C" fn(*const EntityHandle128, u8) =
                                    std::mem::transmute(base + RVA_SET_ENTITY_INVINCIBLE_A);
                                inv_a(&pd.h128, 1);
                            }
                            unsafe {
                                drive_ped_step(base, pd.h128, p0, yaw0, tgt0, pd.def.speed_mps, true);
                            }
                            pd.last_task_leg = 0;
                        }
                    }
                    SlotState::Pending | SlotState::Empty => pending += 1,
                    SlotState::Cancelled => {}
                }
            }

            // Keep hero stationary at waypoint 0 & poll/retry driver-seat warp while waiting for actors
            let hero_p0 = stationary_pose(sample_waypoints(&scene.hero.waypoints, 0.0));
            unsafe {
                drive_vehicle_pose(base, d.hero_h128, hero_p0, scene.hero.lights_on);
                apply_follow_camera(base, hero_p0.yaw_deg, scene.camera);
                if !d.hero_seated {
                    if is_local_player_seated(base) {
                        d.hero_seated = true;
                        pc_log!("[BENCH_V2_HERO_SEATED] phase=SpawnActors in_veh=true");
                    } else {
                        d.seat_retry_ticks += 1;
                        if d.seat_retry_ticks % 8 == 0 {
                            d.hero_seated = seat_local_player_in_vehicle(base, d.hero_h128);
                        }
                    }
                }
            }

            let elapsed = d
                .spawn_started_at
                .map_or(0.0, |t| t.elapsed().as_secs_f64());
            if pending == 0 || elapsed >= SPAWN_WAIT_TIMEOUT_SEC {
                // One more ambient sweep excluding our hero & spawned actors
                let mut keep_v = Vec::with_capacity(1 + d.traffic.len());
                keep_v.push(d.hero_ptr);
                for tr in &d.traffic {
                    let s = slots_copy[tr.slot_idx];
                    if s.entity_ptr != 0 {
                        keep_v.push(s.entity_ptr);
                    }
                }
                let mut keep_p = Vec::with_capacity(d.peds.len());
                for pd in &d.peds {
                    let s = slots_copy[pd.slot_idx];
                    if s.entity_ptr != 0 {
                        keep_p.push(s.entity_ptr);
                    }
                }
                let (cv2, cp2) = unsafe { clear_ambient_entities(base, &keep_v, &keep_p) };
                d.keep_veh_ptrs = keep_v;
                d.keep_ped_ptrs = keep_p;
                pc_log!(
                    "[BENCH_V2_ACTORS_READY] spawned_veh={}/{} spawned_ped={}/{} pending={} elapsed={:.2}s post_clear=({},{})",
                    spawned_v,
                    d.traffic.len(),
                    spawned_p,
                    d.peds.len(),
                    pending,
                    elapsed,
                    cv2,
                    cp2
                );
                d.post_spawn_at = Some(Instant::now());
                d.phase = BenchPhase::PostSpawnSettle;
            }
        }

        BenchPhase::PostSpawnSettle => {
            let hero_p0 = stationary_pose(sample_waypoints(&scene.hero.waypoints, 0.0));
            unsafe {
                if !d.hero_seated {
                    if is_local_player_seated(base) {
                        d.hero_seated = true;
                        pc_log!("[BENCH_V2_HERO_SEATED] phase=PostSpawnSettle in_veh=true");
                    } else {
                        d.seat_retry_ticks += 1;
                        if d.seat_retry_ticks % 8 == 1 {
                            d.hero_seated = seat_local_player_in_vehicle(base, d.hero_h128);
                        }
                    }
                }
                drive_vehicle_pose(base, d.hero_h128, hero_p0, scene.hero.lights_on);
                apply_follow_camera(base, hero_p0.yaw_deg, scene.camera);
            }
            for tr in &d.traffic {
                if tr.h128.is_valid() {
                    let p0 = stationary_pose(sample_waypoints(&tr.def.waypoints, 0.0));
                    unsafe { drive_vehicle_pose(base, tr.h128, p0, tr.def.lights_on) };
                }
            }
            let settle_elapsed = d
                .post_spawn_at
                .map_or(0.0, |t| t.elapsed().as_secs_f64());
            let ready_to_start = (settle_elapsed >= POST_SPAWN_SETTLE_SEC && d.hero_seated)
                || settle_elapsed >= HERO_SEAT_MAX_WAIT_SEC;
            if ready_to_start {
                d.hero_seated = unsafe { is_local_player_seated(base) };
                d.run_started_at = Some(Instant::now());
                d.checkpoints_logged = [false; 3];
                d.phase = BenchPhase::Running;
                // Synchronize `snap_native.dll` profiler window (`GTA6_PROF_AFTER_SETTLE_SEC=0:30`)
                // and checkpoint PNG captures (`GTA6_CAP_AFTER_SETTLE_SEC=5,15,25`) to t = 0.000s!
                diag_teleport::notify_native_teleport_settled_pub();
                pc_log!(
                    "[BENCH_V2_START] scene='{}' intensity={} duration={:.1}s hero_seated={}",
                    scene.scene_id,
                    d.intensity.as_str(),
                    scene.duration_sec,
                    d.hero_seated
                );
            }
        }

        BenchPhase::Running => {
            let t = d.run_started_at.map_or(0.0, |t0| t0.elapsed().as_secs_f64());
            let t_clamped = t.min(scene.duration_sec);

            // 1. Periodically sweep any scenario/parked ambient vehicles or peds that stream in
            //    as the hero drives forward so entity count stays 100% locked across the entire 30s run.
            if d.tick_counter % 20 == 0 {
                unsafe {
                    let _ = clear_ambient_entities(base, &d.keep_veh_ptrs, &d.keep_ped_ptrs);
                }
            }

            // 2. Drive hero car along exact wall-clock spline
            let hero_pose = sample_waypoints(&scene.hero.waypoints, t_clamped);
            unsafe {
                drive_vehicle_pose(base, d.hero_h128, hero_pose, scene.hero.lights_on);
                apply_follow_camera(base, hero_pose.yaw_deg, scene.camera);
            }

            // 2. Drive all active fixed traffic cars along exact wall-clock splines
            let mut live_v = 0usize;
            for tr in &d.traffic {
                if tr.h128.is_valid() {
                    let pose = sample_waypoints(&tr.def.waypoints, t_clamped);
                    unsafe { drive_vehicle_pose(base, tr.h128, pose, tr.def.lights_on) };
                    live_v += 1;
                }
            }

            // 3. Advance sidewalk peds along deterministic ping-pong tracks
            let mut live_p = 0usize;
            for pd in &mut d.peds {
                if pd.h128.is_valid() {
                    let (pos, yaw, tgt) = sample_ped_pingpong(&pd.def, t_clamped);
                    let dx = pd.def.end[0] - pd.def.start[0];
                    let dy = pd.def.end[1] - pd.def.start[1];
                    let dist = (dx * dx + dy * dy).sqrt().max(0.25);
                    let leg_sec = (dist / pd.def.speed_mps.clamp(0.4, 4.0)) as f64;
                    let cur_leg = if leg_sec > 0.0 {
                        (t_clamped / leg_sec) as i32
                    } else {
                        0
                    };
                    let reissue = cur_leg != pd.last_task_leg;
                    if reissue {
                        pd.last_task_leg = cur_leg;
                    }
                    unsafe {
                        drive_ped_step(base, pd.h128, pos, yaw, tgt, pd.def.speed_mps, reissue);
                    }
                    live_p += 1;
                }
            }

            // 4. Determinism checkpoints at t = 5s / 15s / 25s
            const CKPT_SECS: [f64; 3] = [5.0, 15.0, 25.0];
            for (ci, &cs) in CKPT_SECS.iter().enumerate() {
                if !d.checkpoints_logged[ci] && t >= cs && cs <= scene.duration_sec {
                    d.checkpoints_logged[ci] = true;
                    let actual = unsafe { read_entity_world_pos(base, d.hero_h128) }
                        .unwrap_or([f32::NAN; 3]);
                    let err_m = ((actual[0] - hero_pose.x).powi(2)
                        + (actual[1] - hero_pose.y).powi(2)
                        + (actual[2] - hero_pose.z).powi(2))
                    .sqrt();
                    let pools = unsafe { pool_counts(base) };
                    let in_veh = unsafe { is_local_player_seated(base) };
                    pc_log!(
                        "[BENCH_V2_CHECKPOINT] scene='{}' ckpt={:.0}s t_wall={:.4}s target=({:.3},{:.3},{:.3},yaw={:.2}) actual=({:.3},{:.3},{:.3}) err_m={:.4} live_veh={} live_ped={} pools=({},{}) in_veh={}",
                        scene.scene_id,
                        cs,
                        t,
                        hero_pose.x,
                        hero_pose.y,
                        hero_pose.z,
                        hero_pose.yaw_deg,
                        actual[0],
                        actual[1],
                        actual[2],
                        err_m,
                        live_v,
                        live_p,
                        pools.0,
                        pools.1,
                        in_veh
                    );
                }
            }

            // 5. Transition to clean teardown once duration finishes
            if t >= scene.duration_sec {
                for tr in &d.traffic {
                    unsafe { delete_spawned_vehicle(base, tr.h128) };
                }
                for pd in &d.peds {
                    unsafe { delete_spawned_ped(base, pd.h128) };
                }
                unsafe { delete_spawned_vehicle(base, d.hero_h128) };
                d.teardown_ticks = 0;
                d.phase = BenchPhase::TeardownWait;
            }
        }

        BenchPhase::TeardownWait => {
            d.teardown_ticks += 1;
            if d.teardown_ticks >= 15 {
                let pools_after = unsafe { pool_counts(base) };
                if !d.auto_exit {
                    unsafe {
                        set_local_player_invincible(base, false);
                        set_population_density(base, 1.0);
                        *((base + RVA_CLOCK_PAUSED_U8) as *mut u8) = 0;
                        *((base + RVA_RAIN_OVERRIDE_F32) as *mut f32) = -1.0;
                    }
                }
                let spawned_v = d.traffic.iter().filter(|x| x.h128.is_valid()).count();
                let spawned_p = d.peds.iter().filter(|x| x.h128.is_valid()).count();
                pc_log!(
                    "[BENCH_V2_SUMMARY] scene='{}' intensity={} duration={:.1}s spawned_veh={}/{} spawned_ped={}/{} pool_before=({},{}) pool_after=({},{}) teardown_ok=1",
                    scene.scene_id,
                    d.intensity.as_str(),
                    scene.duration_sec,
                    spawned_v,
                    d.traffic.len(),
                    spawned_p,
                    d.peds.len(),
                    d.pool_before_spawn.0,
                    d.pool_before_spawn.1,
                    pools_after.0,
                    pools_after.1
                );
                d.phase = BenchPhase::Done;
                if d.auto_exit {
                    unsafe { windows_sys::Win32::System::Threading::ExitProcess(0) };
                }
            }
        }

        BenchPhase::Done => {}
    }
}

fn any_bench_env_set() -> bool {
    for key in [
        "GTA6_BENCH_SCENE",
        "GTA6_BENCH_DUMP_MODELS",
        "GTA6_BENCH_PROBE_ROAD",
    ] {
        if std::env::var(key)
            .ok()
            .is_some_and(|s| !s.trim().is_empty() && s.trim() != "0")
        {
            return true;
        }
    }
    false
}

/// Build-time replacement for `0x022a2374: call 0x051f20f0` (`scrThread::Tick`).
///
/// Default-OFF path: executes original `scrThread::Tick`, then returns immediately on a single
/// relaxed atomic load (`BENCH_STATE == 1`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_bench_script_tick() {
    let base = exe_base();
    if base != 0 {
        let orig: unsafe extern "C" fn() =
            unsafe { std::mem::transmute(base + RVA_SCR_THREAD_TICK) };
        unsafe { orig() };
    }
    let st = BENCH_STATE.load(Ordering::Relaxed);
    if st == 1 {
        return;
    }
    if st == 0 {
        if any_bench_env_set() {
            BENCH_STATE.store(2, Ordering::Release);
        } else {
            BENCH_STATE.store(1, Ordering::Release);
            return;
        }
    }
    if base != 0 {
        director_tick(base);
    }
}

// =============================================================================
// Unit Tests (Offline Verification)
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_JSON: &str = r#"{
        "scene_id": "downtown_night_ave",
        "description": "Downtown night avenue test",
        "duration_sec": 30.0,
        "time_hm": [20, 30],
        "weather_idx": 58,
        "rain_override": -1.0,
        "camera": {
            "follow_heading_offset_deg": 0.0,
            "pitch_deg": -8.0,
            "fov_deg": 55.0
        },
        "hero": {
            "model": "tempesta",
            "colors": [27, 27],
            "lights_on": true,
            "waypoints": [
                {"t": 0.0, "x": -487.5, "y": 21.2, "z": 2.5, "yaw_deg": 175.0, "speed_mps": 13.0},
                {"t": 15.0, "x": -487.5, "y": 216.2, "z": 3.0, "yaw_deg": -175.0, "speed_mps": 13.0},
                {"t": 30.0, "x": -487.5, "y": 411.2, "z": 3.5, "yaw_deg": -175.0, "speed_mps": 13.0}
            ]
        },
        "traffic_pool": [
            {
                "model": "clarion",
                "colors": [111, 111],
                "lights_on": true,
                "waypoints": [
                    {"t": 0.0, "x": -483.5, "y": 40.0, "z": 2.5, "yaw_deg": 0.0, "speed_mps": 12.0},
                    {"t": 30.0, "x": -483.5, "y": 400.0, "z": 2.5, "yaw_deg": 0.0, "speed_mps": 12.0}
                ]
            }
        ],
        "ped_pool": [
            {
                "model": "@auto_ped:0",
                "start": [-478.0, 45.0, 2.5],
                "end": [-478.0, 75.0, 2.5],
                "speed": 1.5
            }
        ]
    }"#;

    #[test]
    fn parses_scene_json_cleanly() {
        let sc = parse_scene_json(SAMPLE_JSON).expect("valid scene json");
        assert_eq!(sc.scene_id, "downtown_night_ave");
        assert_eq!(sc.duration_sec, 30.0);
        assert_eq!(sc.time_hm, Some((20, 30)));
        assert_eq!(sc.weather_idx, Some(58));
        assert_eq!(sc.hero.model, "tempesta");
        assert_eq!(sc.hero.colors, vec![27, 27]);
        assert_eq!(sc.hero.waypoints.len(), 3);
        assert_eq!(sc.traffic_pool.len(), 1);
        assert_eq!(sc.ped_pool.len(), 1);
    }

    #[test]
    fn spline_samples_exact_position_and_shortest_arc_yaw() {
        let sc = parse_scene_json(SAMPLE_JSON).unwrap();
        let mid = sample_waypoints(&sc.hero.waypoints, 7.5);
        assert!((mid.x - (-487.5)).abs() < 1e-4);
        assert!((mid.y - 118.7).abs() < 1e-3);
        assert!((mid.z - 2.75).abs() < 1e-4);
        // Shortest arc between +175 deg and -175 deg passes through +/-180 deg!
        assert!((mid.yaw_deg.abs() - 180.0).abs() < 1e-3);
        assert!((mid.vy - 13.0).abs() < 1e-3);
    }

    #[test]
    fn intensity_presets_and_overrides_slice_deterministically() {
        assert_eq!(resolve_actor_counts(IntensityPreset::Low, None, None, 50, 80), (10, 15));
        assert_eq!(resolve_actor_counts(IntensityPreset::Normal, None, None, 50, 80), (22, 32));
        assert_eq!(resolve_actor_counts(IntensityPreset::Heavy, None, None, 50, 80), (36, 55));
        assert_eq!(resolve_actor_counts(IntensityPreset::Extreme, None, None, 50, 80), (50, 80));
        assert_eq!(resolve_actor_counts(IntensityPreset::Normal, Some(5), Some(8), 50, 80), (5, 8));
        assert_eq!(resolve_actor_counts(IntensityPreset::Extreme, None, None, 12, 20), (12, 20));
    }

    #[test]
    fn ped_pingpong_oscillates_smoothly_without_nan() {
        let def = PedActorDef {
            model: "@auto_ped:0".into(),
            start: [0.0, 0.0, 2.0],
            end: [0.0, 30.0, 2.0],
            speed_mps: 1.5,
        };
        // 30m at 1.5m/s -> 20s outbound, 20s return
        let (p0, yaw0, _) = sample_ped_pingpong(&def, 0.0);
        assert!((p0[1] - 0.0).abs() < 1e-4);
        assert!(yaw0.abs() < 1e-3); // +Y = 0 deg

        let (p10, _, _) = sample_ped_pingpong(&def, 10.0);
        assert!((p10[1] - 15.0).abs() < 1e-3);

        let (p30, yaw30, _) = sample_ped_pingpong(&def, 30.0);
        assert!((p30[1] - 15.0).abs() < 1e-3);
        assert!((yaw30.abs() - 180.0).abs() < 1e-3); // -Y = +/-180 deg
    }

    #[test]
    fn joaat32_matches_known_rage_hashes() {
        assert_eq!(joaat32("hud_quick_select"), 0x2c79_0e9c);
        assert_eq!(joaat32("pause_menu"), 0x01c4_6ad2);
        assert_eq!(joaat32("shop_menu"), 0x4ce0_2008);
        assert_eq!(joaat32("TEMPESTA"), joaat32("tempesta"));
    }
}
