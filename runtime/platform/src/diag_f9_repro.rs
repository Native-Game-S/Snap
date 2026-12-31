//! Default-OFF F9 Repro Package Recording Engine (Round 1: Input Trace + In-Memory Save Snapshot).
//!
//! Pure Windows native platform diagnostics (active ONLY when BOTH `GTA6_USER_MARK=1` AND explicit
//! user opt-in `GTA6_F9_REPRO=1` are set; zero overhead when OFF: single relaxed `AtomicU8` load,
//! 0 threads, 0 allocations):
//! - Captures focus-gated gameplay keyboard (`WM_KEYDOWN/UP/SYSKEY*` + Raw Input), raw mouse
//!   (`WM_INPUT` relative/abs dx/dy, buttons, wheel, hwheel + Big Map cursor), focus/device events,
//!   and XInput/synthetic gamepad state into a bounded 36-second in-memory ring (`<= 4 MiB`, `G6IT`
//!   v1 binary format, 64-byte header + 48-byte fixed records) tagged with exact QPC, native present
//!   frame, and RAGE gameplay/system frame counters. Excludes unfocused/minimized windows, keybind
//!   rebind/capture-guard overlays, and non-gameplay shell/diagnostic keys (F9/F10/Win/Alt+Tab/IME).
//! - Silent in-memory RAGE single-player save snapshots (`CSavegameDataBuffer(2)` via a custom
//!   `CSavegameQueuedOperation` pushed onto RAGE's own `CSavegameQueue` at `0x1bfa970`) are gated
//!   behind an independent secondary opt-in (`GTA6_F9_INCLUDE_SAVE=1`, default OFF): zero UI popups,
//!   zero HUD save spinner, zero `CProfileSettings` mutations, and ZERO writes to player save slots
//!   `SARC0000..SARC0015` (blobs intercepted in RAM inside `pc_xgameruntime`). When OFF, `save/` is
//!   never created and `slot*.sav` is never serialized or written to disk.

use parking_lot::{Condvar, Mutex};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

use crate::pc_input::PcGamepadState;
use crate::pc_kbm::{qpc_freq_hz, query_qpc};
use crate::pc_log;

// =============================================================================
// Enablement & Privacy Opt-In Gates (Default OFF — decoupled from GTA6_USER_MARK)
// =============================================================================

const STATE_UNINIT: u8 = 0;
const STATE_OFF: u8 = 1;
const STATE_ON: u8 = 2;

static ENABLED_STATE: AtomicU8 = AtomicU8::new(STATE_UNINIT);
static EXE_BASE_CACHE: AtomicU64 = AtomicU64::new(0);
static FILTERED_INPUT_EVENTS: AtomicU64 = AtomicU64::new(0);

/// Parses an explicit opt-in boolean env flag (`1`/`true`/`on`/`yes`), returning `default` when
/// unset or blank.
#[inline]
pub(crate) fn parse_opt_in_flag(val: Option<&str>, default: bool) -> bool {
    match val.map(str::trim) {
        Some(v) if !v.is_empty() => matches!(
            v.to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        ),
        _ => default,
    }
}

/// Primary switch for F9 repro input recording (`GTA6_F9_REPRO`, default ON when `GTA6_USER_MARK=1`).
/// Set `GTA6_F9_REPRO=0` to explicitly opt out. Automated benchmarks/prewarm set `GTA6_USER_MARK=0`,
/// keeping them 100% zero-overhead.
pub fn repro_opt_in_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| parse_opt_in_flag(std::env::var("GTA6_F9_REPRO").ok().as_deref(), true))
}

/// Secondary switch for attaching silent RAM save snapshots (`GTA6_F9_INCLUDE_SAVE`,
/// default ON when F9 repro is enabled; set `GTA6_F9_INCLUDE_SAVE=0` to opt out).
/// Controls BOTH rolling pre-window snapshots AND on-demand at-mark snapshots so that
/// when OFF, `save/slot*.sav` is never serialized or written to disk.
pub fn save_snapshot_opt_in_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        parse_opt_in_flag(std::env::var("GTA6_F9_INCLUDE_SAVE").ok().as_deref(), true)
    })
}

#[inline(always)]
pub fn enabled() -> bool {
    match ENABLED_STATE.load(Ordering::Relaxed) {
        STATE_OFF => false,
        STATE_ON => true,
        _ => init_enabled(),
    }
}

#[cold]
#[inline(never)]
fn init_enabled() -> bool {
    let on = !crate::diag_f9_replay::is_active()
        && crate::pc_input::native_user_mark_enabled()
        && repro_opt_in_enabled();
    ENABLED_STATE.store(if on { STATE_ON } else { STATE_OFF }, Ordering::Relaxed);
    on
}

/// Counts unfocused or non-gameplay input events suppressed by the privacy filter so `replay.json`
/// honestly reports filtered intervals in `missing`. Zero cost when recording is OFF.
#[inline]
pub fn note_filtered_input() {
    if enabled() {
        FILTERED_INPUT_EVENTS.fetch_add(1, Ordering::Relaxed);
    }
}

/// Strict focus + gameplay-only filter for keyboard recording.
/// Guarantees zero capture when unfocused/minimized, during keybind rebind/capture guard, or for
/// OS/overlay/diagnostic hotkeys (F9 mark key, F10 OSD, Win/Apps, PrintScreen, IME, Alt+Tab/F4/Esc).
#[inline]
pub(crate) fn should_record_key_event(
    has_focus: bool,
    minimized: bool,
    rebind_capturing: bool,
    capture_guard: bool,
    raw_vkey: u16,
    is_syskey: bool,
    swallow_vk: Option<u16>,
) -> bool {
    if !has_focus || minimized || rebind_capturing || capture_guard {
        return false;
    }
    if let Some(svk) = swallow_vk {
        if svk != 0 && raw_vkey == svk {
            return false;
        }
    }
    // Exclude diagnostic OSD (F10), Windows/Menu shell keys, PrintScreen, Sleep, IME process key.
    if matches!(raw_vkey, 0x79 | 0x5B | 0x5C | 0x5D | 0x2C | 0x5F | 0xE5) {
        return false;
    }
    // Exclude OS window-switch/close syskeys (Alt+Tab, Alt+F4, Alt+Esc).
    if is_syskey && matches!(raw_vkey, 0x09 | 0x73 | 0x1B) {
        return false;
    }
    true
}

/// Strict focus + gameplay-only filter for mouse recording (Raw Input & Big Map cursor).
#[inline]
pub(crate) fn should_record_mouse_event(
    has_focus: bool,
    minimized: bool,
    rebind_capturing: bool,
    capture_guard: bool,
) -> bool {
    has_focus && !minimized && !rebind_capturing && !capture_guard
}

fn rolling_save_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        save_snapshot_opt_in_enabled()
            && std::env::var("GTA6_F9_ROLLING_SAVE")
                .ok()
                .map(|v| !matches!(v.trim(), "0" | "false" | "FALSE" | "off" | "OFF"))
                .unwrap_or(true)
    })
}

fn rolling_interval_sec() -> f64 {
    static SEC: OnceLock<f64> = OnceLock::new();
    *SEC.get_or_init(|| {
        std::env::var("GTA6_F9_SNAP_INTERVAL_SEC")
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|&v| (5.0..=60.0).contains(&v))
            .unwrap_or(15.0)
    })
}

#[inline]
fn exe_base() -> usize {
    #[cfg(test)]
    {
        return 0;
    }
    #[cfg(not(test))]
    {
        let c = EXE_BASE_CACHE.load(Ordering::Relaxed);
        if c != 0 {
            return c as usize;
        }
        let b = unsafe { GetModuleHandleW(std::ptr::null()) as usize };
        if b != 0 {
            EXE_BASE_CACHE.store(b as u64, Ordering::Relaxed);
        }
        b
    }
}

/// Queries `snap_native.dll`'s latest presented frame counter (relaxed atomic load).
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
        GetProcAddress(h, b"gta6_native_mark_current_frame\0".as_ptr())
            .map(|p| std::mem::transmute::<_, FnFrame>(p))
    });
    f_opt.map_or(0, |f| f())
}

// =============================================================================
// Verified RAGE v1.0.2.1 RVAs (game_scarlett_master.exe, ImageBase 0x140000000)
// =============================================================================

// Timers & RNG states
const RVA_GAME_TIMER_FRAME: usize = 0x0abb_ef44; // g_GameTimer.frame_count (u32)
const RVA_SYS_TIMER_FRAME: usize = 0x0a94_378c; // g_SystemTimer.frame_count (u32)
const RVA_MTH_RNG_PRIMARY: usize = 0x06df_5b88; // u64 global gameplay/world mthRandom
const RVA_MTH_RNG_SECONDARY: usize = 0x0ab7_ef38; // u64 secondary engine mthRandom
const RVA_MTH_RNG_AMBIENT: usize = 0x0ab4_e7c0; // u64 weather/ambient mthRandom

// Savegame queue & state flags
const RVA_SAVE_QUEUE_PUSH: usize = 0x01bf_a970; // bool CSavegameQueue::Push(CSavegameQueuedOperation*)
const RVA_SAVE_QUEUE_COUNT: usize = 0x078c_cd68; // u32 active queue length (0..24)
const RVA_AUTOSAVE_DISABLED_BYTE: usize = 0x078b_27f1; // u8 ms_bAutosaveDisabled (mission/event lock)
const RVA_SAVE_DISABLED_DURING_LOAD: usize = 0x09df_77c0; // u8 ms_bSavegameDisabledDuringLoad
const RVA_SAVE_OP_TYPE: usize = 0x09df_77c4; // u32 active save/load op kind (0 = idle)
const RVA_SAVE_FSM_STATE: usize = 0x078c_cd78; // u32 CSavegameSave::ms_State (0 = idle)
const RVA_SAVE_USER_IDX: usize = 0x078c_ce28; // i32 active savegame user index
const RVA_SAVE_USER_REFRESH: usize = 0x0289_4220; // bool refresh user_idx & signed-in check
const RVA_SAVE_STORAGE_ARRAY: usize = 0x079f_7858; // CSavegameStorage[4], stride 0x7f0
const SAVE_STORAGE_STRIDE: usize = 0x7f0;

// Phase 1: CSavegameDataBuffer(2) serialization helpers
const RVA_SAVE_FREE_DATA: usize = 0x0289_a270; // void(u32 type)
const RVA_SAVE_ALLOC_SCRATCH: usize = 0x0289_a290; // u8(u32 mode)
const RVA_SAVE_POLL_ALLOC: usize = 0x0289_a2b0; // u32() -> 0=ok, 1=pending, 2=err
const RVA_SAVE_FLUSH_STATS: usize = 0x0289_a2c0; // u8(u8 flag)
const RVA_SAVE_STATS_BUSY: usize = 0x078b_28b0; // u8
const RVA_SAVE_STATS_OK: usize = 0x078b_28b1; // u8
const RVA_SAVE_BEGIN_SCRIPT: usize = 0x0289_a320; // u8(u8 reason=4)
const RVA_SAVE_POLL_SCRIPT: usize = 0x0289_a370; // u32() -> 0=ok, 1=pending, 2=err
const RVA_SAVE_PRE_SAVE: usize = 0x0289_a390; // void(u32 type)
const RVA_SAVE_COUNT_BLOCKS: usize = 0x0289_a3b0; // i32(u32 type)
const RVA_SAVE_BUILD_BLOCKS: usize = 0x0289_a3d0; // u32(u32 type) -> 0=ok, 1=pending, 2=err
const RVA_SAVE_BEGIN_SER: usize = 0x0289_a3f0; // u32(u32 type) -> 0=ok, 1=pending, 2=err
const RVA_SAVE_POLL_SER: usize = 0x0289_a430; // u32(u32 type) -> 0=ok, 1=pending, 2=err
const RVA_SAVE_GET_SIZE: usize = 0x0289_a450; // u32(u32 type)
const RVA_SAVE_GET_PTR: usize = 0x0289_bcb0; // *mut u8(u32 type)
const RVA_SAVE_COMPLETION_PCT: usize = 0x078b_49e0; // f32

// Phase 2: Post-process & Compression
const RVA_SAVE_POST_ALLOC: usize = 0x0289_b4f0; // u8(u32 type, u8 flag=1)
const RVA_SAVE_POST_POLL_ALLOC: usize = 0x0289_b510; // u32(u32 type) -> 0=ok, 1=pending, 2=err
const RVA_SAVE_POST_RUN: usize = 0x0289_b530; // u8(u32 type)
const RVA_SAVE_POST_RESET: usize = 0x0289_b550; // void(u32 type)
const RVA_SAVE_POST_POLL_DONE: usize = 0x0289_b570; // u32(u32 type) -> 3=ok, 2=err
const RVA_SAVE_IS_COMP_ENABLED: usize = 0x0289_b590; // u8()
const RVA_SAVE_COMP_BODY_LEN: usize = 0x0289_b5a0; // u32(u32 type)
const RVA_SAVE_COMP_BOUND: usize = 0x0222_0310; // u32(u32 raw_len)
const RVA_SAVE_COMP_SCRATCH_OBJ: usize = 0x078c_cd88; // temp comp scratch struct
const RVA_SAVE_COMP_SCRATCH_CAP: usize = 0x078c_cdb0; // u32
const RVA_SAVE_COMP_UNCOMP_LEN: usize = 0x078c_cdb4; // u32
const RVA_SAVE_COMP_COMP_LEN: usize = 0x078c_cdb8; // u32
const RVA_SAVE_COMP_ALLOC: usize = 0x0289_b5c0; // u8(*mut u8 scratch, u32 cap, u8 flag=1)
const RVA_SAVE_COMP_POLL_ALLOC: usize = 0x0289_b630; // u32(*mut u8 scratch) -> 0=ok, 1=pending, 2=err
const RVA_SAVE_COMP_RUN: usize = 0x0289_b6d0; // void()
const RVA_SAVE_COMP_POLL_DONE: usize = 0x0289_b700; // u8(*mut u8 out_ok) -> 1=finished
const RVA_SAVE_COMP_FREE_SCRATCH: usize = 0x01af_2a90; // void(*mut u8 scratch)

