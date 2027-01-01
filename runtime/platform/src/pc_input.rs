//! Pure Windows PC Input Services (`XInput` + Win32 Raw Input Keyboard/Mouse).
//!
//! Linked directly into RAGE's `ioPad`, `ioKeyboard`, and `CControl` subsystems at build time via
//! `tools/pe_relinker` (`gameinput.dll` dropped completely from `gta6pc.exe` PE imports;
//! zero `IGameInput` / `IGameInputDevice` / `IGameInputReading` COM objects).

use parking_lot::Mutex;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::time::Instant;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::XboxController::{
    XINPUT_STATE, XINPUT_VIBRATION, XInputGetState, XInputSetState,
};

use crate::pc_log;

// RAGE EXE RVAs (game_scarlett_master.exe v1.0.2.1)
const RVA_RAGE_LOCK: usize = 0x0000_4b40;
const RVA_RAGE_UNLOCK: usize = 0x04d9_dab0;

const RVA_PAD_HAS_ID: usize = 0x006a_ec10;
const RVA_PAD_SLOT_CLEAR: usize = 0x006a_ef40;
const RVA_PAD_SLOT_COPY: usize = 0x0221_1310;
const RVA_PAD_LIST_PUSH: usize = 0x0221_16b0;
const RVA_PAD_MGR_ON_CONNECT: usize = 0x0221_1da0;

const RVA_KB_LOCK: usize = 0x09ab_1b68;
const RVA_KB_CUR_PTR: usize = 0x09ab_1bb0;
const RVA_KB_PREV_PTR: usize = 0x09ab_1bb8;
const RVA_KB_MERGED: usize = 0x09ab_19e8;
const RVA_KB_DOUBLE_BUF: usize = 0x09ab_17e8;
const RVA_KB_BUF_IDX: usize = 0x09ab_1ae8;
const RVA_KB_MAP_VK: usize = 0x043a_1f60;

const PAD_DEVICE_ID: [u8; 32] = *b"GTA6PC-XINPUT-GAMEPAD-0000000001";

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PcGamepadState {
    pub buttons: u32,
    pub left_trigger: f32,
    pub right_trigger: f32,
    pub left_thumb_x: f32,
    pub left_thumb_y: f32,
    pub right_thumb_x: f32,
    pub right_thumb_y: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PcRumbleParams {
    pub low_frequency: f32,
    pub high_frequency: f32,
    pub left_trigger: f32,
    pub right_trigger: f32,
}

pub type XInputFilterFn = unsafe extern "C" fn(*mut c_void, u32, *mut c_void);

#[derive(Clone, Copy)]
struct XInputFilterEntry {
    handle: u64,
    func: XInputFilterFn,
    user_data: usize,
}

static XINPUT_FILTERS: Mutex<Vec<XInputFilterEntry>> = Mutex::new(Vec::new());
static XINPUT_FILTER_COUNT: AtomicU32 = AtomicU32::new(0);
static XINPUT_FILTER_NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);

pub fn register_xinput_filter(
    func: Option<XInputFilterFn>,
    user_data: *mut c_void,
    out_handle: *mut u64,
) -> i32 {
    let (Some(cb), false) = (func, out_handle.is_null()) else {
        return -1;
    };
    let h = XINPUT_FILTER_NEXT_HANDLE.fetch_add(1, Ordering::Relaxed).max(1);
    let mut list = XINPUT_FILTERS.lock();
    list.push(XInputFilterEntry {
        handle: h,
        func: cb,
        user_data: user_data as usize,
    });
    XINPUT_FILTER_COUNT.store(list.len() as u32, Ordering::Release);
    drop(list);
    unsafe {
        *out_handle = h;
    }
    0
}

pub fn unregister_xinput_filter(handle: u64) -> i32 {
    if handle == 0 {
        return -1;
    }
    let mut list = XINPUT_FILTERS.lock();
    let before = list.len();
    list.retain(|e| e.handle != handle);
    let after = list.len();
    XINPUT_FILTER_COUNT.store(after as u32, Ordering::Release);
    if after < before { 0 } else { -1 }
}

#[inline]
fn apply_xinput_filters(slot: u32, xs: &mut XINPUT_STATE) {
    if XINPUT_FILTER_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    let snapshot: Vec<XInputFilterEntry> = XINPUT_FILTERS.lock().clone();
    for entry in snapshot {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            (entry.func)(entry.user_data as *mut c_void, slot, (xs as *mut XINPUT_STATE).cast());
        }));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_register_xinput_filter_cb(
    cb: Option<XInputFilterFn>,
    user_data: *mut c_void,
    out_handle: *mut u64,
) -> i32 {
    register_xinput_filter(cb, user_data, out_handle)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_pc_unregister_xinput_filter_cb(handle: u64) -> i32 {
    unregister_xinput_filter(handle)
}

#[derive(Clone, Copy, Default)]
struct AutoAction {
    start_ms: u64,
    dur_ms: u64,
    /// 0 = process start, 1 = `@` WORLD_ANCHOR relative, 2 = `^` TELEPORT_SETTLED relative.
    time_mode: u8,
    buttons: u32,
    lt: f32,
    rt: f32,
    lx: f32,
    ly: f32,
    rx: f32,
    ry: f32,
}

static T0: OnceLock<Instant> = OnceLock::new();
static AUTOPRESS_A_START: OnceLock<Option<u64>> = OnceLock::new();
static AUTO_SCRIPT: OnceLock<Vec<AutoAction>> = OnceLock::new();
static ACTIVE_XINPUT_SLOT: AtomicU32 = AtomicU32::new(0);
static BENCH_PAD_ACTIVE: AtomicBool = AtomicBool::new(false);
static BENCH_PAD_STATE: OnceLock<parking_lot::Mutex<PcGamepadState>> = OnceLock::new();

/// Set or clear closed-loop real-physics driving gamepad input from Benchmark v2 (`bench_director`).
/// Default-OFF (`BENCH_PAD_ACTIVE == false`): costs a single relaxed atomic load when inactive.
pub fn set_bench_pad_override(state: Option<PcGamepadState>) {
    match state {
        Some(st) => {
            *BENCH_PAD_STATE
                .get_or_init(|| parking_lot::Mutex::new(PcGamepadState::default()))
                .lock() = st;
            BENCH_PAD_ACTIVE.store(true, Ordering::Release);
        }
        None => {
            BENCH_PAD_ACTIVE.store(false, Ordering::Release);
            if let Some(m) = BENCH_PAD_STATE.get() {
                *m.lock() = PcGamepadState::default();
            }
        }
    }
}

#[inline]
pub fn is_bench_pad_override_active() -> bool {
    BENCH_PAD_ACTIVE.load(Ordering::Relaxed)
}

#[inline]
fn exe_base() -> usize {
    unsafe { GetModuleHandleW(std::ptr::null()) as usize }
}

fn now_us() -> u64 {
    T0.get_or_init(Instant::now).elapsed().as_micros() as u64
}

fn parse_auto_chord(chord: &str) -> AutoAction {
    let mut act = AutoAction::default();
    for part in chord.split('+') {
        match part.trim().to_ascii_uppercase().as_str() {
            "A" => act.buttons |= 0x4,
            "B" => act.buttons |= 0x8,
            "X" => act.buttons |= 0x10,
            "Y" => act.buttons |= 0x20,
            "U" | "UP" => act.buttons |= 0x40,
            "D" | "DOWN" => act.buttons |= 0x80,
            "L" | "LEFT" => act.buttons |= 0x100,
            "R" | "RIGHT" => act.buttons |= 0x200,
            "LB" => act.buttons |= 0x400,
            "RB" => act.buttons |= 0x800,
            "LS" => act.buttons |= 0x1000,
            "RS" => act.buttons |= 0x2000,
            "S" | "START" => act.buttons |= 0x1,
            "BACK" | "VIEW" => act.buttons |= 0x2,
            "LT" => act.lt = 1.0,
            "RT" => act.rt = 1.0,
            "RT_HALF" | "RTH" => act.rt = 0.58,
            "LS_UP" | "LSU" => act.ly = 1.0,
            "LS_DOWN" | "LSD" => act.ly = -1.0,
            "LS_LEFT" | "LSL" => act.lx = -1.0,
            "LS_RIGHT" | "LSR" => act.lx = 1.0,
            "LS_UL" => {
                act.lx = -0.707;
                act.ly = 0.707;
            }
            "LS_UR" => {
                act.lx = 0.707;
                act.ly = 0.707;
            }
            "LS_DL" => {
                act.lx = -0.707;
                act.ly = -0.707;
            }
            "LS_DR" => {
                act.lx = 0.707;
                act.ly = -0.707;
            }
            "RS_LEFT" | "RSL" => act.rx = -0.65,
            "RS_RIGHT" | "RSR" => act.rx = 0.65,
            "RSL_SLOW" => act.rx = -0.35,
            "RSR_SLOW" => act.rx = 0.35,
            "RSD" | "RS_DOWN" | "SCROLL_DOWN" => act.ry = -0.55,
            "RSU" | "RS_UP" | "SCROLL_UP" => act.ry = 0.55,
            other => {
                if let Some((k, v)) = other.split_once('=') {
                    if let Ok(fv) = v.trim().parse::<f32>() {
                        match k.trim() {
                            "LT" => act.lt = fv.clamp(0.0, 1.0),
                            "RT" => act.rt = fv.clamp(0.0, 1.0),
                            "LX" => act.lx = fv.clamp(-1.0, 1.0),
                            "LY" => act.ly = fv.clamp(-1.0, 1.0),
                            "RX" => act.rx = fv.clamp(-1.0, 1.0),
                            "RY" => act.ry = fv.clamp(-1.0, 1.0),
                            _ => {}
                        }
                    }
                }
            }
        }
    }
    act
}

pub(crate) fn native_anchor_elapsed_ms() -> i64 {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    type FnAnchorMs = extern "C" fn() -> i64;
    static FN: OnceLock<Option<FnAnchorMs>> = OnceLock::new();
    let f_opt = *FN.get_or_init(|| unsafe {
        let mut name_w: Vec<u16> = "snap_native.dll\0".encode_utf16().collect();
        let h = GetModuleHandleW(name_w.as_mut_ptr());
        if h.is_null() {
            return None;
        }
        GetProcAddress(h, b"gta6_native_anchor_elapsed_ms\0".as_ptr())
            .map(|p| std::mem::transmute::<_, FnAnchorMs>(p))
    });
    f_opt.map_or(-1, |f| f())
}

pub(crate) fn native_teleport_settled_elapsed_ms() -> i64 {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    type FnSettleMs = extern "C" fn() -> i64;
    static FN: OnceLock<Option<FnSettleMs>> = OnceLock::new();
    let f_opt = *FN.get_or_init(|| unsafe {
        let mut name_w: Vec<u16> = "snap_native.dll\0".encode_utf16().collect();
        let h = GetModuleHandleW(name_w.as_mut_ptr());
        if h.is_null() {
            return None;
        }
        GetProcAddress(h, b"gta6_native_teleport_settled_elapsed_ms\0".as_ptr())
            .map(|p| std::mem::transmute::<_, FnSettleMs>(p))
    });
    f_opt.map_or(-1, |f| f())
}

pub(crate) fn native_user_mark_enabled() -> bool {
    static EN: OnceLock<bool> = OnceLock::new();
    *EN.get_or_init(|| {
        std::env::var("GTA6_USER_MARK")
            .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"))
            || std::env::var("GTA6_USER_MARK_DIR")
                .is_ok_and(|v| !v.trim().is_empty() && v.trim() != "0")
            || std::env::var("GTA6_USER_MARK_AUTO_SEC")
                .is_ok_and(|v| !v.trim().is_empty() && v.trim() != "0")
    })
}

pub(crate) fn native_user_mark_hotkey_vk() -> u32 {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    type FnVk = extern "C" fn() -> u32;
    static VK: OnceLock<u32> = OnceLock::new();
    *VK.get_or_init(|| unsafe {
        let mut name_w: Vec<u16> = "snap_native.dll\0".encode_utf16().collect();
        let h = GetModuleHandleW(name_w.as_mut_ptr());
        if !h.is_null() {
            if let Some(p) = GetProcAddress(h, b"gta6_native_mark_hotkey_vk\0".as_ptr()) {
                let f: FnVk = std::mem::transmute(p);
                return f();
            }
        }
        0x78 // VK_F9 default
    })
}

pub(crate) fn trigger_native_user_mark() {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    type FnTrig = extern "C" fn() -> u32;
    static FN: OnceLock<Option<FnTrig>> = OnceLock::new();
    let f_opt = *FN.get_or_init(|| unsafe {
        let mut name_w: Vec<u16> = "snap_native.dll\0".encode_utf16().collect();
        let h = GetModuleHandleW(name_w.as_mut_ptr());
        if h.is_null() {
            return None;
        }
        GetProcAddress(h, b"gta6_native_mark_trigger\0".as_ptr())
            .map(|p| std::mem::transmute::<_, FnTrig>(p))
    });
    if let Some(f) = f_opt {
        let _ = f();
    }
}

fn isolate_script_input() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("GTA6_AUTO_ISOLATE_INPUT").is_ok_and(|v| v.trim() == "1"))
}