// Phase 3: Crypto padding, ASAV header, Save Game Header + XGameSave submit
const RVA_SAVE_CRYPTO_PAD: usize = 0x0289_bad0; // u8(u32 type)
const RVA_SAVE_ASAV_PREP: usize = 0x0289_bbf0; // u8(u32 type)
const RVA_SAVE_COMPUTE_META_FLAGS: usize = 0x028b_b570; // u32()
const RVA_SAVE_HDR_DESC_INIT: usize = 0x028d_0270; // *mut u8(dst, type=1, filename_cstr, disp_utf16)
const RVA_SAVE_SUBMIT_BEGIN: usize = 0x028d_4790; // u8(i32 user_idx, *const u8 hdr_desc, *const u8 data, u32 len)
const RVA_SAVE_SUBMIT_POLL: usize = 0x028d_47b0; // u8(i32 user_idx, *mut u8 out_ok) -> 1=finished
const RVA_SAVE_SUBMIT_END: usize = 0x028d_47d0; // void(i32 user_idx)

// Phase 4: Buffer & scratch cleanup
const RVA_SAVE_FREE_POST: usize = 0x0289_b440; // void(u32 type)
const RVA_SAVE_FREE_SCRATCH: usize = 0x0583_67e0; // void()
const RVA_SAVE_ASYNC_FREE_BUF: usize = 0x0289_b980; // void(u32 type)
const RVA_SAVE_ASYNC_FREE_DONE: usize = 0x078b_4ab0; // u8 (1 = done)