fn load_auto_script_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if (trimmed.ends_with(".txt") || trimmed.ends_with(".route"))
        && std::path::Path::new(trimmed).is_file()
    {
        if let Ok(contents) = std::fs::read_to_string(trimmed) {
            let mut joined = Vec::new();
            for line in contents.lines() {
                let l = line.split('#').next().unwrap_or("").trim();
                if !l.is_empty() {
                    joined.push(l);
                }
            }
            return joined.join(",");
        }
    }
    trimmed.to_string()
}

fn auto_script_state() -> PcGamepadState {
    let script = AUTO_SCRIPT.get_or_init(|| {
        let mut out = Vec::new();
        let raw_opt = std::env::var("GTA6_AUTO_SCRIPT_FILE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| std::env::var("GTA6_AUTO_SCRIPT").ok());
        if let Some(raw_env) = raw_opt {
            let raw = load_auto_script_text(&raw_env);
            for tok in raw.split(',') {
                let mut it = tok.trim().split(':');
                if let (Some(ts_raw), Some(chord)) = (it.next(), it.next()) {
                    let dur_ms = it
                        .next()
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .unwrap_or(220);
                    let ts_trim = ts_raw.trim();
                    let (time_mode, ts_num) = if let Some(rest) = ts_trim.strip_prefix('@') {
                        (1u8, rest)
                    } else if let Some(rest) = ts_trim.strip_prefix('^') {
                        (2u8, rest)
                    } else {
                        (0u8, ts_trim)
                    };
                    if let Ok(sec) = ts_num.parse::<f64>() {
                        if sec >= 0.0 {
                            let mut act = parse_auto_chord(chord);
                            let any_analog = act.lt != 0.0
                                || act.rt != 0.0
                                || act.lx != 0.0
                                || act.ly != 0.0
                                || act.rx != 0.0
                                || act.ry != 0.0;
                            if act.buttons != 0 || any_analog {
                                act.start_ms = (sec * 1000.0) as u64;
                                act.dur_ms = dur_ms;
                                act.time_mode = time_mode;
                                out.push(act);
                            }
                        }
                    }
                }
            }
        }
        out
    });
    let ms = now_us() / 1000;
    let anc_ms = native_anchor_elapsed_ms();
    let set_ms = if script.iter().any(|a| a.time_mode == 2) {
        native_teleport_settled_elapsed_ms()
    } else {
        -1
    };
    let mut gp = PcGamepadState::default();
    let mut matched = false;
    for act in script {
        let cur_t = match act.time_mode {
            1 => {
                if anc_ms < 0 {
                    continue;
                }
                anc_ms as u64
            }
            2 => {
                if set_ms < 0 {
                    continue;
                }
                set_ms as u64
            }
            _ => ms,
        };
        if cur_t >= act.start_ms && cur_t < act.start_ms.saturating_add(act.dur_ms) {
            matched = true;
            gp.buttons |= act.buttons;
            if act.lt > gp.left_trigger {
                gp.left_trigger = act.lt;
            }
            if act.rt > gp.right_trigger {
                gp.right_trigger = act.rt;
            }
            if act.lx != 0.0 {
                gp.left_thumb_x = act.lx;
            }
            if act.ly != 0.0 {
                gp.left_thumb_y = act.ly;
            }
            if act.rx != 0.0 {
                gp.right_thumb_x = act.rx;
            }
            if act.ry != 0.0 {
                gp.right_thumb_y = act.ry;
            }
        }
    }
    if matched {
        return gp;
    }
    let start_sec = *AUTOPRESS_A_START.get_or_init(|| {
        std::env::var("GTA6_AUTOPRESS_A_SEC")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
    });
    let Some(t0_sec) = start_sec else {
        return gp;
    };
    let base = t0_sec * 1000;
    if ms < base {
        return gp;
    }
    let rel = (ms - base) % 3000;
    if rel < 250 {
        gp.buttons = 0x4;
    }
    gp
}

fn pad_state_nonzero(st: &PcGamepadState) -> bool {
    st.buttons != 0
        || st.left_trigger != 0.0
        || st.right_trigger != 0.0
        || st.left_thumb_x != 0.0
        || st.left_thumb_y != 0.0
        || st.right_thumb_x != 0.0
        || st.right_thumb_y != 0.0
}

/// Polls ONLY physical XInput controllers plus opt-in `GTA6_AUTO_SCRIPT` / `GTA6_AUTOPRESS_A_SEC`.
/// Returns `(state, has_source)` where `has_source` is `true` only when a physical XInput pad is
/// connected or an automation script is actively outputting gamepad state. Keyboard keys are NEVER
/// translated into gamepad buttons or sticks.
fn poll_xinput_pad() -> (PcGamepadState, bool) {
    if crate::diag_f9_replay::is_active() {
        return crate::diag_f9_replay::poll_replay_pad_state();
    }
    if BENCH_PAD_ACTIVE.load(Ordering::Acquire) {
        if let Some(m) = BENCH_PAD_STATE.get() {
            return (*m.lock(), true);
        }
    }
    let auto_gp = auto_script_state();
    let auto_active = pad_state_nonzero(&auto_gp);
    if isolate_script_input() {
        return (auto_gp, auto_active);
    }

    let mut xinput_state: Option<PcGamepadState> = None;
    let mut xs: XINPUT_STATE = unsafe { std::mem::zeroed() };
    for slot in 0..4u32 {
        if unsafe { XInputGetState(slot, &mut xs) } == 0 {
            apply_xinput_filters(slot, &mut xs);
            ACTIVE_XINPUT_SLOT.store(slot, Ordering::Relaxed);
            static XINPUT_LOGGED: AtomicU32 = AtomicU32::new(0);
            if XINPUT_LOGGED.swap(1, Ordering::Relaxed) == 0 {
                pc_log!("Xbox XInput controller connected on slot {slot}!");
            }
            let gp = xs.Gamepad;
            let mut b = 0u32;
            let w = gp.wButtons;
            if w & 0x0010 != 0 { b |= 0x1; }     // Start -> Menu
            if w & 0x0020 != 0 { b |= 0x2; }     // Back -> View
            if w & 0x1000 != 0 { b |= 0x4; }     // A
            if w & 0x2000 != 0 { b |= 0x8; }     // B
            if w & 0x4000 != 0 { b |= 0x10; }    // X
            if w & 0x8000 != 0 { b |= 0x20; }    // Y
            if w & 0x0001 != 0 { b |= 0x40; }    // Up
            if w & 0x0002 != 0 { b |= 0x80; }    // Down
            if w & 0x0004 != 0 { b |= 0x100; }   // Left
            if w & 0x0008 != 0 { b |= 0x200; }   // Right
            if w & 0x0100 != 0 { b |= 0x400; }   // LB
            if w & 0x0200 != 0 { b |= 0x800; }   // RB
            if w & 0x0040 != 0 { b |= 0x1000; }  // LS
            if w & 0x0080 != 0 { b |= 0x2000; }  // RS
            let norm = |v: i16| (v as f32 / 32767.0).clamp(-1.0, 1.0);
            let lx = norm(gp.sThumbLX);
            let ly = norm(gp.sThumbLY);
            let rx = norm(gp.sThumbRX);
            let ry = norm(gp.sThumbRY);
            let lt = gp.bLeftTrigger as f32 / 255.0;
            let rt = gp.bRightTrigger as f32 / 255.0;
            if b != 0
                || lt > 0.15
                || rt > 0.15
                || lx.abs() > 0.25
                || ly.abs() > 0.25
                || rx.abs() > 0.25
                || ry.abs() > 0.25
            {
                crate::pc_kbm_icons::note_gamepad_activity("xinput");
            }
            xinput_state = Some(PcGamepadState {
                buttons: b,
                left_trigger: lt,
                right_trigger: rt,
                left_thumb_x: lx,
                left_thumb_y: ly,
                right_thumb_x: rx,
                right_thumb_y: ry,
            });
            break;
        }
    }

    let has_xinput = xinput_state.is_some();
    let mut st = xinput_state.unwrap_or_default();
    st.buttons |= auto_gp.buttons;
    if auto_gp.left_trigger > st.left_trigger {
        st.left_trigger = auto_gp.left_trigger;
    }
    if auto_gp.right_trigger > st.right_trigger {
        st.right_trigger = auto_gp.right_trigger;
    }
    if auto_gp.left_thumb_x != 0.0 {
        st.left_thumb_x = auto_gp.left_thumb_x;
    }
    if auto_gp.left_thumb_y != 0.0 {
        st.left_thumb_y = auto_gp.left_thumb_y;
    }
    if auto_gp.right_thumb_x != 0.0 {
        st.right_thumb_x = auto_gp.right_thumb_x;
    }
    if auto_gp.right_thumb_y != 0.0 {
        st.right_thumb_y = auto_gp.right_thumb_y;
    }

    static FIRST_POLL: AtomicU64 = AtomicU64::new(0);
    if FIRST_POLL.fetch_add(1, Ordering::Relaxed) == 0 {
        pc_log!(
            "Native Windows XInput pad polling active (keyboard-to-gamepad fallback removed, 0 COM)"
        );
    }
    static LAST_BTN: AtomicU32 = AtomicU32::new(0);
    static BTN_LOGS: AtomicU32 = AtomicU32::new(0);
    let prev = LAST_BTN.swap(st.buttons, Ordering::Relaxed);
    if st.buttons != prev && st.buttons != 0 && BTN_LOGS.fetch_add(1, Ordering::Relaxed) < 64 {
        pc_log!("Native Gamepad button press: buttons={:#x}", st.buttons);
    }
    (st, has_xinput || auto_active)
}

#[inline]
unsafe fn pad_slot_has_id(slot: *const u8) -> bool {
    if slot.is_null() {
        return false;
    }
    let has_id: unsafe extern "C" fn(*const u8) -> u8 =
        unsafe { std::mem::transmute(exe_base() + RVA_PAD_HAS_ID) };
    unsafe { has_id(slot) != 0 }
}

/// Replaces `0x0592582c..0x0592586e` (`ioPadManager::Init` device callback registration).
/// Registers the native PC controller slot directly with RAGE's `0x02211da0` without any
/// `IGameInput` or `IGameInputDevice` COM object (`[slot + 0x20] == NULL`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_pad_mgr_init(mgr: *mut u8) {
    if mgr.is_null() {
        return;
    }
    unsafe { *(mgr.add(0x558) as *mut u64) = 1 };
    let mgr_addr = mgr as usize;
    let _ = std::thread::Builder::new()
        .name("pc-xinput-init".into())
        .spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(10));
            #[repr(C, align(16))]
            struct NativePadSlot([u8; 0x48]);
            let mut slot = NativePadSlot([0u8; 0x48]);
            slot.0[0x00..0x20].copy_from_slice(&PAD_DEVICE_ID);
            // `[slot + 0x20] = 0` (zero COM pointers!) and initialize RAGE's embedded `RLock`
            // (`+0x28..+0x48`) identically to `0x02211d10` / `0x006aef40`.
            unsafe {
                *(slot.0.as_mut_ptr().add(0x28) as *mut u64) = 0xFFFF_FFFF_0000_0000;
                *(slot.0.as_mut_ptr().add(0x30) as *mut u64) = 0x7F;
                *(slot.0.as_mut_ptr().add(0x38) as *mut u32) = 0;
                *(slot.0.as_mut_ptr().add(0x44) as *mut u32) = 0x3E8;
                let on_connect: unsafe extern "C" fn(*mut u8, *const u8, u32) =
                    std::mem::transmute(exe_base() + RVA_PAD_MGR_ON_CONNECT);
                on_connect(mgr_addr as *mut u8, slot.0.as_ptr(), 1);
            }
            pc_log!("Registered native PC XInput controller slot with RAGE ioPadManager");
        });
}

static PAD_POLL_RAN_THIS_TICK: AtomicBool = AtomicBool::new(false);

/// Runs default-OFF diagnostic hooks (`GTA6_PRINT_POS`, `GTA6_TELEPORT`, `GTA6_USER_MARK`,
/// `GTA6_INPUT_RECORD`) on ticks where no `ioPad` was connected so `ioPad::PollSlots` skipped
/// `gta6_pc_pad_poll_state`. Zero overhead when all diagnostic env vars are unset.
pub(crate) fn tick_diag_if_pad_unpolled() {
    if PAD_POLL_RAN_THIS_TICK.swap(false, Ordering::AcqRel) {
        return;
    }
    let mut dummy = PcGamepadState::default();
    static DIAG_TP_UNPOLLED_FLAG: AtomicU8 = AtomicU8::new(0);
    match DIAG_TP_UNPOLLED_FLAG.load(Ordering::Relaxed) {
        1 => {}
        2 => crate::diag_teleport::on_main_update_poll(&mut dummy),
        _ => {
            let on = std::env::var("GTA6_TELEPORT")
                .is_ok_and(|s| !s.trim().is_empty() && s.trim() != "0")
                || std::env::var("GTA6_PRINT_POS").is_ok_and(|s| s.trim() == "1")
                || native_user_mark_enabled()
                || crate::diag_f9_replay::is_active();
            DIAG_TP_UNPOLLED_FLAG.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            if on {
                crate::diag_teleport::on_main_update_poll(&mut dummy);
            }
        }
    }
    if crate::diag_input_rec::is_active() && crate::diag_input_rec::mode_fast() == 2 {
        crate::diag_input_rec::on_pad_poll(&mut dummy);
    }
}