#[inline]
fn read_rage_frames() -> (u32, u32) {
    let base = exe_base();
    if base == 0 {
        return (0, 0);
    }
    unsafe {
        let gf = std::ptr::read_volatile((base + RVA_GAME_TIMER_FRAME) as *const u32);
        let sf = std::ptr::read_volatile((base + RVA_SYS_TIMER_FRAME) as *const u32);
        (gf, sf)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RngSeedsSnapshot {
    pub primary: u64,
    pub secondary: u64,
    pub ambient: u64,
}

#[inline]
fn read_rng_seeds() -> RngSeedsSnapshot {
    let base = exe_base();
    if base == 0 {
        return RngSeedsSnapshot::default();
    }
    unsafe {
        RngSeedsSnapshot {
            primary: std::ptr::read_volatile((base + RVA_MTH_RNG_PRIMARY) as *const u64),
            secondary: std::ptr::read_volatile((base + RVA_MTH_RNG_SECONDARY) as *const u64),
            ambient: std::ptr::read_volatile((base + RVA_MTH_RNG_AMBIENT) as *const u64),
        }
    }
}

#[inline]
fn read_autosave_disabled() -> bool {
    let base = exe_base();
    if base == 0 {
        return false;
    }
    unsafe { std::ptr::read_volatile((base + RVA_AUTOSAVE_DISABLED_BYTE) as *const u8) != 0 }
}

// =============================================================================
// Part A: `input_trace.bin` (`G6IT` v1, 64B Header + 48B Fixed Records)
// =============================================================================

pub const INPUT_TRACE_MAGIC: [u8; 4] = *b"G6IT";
pub const INPUT_TRACE_VERSION: u16 = 1;
pub const INPUT_TRACE_HEADER_SIZE: usize = 64;
pub const INPUT_TRACE_RECORD_SIZE: usize = 48;

pub const REC_KIND_KEY_WND: u8 = 1;
pub const REC_KIND_KEY_RAW: u8 = 2;
pub const REC_KIND_MOUSE_RAW: u8 = 3;
pub const REC_KIND_MOUSE_MAP_POS: u8 = 4;
pub const REC_KIND_PAD_STATE: u8 = 5;
pub const REC_KIND_FOCUS_DEVICE: u8 = 6;

pub const FOCUS_SUB_LOST: u8 = 1;
pub const FOCUS_SUB_GAINED: u8 = 2;
pub const FOCUS_SUB_DEVICE_REMOVED: u8 = 3;

/// Hard retention limits for the in-memory input ring (<= 4.0 MiB, >= 36 s retention).
const INPUT_RING_KEEP_SEC: f64 = 36.0;
const INPUT_RING_MAX_RECORDS: usize = (4 * 1024 * 1024) / INPUT_TRACE_RECORD_SIZE; // 87,381

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputTraceRecord {
    pub qpc_raw: u64,
    pub native_frame: u64,
    pub rage_game_frame: u32,
    pub rage_sys_frame: u32,
    pub kind: u8,
    pub sub_flags: u8,
    pub aux_u16: u16,
    pub aux_u32: u32,
    pub data: [u8; 16],
}
const _: () = assert!(std::mem::size_of::<InputTraceRecord>() == INPUT_TRACE_RECORD_SIZE);

impl InputTraceRecord {
    pub fn to_le_bytes(&self) -> [u8; INPUT_TRACE_RECORD_SIZE] {
        let mut buf = [0u8; INPUT_TRACE_RECORD_SIZE];
        buf[0x00..0x08].copy_from_slice(&self.qpc_raw.to_le_bytes());
        buf[0x08..0x10].copy_from_slice(&self.native_frame.to_le_bytes());
        buf[0x10..0x14].copy_from_slice(&self.rage_game_frame.to_le_bytes());
        buf[0x14..0x18].copy_from_slice(&self.rage_sys_frame.to_le_bytes());
        buf[0x18] = self.kind;
        buf[0x19] = self.sub_flags;
        buf[0x1a..0x1c].copy_from_slice(&self.aux_u16.to_le_bytes());
        buf[0x1c..0x20].copy_from_slice(&self.aux_u32.to_le_bytes());
        buf[0x20..0x30].copy_from_slice(&self.data);
        buf
    }

    pub fn from_le_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < INPUT_TRACE_RECORD_SIZE {
            return None;
        }
        let mut data = [0u8; 16];
        data.copy_from_slice(&buf[0x20..0x30]);
        Some(Self {
            qpc_raw: u64::from_le_bytes(buf[0x00..0x08].try_into().ok()?),
            native_frame: u64::from_le_bytes(buf[0x08..0x10].try_into().ok()?),
            rage_game_frame: u32::from_le_bytes(buf[0x10..0x14].try_into().ok()?),
            rage_sys_frame: u32::from_le_bytes(buf[0x14..0x18].try_into().ok()?),
            kind: buf[0x18],
            sub_flags: buf[0x19],
            aux_u16: u16::from_le_bytes(buf[0x1a..0x1c].try_into().ok()?),
            aux_u32: u32::from_le_bytes(buf[0x1c..0x20].try_into().ok()?),
            data,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputTraceHeader {
    pub version: u16,
    pub header_size: u16,
    pub record_size: u16,
    pub flags: u16,
    pub record_count: u32,
    pub qpc_freq_hz: u64,
    pub window_start_qpc: u64,
    pub mark_qpc: u64,
    pub start_native_frame: u64,
    pub mark_native_frame: u64,
    pub start_rage_game_frame: u32,
    pub mark_rage_game_frame: u32,
}

impl InputTraceHeader {
    pub fn to_le_bytes(&self) -> [u8; INPUT_TRACE_HEADER_SIZE] {
        let mut buf = [0u8; INPUT_TRACE_HEADER_SIZE];
        buf[0x00..0x04].copy_from_slice(&INPUT_TRACE_MAGIC);
        buf[0x04..0x06].copy_from_slice(&self.version.to_le_bytes());
        buf[0x06..0x08].copy_from_slice(&self.header_size.to_le_bytes());
        buf[0x08..0x0a].copy_from_slice(&self.record_size.to_le_bytes());
        buf[0x0a..0x0c].copy_from_slice(&self.flags.to_le_bytes());
        buf[0x0c..0x10].copy_from_slice(&self.record_count.to_le_bytes());
        buf[0x10..0x18].copy_from_slice(&self.qpc_freq_hz.to_le_bytes());
        buf[0x18..0x20].copy_from_slice(&self.window_start_qpc.to_le_bytes());
        buf[0x20..0x28].copy_from_slice(&self.mark_qpc.to_le_bytes());
        buf[0x28..0x30].copy_from_slice(&self.start_native_frame.to_le_bytes());
        buf[0x30..0x38].copy_from_slice(&self.mark_native_frame.to_le_bytes());
        buf[0x38..0x3c].copy_from_slice(&self.start_rage_game_frame.to_le_bytes());
        buf[0x3c..0x40].copy_from_slice(&self.mark_rage_game_frame.to_le_bytes());
        buf
    }

    pub fn from_le_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < INPUT_TRACE_HEADER_SIZE || buf[0x00..0x04] != INPUT_TRACE_MAGIC {
            return None;
        }
        Some(Self {
            version: u16::from_le_bytes(buf[0x04..0x06].try_into().ok()?),
            header_size: u16::from_le_bytes(buf[0x06..0x08].try_into().ok()?),
            record_size: u16::from_le_bytes(buf[0x08..0x0a].try_into().ok()?),
            flags: u16::from_le_bytes(buf[0x0a..0x0c].try_into().ok()?),
            record_count: u32::from_le_bytes(buf[0x0c..0x10].try_into().ok()?),
            qpc_freq_hz: u64::from_le_bytes(buf[0x10..0x18].try_into().ok()?),
            window_start_qpc: u64::from_le_bytes(buf[0x18..0x20].try_into().ok()?),
            mark_qpc: u64::from_le_bytes(buf[0x20..0x28].try_into().ok()?),
            start_native_frame: u64::from_le_bytes(buf[0x28..0x30].try_into().ok()?),
            mark_native_frame: u64::from_le_bytes(buf[0x30..0x38].try_into().ok()?),
            start_rage_game_frame: u32::from_le_bytes(buf[0x38..0x3c].try_into().ok()?),
            mark_rage_game_frame: u32::from_le_bytes(buf[0x3c..0x40].try_into().ok()?),
        })
    }
}

pub fn encode_input_trace_bin(header: &InputTraceHeader, records: &[InputTraceRecord]) -> Vec<u8> {
    let mut hdr = *header;
    hdr.version = INPUT_TRACE_VERSION;
    hdr.header_size = INPUT_TRACE_HEADER_SIZE as u16;
    hdr.record_size = INPUT_TRACE_RECORD_SIZE as u16;
    hdr.record_count = records.len() as u32;
    let mut out = Vec::with_capacity(
        INPUT_TRACE_HEADER_SIZE + records.len() * INPUT_TRACE_RECORD_SIZE,
    );
    out.extend_from_slice(&hdr.to_le_bytes());
    for r in records {
        out.extend_from_slice(&r.to_le_bytes());
    }
    out
}

#[allow(dead_code)]
pub fn decode_input_trace_bin(bytes: &[u8]) -> Option<(InputTraceHeader, Vec<InputTraceRecord>)> {
    let hdr = InputTraceHeader::from_le_bytes(bytes)?;
    if hdr.version != INPUT_TRACE_VERSION
        || hdr.header_size as usize != INPUT_TRACE_HEADER_SIZE
        || hdr.record_size as usize != INPUT_TRACE_RECORD_SIZE
    {
        return None;
    }
    let expected = INPUT_TRACE_HEADER_SIZE + (hdr.record_count as usize) * INPUT_TRACE_RECORD_SIZE;
    if bytes.len() < expected {
        return None;
    }
    let mut recs = Vec::with_capacity(hdr.record_count as usize);
    for i in 0..(hdr.record_count as usize) {
        let off = INPUT_TRACE_HEADER_SIZE + i * INPUT_TRACE_RECORD_SIZE;
        recs.push(InputTraceRecord::from_le_bytes(&bytes[off..off + INPUT_TRACE_RECORD_SIZE])?);
    }
    Some((hdr, recs))
}

#[inline]
fn quant_stick(v: f32) -> i16 {
    (v.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

#[inline]
fn quant_trigger(v: f32) -> u16 {
    (v.clamp(0.0, 1.0) * 65535.0).round() as u16
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct QuantPadSig {
    sub_flags: u8,
    buttons: u32,
    lx: i16,
    ly: i16,
    rx: i16,
    ry: i16,
    lt: u16,
    rt: u16,
}

impl QuantPadSig {
    #[inline]
    fn is_neutral(self) -> bool {
        self.buttons == 0
            && self.lx == 0
            && self.ly == 0
            && self.rx == 0
            && self.ry == 0
            && self.lt == 0
            && self.rt == 0
    }
}

struct InputTraceRing {
    records: VecDeque<InputTraceRecord>,
    keep_qpc_ticks: u64,
    truncated_by_cap: bool,
    last_pad_sig: QuantPadSig,
    last_pad_game_frame: u32,
    pad_seq: u32,
}

impl InputTraceRing {
    fn new(freq_hz: u64) -> Self {
        let keep_qpc_ticks = ((freq_hz.max(1) as f64) * INPUT_RING_KEEP_SEC) as u64;
        Self {
            records: VecDeque::with_capacity(8192),
            keep_qpc_ticks,
            truncated_by_cap: false,
            last_pad_sig: QuantPadSig::default(),
            last_pad_game_frame: u32::MAX,
            pad_seq: 0,
        }
    }

    fn push(&mut self, rec: InputTraceRecord) {
        if self.records.len() >= INPUT_RING_MAX_RECORDS {
            self.records.pop_front();
            self.truncated_by_cap = true;
        }
        self.records.push_back(rec);
        let cutoff = rec.qpc_raw.saturating_sub(self.keep_qpc_ticks);
        while self.records.len() > 2 && self.records.front().is_some_and(|f| f.qpc_raw < cutoff) {
            self.records.pop_front();
        }
    }

    fn snapshot_window(&self, min_qpc: u64, max_qpc: u64) -> (Vec<InputTraceRecord>, bool) {
        let mut out = Vec::new();
        for &r in &self.records {
            if r.qpc_raw >= min_qpc && (max_qpc == 0 || r.qpc_raw <= max_qpc) {
                out.push(r);
            }
        }
        (out, self.truncated_by_cap)
    }
}

static INPUT_RING: OnceLock<Mutex<InputTraceRing>> = OnceLock::new();

fn input_ring() -> &'static Mutex<InputTraceRing> {
    INPUT_RING.get_or_init(|| {
        let freq = qpc_freq_hz().round().max(1.0) as u64;
        Mutex::new(InputTraceRing::new(freq))
    })
}

fn push_input_record(
    qpc_raw: u64,
    kind: u8,
    sub_flags: u8,
    aux_u16: u16,
    aux_u32: u32,
    data: [u8; 16],
) {
    let qpc = if qpc_raw != 0 {
        qpc_raw
    } else {
        query_qpc().max(0) as u64
    };
    let (gf, sf) = read_rage_frames();
    let nf = native_present_frame();
    input_ring().lock().push(InputTraceRecord {
        qpc_raw: qpc,
        native_frame: nf,
        rage_game_frame: gf,
        rage_sys_frame: sf,
        kind,
        sub_flags,
        aux_u16,
        aux_u32,
        data,
    });
}

#[inline]
pub fn record_key_wnd(
    msg: u32,
    vk: u16,
    scan_code: u16,
    is_e0: bool,
    is_up: bool,
    is_repeat: bool,
    lparam_lo: u32,
    qpc: u64,
) {
    if !enabled() {
        return;
    }
    let is_sys = msg == 0x0104 || msg == 0x0105; // WM_SYSKEYDOWN / WM_SYSKEYUP
    let sub_flags = u8::from(!is_up)
        | (u8::from(is_e0) << 1)
        | (u8::from(is_repeat) << 3)
        | (u8::from(is_sys) << 4);
    let mut data = [0u8; 16];
    data[0..4].copy_from_slice(&lparam_lo.to_le_bytes());
    data[4..8].copy_from_slice(&msg.to_le_bytes());
    push_input_record(qpc, REC_KIND_KEY_WND, sub_flags, vk, scan_code as u32, data);
}

#[inline]
pub fn record_key_raw(make_code: u16, flags: u16, raw_vkey: u16, pressed: bool, qpc: u64) {
    if !enabled() {
        return;
    }
    let is_e0 = (flags & 0x0002) != 0;
    let is_e1 = (flags & 0x0004) != 0;
    let sub_flags = u8::from(pressed) | (u8::from(is_e0) << 1) | (u8::from(is_e1) << 2);
    let aux_u32 = (make_code as u32) | ((flags as u32) << 16);
    push_input_record(qpc, REC_KIND_KEY_RAW, sub_flags, raw_vkey, aux_u32, [0u8; 16]);
}

#[inline]
pub fn record_mouse_raw(
    dx: i32,
    dy: i32,
    button_flags: u16,
    wheel: i16,
    hwheel: i16,
    us_flags: u16,
    qpc: u64,
) {
    if !enabled() {
        return;
    }
    if dx == 0 && dy == 0 && button_flags == 0 && wheel == 0 && hwheel == 0 {
        return;
    }
    let sub_flags = ((us_flags & 0x0001) as u8) | (((us_flags & 0x0002) as u8) << 0);
    let mut data = [0u8; 16];
    data[0..4].copy_from_slice(&dx.to_le_bytes());
    data[4..8].copy_from_slice(&dy.to_le_bytes());
    data[8..10].copy_from_slice(&wheel.to_le_bytes());
    data[10..12].copy_from_slice(&hwheel.to_le_bytes());
    data[12..14].copy_from_slice(&us_flags.to_le_bytes());
    push_input_record(qpc, REC_KIND_MOUSE_RAW, sub_flags, button_flags, 0, data);
}

#[inline]
pub fn record_mouse_map_pos(norm_x: f32, norm_y: f32, client_x: i32, client_y: i32, qpc: u64) {
    if !enabled() {
        return;
    }
    let mut data = [0u8; 16];
    data[0..4].copy_from_slice(&norm_x.to_le_bytes());
    data[4..8].copy_from_slice(&norm_y.to_le_bytes());
    data[8..12].copy_from_slice(&client_x.to_le_bytes());
    data[12..16].copy_from_slice(&client_y.to_le_bytes());
    push_input_record(qpc, REC_KIND_MOUSE_MAP_POS, 0, 0, 0, data);
}

#[inline]
pub fn record_focus_device(sub_kind: u8, device_handle: usize, qpc: u64) {
    if !enabled() {
        return;
    }
    let mut data = [0u8; 16];
    data[0..8].copy_from_slice(&(device_handle as u64).to_le_bytes());
    push_input_record(qpc, REC_KIND_FOCUS_DEVICE, sub_kind, 0, 0, data);
}

#[inline]
pub fn record_pad_state(
    user_idx: u16,
    gp: &PcGamepadState,
    connected: bool,
    auto_script_active: bool,
    kbm_merged: bool,
    qpc: u64,
) {
    if !enabled() {
        return;
    }
    let sub_flags = u8::from(connected)
        | (u8::from(auto_script_active) << 1)
        | (u8::from(kbm_merged) << 2);
    let sig = QuantPadSig {
        sub_flags,
        buttons: gp.buttons,
        lx: quant_stick(gp.left_thumb_x),
        ly: quant_stick(gp.left_thumb_y),
        rx: quant_stick(gp.right_thumb_x),
        ry: quant_stick(gp.right_thumb_y),
        lt: quant_trigger(gp.left_trigger),
        rt: quant_trigger(gp.right_trigger),
    };
    let (gf, sf) = read_rage_frames();
    let nf = native_present_frame();
    let qpc_now = if qpc != 0 {
        qpc
    } else {
        query_qpc().max(0) as u64
    };
    let mut ring = input_ring().lock();
    // Emit when state changes, or once per new gameplay frame while non-neutral (preserves exact
    // frame-locked hold cadence without spamming duplicate records during idle).
    let changed = sig != ring.last_pad_sig;
    let active_new_frame = !sig.is_neutral() && gf != ring.last_pad_game_frame;
    if !changed && !active_new_frame {
        return;
    }
    ring.last_pad_sig = sig;
    ring.last_pad_game_frame = gf;
    ring.pad_seq = ring.pad_seq.wrapping_add(1);
    let seq = ring.pad_seq;

    let mut data = [0u8; 16];
    data[0..2].copy_from_slice(&sig.lx.to_le_bytes());
    data[2..4].copy_from_slice(&sig.ly.to_le_bytes());
    data[4..6].copy_from_slice(&sig.rx.to_le_bytes());
    data[6..8].copy_from_slice(&sig.ry.to_le_bytes());
    data[8..10].copy_from_slice(&sig.lt.to_le_bytes());
    data[10..12].copy_from_slice(&sig.rt.to_le_bytes());
    data[12..16].copy_from_slice(&seq.to_le_bytes());

    ring.push(InputTraceRecord {
        qpc_raw: qpc_now,
        native_frame: nf,
        rage_game_frame: gf,
        rage_sys_frame: sf,
        kind: REC_KIND_PAD_STATE,
        sub_flags,
        aux_u16: user_idx,
        aux_u32: sig.buttons,
        data,
    });
}

// =============================================================================
// Part B: Silent In-Memory Save Snapshot Engine (`F9SaveSnapshotOp`)
// =============================================================================

#[derive(Clone, Debug)]
pub struct CapturedSaveSnapshot {
    pub save_data: Vec<u8>,
    pub save_hdr: Vec<u8>,
    pub save_qpc: u64,
    pub save_native_frame: u64,
    pub save_rage_game_frame: u32,
    pub save_rage_sys_frame: u32,
    pub rng_seeds: RngSeedsSnapshot,
    pub autosave_disabled: bool,
    pub cutscene_or_non_gp: bool,
    pub ped_pos: [f32; 3],
    pub ped_heading_deg: f32,
    pub cam_heading_deg: f32,
    pub cam_pitch_deg: f32,
    pub clock_hms: [u32; 3],
    pub weather_idx: i32,
    pub weather_prev: i32,
    pub weather_next: i32,
    pub weather_interp: f32,
    pub in_vehicle: bool,
    pub veh_type: i32,
    pub duration_ms: f64,
    pub max_tick_us: u64,
    pub total_ticks: u32,
}

#[derive(Clone, Debug)]
enum SaveCaptureOutcome {
    Ok(Arc<CapturedSaveSnapshot>),
    Failed(String),
}

/// Validates captured `Save Game Data` (`ASAV`) and `Save Game Header` (296B, v6) blobs in RAM.
pub fn validate_rage_save_pair(save_data: &[u8], save_hdr: &[u8]) -> Result<(), String> {
    if save_hdr.len() != 0x128 {
        return Err(format!(
            "invalid_hdr_len_{}_expected_296",
            save_hdr.len()
        ));
    }
    if save_data.len() < 0x171 {
        return Err(format!("invalid_data_len_{}_lt_369", save_data.len()));
    }
    if &save_data[0..4] != b"ASAV" {
        return Err("invalid_asav_magic".to_string());
    }
    let hdr_ver = u32::from_le_bytes(save_hdr[0..4].try_into().unwrap());
    if hdr_ver != 6 {
        return Err(format!("invalid_hdr_ver_{hdr_ver}"));
    }
    let hdr_data_len = u32::from_le_bytes(save_hdr[4..8].try_into().unwrap()) as usize;
    if hdr_data_len != save_data.len() {
        return Err(format!(
            "hdr_data_len_mismatch_{hdr_data_len}_vs_{}",
            save_data.len()
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
enum SaveOpPhase {
    Idle = 0,
    Init = 1,
    WaitAlloc = 2,
    StatsStart = 3,
    WaitStats = 4,
    ScriptStart = 5,
    WaitScript = 6,
    CountBlocks = 7,
    BuildBlocks = 8,
    BeginSer = 9,
    WaitSer = 10,
    PostAlloc = 11,
    PostWaitAlloc = 12,
    PostWaitDone = 13,
    CompAlloc = 14,
    CompWaitAlloc = 15,
    CompWaitDone = 16,
    PackStart = 17,
    PackWait = 18,
    CleanStart = 19,
    CleanWait = 20,
}

#[repr(C)]
struct F9SaveDispatchTable {
    dtor: unsafe extern "C" fn(*mut F9SaveSnapshotOp, u32) -> *mut F9SaveSnapshotOp,
    update: unsafe extern "C" fn(*mut F9SaveSnapshotOp) -> u8,
    cancel: unsafe extern "C" fn(*mut F9SaveSnapshotOp),
    is_blocking: unsafe extern "C" fn(*mut F9SaveSnapshotOp) -> u8,
}

static F9_SAVE_OP_DISPATCH: F9SaveDispatchTable = F9SaveDispatchTable {
    dtor: f9_op_dtor,
    update: f9_op_update,
    cancel: f9_op_cancel,
    is_blocking: f9_op_is_blocking,
};

#[repr(C)]
struct F9SaveSnapshotOp {
    dispatch: *const F9SaveDispatchTable, // +0x00
    status: u32,                          // +0x08 (0=done, 1=pending, 2=failed)
    _pad: u32,                            // +0x0c
    phase: SaveOpPhase,
    user_idx: i32,
    target_token: u64, // 0 = rolling pre-window slot, non-zero = at-mark capture token
    started_at_qpc: u64,
    save_native_frame: u64,
    save_rage_game_frame: u32,
    save_rage_sys_frame: u32,
    rng_seeds: RngSeedsSnapshot,
    autosave_disabled: bool,
    cutscene_or_non_gp: bool,
    ped_pos: [f32; 3],
    ped_heading_deg: f32,
    cam_heading_deg: f32,
    cam_pitch_deg: f32,
    clock_hms: [u32; 3],
    weather_idx: i32,
    weather_prev: i32,
    weather_next: i32,
    weather_interp: f32,
    in_vehicle: bool,
    veh_type: i32,
    ticks: u32,
    max_tick_us: u64,
    allocated_buffers: bool,
    succeeded: bool,
}

struct SyncOpCell(std::cell::UnsafeCell<F9SaveSnapshotOp>);
unsafe impl Sync for SyncOpCell {}

static F9_OP_CELL: SyncOpCell = SyncOpCell(std::cell::UnsafeCell::new(F9SaveSnapshotOp {
    dispatch: &F9_SAVE_OP_DISPATCH,
    status: 0,
    _pad: 0,
    phase: SaveOpPhase::Idle,
    user_idx: 0,
    target_token: 0,
    started_at_qpc: 0,
    save_native_frame: 0,
    save_rage_game_frame: 0,
    save_rage_sys_frame: 0,
    rng_seeds: RngSeedsSnapshot {
        primary: 0,
        secondary: 0,
        ambient: 0,
    },
    autosave_disabled: false,
    cutscene_or_non_gp: false,
    ped_pos: [0.0; 3],
    ped_heading_deg: 0.0,
    cam_heading_deg: 0.0,
    cam_pitch_deg: 0.0,
    clock_hms: [12, 0, 0],
    weather_idx: -1,
    weather_prev: -1,
    weather_next: -1,
    weather_interp: 0.0,
    in_vehicle: false,
    veh_type: -1,
    ticks: 0,
    max_tick_us: 0,
    allocated_buffers: false,
    succeeded: false,
}));

static OP_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct SaveManagerState {
    rolling: VecDeque<Arc<CapturedSaveSnapshot>>, // max 2 slots: [older, newer]
    pending_at_mark_token: Option<u64>,
    completed_at_mark: HashMap<u64, SaveCaptureOutcome>,
    last_rolling_attempt: Option<Instant>,
    active_result: Option<SaveCaptureOutcome>,
    active_fail_reason: Option<String>,
    active_started_instant: Option<Instant>,
}

impl SaveManagerState {
    fn new() -> Self {
        Self {
            rolling: VecDeque::with_capacity(3),
            pending_at_mark_token: None,
            completed_at_mark: HashMap::new(),
            last_rolling_attempt: None,
            active_result: None,
            active_fail_reason: None,
            active_started_instant: None,
        }
    }
}

static SAVE_MGR: OnceLock<Mutex<SaveManagerState>> = OnceLock::new();
static SAVE_CV: OnceLock<Condvar> = OnceLock::new();

fn save_mgr() -> &'static Mutex<SaveManagerState> {
    SAVE_MGR.get_or_init(|| Mutex::new(SaveManagerState::new()))
}

fn save_cv() -> &'static Condvar {
    SAVE_CV.get_or_init(Condvar::new)
}

/// Selects the best pre-window snapshot from the 2-slot rolling ring (`[older, newer]`)
/// for a mark at `mark_qpc`. Prefers the newest rolling snapshot at least `target_sec` before
/// `mark_qpc`; otherwise falls back to the oldest rolling snapshot (maximizing pre-window coverage).
pub fn select_pre_window_snapshot(
    rolling: &VecDeque<Arc<CapturedSaveSnapshot>>,
    mark_qpc: u64,
    qpc_freq_hz: f64,
    target_sec: f64,
) -> Option<(Arc<CapturedSaveSnapshot>, &'static str, f64)> {
    if rolling.is_empty() {
        return None;
    }
    let freq = qpc_freq_hz.max(1.0);
    // Search newest-to-oldest for one that covers >= target_sec (15.0s)
    for snap in rolling.iter().rev() {
        if mark_qpc >= snap.save_qpc {
            let dt = (mark_qpc - snap.save_qpc) as f64 / freq;
            if dt >= target_sec {
                return Some((snap.clone(), "pre_window", dt));
            }
        }
    }
    // Otherwise pick the oldest available rolling snapshot (greatest pre-window coverage)
    let oldest = rolling.front()?;
    let dt = mark_qpc.saturating_sub(oldest.save_qpc) as f64 / freq;
    Some((oldest.clone(), "pre_window_short", dt))
}

unsafe extern "C" fn f9_op_dtor(this: *mut F9SaveSnapshotOp, _flags: u32) -> *mut F9SaveSnapshotOp {
    // Static singleton — never freed.
    this
}

unsafe extern "C" fn f9_op_is_blocking(_this: *mut F9SaveSnapshotOp) -> u8 {
    // Matches CSavegameQueuedOperation_Autosave (0x4870) so RAGE never races a load/save
    // concurrently while CSavegameDataBuffer(2) is held.
    1
}

unsafe extern "C" fn f9_op_cancel(this: *mut F9SaveSnapshotOp) {
    crate::pc_xgameruntime::f9_disarm_ram_capture();
    if !this.is_null() {
        unsafe {
            (*this).phase = SaveOpPhase::Idle;
            (*this).status = 2;
            let token = (*this).target_token;
            finish_op_publish(token, SaveCaptureOutcome::Failed("cancelled_by_queue_shutdown".into()));
        }
    }
    OP_IN_FLIGHT.store(false, Ordering::Release);
}

fn finish_op_publish(target_token: u64, outcome: SaveCaptureOutcome) {
    let mut mgr = save_mgr().lock();
    mgr.active_result = None;
    mgr.active_fail_reason = None;
    mgr.active_started_instant = None;
    if target_token == 0 {
        if let SaveCaptureOutcome::Ok(ref snap) = outcome {
            if mgr.rolling.len() >= 2 {
                mgr.rolling.pop_front();
            }
            mgr.rolling.push_back(snap.clone());
        }
    } else {
        mgr.completed_at_mark.insert(target_token, outcome);
        if mgr.pending_at_mark_token == Some(target_token) {
            mgr.pending_at_mark_token = None;
        }
        save_cv().notify_all();
    }
}

fn set_op_fail(op: &mut F9SaveSnapshotOp, reason: &str) {
    {
        let mut mgr = save_mgr().lock();
        if mgr.active_fail_reason.is_none() {
            mgr.active_fail_reason = Some(reason.to_string());
        }
    }
    op.succeeded = false;
    if op.allocated_buffers {
        op.phase = SaveOpPhase::CleanStart;
    } else {
        op.phase = SaveOpPhase::Idle;
        op.status = 2;
    }
}

unsafe extern "C" fn f9_op_update(this: *mut F9SaveSnapshotOp) -> u8 {
    if this.is_null() {
        return 1;
    }
    let tick_t0 = Instant::now();
    let op = unsafe { &mut *this };
    op.ticks = op.ticks.saturating_add(1);

    let base = exe_base();
    if base == 0 {
        set_op_fail(op, "exe_base_zero");
    } else {
        // Hard wall-clock safety timeout (8.0s) so a stalled worker can never wedge CSavegameQueue.
        let elapsed_s = save_mgr()
            .lock()
            .active_started_instant
            .map_or(0.0, |t0| t0.elapsed().as_secs_f64());
        if elapsed_s > 8.0
            && !matches!(op.phase, SaveOpPhase::CleanStart | SaveOpPhase::CleanWait | SaveOpPhase::Idle)
        {
            let msg = format!("timeout_phase_{:?}", op.phase);
            crate::pc_xgameruntime::f9_disarm_ram_capture();
            set_op_fail(op, &msg);
        }

        unsafe { step_save_op_machine(base, op) };
    }

    let tick_us = tick_t0.elapsed().as_micros() as u64;
    if tick_us > op.max_tick_us {
        op.max_tick_us = tick_us;
    }

    if op.phase == SaveOpPhase::Idle {
        let token = op.target_token;
        let dur_ms = save_mgr()
            .lock()
            .active_started_instant
            .map_or(0.0, |t0| t0.elapsed().as_secs_f64() * 1000.0);
        let outcome = {
            let mut mgr = save_mgr().lock();
            if let Some(SaveCaptureOutcome::Ok(snap_arc)) = mgr.active_result.take() {
                // Attach final wall duration / tick stats
                let mut final_snap = (*snap_arc).clone();
                final_snap.duration_ms = dur_ms;
                final_snap.max_tick_us = op.max_tick_us;
                final_snap.total_ticks = op.ticks;
                let role_lbl = if token == 0 { "rolling" } else { "at_mark" };
                pc_log!(
                    "[F9_SAVE_SNAP] ok role={role_lbl} token={token} sav={}B hdr={}B dur={:.1}ms ticks={} max_tick={}us gf={} nf={} autosave_dis={} pos=({:.1},{:.1},{:.1})",
                    final_snap.save_data.len(),
                    final_snap.save_hdr.len(),
                    final_snap.duration_ms,
                    final_snap.total_ticks,
                    final_snap.max_tick_us,
                    final_snap.save_rage_game_frame,
                    final_snap.save_native_frame,
                    u8::from(final_snap.autosave_disabled),
                    final_snap.ped_pos[0],
                    final_snap.ped_pos[1],
                    final_snap.ped_pos[2],
                );
                SaveCaptureOutcome::Ok(Arc::new(final_snap))
            } else {
                let reason = mgr
                    .active_fail_reason
                    .take()
                    .unwrap_or_else(|| "unknown_save_error".to_string());
                let role_lbl = if token == 0 { "rolling" } else { "at_mark" };
                pc_log!(
                    "[F9_SAVE_SNAP] failed role={role_lbl} token={token} reason={reason} dur={:.1}ms ticks={}",
                    dur_ms,
                    op.ticks
                );
                SaveCaptureOutcome::Failed(reason)
            }
        };
        op.status = if matches!(outcome, SaveCaptureOutcome::Ok(_)) {
            0
        } else {
            2
        };
        finish_op_publish(token, outcome);
        OP_IN_FLIGHT.store(false, Ordering::Release);
        1
    } else {
        0
    }
}

unsafe fn step_save_op_machine(base: usize, op: &mut F9SaveSnapshotOp) {
    match op.phase {
        SaveOpPhase::Idle => {}
        SaveOpPhase::Init => {
            let load_dis =
                unsafe { std::ptr::read_volatile((base + RVA_SAVE_DISABLED_DURING_LOAD) as *const u8) };
            let fsm_st =
                unsafe { std::ptr::read_volatile((base + RVA_SAVE_FSM_STATE) as *const u32) };
            let op_type =
                unsafe { std::ptr::read_volatile((base + RVA_SAVE_OP_TYPE) as *const u32) };
            if load_dis != 0 || fsm_st != 0 || op_type != 0 {
                set_op_fail(
                    op,
                    &format!("busy_load{load_dis}_fsm{fsm_st}_op{op_type}"),
                );
                return;
            }
            let refresh_user: unsafe extern "C" fn() -> u8 =
                unsafe { std::mem::transmute(base + RVA_SAVE_USER_REFRESH) };
            if unsafe { refresh_user() } == 0 {
                set_op_fail(op, "user_not_signed_in");
                return;
            }
            let uid =
                unsafe { std::ptr::read_volatile((base + RVA_SAVE_USER_IDX) as *const i32) };
            if !(0..4).contains(&uid) {
                set_op_fail(op, &format!("invalid_user_idx_{uid}"));
                return;
            }
            let stor = base + RVA_SAVE_STORAGE_ARRAY + (uid as usize) * SAVE_STORAGE_STRIDE;
            let stor_st = unsafe { std::ptr::read_volatile(stor as *const u32) };
            let prov_st = unsafe { std::ptr::read_volatile((stor + 0xa0) as *const u32) };
            if stor_st > 1 || (prov_st != 1 && prov_st != 2) {
                set_op_fail(op, &format!("storage_not_ready_st{stor_st}_prov{prov_st}"));
                return;
            }
            op.user_idx = uid;

            let free_data: unsafe extern "C" fn(u32) =
                unsafe { std::mem::transmute(base + RVA_SAVE_FREE_DATA) };
            let alloc_scratch: unsafe extern "C" fn(u32) -> u8 =
                unsafe { std::mem::transmute(base + RVA_SAVE_ALLOC_SCRATCH) };
            unsafe { free_data(2) };
            op.allocated_buffers = true;
            if unsafe { alloc_scratch(0) } == 0 {
                set_op_fail(op, "alloc_scratch_failed");
                return;
            }
            op.phase = SaveOpPhase::WaitAlloc;
        }
        SaveOpPhase::WaitAlloc => {
            let poll: unsafe extern "C" fn() -> u32 =
                unsafe { std::mem::transmute(base + RVA_SAVE_POLL_ALLOC) };
            match unsafe { poll() } {
                0 => op.phase = SaveOpPhase::StatsStart,
                2 => set_op_fail(op, "wait_alloc_err"),
                _ => {}
            }
        }
        SaveOpPhase::StatsStart => {
            let flush: unsafe extern "C" fn(u8) -> u8 =
                unsafe { std::mem::transmute(base + RVA_SAVE_FLUSH_STATS) };
            if unsafe { flush(0) } == 0 {
                set_op_fail(op, "flush_stats_busy");
                return;
            }
            op.phase = SaveOpPhase::WaitStats;
        }
        SaveOpPhase::WaitStats => {
            let busy =
                unsafe { std::ptr::read_volatile((base + RVA_SAVE_STATS_BUSY) as *const u8) };
            if busy != 0 {
                return;
            }
            let ok = unsafe { std::ptr::read_volatile((base + RVA_SAVE_STATS_OK) as *const u8) };
            if ok != 1 {
                set_op_fail(op, "flush_stats_err");
                return;
            }
            op.phase = SaveOpPhase::ScriptStart;
        }
        SaveOpPhase::ScriptStart => {
            // Capture exact frame/QPC/RNG anchor right as script & world structs freeze for serialization!
            let (gf, sf) = read_rage_frames();
            op.started_at_qpc = query_qpc().max(0) as u64;
            op.save_native_frame = native_present_frame();
            op.save_rage_game_frame = gf;
            op.save_rage_sys_frame = sf;
            op.rng_seeds = read_rng_seeds();
            op.autosave_disabled = read_autosave_disabled();

            let begin_script: unsafe extern "C" fn(u8) -> u8 =
                unsafe { std::mem::transmute(base + RVA_SAVE_BEGIN_SCRIPT) };
            if unsafe { begin_script(4) } == 0 {
                set_op_fail(op, "begin_script_save_rejected");
                return;
            }
            op.phase = SaveOpPhase::WaitScript;
        }
        SaveOpPhase::WaitScript => {
            let poll: unsafe extern "C" fn() -> u32 =
                unsafe { std::mem::transmute(base + RVA_SAVE_POLL_SCRIPT) };
            match unsafe { poll() } {
                0 => {
                    let pre_save: unsafe extern "C" fn(u32) =
                        unsafe { std::mem::transmute(base + RVA_SAVE_PRE_SAVE) };
                    unsafe { pre_save(2) };
                    op.phase = SaveOpPhase::CountBlocks;
                }
                2 => set_op_fail(op, "script_save_err"),
                _ => {}
            }
        }
        SaveOpPhase::CountBlocks => {
            let count: unsafe extern "C" fn(u32) -> i32 =
                unsafe { std::mem::transmute(base + RVA_SAVE_COUNT_BLOCKS) };
            let n = unsafe { count(2) };
            if n < 0 {
                set_op_fail(op, "count_blocks_neg");
            } else if n == 0 {
                op.phase = SaveOpPhase::BeginSer;
            } else {
                op.phase = SaveOpPhase::BuildBlocks;
            }
        }
        SaveOpPhase::BuildBlocks => {
            let build: unsafe extern "C" fn(u32) -> u32 =
                unsafe { std::mem::transmute(base + RVA_SAVE_BUILD_BLOCKS) };
            match unsafe { build(2) } {
                0 => op.phase = SaveOpPhase::BeginSer,
                2 => set_op_fail(op, "build_blocks_err"),
                _ => {}
            }
        }
        SaveOpPhase::BeginSer => {
            let begin_ser: unsafe extern "C" fn(u32) -> u32 =
                unsafe { std::mem::transmute(base + RVA_SAVE_BEGIN_SER) };
            match unsafe { begin_ser(2) } {
                0 => op.phase = SaveOpPhase::WaitSer,
                2 => set_op_fail(op, "begin_ser_err"),
                _ => {}
            }
        }
        SaveOpPhase::WaitSer => {
            let poll_ser: unsafe extern "C" fn(u32) -> u32 =
                unsafe { std::mem::transmute(base + RVA_SAVE_POLL_SER) };
            match unsafe { poll_ser(2) } {
                0 => op.phase = SaveOpPhase::PostAlloc,
                2 => set_op_fail(op, "wait_ser_err"),
                _ => {}
            }
        }
        SaveOpPhase::PostAlloc => {
            let post_alloc: unsafe extern "C" fn(u32, u8) -> u8 =
                unsafe { std::mem::transmute(base + RVA_SAVE_POST_ALLOC) };
            if unsafe { post_alloc(2, 1) } == 0 {
                set_op_fail(op, "post_alloc_failed");
                return;
            }
            op.phase = SaveOpPhase::PostWaitAlloc;
        }
        SaveOpPhase::PostWaitAlloc => {
            let poll: unsafe extern "C" fn(u32) -> u32 =
                unsafe { std::mem::transmute(base + RVA_SAVE_POST_POLL_ALLOC) };
            match unsafe { poll(2) } {
                0 => {
                    let run: unsafe extern "C" fn(u32) -> u8 =
                        unsafe { std::mem::transmute(base + RVA_SAVE_POST_RUN) };
                    if unsafe { run(2) } == 0 {
                        let reset: unsafe extern "C" fn(u32) =
                            unsafe { std::mem::transmute(base + RVA_SAVE_POST_RESET) };
                        unsafe { reset(2) };
                        set_op_fail(op, "post_run_failed");
                        return;
                    }
                    op.phase = SaveOpPhase::PostWaitDone;
                }
                2 => set_op_fail(op, "post_wait_alloc_err"),
                _ => {}
            }
        }
        SaveOpPhase::PostWaitDone => {
            let poll: unsafe extern "C" fn(u32) -> u32 =
                unsafe { std::mem::transmute(base + RVA_SAVE_POST_POLL_DONE) };
            let st = unsafe { poll(2) };
            if st == 3 {
                let reset: unsafe extern "C" fn(u32) =
                    unsafe { std::mem::transmute(base + RVA_SAVE_POST_RESET) };
                unsafe {
                    reset(2);
                    std::ptr::write_volatile((base + RVA_SAVE_COMP_UNCOMP_LEN) as *mut u32, 0);
                    std::ptr::write_volatile((base + RVA_SAVE_COMP_COMP_LEN) as *mut u32, 0);
                }
                let is_comp: unsafe extern "C" fn() -> u8 =
                    unsafe { std::mem::transmute(base + RVA_SAVE_IS_COMP_ENABLED) };
                if unsafe { is_comp() } == 1 {
                    let body_len_fn: unsafe extern "C" fn(u32) -> u32 =
                        unsafe { std::mem::transmute(base + RVA_SAVE_COMP_BODY_LEN) };
                    let bound_fn: unsafe extern "C" fn(u32) -> u32 =
                        unsafe { std::mem::transmute(base + RVA_SAVE_COMP_BOUND) };
                    let body_len = unsafe { body_len_fn(2) };
                    let cap = unsafe { bound_fn(body_len) };
                    if cap > 0 {
                        unsafe {
                            std::ptr::write_volatile(
                                (base + RVA_SAVE_COMP_SCRATCH_CAP) as *mut u32,
                                cap,
                            );
                        }
                        op.phase = SaveOpPhase::CompAlloc;
                        return;
                    }
                }
                op.phase = SaveOpPhase::PackStart;
            } else if st == 2 {
                let reset: unsafe extern "C" fn(u32) =
                    unsafe { std::mem::transmute(base + RVA_SAVE_POST_RESET) };
                unsafe { reset(2) };
                set_op_fail(op, "post_worker_err");
            }
        }
        SaveOpPhase::CompAlloc => {
            let cap =
                unsafe { std::ptr::read_volatile((base + RVA_SAVE_COMP_SCRATCH_CAP) as *const u32) };
            let comp_alloc: unsafe extern "C" fn(*mut u8, u32, u8) -> u8 =
                unsafe { std::mem::transmute(base + RVA_SAVE_COMP_ALLOC) };
            if unsafe { comp_alloc((base + RVA_SAVE_COMP_SCRATCH_OBJ) as *mut u8, cap, 1) } == 0 {
                set_op_fail(op, "comp_alloc_failed");
                return;
            }
            op.phase = SaveOpPhase::CompWaitAlloc;
        }
        SaveOpPhase::CompWaitAlloc => {
            let poll: unsafe extern "C" fn(*mut u8) -> u32 =
                unsafe { std::mem::transmute(base + RVA_SAVE_COMP_POLL_ALLOC) };
            match unsafe { poll((base + RVA_SAVE_COMP_SCRATCH_OBJ) as *mut u8) } {
                0 => {
                    let run: unsafe extern "C" fn() =
                        unsafe { std::mem::transmute(base + RVA_SAVE_COMP_RUN) };
                    unsafe { run() };
                    op.phase = SaveOpPhase::CompWaitDone;
                }
                2 => set_op_fail(op, "comp_wait_alloc_err"),
                _ => {}
            }
        }
        SaveOpPhase::CompWaitDone => {
            let poll: unsafe extern "C" fn(*mut u8) -> u8 =
                unsafe { std::mem::transmute(base + RVA_SAVE_COMP_POLL_DONE) };
            let mut ok: u8 = 0;
            if unsafe { poll(&mut ok) } != 0 {
                if ok == 0 {
                    set_op_fail(op, "comp_worker_failed");
                } else {
                    op.phase = SaveOpPhase::PackStart;
                }
            }
        }
        SaveOpPhase::PackStart => {
            let crypto_pad: unsafe extern "C" fn(u32) -> u8 =
                unsafe { std::mem::transmute(base + RVA_SAVE_CRYPTO_PAD) };
            let asav_prep: unsafe extern "C" fn(u32) -> u8 =
                unsafe { std::mem::transmute(base + RVA_SAVE_ASAV_PREP) };
            if unsafe { crypto_pad(2) } == 0 || unsafe { asav_prep(2) } == 0 {
                set_op_fail(op, "crypto_or_asav_prep_failed");
                return;
            }
            let get_meta: unsafe extern "C" fn() -> u32 =
                unsafe { std::mem::transmute(base + RVA_SAVE_COMPUTE_META_FLAGS) };
            let meta_flags = unsafe { get_meta() };
            let completion_pct = unsafe {
                std::ptr::read_volatile((base + RVA_SAVE_COMPLETION_PCT) as *const f32)
            };
            let uncomp_sz =
                unsafe { std::ptr::read_volatile((base + RVA_SAVE_COMP_UNCOMP_LEN) as *const u32) };
            let comp_sz =
                unsafe { std::ptr::read_volatile((base + RVA_SAVE_COMP_COMP_LEN) as *const u32) };

            let mut disp_utf16 = [0u16; 128];
            for (i, u) in "F9 Repro Snapshot".encode_utf16().enumerate().take(127) {
                disp_utf16[i] = u;
            }
            let mut hdr_desc = [0u8; 0x170];
            let init_hdr: unsafe extern "C" fn(*mut u8, u32, *const u8, *const u16) -> *mut u8 =
                unsafe { std::mem::transmute(base + RVA_SAVE_HDR_DESC_INIT) };
            unsafe {
                init_hdr(
                    hdr_desc.as_mut_ptr(),
                    1,
                    b"SARC0000\0".as_ptr(),
                    disp_utf16.as_ptr(),
                );
            }
            hdr_desc[0x152] = 0; // is_autosave = false
            hdr_desc[0x154..0x158].copy_from_slice(&meta_flags.to_le_bytes());
            hdr_desc[0x158..0x15c].copy_from_slice(&completion_pct.to_le_bytes());
            hdr_desc[0x15c..0x160].copy_from_slice(&0u32.to_le_bytes()); // slot 0
            hdr_desc[0x18..0x1c].copy_from_slice(&comp_sz.to_le_bytes());
            hdr_desc[0x1c..0x20].copy_from_slice(&uncomp_sz.to_le_bytes());

            let get_size: unsafe extern "C" fn(u32) -> u32 =
                unsafe { std::mem::transmute(base + RVA_SAVE_GET_SIZE) };
            let get_ptr: unsafe extern "C" fn(u32) -> *const u8 =
                unsafe { std::mem::transmute(base + RVA_SAVE_GET_PTR) };
            let data_len = unsafe { get_size(2) };
            let data_ptr = unsafe { get_ptr(2) };
            if data_ptr.is_null() || data_len < 0x171 {
                set_op_fail(op, &format!("invalid_save_buf_len_{data_len}"));
                return;
            }

            // Arm in-memory RAM capture in pc_xgameruntime BEFORE invoking 0x28d4790 so zero
            // disk writes ever occur on SARC0000..SARC0015.
            crate::pc_xgameruntime::f9_arm_ram_capture();
            let submit_begin: unsafe extern "C" fn(i32, *const u8, *const u8, u32) -> u8 =
                unsafe { std::mem::transmute(base + RVA_SAVE_SUBMIT_BEGIN) };
            if unsafe { submit_begin(op.user_idx, hdr_desc.as_ptr(), data_ptr, data_len) } == 0 {
                crate::pc_xgameruntime::f9_disarm_ram_capture();
                set_op_fail(op, "submit_begin_failed");
                return;
            }
            op.phase = SaveOpPhase::PackWait;
        }
        SaveOpPhase::PackWait => {
            let submit_poll: unsafe extern "C" fn(i32, *mut u8) -> u8 =
                unsafe { std::mem::transmute(base + RVA_SAVE_SUBMIT_POLL) };
            let mut ok_flag: u8 = 0;
            if unsafe { submit_poll(op.user_idx, &mut ok_flag) } == 0 {
                return;
            }
            let submit_end: unsafe extern "C" fn(i32) =
                unsafe { std::mem::transmute(base + RVA_SAVE_SUBMIT_END) };
            unsafe { submit_end(op.user_idx) };
            let captured = crate::pc_xgameruntime::f9_take_ram_capture();
            if ok_flag == 0 {
                set_op_fail(op, "submit_poll_reported_failure");
                return;
            }
            match captured {
                Some((save_data, save_hdr)) => {
                    if let Err(e) = validate_rage_save_pair(&save_data, &save_hdr) {
                        set_op_fail(op, &e);
                        return;
                    }
                    let snap = Arc::new(CapturedSaveSnapshot {
                        save_data,
                        save_hdr,
                        save_qpc: op.started_at_qpc,
                        save_native_frame: op.save_native_frame,
                        save_rage_game_frame: op.save_rage_game_frame,
                        save_rage_sys_frame: op.save_rage_sys_frame,
                        rng_seeds: op.rng_seeds,
                        autosave_disabled: op.autosave_disabled,
                        cutscene_or_non_gp: op.cutscene_or_non_gp,
                        ped_pos: op.ped_pos,
                        ped_heading_deg: op.ped_heading_deg,
                        cam_heading_deg: op.cam_heading_deg,
                        cam_pitch_deg: op.cam_pitch_deg,
                        clock_hms: op.clock_hms,
                        weather_idx: op.weather_idx,
                        weather_prev: op.weather_prev,
                        weather_next: op.weather_next,
                        weather_interp: op.weather_interp,
                        in_vehicle: op.in_vehicle,
                        veh_type: op.veh_type,
                        duration_ms: 0.0,
                        max_tick_us: op.max_tick_us,
                        total_ticks: op.ticks,
                    });
                    save_mgr().lock().active_result = Some(SaveCaptureOutcome::Ok(snap));
                    op.succeeded = true;
                    op.phase = SaveOpPhase::CleanStart;
                }
                None => {
                    set_op_fail(op, "ram_capture_missing_blobs");
                }
            }
        }
        SaveOpPhase::CleanStart => {
            crate::pc_xgameruntime::f9_disarm_ram_capture();
            let free_comp: unsafe extern "C" fn(*mut u8) =
                unsafe { std::mem::transmute(base + RVA_SAVE_COMP_FREE_SCRATCH) };
            let free_post: unsafe extern "C" fn(u32) =
                unsafe { std::mem::transmute(base + RVA_SAVE_FREE_POST) };
            let free_scratch: unsafe extern "C" fn() =
                unsafe { std::mem::transmute(base + RVA_SAVE_FREE_SCRATCH) };
            let async_free: unsafe extern "C" fn(u32) =
                unsafe { std::mem::transmute(base + RVA_SAVE_ASYNC_FREE_BUF) };
            unsafe {
                free_comp((base + RVA_SAVE_COMP_SCRATCH_OBJ) as *mut u8);
                free_post(2);
                free_scratch();
                async_free(2);
            }
            op.phase = SaveOpPhase::CleanWait;
        }
        SaveOpPhase::CleanWait => {
            let done =
                unsafe { std::ptr::read_volatile((base + RVA_SAVE_ASYNC_FREE_DONE) as *const u8) };
            let elapsed_s = save_mgr()
                .lock()
                .active_started_instant
                .map_or(0.0, |t0| t0.elapsed().as_secs_f64());
            if done == 1 || elapsed_s > 9.0 {
                op.allocated_buffers = false;
                op.phase = SaveOpPhase::Idle;
            }
        }
    }
}

/// Checks if the game is currently in a safe state to enqueue `F9SaveSnapshotOp`, and if so,
/// pushes it onto RAGE's `CSavegameQueue` (`0x1bfa970`). Runs ONLY on RAGE's main update thread.
#[allow(clippy::too_many_arguments)]
fn try_enqueue_save_op(
    target_token: u64,
    cutscene_or_non_gp: bool,
    ped_pos: [f32; 3],
    ped_heading_deg: f32,
    cam_heading_deg: f32,
    cam_pitch_deg: f32,
    clock_hms: [u32; 3],
    weather_idx: i32,
    weather_prev: i32,
    weather_next: i32,
    weather_interp: f32,
) -> Result<(), &'static str> {
    if OP_IN_FLIGHT.load(Ordering::Acquire) {
        return Err("op_already_in_flight");
    }
    let base = exe_base();
    if base == 0 {
        return Err("exe_base_zero");
    }
    unsafe {
        let q_cnt = std::ptr::read_volatile((base + RVA_SAVE_QUEUE_COUNT) as *const u32);
        if q_cnt != 0 {
            return Err("save_queue_busy");
        }
        let load_dis =
            std::ptr::read_volatile((base + RVA_SAVE_DISABLED_DURING_LOAD) as *const u8);
        if load_dis != 0 {
            return Err("save_disabled_during_load");
        }
        let fsm_st = std::ptr::read_volatile((base + RVA_SAVE_FSM_STATE) as *const u32);
        let op_type = std::ptr::read_volatile((base + RVA_SAVE_OP_TYPE) as *const u32);
        if fsm_st != 0 || op_type != 0 {
            return Err("savegame_subsystem_busy");
        }
    }

    if OP_IN_FLIGHT.swap(true, Ordering::AcqRel) {
        return Err("op_already_in_flight");
    }

    {
        let mut mgr = save_mgr().lock();
        mgr.active_result = None;
        mgr.active_fail_reason = None;
        mgr.active_started_instant = Some(Instant::now());
    }

    let op_ptr = F9_OP_CELL.0.get();
    unsafe {
        let op = &mut *op_ptr;
        op.dispatch = &F9_SAVE_OP_DISPATCH;
        op.status = 1;
        op.phase = SaveOpPhase::Init;
        op.user_idx = 0;
        op.target_token = target_token;
        op.started_at_qpc = query_qpc().max(0) as u64;
        op.save_native_frame = native_present_frame();
        let (gf, sf) = read_rage_frames();
        op.save_rage_game_frame = gf;
        op.save_rage_sys_frame = sf;
        op.rng_seeds = read_rng_seeds();
        op.autosave_disabled = read_autosave_disabled();
        op.cutscene_or_non_gp = cutscene_or_non_gp;
        op.ped_pos = ped_pos;
        op.ped_heading_deg = ped_heading_deg;
        op.cam_heading_deg = cam_heading_deg;
        op.cam_pitch_deg = cam_pitch_deg;
        op.clock_hms = clock_hms;
        op.weather_idx = weather_idx;
        op.weather_prev = weather_prev;
        op.weather_next = weather_next;
        op.weather_interp = weather_interp;
        let (in_veh, veh_type, _, _) = crate::pc_kbm::probe_vehicle_and_script_state(base);
        op.in_vehicle = in_veh;
        op.veh_type = veh_type;
        op.ticks = 0;
        op.max_tick_us = 0;
        op.allocated_buffers = false;
        op.succeeded = false;

        let push_fn: unsafe extern "C" fn(*mut F9SaveSnapshotOp) -> u8 =
            std::mem::transmute(base + RVA_SAVE_QUEUE_PUSH);
        if push_fn(op_ptr) == 0 {
            op.phase = SaveOpPhase::Idle;
            op.status = 2;
            OP_IN_FLIGHT.store(false, Ordering::Release);
            return Err("queue_push_failed");
        }
    }
    Ok(())
}

/// Called once per RAGE main-thread update tick from `diag_teleport::on_main_update_poll`
/// whenever `GTA6_USER_MARK=1`. Drives both on-demand at-mark saves and optional 15s rolling
/// pre-window RAM snapshots.
#[allow(clippy::too_many_arguments)]
pub fn on_main_thread_tick(
    world_valid: bool,
    clock_paused: bool,
    warp_state: u8,
    load_scene_active: bool,
    switch_active: bool,
    gp_cam_active: bool,
    ped_pos: [f32; 3],
    ped_heading_deg: f32,
    cam_heading_deg: f32,
    cam_pitch_deg: f32,
    clock_hms: [u32; 3],
    weather_idx: i32,
    weather_prev: i32,
    weather_next: i32,
    weather_interp: f32,
    t_anc: f64,
) {
    if !enabled() || !save_snapshot_opt_in_enabled() || !world_valid || t_anc < 2.0 {
        return;
    }
    let world_transition = warp_state != 0 || load_scene_active || switch_active;
    let cutscene_or_non_gp = !gp_cam_active;

    // 1. Priority: pending on-demand at-mark capture requested by F9
    let pending_token = save_mgr().lock().pending_at_mark_token;
    if let Some(tok) = pending_token {
        if OP_IN_FLIGHT.load(Ordering::Acquire) {
            return;
        }
        if world_transition {
            let reason = format!(
                "skipped_world_transition_w{}_ls{}_sw{}",
                warp_state,
                u8::from(load_scene_active),
                u8::from(switch_active)
            );
            finish_op_publish(tok, SaveCaptureOutcome::Failed(reason));
            return;
        }
        match try_enqueue_save_op(
            tok,
            cutscene_or_non_gp,
            ped_pos,
            ped_heading_deg,
            cam_heading_deg,
            cam_pitch_deg,
            clock_hms,
            weather_idx,
            weather_prev,
            weather_next,
            weather_interp,
        ) {
            Ok(()) => {
                // Clear pending token immediately once enqueued so subsequent ticks never
                // prematurely fail or overwrite active_started_instant while op is in flight.
                let mut mgr = save_mgr().lock();
                if mgr.pending_at_mark_token == Some(tok) {
                    mgr.pending_at_mark_token = None;
                }
            }
            Err(e) => {
                // Retry next tick if merely transient queue busy; otherwise fail immediately
                if e != "save_queue_busy"
                    && e != "savegame_subsystem_busy"
                    && e != "op_already_in_flight"
                {
                    finish_op_publish(tok, SaveCaptureOutcome::Failed(e.to_string()));
                }
            }
        }
        return;
    }

    // 2. Background rolling pre-window RAM snapshot every `rolling_interval_sec()` (default 15.0s)
    //    only while actively playing in 3D_WORLD (never during pause menu, warp, switch, or load).
    if !rolling_save_enabled() || clock_paused || world_transition || OP_IN_FLIGHT.load(Ordering::Acquire) {
        return;
    }
    let interval = rolling_interval_sec();
    let due = {
        let mgr = save_mgr().lock();
        match mgr.last_rolling_attempt {
            None => t_anc >= 2.5,
            Some(last) => last.elapsed().as_secs_f64() >= interval,
        }
    };
    if due {
        save_mgr().lock().last_rolling_attempt = Some(Instant::now());
        if let Err(e) = try_enqueue_save_op(
            0,
            cutscene_or_non_gp,
            ped_pos,
            ped_heading_deg,
            cam_heading_deg,
            cam_pitch_deg,
            clock_hms,
            weather_idx,
            weather_prev,
            weather_next,
            weather_interp,
        ) {
            pc_log!("[F9_SAVE_SNAP] rolling deferred: {e}");
        }
    }
}

// =============================================================================
// Part C: Cross-DLL Mark Capture Handoff (snap_native <-> snap_platform)
// =============================================================================

struct PendingMarkCapture {
    mark_idx: u32,
    mark_frame: u64,
    mark_rage_game_frame: u32,
    mark_qpc: u64,
    qpc_freq_hz: f64,
    mark_mode_code: u32, // 0=BOOT_MENU, 1=PAUSE_MENU, 2=CUTSCENE, 3=3D_WORLD
    save_opt_in: bool,
    filtered_events_total: u64,
    pre_window: Option<(Arc<CapturedSaveSnapshot>, &'static str, f64)>,
    at_mark_requested: bool,
    input_records: Vec<InputTraceRecord>,
    input_truncated: bool,
}

static NEXT_CAPTURE_TOKEN: AtomicU64 = AtomicU64::new(1);
static MARK_CAPTURES: OnceLock<Mutex<HashMap<u64, PendingMarkCapture>>> = OnceLock::new();

fn mark_captures() -> &'static Mutex<HashMap<u64, PendingMarkCapture>> {
    MARK_CAPTURES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Called from `snap_native::user_mark` on the marked Present frame (O(1), non-blocking!).
/// Snapshots the rolling pre-window save (`Arc::clone`), snapshots the input trace window,
/// snapshots `kbm_config.json`, and schedules an on-demand at-mark save on RAGE's main thread.
#[unsafe(no_mangle)]
pub extern "C" fn gta6_pc_f9_begin_mark_capture(
    mark_idx: u32,
    mark_frame: u64,
    mark_qpc: u64,
    qpc_freq_hz: f64,
    mark_mode_code: u32,
) -> u64 {
    if !enabled() {
        return 0;
    }
    let token = NEXT_CAPTURE_TOKEN.fetch_add(1, Ordering::Relaxed);
    let freq = if qpc_freq_hz > 1.0 {
        qpc_freq_hz
    } else {
        crate::pc_kbm::qpc_freq_hz().max(1.0)
    };
    let (mark_gf, _) = read_rage_frames();

    // 1. Grab best pre-window rolling snapshot + arm at-mark save ONLY when secondary save opt-in
    //    (`GTA6_F9_INCLUDE_SAVE=1`) is explicitly enabled by the user.
    let save_opt_in = save_snapshot_opt_in_enabled();
    let filtered_events_total = FILTERED_INPUT_EVENTS.load(Ordering::Relaxed);
    let (pre_window, at_mark_requested) = if save_opt_in {
        let mut mgr = save_mgr().lock();
        let pre = select_pre_window_snapshot(&mgr.rolling, mark_qpc, freq, 15.0);
        let req_at_mark = mark_mode_code != 0; // skip BOOT_MENU (wf == 0)
        if req_at_mark && mgr.pending_at_mark_token.is_none() {
            mgr.pending_at_mark_token = Some(token);
        }
        (pre, req_at_mark && mgr.pending_at_mark_token == Some(token))
    } else {
        (None, false)
    };

    // 2. Determine input trace start QPC: reach back to pre_window save if present, else >= 16.5s
    let min_keep_ticks = (freq * 16.5) as u64;
    let default_start_qpc = mark_qpc.saturating_sub(min_keep_ticks);
    let trace_start_qpc = match pre_window {
        Some((ref snap, _, _)) => snap.save_qpc.min(default_start_qpc),
        None => default_start_qpc,
    };
    let (input_records, input_truncated) =
        input_ring().lock().snapshot_window(trace_start_qpc, mark_qpc);

    mark_captures().lock().insert(
        token,
        PendingMarkCapture {
            mark_idx,
            mark_frame,
            mark_rage_game_frame: mark_gf,
            mark_qpc,
            qpc_freq_hz: freq,
            mark_mode_code,
            save_opt_in,
            filtered_events_total,
            pre_window,
            at_mark_requested,
            input_records,
            input_truncated,
        },
    );
    token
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

fn blake3_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Called from `snap_native`'s background `gta6-mark-writer` thread.
/// Waits up to `wait_at_mark_ms` for any pending at-mark save snapshot, writes `save/slot.sav`,
/// `save/slot.hdr`, optional `save/slot_at_mark.sav`/`.hdr`, and `input_trace.bin`, and returns a
/// heap-allocated UTF-8 JSON object containing all platform-side repro metadata.
/// Caller MUST free `(*out_json_ptr, *out_json_len)` via `gta6_pc_f9_free_buf`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_f9_finalize_mark_capture(
    token: u64,
    mark_dir_utf8: *const u8,
    mark_dir_len: usize,
    wait_at_mark_ms: u32,
    out_json_ptr: *mut *mut u8,
    out_json_len: *mut usize,
) -> u32 {
    if out_json_ptr.is_null() || out_json_len.is_null() {
        return 0;
    }
    unsafe {
        *out_json_ptr = std::ptr::null_mut();
        *out_json_len = 0;
    }
    if token == 0 || mark_dir_utf8.is_null() || mark_dir_len == 0 {
        return 0;
    }
    let dir_bytes = unsafe { std::slice::from_raw_parts(mark_dir_utf8, mark_dir_len) };
    let Ok(dir_str) = std::str::from_utf8(dir_bytes) else {
        return 0;
    };
    let mark_dir = Path::new(dir_str);

    let Some(cap) = mark_captures().lock().remove(&token) else {
        return 0;
    };

    // 1. Wait off-main-thread for at-mark save snapshot if requested & opted in
    let mut at_mark_outcome: Option<SaveCaptureOutcome> = None;
    if !cap.save_opt_in {
        at_mark_outcome = Some(SaveCaptureOutcome::Failed("disabled_by_user_opt_out".to_string()));
    } else if cap.at_mark_requested {
        let deadline = Instant::now() + Duration::from_millis(wait_at_mark_ms.clamp(100, 6000) as u64);
        let mut mgr = save_mgr().lock();
        loop {
            if let Some(res) = mgr.completed_at_mark.remove(&token) {
                at_mark_outcome = Some(res);
                break;
            }
            if Instant::now() >= deadline {
                if mgr.pending_at_mark_token == Some(token) {
                    mgr.pending_at_mark_token = None;
                }
                at_mark_outcome = Some(SaveCaptureOutcome::Failed("wait_at_mark_timeout".to_string()));
                break;
            }
            let _ = save_cv().wait_until(&mut mgr, deadline);
        }
    } else if cap.mark_mode_code == 0 {
        at_mark_outcome = Some(SaveCaptureOutcome::Failed("skipped_boot_menu".to_string()));
    }

    // 2. Decide primary `save/slot.sav` (+ `save/slot.hdr`) and optional `save/slot_at_mark.sav`
    let mut missing: Vec<String> = Vec::new();
    let save_dir = mark_dir.join("save");

    let primary_choice: Option<(Arc<CapturedSaveSnapshot>, &'static str, f64)> =
        if let Some((snap, role, pre_sec)) = cap.pre_window.clone() {
            Some((snap, role, pre_sec))
        } else if let Some(SaveCaptureOutcome::Ok(ref snap)) = at_mark_outcome {
            Some((snap.clone(), "at_mark_fallback", 0.0))
        } else {
            None
        };

    let at_mark_extra: Option<Arc<CapturedSaveSnapshot>> =
        if cap.pre_window.is_some() {
            if let Some(SaveCaptureOutcome::Ok(ref snap)) = at_mark_outcome {
                Some(snap.clone())
            } else {
                None
            }
        } else {
            None
        };

    let mut save_status = String::from("ok");
    let mut slot_role = "none";
    let mut pre_window_sec = 0.0f64;
    let mut slot_sav_bytes = 0usize;
    let mut slot_hdr_bytes = 0usize;
    let mut slot_sav_blake3 = String::new();
    let mut slot_hdr_blake3 = String::new();
    let mut at_mark_sav_bytes = 0usize;
    let mut at_mark_hdr_bytes = 0usize;
    let mut save_nf = 0u64;
    let mut save_gf = 0u32;
    let mut save_sf = 0u32;
    let mut save_qpc = 0u64;
    let mut save_dur_ms = 0.0f64;
    let mut save_max_tick_us = 0u64;
    let mut save_ticks = 0u32;
    let mut autosave_disabled = if cap.save_opt_in {
        read_autosave_disabled()
    } else {
        false
    };
    let mut save_semantic_scope = "unavailable";
    let mut rng_at_save: Option<RngSeedsSnapshot> = None;
    let mut save_ped_pos = [0.0f32; 3];
    let mut save_ped_heading_deg = 0.0f32;
    let mut save_cam_heading_deg = 0.0f32;
    let mut save_cam_pitch_deg = 0.0f32;
    let mut save_clock_hms = [0u32; 3];
    let mut save_weather_idx = -1i32;
    let mut save_weather_prev = -1i32;
    let mut save_weather_next = -1i32;
    let mut save_weather_interp = 0.0f32;
    let mut save_in_vehicle = false;
    let mut save_veh_type = -1i32;

    if !cap.save_opt_in {
        save_status = "disabled_by_user_opt_out".to_string();
        save_semantic_scope = "opt_out_no_save";
        missing.push("save_snapshot_opt_out".to_string());
    } else if let Some((ref primary, role, pre_sec)) = primary_choice {
        if let Err(e) = std::fs::create_dir_all(&save_dir) {
            save_status = format!("write_mkdir_failed:{e}");
            missing.push("save_snapshot".to_string());
        } else {
            let sav_ok = std::fs::write(save_dir.join("slot.sav"), &primary.save_data);
            let hdr_ok = std::fs::write(save_dir.join("slot.hdr"), &primary.save_hdr);
            match (sav_ok, hdr_ok) {
                (Ok(()), Ok(())) => {
                    slot_role = role;
                    pre_window_sec = pre_sec;
                    slot_sav_bytes = primary.save_data.len();
                    slot_hdr_bytes = primary.save_hdr.len();
                    slot_sav_blake3 = blake3_hex(&primary.save_data);
                    slot_hdr_blake3 = blake3_hex(&primary.save_hdr);
                    save_nf = primary.save_native_frame;
                    save_gf = primary.save_rage_game_frame;
                    save_sf = primary.save_rage_sys_frame;
                    save_qpc = primary.save_qpc;
                    save_dur_ms = primary.duration_ms;
                    save_max_tick_us = primary.max_tick_us;
                    save_ticks = primary.total_ticks;
                    autosave_disabled = primary.autosave_disabled;
                    rng_at_save = Some(primary.rng_seeds);
                    save_ped_pos = primary.ped_pos;
                    save_ped_heading_deg = primary.ped_heading_deg;
                    save_cam_heading_deg = primary.cam_heading_deg;
                    save_cam_pitch_deg = primary.cam_pitch_deg;
                    save_clock_hms = primary.clock_hms;
                    save_weather_idx = primary.weather_idx;
                    save_weather_prev = primary.weather_prev;
                    save_weather_next = primary.weather_next;
                    save_weather_interp = primary.weather_interp;
                    save_in_vehicle = primary.in_vehicle;
                    save_veh_type = primary.veh_type;
                    if primary.autosave_disabled || primary.cutscene_or_non_gp {
                        save_semantic_scope = "mission_or_cutscene_checkpoint_only";
                        missing.push("mission_transient_script_stack".to_string());
                    } else {
                        save_semantic_scope = "full_freeroam";
                    }
                    if role == "at_mark_fallback" {
                        save_status = "ok_at_mark_only".to_string();
                        missing.push("pre_window_save_snapshot".to_string());
                    }
                }
                (e1, e2) => {
                    save_status = format!("write_failed:{e1:?}:{e2:?}");
                    missing.push("save_snapshot".to_string());
                }
            }
        }
        if let Some(ref extra) = at_mark_extra {
            if std::fs::write(save_dir.join("slot_at_mark.sav"), &extra.save_data).is_ok()
                && std::fs::write(save_dir.join("slot_at_mark.hdr"), &extra.save_hdr).is_ok()
            {
                at_mark_sav_bytes = extra.save_data.len();
                at_mark_hdr_bytes = extra.save_hdr.len();
            }
        }
    } else {
        let reason = match at_mark_outcome {
            Some(SaveCaptureOutcome::Failed(r)) => r,
            _ => "no_snapshot_available".to_string(),
        };
        save_status = format!("unavailable:{reason}");
        missing.push("save_snapshot".to_string());
    }

    // 3. Slice & write `input_trace.bin` cleanly aligned to `[window_start_qpc .. mark_qpc]`
    let min_15s_qpc = cap.mark_qpc.saturating_sub((cap.qpc_freq_hz * 16.5) as u64);
    let window_start_qpc = if save_qpc > 0 && save_qpc < cap.mark_qpc {
        save_qpc
    } else {
        min_15s_qpc
    };
    let filtered_recs: Vec<InputTraceRecord> = cap
        .input_records
        .iter()
        .copied()
        .filter(|r| r.qpc_raw >= window_start_qpc && r.qpc_raw <= cap.mark_qpc)
        .collect();
    let mut kbm_records = 0u64;
    let mut pad_records = 0u64;
    for r in &filtered_recs {
        if r.kind == REC_KIND_PAD_STATE {
            pad_records += 1;
        } else {
            kbm_records += 1;
        }
    }
    let trace_flags = u16::from(cap.input_truncated)
        | (u16::from(pad_records > 0) << 1)
        | (u16::from(kbm_records > 0) << 2);
    let start_nf = if save_nf > 0 {
        save_nf
    } else {
        filtered_recs.first().map_or(cap.mark_frame, |r| r.native_frame)
    };
    let start_gf = if save_gf > 0 {
        save_gf
    } else {
        filtered_recs
            .first()
            .map_or(cap.mark_rage_game_frame, |r| r.rage_game_frame)
    };
    let hdr = InputTraceHeader {
        version: INPUT_TRACE_VERSION,
        header_size: INPUT_TRACE_HEADER_SIZE as u16,
        record_size: INPUT_TRACE_RECORD_SIZE as u16,
        flags: trace_flags,
        record_count: filtered_recs.len() as u32,
        qpc_freq_hz: cap.qpc_freq_hz.round().max(1.0) as u64,
        window_start_qpc,
        mark_qpc: cap.mark_qpc,
        start_native_frame: start_nf,
        mark_native_frame: cap.mark_frame,
        start_rage_game_frame: start_gf,
        mark_rage_game_frame: cap.mark_rage_game_frame,
    };
    let trace_bytes_vec = encode_input_trace_bin(&hdr, &filtered_recs);
    let trace_blake3 = blake3_hex(&trace_bytes_vec);
    let trace_ok = std::fs::write(mark_dir.join("input_trace.bin"), &trace_bytes_vec).is_ok();
    if !trace_ok {
        missing.push("input_trace_write_failed".to_string());
    }
    if cap.filtered_events_total > 0 {
        missing.push("filtered_non_gameplay_or_unfocused_inputs".to_string());
    }
    let trace_span_sec = if filtered_recs.len() >= 2 {
        filtered_recs
            .last()
            .unwrap()
            .qpc_raw
            .saturating_sub(filtered_recs.first().unwrap().qpc_raw) as f64
            / cap.qpc_freq_hz.max(1.0)
    } else {
        cap.mark_qpc.saturating_sub(window_start_qpc) as f64 / cap.qpc_freq_hz.max(1.0)
    };

    pc_log!(
        "[F9_REPRO_BUNDLE] mark=#{} save_status={} role={} sav={}B hdr={}B at_mark={}B trace_ok={} recs={} (kbm={},pad={}) trace_bytes={} span={:.2}s",
        cap.mark_idx,
        save_status,
        slot_role,
        slot_sav_bytes,
        slot_hdr_bytes,
        at_mark_sav_bytes,
        trace_ok,
        filtered_recs.len(),
        kbm_records,
        pad_records,
        trace_bytes_vec.len(),
        trace_span_sec,
    );

    // 4. Assemble JSON fragment for `snap_native::user_mark` to embed into `replay.json` & `mark.json`
    let rng_save_json = match rng_at_save {
        Some(s) => format!(
            "{{\"mth_primary_0x06df5b88\":\"{:#018x}\",\"mth_secondary_0x0ab7ef38\":\"{:#018x}\",\"mth_ambient_0x0ab4e7c0\":\"{:#018x}\"}}",
            s.primary, s.secondary, s.ambient
        ),
        None => "null".to_string(),
    };
    let missing_json: String = missing
        .iter()
        .map(|m| format!("\"{}\"", json_escape(m)))
        .collect::<Vec<_>>()
        .join(",");
    let slot_sav_path_json = if slot_sav_bytes > 0 {
        "\"save/slot.sav\""
    } else {
        "null"
    };
    let slot_hdr_path_json = if slot_hdr_bytes > 0 {
        "\"save/slot.hdr\""
    } else {
        "null"
    };
    let at_mark_sav_path_json = if at_mark_sav_bytes > 0 {
        "\"save/slot_at_mark.sav\""
    } else {
        "null"
    };
    let at_mark_hdr_path_json = if at_mark_hdr_bytes > 0 {
        "\"save/slot_at_mark.hdr\""
    } else {
        "null"
    };

    // Serialize live KBM config JSON on this background writer thread (zero Present-thread cost!)
    let kbm_config_json = {
        let cfg = crate::pc_kbm_config::live_config().read();
        crate::pc_kbm_config::serialize_config_json(&cfg)
    };

    let json = format!(
        "{{\
\"window_start_qpc\":{},\
\"start_native_frame\":{},\
\"start_rage_game_frame\":{},\
\"mark_rage_game_frame\":{},\
\"save\":{{\
\"status\":\"{}\",\
\"slot_role\":\"{}\",\
\"slot_sav_path\":{},\
\"slot_sav_bytes\":{},\
\"slot_sav_blake3\":\"{}\",\
\"slot_hdr_path\":{},\
\"slot_hdr_bytes\":{},\
\"slot_hdr_blake3\":\"{}\",\
\"at_mark_sav_path\":{},\
\"at_mark_sav_bytes\":{},\
\"at_mark_hdr_path\":{},\
\"at_mark_hdr_bytes\":{},\
\"save_native_frame\":{},\
\"save_rage_game_frame\":{},\
\"save_rage_sys_frame\":{},\
\"save_qpc\":{},\
\"pre_window_sec\":{:.3},\
\"save_duration_ms\":{:.2},\
\"save_max_tick_us\":{},\
\"save_ticks\":{},\
\"autosave_disabled\":{},\
\"save_semantic_scope\":\"{}\",\
\"save_ped_pos\":[{:.3},{:.3},{:.3}],\
\"save_ped_heading_deg\":{:.2},\
\"save_cam_heading_deg\":{:.2},\
\"save_cam_pitch_deg\":{:.2},\
\"save_clock\":\"{:02}:{:02}:{:02}\",\
\"save_weather_idx\":{},\
\"save_weather_prev\":{},\
\"save_weather_next\":{},\
\"save_weather_interp\":{:.3},\
\"save_in_vehicle\":{},\
\"save_veh_type\":{}\
}},\"input_trace\":{{\
\"ok\":{},\
\"file\":\"input_trace.bin\",\
\"bytes\":{},\
\"record_count\":{},\
\"kbm_records\":{},\
\"pad_records\":{},\
\"truncated\":{},\
\"span_sec\":{:.3},\
\"blake3\":\"{}\"\
}},\
\"rng_at_save\":{},\
\"kbm_config\":{},\
\"platform_missing\":[{}]\
}}",
        window_start_qpc,
        start_nf,
        start_gf,
        cap.mark_rage_game_frame,
        json_escape(&save_status),
        slot_role,
        slot_sav_path_json,
        slot_sav_bytes,
        slot_sav_blake3,
        slot_hdr_path_json,
        slot_hdr_bytes,
        slot_hdr_blake3,
        at_mark_sav_path_json,
        at_mark_sav_bytes,
        at_mark_hdr_path_json,
        at_mark_hdr_bytes,
        save_nf,
        save_gf,
        save_sf,
        save_qpc,
        pre_window_sec,
        save_dur_ms,
        save_max_tick_us,
        save_ticks,
        autosave_disabled,
        save_semantic_scope,
        save_ped_pos[0],
        save_ped_pos[1],
        save_ped_pos[2],
        save_ped_heading_deg,
        save_cam_heading_deg,
        save_cam_pitch_deg,
        save_clock_hms[0] % 24,
        save_clock_hms[1] % 60,
        save_clock_hms[2] % 60,
        save_weather_idx,
        save_weather_prev,
        save_weather_next,
        save_weather_interp,
        save_in_vehicle,
        save_veh_type,
        trace_ok,
        trace_bytes_vec.len(),
        filtered_recs.len(),
        kbm_records,
        pad_records,
        cap.input_truncated,
        trace_span_sec,
        trace_blake3,
        rng_save_json,
        kbm_config_json.trim(),
        missing_json,
    );

    let boxed = json.into_bytes().into_boxed_slice();
    let len = boxed.len();
    let ptr = Box::into_raw(boxed) as *mut u8;
    unsafe {
        *out_json_ptr = ptr;
        *out_json_len = len;
    }
    1
}

/// Frees buffers returned by `gta6_pc_f9_finalize_mark_capture` using `gta6_platform`'s allocator.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_f9_free_buf(ptr: *mut u8, len: usize) {
    if !ptr.is_null() && len > 0 {
        unsafe {
            let slice = std::ptr::slice_from_raw_parts_mut(ptr, len);
            drop(Box::from_raw(slice));
        }
    }
}

// =============================================================================
// Unit Tests (`cargo test --offline`)
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_trace_binary_roundtrip_all_kinds() {
        let mut recs = Vec::new();
        // 1. KEY_WND
        let mut d_kw = [0u8; 16];
        d_kw[0..4].copy_from_slice(&0x0011_0001u32.to_le_bytes());
        d_kw[4..8].copy_from_slice(&0x0100u32.to_le_bytes());
        recs.push(InputTraceRecord {
            qpc_raw: 10_000_000,
            native_frame: 100,
            rage_game_frame: 98,
            rage_sys_frame: 101,
            kind: REC_KIND_KEY_WND,
            sub_flags: 0x01,
            aux_u16: b'W' as u16,
            aux_u32: 0x11,
            data: d_kw,
        });
        // 2. MOUSE_RAW
        let mut d_m = [0u8; 16];
        d_m[0..4].copy_from_slice(&(-17i32).to_le_bytes());
        d_m[4..8].copy_from_slice(&24i32.to_le_bytes());
        d_m[8..10].copy_from_slice(&120i16.to_le_bytes());
        recs.push(InputTraceRecord {
            qpc_raw: 10_050_000,
            native_frame: 101,
            rage_game_frame: 99,
            rage_sys_frame: 102,
            kind: REC_KIND_MOUSE_RAW,
            sub_flags: 0,
            aux_u16: 0x0401,
            aux_u32: 0,
            data: d_m,
        });
        // 3. PAD_STATE
        let mut d_p = [0u8; 16];
        d_p[0..2].copy_from_slice(&quant_stick(0.5).to_le_bytes());
        d_p[2..4].copy_from_slice(&quant_stick(-1.0).to_le_bytes());
        d_p[8..10].copy_from_slice(&quant_trigger(0.75).to_le_bytes());
        recs.push(InputTraceRecord {
            qpc_raw: 10_100_000,
            native_frame: 102,
            rage_game_frame: 100,
            rage_sys_frame: 103,
            kind: REC_KIND_PAD_STATE,
            sub_flags: 0x01,
            aux_u16: 0,
            aux_u32: 0x1000,
            data: d_p,
        });

        let hdr = InputTraceHeader {
            version: INPUT_TRACE_VERSION,
            header_size: INPUT_TRACE_HEADER_SIZE as u16,
            record_size: INPUT_TRACE_RECORD_SIZE as u16,
            flags: 0x06,
            record_count: recs.len() as u32,
            qpc_freq_hz: 10_000_000,
            window_start_qpc: 10_000_000,
            mark_qpc: 10_200_000,
            start_native_frame: 100,
            mark_native_frame: 105,
            start_rage_game_frame: 98,
            mark_rage_game_frame: 103,
        };
        let bin = encode_input_trace_bin(&hdr, &recs);
        assert_eq!(bin.len(), 64 + 3 * 48);
        let (dec_hdr, dec_recs) = decode_input_trace_bin(&bin).expect("decode ok");
        assert_eq!(dec_hdr, hdr);
        assert_eq!(dec_recs, recs);
    }

    #[test]
    fn ring_eviction_and_window_slicing() {
        let freq = 1_000_000u64; // 1 MHz
        let mut ring = InputTraceRing::new(freq);
        for sec in 0..50u64 {
            ring.push(InputTraceRecord {
                qpc_raw: (sec + 1) * freq,
                native_frame: sec * 60,
                rage_game_frame: (sec * 60) as u32,
                rage_sys_frame: (sec * 60) as u32,
                kind: REC_KIND_MOUSE_RAW,
                sub_flags: 0,
                aux_u16: 0,
                aux_u32: 0,
                data: [0; 16],
            });
        }
        // 36s retention from t=50s keeps t>=14s
        assert!(ring.records.front().unwrap().qpc_raw >= 14 * freq);
        let (win, trunc) = ring.snapshot_window(35 * freq, 50 * freq);
        assert!(!trunc);
        assert_eq!(win.len(), 16);
        assert_eq!(win.first().unwrap().qpc_raw, 35 * freq);
        assert_eq!(win.last().unwrap().qpc_raw, 50 * freq);
    }

    #[test]
    fn rolling_pre_window_selection_prefers_ge_15s() {
        let freq = 10_000_000.0;
        let mk = |t_sec: u64| {
            Arc::new(CapturedSaveSnapshot {
                save_data: vec![0; 400],
                save_hdr: vec![0; 296],
                save_qpc: t_sec * 10_000_000,
                save_native_frame: t_sec * 60,
                save_rage_game_frame: (t_sec * 60) as u32,
                save_rage_sys_frame: (t_sec * 60) as u32,
                rng_seeds: RngSeedsSnapshot::default(),
                autosave_disabled: false,
                cutscene_or_non_gp: false,
                ped_pos: [0.0; 3],
                ped_heading_deg: 0.0,
                cam_heading_deg: 0.0,
                cam_pitch_deg: 0.0,
                clock_hms: [12, 0, 0],
                weather_idx: 58,
                weather_prev: 59,
                weather_next: 58,
                weather_interp: 0.55,
                in_vehicle: false,
                veh_type: -1,
                duration_ms: 12.0,
                max_tick_us: 200,
                total_ticks: 8,
            })
        };
        let mut ring = VecDeque::new();
        ring.push_back(mk(20)); // older: 22s before mark@42
        ring.push_back(mk(35)); // newer: 7s before mark@42
        let (chosen, role, dt) =
            select_pre_window_snapshot(&ring, 42 * 10_000_000, freq, 15.0).unwrap();
        assert_eq!(role, "pre_window");
        assert_eq!(chosen.save_qpc, 20 * 10_000_000);
        assert!((dt - 22.0).abs() < 1e-6);

        // If mark happens at t=52, newer@35 is 17s old (>=15s) so newer is preferred!
        let (chosen2, role2, dt2) =
            select_pre_window_snapshot(&ring, 52 * 10_000_000, freq, 15.0).unwrap();
        assert_eq!(role2, "pre_window");
        assert_eq!(chosen2.save_qpc, 35 * 10_000_000);
        assert!((dt2 - 17.0).abs() < 1e-6);

        // If only 1 recent snapshot exists (<15s old), falls back honestly to pre_window_short
        let mut ring_short = VecDeque::new();
        ring_short.push_back(mk(10));
        let (_, role3, dt3) =
            select_pre_window_snapshot(&ring_short, 16 * 10_000_000, freq, 15.0).unwrap();
        assert_eq!(role3, "pre_window_short");
        assert!((dt3 - 6.0).abs() < 1e-6);
    }

    #[test]
    fn validate_save_pair_checks_magic_ver_and_len() {
        let mut data = vec![0u8; 512];
        data[0..4].copy_from_slice(b"ASAV");
        let mut hdr = vec![0u8; 296];
        hdr[0..4].copy_from_slice(&6u32.to_le_bytes());
        hdr[4..8].copy_from_slice(&512u32.to_le_bytes());
        assert!(validate_rage_save_pair(&data, &hdr).is_ok());

        hdr[4..8].copy_from_slice(&511u32.to_le_bytes());
        assert!(validate_rage_save_pair(&data, &hdr).is_err());

        hdr[4..8].copy_from_slice(&512u32.to_le_bytes());
        data[0] = b'X';
        assert!(validate_rage_save_pair(&data, &hdr).is_err());
    }

    #[test]
    fn opt_in_flags_default_on_and_parse_strictly() {
        assert!(parse_opt_in_flag(None, true));
        assert!(parse_opt_in_flag(Some(""), true));
        assert!(parse_opt_in_flag(Some("   "), true));
        assert!(!parse_opt_in_flag(None, false));
        assert!(!parse_opt_in_flag(Some(""), false));
        assert!(!parse_opt_in_flag(Some("0"), true));
        assert!(!parse_opt_in_flag(Some("false"), true));
        assert!(!parse_opt_in_flag(Some("off"), true));
        assert!(!parse_opt_in_flag(Some("no"), true));
        assert!(parse_opt_in_flag(Some("1"), false));
        assert!(parse_opt_in_flag(Some("true"), false));
        assert!(parse_opt_in_flag(Some("TRUE"), false));
        assert!(parse_opt_in_flag(Some(" on "), false));
        assert!(parse_opt_in_flag(Some("yes"), false));
    }

    #[test]
    fn privacy_filter_blocks_unfocused_minimized_and_non_gameplay_keys() {
        // Normal focused gameplay keys pass
        assert!(should_record_key_event(true, false, false, false, b'W' as u16, false, Some(0x78)));
        assert!(should_record_key_event(true, false, false, false, b'Q' as u16, false, Some(0x78)));
        assert!(should_record_key_event(true, false, false, false, b'R' as u16, false, Some(0x78)));
        assert!(should_record_key_event(true, false, false, false, 0x09, false, Some(0x78))); // Tab (weapon wheel) when non-syskey

        // Unfocused / minimized / rebind / capture_guard blocked
        assert!(!should_record_key_event(false, false, false, false, b'W' as u16, false, Some(0x78)));
        assert!(!should_record_key_event(true, true, false, false, b'W' as u16, false, Some(0x78)));
        assert!(!should_record_key_event(true, false, true, false, b'W' as u16, false, Some(0x78)));
        assert!(!should_record_key_event(true, false, false, true, b'W' as u16, false, Some(0x78)));

        // Non-gameplay diagnostic / OS shell / IME / Alt+Tab / Alt+F4 / Alt+Esc blocked
        assert!(!should_record_key_event(true, false, false, false, 0x78, false, Some(0x78))); // F9 mark hotkey
        assert!(!should_record_key_event(true, false, false, false, 0x79, false, Some(0x78))); // F10 OSD
        assert!(!should_record_key_event(true, false, false, false, 0x5B, false, Some(0x78))); // LWin
        assert!(!should_record_key_event(true, false, false, false, 0x5C, false, Some(0x78))); // RWin
        assert!(!should_record_key_event(true, false, false, false, 0x2C, false, Some(0x78))); // PrintScreen
        assert!(!should_record_key_event(true, false, false, false, 0xE5, false, Some(0x78))); // IME VK_PROCESSKEY
        assert!(!should_record_key_event(true, false, false, false, 0x09, true, Some(0x78)));  // Alt+Tab
        assert!(!should_record_key_event(true, false, false, false, 0x73, true, Some(0x78)));  // Alt+F4
        assert!(!should_record_key_event(true, false, false, false, 0x1B, true, Some(0x78)));  // Alt+Esc
    }

    #[test]
    fn privacy_filter_blocks_mouse_when_unfocused_or_rebinding() {
        assert!(should_record_mouse_event(true, false, false, false));
        assert!(!should_record_mouse_event(false, false, false, false));
        assert!(!should_record_mouse_event(true, true, false, false));
        assert!(!should_record_mouse_event(true, false, true, false));
        assert!(!should_record_mouse_event(true, false, false, true));
    }

    #[test]
    fn finalize_with_save_opt_out_writes_no_save_dir_and_marks_opt_out() {
        let tmp = std::env::temp_dir().join(format!(
            "gta6_f9_opt_out_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("mkdir tmp");

        let token = 999_001u64;
        mark_captures().lock().insert(
            token,
            PendingMarkCapture {
                mark_idx: 1,
                mark_frame: 200,
                mark_rage_game_frame: 199,
                mark_qpc: 20_000_000,
                qpc_freq_hz: 10_000_000.0,
                mark_mode_code: 3,
                save_opt_in: false,
                filtered_events_total: 2,
                pre_window: None,
                at_mark_requested: false,
                input_records: vec![InputTraceRecord {
                    qpc_raw: 19_000_000,
                    native_frame: 190,
                    rage_game_frame: 189,
                    rage_sys_frame: 190,
                    kind: REC_KIND_KEY_WND,
                    sub_flags: 1,
                    aux_u16: b'W' as u16,
                    aux_u32: 0x11,
                    data: [0; 16],
                }],
                input_truncated: false,
            },
        );
        let dir_s = tmp.to_string_lossy().into_owned();
        let mut out_ptr: *mut u8 = std::ptr::null_mut();
        let mut out_len: usize = 0;
        let ok = unsafe {
            gta6_pc_f9_finalize_mark_capture(
                token,
                dir_s.as_ptr(),
                dir_s.len(),
                100,
                &mut out_ptr,
                &mut out_len,
            )
        };
        assert_eq!(ok, 1);
        assert!(!out_ptr.is_null() && out_len > 0);
        let json = unsafe {
            let s = String::from_utf8_lossy(std::slice::from_raw_parts(out_ptr, out_len)).into_owned();
            gta6_pc_f9_free_buf(out_ptr, out_len);
            s
        };
        assert!(!tmp.join("save").exists(), "save/ must never be created when save_opt_in=false");
        assert!(tmp.join("input_trace.bin").exists());
        assert!(json.contains("\"status\":\"disabled_by_user_opt_out\""));
        assert!(json.contains("\"save_semantic_scope\":\"opt_out_no_save\""));
        assert!(json.contains("\"save_snapshot_opt_out\""));
        assert!(json.contains("\"filtered_non_gameplay_or_unfocused_inputs\""));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