/// Replaces `0x007a4228..0x007a425b` inside `0x007a41b0` (`ioPad::PollSlots`).
/// Writes `PcGamepadState` directly onto the stack with zero heap allocations and zero COM vtables.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_pad_poll_state(
    slot: *const u8,
    out_state: *mut PcGamepadState,
) -> u8 {
    if slot.is_null() || out_state.is_null() || !unsafe { pad_slot_has_id(slot) } {
        return 0;
    }
    PAD_POLL_RAN_THIS_TICK.store(true, Ordering::Release);
    let (mut gp, mut pad_active) = poll_xinput_pad();
    // In replay mode after teleport settles, fill `gp` BEFORE `diag_teleport` so `diag_teleport`'s
    // post-settle `any_input` camera-lock release matches the exact millisecond recorded.
    let replay_post_settle =
        crate::diag_input_rec::mode_fast() == 3 && native_teleport_settled_elapsed_ms() >= 0;
    if replay_post_settle {
        crate::diag_input_rec::on_pad_poll(&mut gp);
        pad_active = true;
    }
    static DIAG_TP_FLAG: AtomicU8 = AtomicU8::new(0);
    match DIAG_TP_FLAG.load(Ordering::Relaxed) {
        1 => {}
        2 => crate::diag_teleport::on_main_update_poll(&mut gp),
        _ => {
            let on = std::env::var("GTA6_TELEPORT")
                .is_ok_and(|s| !s.trim().is_empty() && s.trim() != "0")
                || std::env::var("GTA6_PRINT_POS").is_ok_and(|s| s.trim() == "1")
                || native_user_mark_enabled()
                || crate::diag_f9_replay::is_active();
            DIAG_TP_FLAG.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            if on {
                crate::diag_teleport::on_main_update_poll(&mut gp);
            }
        }
    }
    if !replay_post_settle && crate::diag_input_rec::is_active() {
        crate::diag_input_rec::on_pad_poll(&mut gp);
        if crate::diag_input_rec::mode_fast() == 3 {
            pad_active = true;
        }
    }
    if pad_state_nonzero(&gp) {
        pad_active = true;
    }
    static HAS_AUTO_SCRIPT: OnceLock<bool> = OnceLock::new();
    let auto_script_on = *HAS_AUTO_SCRIPT.get_or_init(|| {
        std::env::var("GTA6_AUTO_SCRIPT")
            .ok()
            .is_some_and(|s| !s.trim().is_empty())
    });
    let bench_pad_on = is_bench_pad_override_active();
    if crate::pc_kbm::has_focus_fast() || auto_script_on || bench_pad_on {
        crate::diag_f9_repro::record_pad_state(
            0,
            &gp,
            pad_active,
            auto_script_on || bench_pad_on,
            false,
            crate::pc_kbm::query_qpc().max(0) as u64,
        );
    } else if pad_active {
        crate::diag_f9_repro::note_filtered_input();
    }
    static PREV_PAD_ACTIVE: AtomicBool = AtomicBool::new(false);
    let was_active = PREV_PAD_ACTIVE.swap(pad_active, Ordering::Relaxed);
    if pad_active || was_active {
        // Emit state while active, plus ONE clean zero-state release tick when disconnecting.
        unsafe { *out_state = gp };
        1
    } else {
        unsafe { *out_state = PcGamepadState::default() };
        0
    }
}

/// Replaces `0x006aece0` (`ioPadManager::CheckActivePad(mgr, out_slot, count, slots)`).
/// Assigns the native PC XInput slot only when a physical XInput controller is actually connected
/// (or a gamepad automation/replay script is explicitly active) — never from keyboard/mouse.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_pad_check_active(
    mgr: *const u8,
    out_slot: *mut u8,
    count: u32,
    slots: *const u8,
) {
    if out_slot.is_null() {
        return;
    }
    let base = exe_base();
    let clear_slot: unsafe extern "C" fn(*mut u8) =
        unsafe { std::mem::transmute(base + RVA_PAD_SLOT_CLEAR) };
    if mgr.is_null() || slots.is_null() || count == 0 {
        unsafe { clear_slot(out_slot) };
        return;
    }
    let (_gp, active) = poll_xinput_pad();
    let replay_active = crate::diag_input_rec::mode_fast() == 3 || crate::diag_f9_replay::is_active();
    if active || replay_active {
        let copy_slot: unsafe extern "C" fn(*mut u8, *const u8) =
            unsafe { std::mem::transmute(base + RVA_PAD_SLOT_COPY) };
        for i in 0..(count as usize) {
            let s = unsafe { slots.add(i * 0x48) };
            if unsafe { pad_slot_has_id(s) } {
                unsafe { copy_slot(out_slot, s) };
                return;
            }
        }
    }
    unsafe { clear_slot(out_slot) };
}

/// Replaces `0x002990cd..0x00299108` (`CollectGamepadDevices`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_pad_collect_if_valid(slot: *const u8, list: *mut c_void) {
    if !slot.is_null() && !list.is_null() && unsafe { pad_slot_has_id(slot) } {
        let push_fn: unsafe extern "C" fn(*mut c_void, *const u8) =
            unsafe { std::mem::transmute(exe_base() + RVA_PAD_LIST_PUSH) };
        unsafe { push_fn(list, slot) };
    }
}

/// Replaces `0x0053997e..0x005399a3` & `0x007a4606..0x007a462b` (`SetRumbleState`)
/// with direct Windows `XInputSetState` controller vibration.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_pad_set_rumble(
    slot: *const u8,
    params: *const PcRumbleParams,
) {
    if slot.is_null() || params.is_null() || !unsafe { pad_slot_has_id(slot) } {
        return;
    }
    let p = unsafe { *params };
    let vib = XINPUT_VIBRATION {
        wLeftMotorSpeed: (p.low_frequency.clamp(0.0, 1.0) * 65535.0) as u16,
        wRightMotorSpeed: (p.high_frequency.clamp(0.0, 1.0) * 65535.0) as u16,
    };
    let xslot = ACTIVE_XINPUT_SLOT.load(Ordering::Relaxed);
    unsafe {
        let _ = XInputSetState(xslot, &vib);
    }
}

/// Replaces `0x043a1c30` (`ioKeyboard::Update`) directly consuming Win32 Raw Input keyboard
/// state (`pc_kbm`) and RAGE's own `0x043a1f60` key-code mapper (zero `GetAsyncKeyState` polling,
/// zero `IGameInputReading` COM objects).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kb_update() {
    let base = exe_base();
    if base == 0 {
        return;
    }
    unsafe {
        let rage_lock: unsafe extern "C" fn(*mut c_void) =
            std::mem::transmute(base + RVA_RAGE_LOCK);
        let rage_unlock: unsafe extern "C" fn(*mut c_void) =
            std::mem::transmute(base + RVA_RAGE_UNLOCK);
        let map_vk: unsafe extern "C" fn(u32, u32) -> u32 =
            std::mem::transmute(base + RVA_KB_MAP_VK);
        let lock_ptr = (base + RVA_KB_LOCK) as *mut c_void;

        rage_lock(lock_ptr);

        let cur = *((base + RVA_KB_CUR_PTR) as *const *mut u8);
        let prev = *((base + RVA_KB_PREV_PTR) as *const *mut u8);
        let merged = (base + RVA_KB_MERGED) as *mut u8;
        let dbl = (base + RVA_KB_DOUBLE_BUF) as *mut u8;
        let idx_ptr = (base + RVA_KB_BUF_IDX) as *mut u32;

        if !cur.is_null() && !prev.is_null() {
            std::ptr::write_bytes(cur, 0, 256);
            let rec_mode = crate::diag_input_rec::mode_fast();
            if rec_mode == 3 && crate::diag_input_rec::is_replay_kb_active() {
                let mask = crate::diag_input_rec::read_replay_kb_mask();
                for (w_idx, &word) in mask.iter().enumerate() {
                    let mut w = word;
                    while w != 0 {
                        let bit = w.trailing_zeros() as usize;
                        let key = w_idx * 64 + bit;
                        if key != 0 && key < 256 {
                            *cur.add(key) = 0x80;
                        }
                        w &= w - 1;
                    }
                }
            } else {
                let mut live_mask = [0u64; 4];
                let mut active_keys: Vec<crate::pc_kbm::ActiveKeyEntry> = Vec::with_capacity(16);
                crate::pc_kbm::snapshot_for_io_keyboard(&mut active_keys);
                for entry in active_keys {
                    let scan = entry.rage_scan & 0xFF;
                    let vk = entry.win_vk as u32;
                    let rage_key = (map_vk(scan, vk) as usize) & 0xFF;
                    if rage_key != 0 {
                        *cur.add(rage_key) = 0x80;
                        if rec_mode == 2 {
                            live_mask[rage_key / 64] |= 1u64 << (rage_key % 64);
                        }
                    }
                }
                if rec_mode == 2 {
                    crate::diag_input_rec::publish_live_kb_mask(live_mask);
                }
            }
            for i in 0..256usize {
                let c = *cur.add(i);
                let p = *prev.add(i);
                if c != 0 {
                    *merged.add(i) = c;
                } else if p != 0 {
                    *merged.add(i) = 0;
                }
                *prev.add(i) = c;
            }
            let next_idx = ((*idx_ptr) ^ 1) & 1;
            std::ptr::copy_nonoverlapping(merged, dbl.add((next_idx as usize) * 256), 256);
            *idx_ptr = next_idx;
        }

        rage_unlock(lock_ptr);
    }
}

#[allow(dead_code)]
pub(crate) fn native_osd_hotkey_vk() -> u32 {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    type FnVk = extern "C" fn() -> u32;
    static VK: OnceLock<u32> = OnceLock::new();
    *VK.get_or_init(|| unsafe {
        let mut name_w: Vec<u16> = "snap_native.dll\0".encode_utf16().collect();
        let h = GetModuleHandleW(name_w.as_mut_ptr());
        if !h.is_null() {
            if let Some(p) = GetProcAddress(h, b"gta6_native_osd_hotkey_vk\0".as_ptr()) {
                let f: FnVk = std::mem::transmute(p);
                return f();
            }
        }
        0x79 // VK_F10 default
    })
}

#[allow(dead_code)]
pub(crate) fn toggle_native_osd() -> bool {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    type FnTog = extern "C" fn() -> u32;
    static FN: OnceLock<Option<FnTog>> = OnceLock::new();
    let f_opt = *FN.get_or_init(|| unsafe {
        let mut name_w: Vec<u16> = "snap_native.dll\0".encode_utf16().collect();
        let h = GetModuleHandleW(name_w.as_mut_ptr());
        if h.is_null() {
            return None;
        }
        GetProcAddress(h, b"gta6_native_osd_toggle\0".as_ptr())
            .map(|p| std::mem::transmute::<_, FnTog>(p))
    });
    f_opt.is_some_and(|f| f() != 0)
}

#[cfg(test)]
mod xinput_filter_tests {
    use super::*;

    unsafe extern "C" fn mask_y_and_dpad(_user: *mut c_void, _slot: u32, state: *mut c_void) {
        if !state.is_null() {
            let xs = unsafe { &mut *(state as *mut XINPUT_STATE) };
            // Clear Y (0x8000) and D-pad (0x000F)
            xs.Gamepad.wButtons &= !(0x8000 | 0x000F);
        }
    }

    #[test]
    fn xinput_filter_register_apply_and_unregister() {
        let mut h: u64 = 0;
        assert_eq!(register_xinput_filter(None, std::ptr::null_mut(), &mut h), -1);
        assert_eq!(register_xinput_filter(Some(mask_y_and_dpad), std::ptr::null_mut(), &mut h), 0);
        assert_ne!(h, 0);

        let mut xs: XINPUT_STATE = unsafe { std::mem::zeroed() };
        xs.Gamepad.wButtons = 0x8000 | 0x1000 | 0x0001; // Y + A + DPadUp
        apply_xinput_filters(0, &mut xs);
        assert_eq!(xs.Gamepad.wButtons, 0x1000); // Only A survives

        assert_eq!(unregister_xinput_filter(h), 0);
        assert_eq!(unregister_xinput_filter(h), -1);

        xs.Gamepad.wButtons = 0x8000 | 0x0001;
        apply_xinput_filters(0, &mut xs);
        assert_eq!(xs.Gamepad.wButtons, 0x8000 | 0x0001); // Restored after unregister
    }
}
