//! Native Windows Keyboard & Raw Input Mouse Platform Service.
//!
//! Pure Windows / RAGE native input pipeline (zero runtime forwarding/emulation, zero `ioPad`
//! synthesis from keyboard or mouse):
//! - Registers `HID_USAGE_PAGE_GENERIC` mouse (`0x02`) Raw Input on the game HWND
//!   (`sgaWindowClass`) with `RIDEV_DEVNOTIFY`, draining `WM_INPUT` via `GetRawInputData` +
//!   bounded `GetRawInputBuffer` batch drain for high-DPI, acceleration-free camera deltas.
//! - Ingests keyboard events from standard Win32 `WM_KEYDOWN`/`WM_KEYUP`/`WM_SYSKEYDOWN`/
//!   `WM_SYSKEYUP` using hardware PS/2 Set 1 scan codes + `E0` extended flags in `lParam`
//!   (distinguishing L/R modifiers, Numpad vs navigation cluster, and respecting standard Win32
//!   `WH_KEYBOARD_LL` overlay/IME key suppression automatically).
//!   handles relative vs absolute mouse streams without first-packet jumps; releases all held
//!   keys/buttons and clears deltas on focus loss, minimize, size/move, or device hot-unplug.
//! - Writes live-rebindable digital & axis actions (weapons, vehicles w/ progressive keyboard
//!   ramping, boat, aircraft, parachute, pushbike, submersible, interactions, phone, big map,
//!   menus, cutscene/dialogue skip & hold-to-confirm) directly into RAGE's `MainPlayerControl`
//!   (`0x0ab778d0`) `ActionNode` channels with max-by-magnitude arbitration alongside XInput pad.
//! - Applies `dt`-free, deadzone-free, acceleration-free linear Raw Input mouse look directly into
//!   RAGE's camera look stage (`0x0420a142` / `0x03220cd3`) with independent Walk/Aim/Drive
//!   sensitivity and natural vehicle follow-cam auto-centering.
//! - Drives native Big Map client cursor tracking (`0x02323392`) and drag-pan (`0x02322ec3`).

use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicI64, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use std::time::Instant;
use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows_sys::Win32::UI::Input::{
    GetRawInputBuffer, GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RID_INPUT, RIDEV_DEVNOTIFY, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetCursorPos, GetForegroundWindow, GetSystemMetrics, PostMessageW, RI_KEY_BREAK,
    RI_KEY_E0, RI_KEY_E1, RI_MOUSE_BUTTON_4_DOWN, RI_MOUSE_BUTTON_4_UP, RI_MOUSE_BUTTON_5_DOWN,
    RI_MOUSE_BUTTON_5_UP, RI_MOUSE_HWHEEL, RI_MOUSE_LEFT_BUTTON_DOWN, RI_MOUSE_LEFT_BUTTON_UP,
    RI_MOUSE_MIDDLE_BUTTON_DOWN, RI_MOUSE_MIDDLE_BUTTON_UP, RI_MOUSE_RIGHT_BUTTON_DOWN,
    RI_MOUSE_RIGHT_BUTTON_UP, RI_MOUSE_WHEEL, SIZE_MINIMIZED, SM_CXSCREEN, SM_CXVIRTUALSCREEN,
    SM_CYSCREEN, SM_CYVIRTUALSCREEN, WA_INACTIVE, WM_ACTIVATE, WM_ACTIVATEAPP, WM_APP,
    WM_ENTERSIZEMOVE, WM_EXITSIZEMOVE, WM_INPUT, WM_INPUT_DEVICE_CHANGE, WM_KEYDOWN, WM_KEYUP,
    WM_KILLFOCUS, WM_MOUSEMOVE, WM_SETFOCUS, WM_SIZE, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

#[link(name = "user32")]
unsafe extern "system" {
    fn GetAsyncKeyState(vKey: i32) -> i16;
    fn GetKeyState(nVirtKey: i32) -> i16;
    fn ScreenToClient(hwnd: HWND, lp_point: *mut POINT) -> i32;
    fn EnumWindows(
        lp_enum_func: unsafe extern "system" fn(HWND, isize) -> i32,
        lparam: isize,
    ) -> i32;
    fn GetWindowThreadProcessId(hwnd: HWND, lpdw_process_id: *mut u32) -> u32;
    fn IsWindowVisible(hwnd: HWND) -> i32;
    fn IsIconic(hwnd: HWND) -> i32;
    fn GetWindowLongW(hwnd: HWND, n_index: i32) -> i32;
    fn GetWindowRect(hwnd: HWND, lp_rect: *mut RECT) -> i32;
}

const GWL_EXSTYLE_IDX: i32 = -20;
const WS_EX_LAYERED_FLAG: u32 = 0x0008_0000;

/// Enabled by `pc_mods` ONLY while >= 1 community mod is loaded/active.
/// Zero cost (~1 ns relaxed atomic load) when 0 mods are active.
static COMMUNITY_MOD_OVERLAY_GUARD: AtomicBool = AtomicBool::new(false);
static LAYERED_OVERLAY_ACTIVE_CACHE: AtomicBool = AtomicBool::new(false);
static LAYERED_OVERLAY_LAST_PROBE_QPC: AtomicI64 = AtomicI64::new(0);

pub fn set_community_mod_overlay_guard(active: bool) {
    COMMUNITY_MOD_OVERLAY_GUARD.store(active, Ordering::Release);
    if !active {
        LAYERED_OVERLAY_ACTIVE_CACHE.store(false, Ordering::Release);
    }
}

/// Pure predicate determining whether a top-level Win32 window positioned above the game
/// window in Z-order is an active in-process layered community mod overlay (e.g. Direct2D
/// `UpdateLayeredWindow` menus such as `UiKit.dll` / `ViceHook`).
#[inline]
pub fn is_layered_overlay_candidate(
    same_pid: bool,
    is_game_hwnd: bool,
    visible: bool,
    iconic: bool,
    ex_style: u32,
    width: i32,
    height: i32,
) -> bool {
    same_pid
        && !is_game_hwnd
        && visible
        && !iconic
        && (ex_style & WS_EX_LAYERED_FLAG) != 0
        && width >= 64
        && height >= 64
}

/// Pure predicate for pausing Raw Input mouse look / button-down edges while an in-process
/// layered community overlay is active (never blocks synthetic test-driver packets or releases).
#[inline]
pub fn should_pause_mouse_for_mod_overlay(
    guard_active: bool,
    layered_overlay_visible: bool,
    is_test_dev: bool,
) -> bool {
    guard_active && layered_overlay_visible && !is_test_dev
}

struct LayeredOverlayProbeCtx {
    pid: u32,
    game_hwnd: usize,
    found: bool,
}

unsafe extern "system" fn enum_layered_overlay_cb(hwnd: HWND, lparam: isize) -> i32 {
    let ctx = unsafe { &mut *(lparam as *mut LayeredOverlayProbeCtx) };
    if hwnd as usize == ctx.game_hwnd {
        // Reached game window in top-to-bottom Z-order; windows below it cannot overlay it.
        return 0;
    }
    let mut wpid: u32 = 0;
    let _ = unsafe { GetWindowThreadProcessId(hwnd, &mut wpid) };
    if wpid != ctx.pid {
        return 1;
    }
    let visible = unsafe { IsWindowVisible(hwnd) } != 0;
    if !visible {
        return 1;
    }
    let iconic = unsafe { IsIconic(hwnd) } != 0;
    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE_IDX) } as u32;
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let rect_ok = unsafe { GetWindowRect(hwnd, &mut rect) } != 0;
    let (w, h) = if rect_ok {
        (rect.right - rect.left, rect.bottom - rect.top)
    } else {
        (0, 0)
    };
    if is_layered_overlay_candidate(true, false, visible, iconic, ex_style, w, h) {
        ctx.found = true;
        return 0;
    }
    1
}

/// Returns `true` when >= 1 community mod is loaded AND a visible in-process `WS_EX_LAYERED`
/// overlay window currently sits above the game window in Z-order.
/// Zero cost (~1 ns relaxed atomic load) when 0 mods are active; throttled to <= 20 Hz otherwise.
#[inline]
fn is_community_mod_overlay_mouse_active() -> bool {
    if !COMMUNITY_MOD_OVERLAY_GUARD.load(Ordering::Relaxed) {
        return false;
    }
    let game_hwnd = REGISTERED_HWND.load(Ordering::Acquire);
    if game_hwnd == 0 {
        return false;
    }
    let now = query_qpc();
    let prev = LAYERED_OVERLAY_LAST_PROBE_QPC.load(Ordering::Relaxed);
    let min_interval = (qpc_freq_hz() * 0.05) as i64; // 50 ms
    if prev > 0 && now.saturating_sub(prev) < min_interval.max(1) {
        return LAYERED_OVERLAY_ACTIVE_CACHE.load(Ordering::Relaxed);
    }
    LAYERED_OVERLAY_LAST_PROBE_QPC.store(now, Ordering::Relaxed);
    let mut ctx = LayeredOverlayProbeCtx {
        pid: std::process::id(),
        game_hwnd,
        found: false,
    };
    unsafe {
        let _ = EnumWindows(
            enum_layered_overlay_cb,
            (&mut ctx as *mut LayeredOverlayProbeCtx) as isize,
        );
    }
    LAYERED_OVERLAY_ACTIVE_CACHE.store(ctx.found, Ordering::Release);
    ctx.found
}

/// Detects standard x64 inline detour prologues (`E9`, `EB`, `FF 25`, `48 B8 .. FF E0`)
/// installed on `user32!GetAsyncKeyState` by in-process community mod overlays (e.g. VISE/ImGui).
#[inline]
pub fn is_hook_jmp_prologue(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    if bytes[0] == 0xE9 || bytes[0] == 0xEB {
        return true;
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0x25 {
        return true;
    }
    if bytes.len() >= 12
        && bytes[0] == 0x48
        && bytes[1] == 0xB8
        && bytes[10] == 0xFF
        && bytes[11] == 0xE0
    {
        return true;
    }
    false
}

#[inline]
fn is_get_async_key_state_hooked() -> bool {
    let fn_ptr = GetAsyncKeyState as *const u8;
    if fn_ptr.is_null() {
        return false;
    }
    let bytes = unsafe { std::slice::from_raw_parts(fn_ptr, 12) };
    is_hook_jmp_prologue(bytes)
}

/// Pure decision rule for suppressing `WM_KEYDOWN`/`WM_SYSKEYDOWN` bleed into RAGE when an
/// in-process community mod overlay hooks `GetAsyncKeyState` and returns `0` for keys it owns.
/// NEVER suppresses `WM_KEYUP`/`WM_SYSKEYUP` so keys can never get stuck held.
#[inline]
pub fn should_swallow_overlay_key_down(
    guard_active: bool,
    is_up: bool,
    api_hooked: bool,
    key_state: i16,
    async_state: i16,
) -> bool {
    guard_active && !is_up && api_hooked && ((key_state as u16) & 0x8000) != 0 && async_state == 0
}

const GIDC_REMOVAL: u32 = 2;
const MOUSE_MOVE_ABSOLUTE: u16 = 0x0001;
const MOUSE_VIRTUAL_DESKTOP: u16 = 0x0002;

use crate::pc_input::{
    native_anchor_elapsed_ms, native_user_mark_enabled, native_user_mark_hotkey_vk,
    trigger_native_user_mark,
};
use crate::pc_kbm_config::{
    DEFAULT_SENS_AIM, DEFAULT_SENS_DRIVE, DEFAULT_SENS_WALK, KbmConfig, LiveAxisBinding,
    LiveDigitalBinding, PromptIconMode, RAMP_CH_BRAKE, RAMP_CH_PITCH, RAMP_CH_ROLL, RAMP_CH_STEER,
    RAMP_CH_THROTTLE, VehicleKeyboardRamp, bump_config_generation, live_config,
    reload_live_config_from_disk, save_config_to_disk,
};
use crate::pc_kbm_icons::{
    ActiveInputDevice, icon_diag_counts, last_input_device, note_kbm_activity,
    should_show_pc_icons,
};
use crate::pc_log;
use crate::pc_settings_ui::{
    is_capture_guard_active, is_rebind_capturing, is_settings_open, poll_ui_refresh_on_game_thread,
    try_consume_rebind_input,
};

/// Canonical key table capacity (`0..256` standard Windows VKs + extended canonical slots).
pub const KEY_TABLE_LEN: usize = 512;

// Canonical key codes (Windows VK compatible; L/R modifiers & Numpad Enter distinguished).
pub const KEY_BACKSPACE: u16 = 0x08;
pub const KEY_TAB: u16 = 0x09;
pub const KEY_ENTER: u16 = 0x0D;
pub const KEY_PAUSE: u16 = 0x13;
pub const KEY_CAPSLOCK: u16 = 0x14;
pub const KEY_ESCAPE: u16 = 0x1B;
pub const KEY_SPACE: u16 = 0x20;
pub const KEY_PAGE_UP: u16 = 0x21;
pub const KEY_PAGE_DOWN: u16 = 0x22;
pub const KEY_END: u16 = 0x23;
pub const KEY_HOME: u16 = 0x24;
pub const KEY_LEFT: u16 = 0x25;
pub const KEY_UP: u16 = 0x26;
pub const KEY_RIGHT: u16 = 0x27;
pub const KEY_DOWN: u16 = 0x28;
pub const KEY_INSERT: u16 = 0x2D;
pub const KEY_DELETE: u16 = 0x2E;

pub const KEY_NUMPAD0: u16 = 0x60;
pub const KEY_NUMPAD1: u16 = 0x61;
pub const KEY_NUMPAD2: u16 = 0x62;
pub const KEY_NUMPAD3: u16 = 0x63;
pub const KEY_NUMPAD4: u16 = 0x64;
pub const KEY_NUMPAD5: u16 = 0x65;
pub const KEY_NUMPAD6: u16 = 0x66;
pub const KEY_NUMPAD7: u16 = 0x67;
pub const KEY_NUMPAD8: u16 = 0x68;
pub const KEY_NUMPAD9: u16 = 0x69;
pub const KEY_MULTIPLY: u16 = 0x6A;
pub const KEY_ADD: u16 = 0x6B;
pub const KEY_SUBTRACT: u16 = 0x6D;
pub const KEY_DECIMAL: u16 = 0x6E;
pub const KEY_DIVIDE: u16 = 0x6F;

pub const KEY_LSHIFT: u16 = 0xA0;
pub const KEY_RSHIFT: u16 = 0xA1;
pub const KEY_LCTRL: u16 = 0xA2;
pub const KEY_RCTRL: u16 = 0xA3;
pub const KEY_LALT: u16 = 0xA4;
pub const KEY_RALT: u16 = 0xA5;

pub const KEY_PLUS: u16 = 0xBB;
pub const KEY_COMMA: u16 = 0xBC;
pub const KEY_MINUS: u16 = 0xBD;
pub const KEY_PERIOD: u16 = 0xBE;
pub const KEY_LBRACKET: u16 = 0xDB;
pub const KEY_RBRACKET: u16 = 0xDD;

/// Distinct canonical code for Numpad Enter (`E0 + 0x1C`), separate from main Enter (`0x0D`).
pub const KEY_NUMPAD_ENTER: u16 = 0x10D;

pub const MOUSE_BTN_LEFT: u8 = 1 << 0;
pub const MOUSE_BTN_RIGHT: u8 = 1 << 1;
pub const MOUSE_BTN_MIDDLE: u8 = 1 << 2;
pub const MOUSE_BTN_X1: u8 = 1 << 3;
pub const MOUSE_BTN_X2: u8 = 1 << 4;

const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
const HID_USAGE_GENERIC_MOUSE: u16 = 0x02;
const WND_KEY_DEVICE_ID: usize = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedKey {
    pub key: u16,
    pub win_vk: u16,
    pub rage_scan: u32,
    pub pressed: bool,
    pub is_e0: bool,
    pub is_e1: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ActiveKeyEntry {
    #[allow(dead_code)]
    pub key: u16,
    pub win_vk: u16,
    pub rage_scan: u32,
}

/// Decodes a Windows `RAWKEYBOARD` packet (`make_code`, `flags`, `raw_vkey`) into a canonical key.
pub fn decode_raw_keyboard(make_code: u16, flags: u16, raw_vkey: u16) -> Option<DecodedKey> {
    if raw_vkey == 0xFF {
        return None;
    }
    let pressed = (flags & RI_KEY_BREAK as u16) == 0;
    let is_e0 = (flags & RI_KEY_E0 as u16) != 0;
    let is_e1 = (flags & RI_KEY_E1 as u16) != 0;

    if is_e1 {
        if make_code == 0x1D {
            return Some(DecodedKey {
                key: KEY_PAUSE,
                win_vk: KEY_PAUSE,
                rage_scan: 0x45,
                pressed,
                is_e0: false,
                is_e1: true,
            });
        }
        return None;
    }

    let mapped: Option<(u16, u16)> = match (make_code, is_e0) {
        (0x01, false) => Some((KEY_ESCAPE, KEY_ESCAPE)),
        (0x02, false) => Some((b'1' as u16, b'1' as u16)),
        (0x03, false) => Some((b'2' as u16, b'2' as u16)),
        (0x04, false) => Some((b'3' as u16, b'3' as u16)),
        (0x05, false) => Some((b'4' as u16, b'4' as u16)),
        (0x06, false) => Some((b'5' as u16, b'5' as u16)),
        (0x07, false) => Some((b'6' as u16, b'6' as u16)),
        (0x08, false) => Some((b'7' as u16, b'7' as u16)),
        (0x09, false) => Some((b'8' as u16, b'8' as u16)),
        (0x0A, false) => Some((b'9' as u16, b'9' as u16)),
        (0x0B, false) => Some((b'0' as u16, b'0' as u16)),
        (0x0C, false) => Some((KEY_MINUS, KEY_MINUS)),
        (0x0D, false) => Some((KEY_PLUS, KEY_PLUS)),
        (0x0E, false) => Some((KEY_BACKSPACE, KEY_BACKSPACE)),
        (0x0F, false) => Some((KEY_TAB, KEY_TAB)),
        (0x10, false) => Some((b'Q' as u16, b'Q' as u16)),
        (0x11, false) => Some((b'W' as u16, b'W' as u16)),
        (0x12, false) => Some((b'E' as u16, b'E' as u16)),
        (0x13, false) => Some((b'R' as u16, b'R' as u16)),
        (0x14, false) => Some((b'T' as u16, b'T' as u16)),
        (0x15, false) => Some((b'Y' as u16, b'Y' as u16)),
        (0x16, false) => Some((b'U' as u16, b'U' as u16)),
        (0x17, false) => Some((b'I' as u16, b'I' as u16)),
        (0x18, false) => Some((b'O' as u16, b'O' as u16)),
        (0x19, false) => Some((b'P' as u16, b'P' as u16)),
        (0x1A, false) => Some((KEY_LBRACKET, KEY_LBRACKET)),
        (0x1B, false) => Some((KEY_RBRACKET, KEY_RBRACKET)),
        (0x1C, false) => Some((KEY_ENTER, KEY_ENTER)),
        (0x1C, true) => Some((KEY_NUMPAD_ENTER, KEY_ENTER)),
        (0x1D, false) => Some((KEY_LCTRL, KEY_LCTRL)),
        (0x1D, true) => Some((KEY_RCTRL, KEY_RCTRL)),
        (0x1E, false) => Some((b'A' as u16, b'A' as u16)),
        (0x1F, false) => Some((b'S' as u16, b'S' as u16)),
        (0x20, false) => Some((b'D' as u16, b'D' as u16)),
        (0x21, false) => Some((b'F' as u16, b'F' as u16)),
        (0x22, false) => Some((b'G' as u16, b'G' as u16)),
        (0x23, false) => Some((b'H' as u16, b'H' as u16)),
        (0x24, false) => Some((b'J' as u16, b'J' as u16)),
        (0x25, false) => Some((b'K' as u16, b'K' as u16)),
        (0x26, false) => Some((b'L' as u16, b'L' as u16)),
        (0x27, false) => Some((0xBA, 0xBA)),
        (0x28, false) => Some((0xDE, 0xDE)),
        (0x29, false) => Some((0xC0, 0xC0)),
        (0x2A, false) => Some((KEY_LSHIFT, KEY_LSHIFT)),
        (0x2B, false) => Some((0xDC, 0xDC)),
        (0x2C, false) => Some((b'Z' as u16, b'Z' as u16)),
        (0x2D, false) => Some((b'X' as u16, b'X' as u16)),
        (0x2E, false) => Some((b'C' as u16, b'C' as u16)),
        (0x2F, false) => Some((b'V' as u16, b'V' as u16)),
        (0x30, false) => Some((b'B' as u16, b'B' as u16)),
        (0x31, false) => Some((b'N' as u16, b'N' as u16)),
        (0x32, false) => Some((b'M' as u16, b'M' as u16)),
        (0x33, false) => Some((KEY_COMMA, KEY_COMMA)),
        (0x34, false) => Some((KEY_PERIOD, KEY_PERIOD)),
        (0x35, false) => Some((0xBF, 0xBF)),
        (0x35, true) => Some((KEY_DIVIDE, KEY_DIVIDE)),
        (0x36, false) | (0x36, true) => Some((KEY_RSHIFT, KEY_RSHIFT)),
        (0x37, false) => Some((KEY_MULTIPLY, KEY_MULTIPLY)),
        (0x37, true) => Some((0x2C, 0x2C)),
        (0x38, false) => Some((KEY_LALT, KEY_LALT)),
        (0x38, true) => Some((KEY_RALT, KEY_RALT)),
        (0x39, false) => Some((KEY_SPACE, KEY_SPACE)),
        (0x3A, false) => Some((KEY_CAPSLOCK, KEY_CAPSLOCK)),
        (0x3B, false) => Some((0x70, 0x70)),
        (0x3C, false) => Some((0x71, 0x71)),
        (0x3D, false) => Some((0x72, 0x72)),
        (0x3E, false) => Some((0x73, 0x73)),
        (0x3F, false) => Some((0x74, 0x74)),
        (0x40, false) => Some((0x75, 0x75)),
        (0x41, false) => Some((0x76, 0x76)),
        (0x42, false) => Some((0x77, 0x77)),
        (0x43, false) => Some((0x78, 0x78)),
        (0x44, false) => Some((0x79, 0x79)),
        (0x45, true) => Some((0x90, 0x90)),
        (0x45, false) => {
            if raw_vkey == KEY_PAUSE {
                Some((KEY_PAUSE, KEY_PAUSE))
            } else {
                Some((0x90, 0x90))
            }
        }
        (0x46, false) => Some((0x91, 0x91)),
        (0x46, true) => Some((KEY_PAUSE, KEY_PAUSE)),
        (0x47, true) => Some((KEY_HOME, KEY_HOME)),
        (0x47, false) => Some((KEY_NUMPAD7, KEY_NUMPAD7)),
        (0x48, true) => Some((KEY_UP, KEY_UP)),
        (0x48, false) => Some((KEY_NUMPAD8, KEY_NUMPAD8)),
        (0x49, true) => Some((KEY_PAGE_UP, KEY_PAGE_UP)),
        (0x49, false) => Some((KEY_NUMPAD9, KEY_NUMPAD9)),
        (0x4A, false) => Some((KEY_SUBTRACT, KEY_SUBTRACT)),
        (0x4B, true) => Some((KEY_LEFT, KEY_LEFT)),
        (0x4B, false) => Some((KEY_NUMPAD4, KEY_NUMPAD4)),
        (0x4C, false) => Some((KEY_NUMPAD5, KEY_NUMPAD5)),
        (0x4D, true) => Some((KEY_RIGHT, KEY_RIGHT)),
        (0x4D, false) => Some((KEY_NUMPAD6, KEY_NUMPAD6)),
        (0x4E, false) => Some((KEY_ADD, KEY_ADD)),
        (0x4F, true) => Some((KEY_END, KEY_END)),
        (0x4F, false) => Some((KEY_NUMPAD1, KEY_NUMPAD1)),
        (0x50, true) => Some((KEY_DOWN, KEY_DOWN)),
        (0x50, false) => Some((KEY_NUMPAD2, KEY_NUMPAD2)),
        (0x51, true) => Some((KEY_PAGE_DOWN, KEY_PAGE_DOWN)),
        (0x51, false) => Some((KEY_NUMPAD3, KEY_NUMPAD3)),
        (0x52, true) => Some((KEY_INSERT, KEY_INSERT)),
        (0x52, false) => Some((KEY_NUMPAD0, KEY_NUMPAD0)),
        (0x53, true) => Some((KEY_DELETE, KEY_DELETE)),
        (0x53, false) => Some((KEY_DECIMAL, KEY_DECIMAL)),
        (0x56, false) => Some((0xE2, 0xE2)),
        (0x57, false) => Some((0x7A, 0x7A)),
        (0x58, false) => Some((0x7B, 0x7B)),
        (0x5B, true) => Some((0x5B, 0x5B)),
        (0x5C, true) => Some((0x5C, 0x5C)),
        (0x5D, true) => Some((0x5D, 0x5D)),
        _ => None,
    };

    if let Some((key, win_vk)) = mapped {
        let rage_scan = (make_code as u32) | if is_e0 { 0x100 } else { 0 };
        return Some(DecodedKey {
            key,
            win_vk,
            rage_scan,
            pressed,
            is_e0,
            is_e1: false,
        });
    }

    if raw_vkey == 0 || raw_vkey >= 0xFF {
        return None;
    }
    let key = match raw_vkey {
        0x10 => KEY_LSHIFT,
        0x11 => {
            if is_e0 {
                KEY_RCTRL
            } else {
                KEY_LCTRL
            }
        }
        0x12 => {
            if is_e0 {
                KEY_RALT
            } else {
                KEY_LALT
            }
        }
        0x0D if is_e0 => KEY_NUMPAD_ENTER,
        v => v,
    };
    let win_vk = if key == KEY_NUMPAD_ENTER {
        KEY_ENTER
    } else {
        key
    };
    let scan_fallback = if make_code != 0 {
        (make_code as u32) | if is_e0 { 0x100 } else { 0 }
    } else {
        default_scan_for_vk(key)
    };
    Some(DecodedKey {
        key,
        win_vk,
        rage_scan: scan_fallback,
        pressed,
        is_e0,
        is_e1: false,
    })
}

pub fn default_scan_for_vk(key: u16) -> u32 {
    match key {
        KEY_ESCAPE => 0x01,
        0x31 => 0x02,
        0x32 => 0x03,
        0x33 => 0x04,
        0x34 => 0x05,
        0x35 => 0x06,
        0x36 => 0x07,
        0x37 => 0x08,
        0x38 => 0x09,
        0x39 => 0x0A,
        0x30 => 0x0B,
        KEY_MINUS => 0x0C,
        KEY_PLUS => 0x0D,
        KEY_BACKSPACE => 0x0E,
        KEY_TAB => 0x0F,
        0x51 => 0x10,
        0x57 => 0x11,
        0x45 => 0x12,
        0x52 => 0x13,
        0x54 => 0x14,
        0x59 => 0x15,
        0x55 => 0x16,
        0x49 => 0x17,
        0x4F => 0x18,
        0x50 => 0x19,
        KEY_LBRACKET => 0x1A,
        KEY_RBRACKET => 0x1B,
        KEY_ENTER => 0x1C,
        KEY_NUMPAD_ENTER => 0x11C,
        KEY_LCTRL => 0x1D,
        KEY_RCTRL => 0x11D,
        0x41 => 0x1E,
        0x53 => 0x1F,
        0x44 => 0x20,
        0x46 => 0x21,
        0x47 => 0x22,
        0x48 => 0x23,
        0x4A => 0x24,
        0x4B => 0x25,
        0x4C => 0x26,
        KEY_LSHIFT => 0x2A,
        0x5A => 0x2C,
        0x58 => 0x2D,
        0x43 => 0x2E,
        0x56 => 0x2F,
        0x42 => 0x30,
        0x4E => 0x31,
        0x4D => 0x32,
        KEY_COMMA => 0x33,
        KEY_PERIOD => 0x34,
        KEY_RSHIFT => 0x36,
        KEY_LALT => 0x38,
        KEY_RALT => 0x138,
        KEY_SPACE => 0x39,
        KEY_CAPSLOCK => 0x3A,
        KEY_HOME => 0x147,
        KEY_UP => 0x148,
        KEY_PAGE_UP => 0x149,
        KEY_LEFT => 0x14B,
        KEY_RIGHT => 0x14D,
        KEY_END => 0x14F,
        KEY_DOWN => 0x150,
        KEY_PAGE_DOWN => 0x151,
        KEY_INSERT => 0x152,
        KEY_DELETE => 0x153,
        _ => 0,
    }
}

/// Per-input edge-preserving action state for `KbmCollector` (mouse buttons & keyboard keys).
///
/// Guarantees:
/// 1. Zero added latency for normal clicks (`0 -> 1` on press, `1 -> 0` on release).
/// 2. Uninterrupted `1, 1, 1, ...` for sustained holds (`IsHeldForDuration`, RMB aim, fire, sprint).
/// 3. Lossless rising edges during rapid mashing (5 Hz, 10 Hz, 15+ Hz, or frame spikes): if a
///    physical `UP` occurred since the previous emitted `true` AND a new physical `DOWN` arrived
///    before the next `snapshot_for_actions()`, emits a mandatory 1-tick `false` (`0.0`) release
///    gap and delivers the queued rising edge on the immediately following tick so RAGE always
///    observes `1.0 -> 0.0 -> 1.0` (`prev == 0.0 && cur == 1.0`) for every distinct physical click.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DigitalEdgeState {
    pub held: bool,
    pub prev_emitted: bool,
    pub saw_release_since_emit: bool,
    pub pending_presses: u8,
}

impl DigitalEdgeState {
    pub const MAX_PENDING_PRESSES: u8 = 4;

    /// Records a physical press (`DOWN`). Returns `true` iff this was a fresh rising edge.
    #[inline]
    pub fn on_down(&mut self) -> bool {
        let was_held = self.held;
        self.held = true;
        if !was_held {
            self.pending_presses = self
                .pending_presses
                .saturating_add(1)
                .min(Self::MAX_PENDING_PRESSES);
            true
        } else {
            false
        }
    }

    /// Records a physical release (`UP`).
    #[inline]
    pub fn on_up(&mut self) {
        self.held = false;
        self.saw_release_since_emit = true;
    }

    #[inline]
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Samples one `ActionMapper` tick (`true` = `1.0`, `false` = `0.0`).
    #[inline]
    pub fn sample_tick(&mut self) -> bool {
        let emit = if self.prev_emitted {
            if self.saw_release_since_emit {
                // Physical release happened after the previous active tick: emit a mandatory
                // 1-tick `0.0` release gap so any queued rapid re-click produces a fresh
                // `0.0 -> 1.0` rising edge on the very next tick.
                self.saw_release_since_emit = false;
                false
            } else if self.held {
                true
            } else {
                false
            }
        } else if self.pending_presses > 0 {
            self.pending_presses -= 1;
            // If more presses are already queued behind this one OR the physical button was
            // already released before this tick, require a `0.0` gap on the next tick.
            self.saw_release_since_emit = self.pending_presses > 0 || !self.held;
            true
        } else if self.held {
            self.saw_release_since_emit = false;
            true
        } else {
            self.saw_release_since_emit = false;
            false
        };
        self.prev_emitted = emit;
        emit
    }
}

pub struct KbmCollector {
    pub seq: u64,
    pub last_qpc: i64,
    pub raw_kb_events: u64,
    pub raw_mouse_events: u64,
    pub raw_buffer_drained: u64,
    pub focus_loss_events: u64,
    pub focus_loss_keys_released: u64,
    pub device_unplug_events: u64,
    pub device_unplug_keys_released: u64,
    pub kb_held: [bool; KEY_TABLE_LEN],
    pub kb_device: [usize; KEY_TABLE_LEN],
    pub kb_win_vk: [u16; KEY_TABLE_LEN],
    pub kb_rage_scan: [u32; KEY_TABLE_LEN],
    pub kb_latch_io: [bool; KEY_TABLE_LEN],
    pub kb_action_edge: [DigitalEdgeState; KEY_TABLE_LEN],
    pending_e1_trail: bool,
    pub mouse_buttons_held: u8,
    pub mouse_btn_edge: [DigitalEdgeState; 5],
    pub mouse_device: usize,
    pub mouse_rel_dx: i64,
    pub mouse_rel_dy: i64,
    pub mouse_action_dx: i64,
    pub mouse_action_dy: i64,
    pub map_drag_dx: i64,
    pub map_drag_dy: i64,
    pub mouse_wheel: i32,
    pub mouse_hwheel: i32,
    pub mouse_wheel_up_pending: u32,
    pub mouse_wheel_down_pending: u32,
    pub mouse_wheel_delta_pending: i32,
    pub mouse_abs_prev: Option<(i32, i32)>,
    pub has_focus: bool,
    pub last_edge_qpc: i64,
    pub recent_key_seq: Vec<u16>,
}

pub struct ActionInputSnapshot {
    pub keys: [bool; KEY_TABLE_LEN],
    pub mouse_btns: u8,
    pub wheel_up: bool,
    pub wheel_down: bool,
    pub _wheel_delta: i32,
    pub mouse_dx: i64,
    pub mouse_dy: i64,
    pub dt_sec: f32,
    pub mouse_axis_sens: f32,
    pub mouse_axis_default_sens: f32,
    pub invert_y: bool,
    pub has_focus: bool,
    pub last_edge_qpc: i64,
}

impl Default for ActionInputSnapshot {
    fn default() -> Self {
        Self {
            keys: [false; KEY_TABLE_LEN],
            mouse_btns: 0,
            wheel_up: false,
            wheel_down: false,
            _wheel_delta: 0,
            mouse_dx: 0,
            mouse_dy: 0,
            dt_sec: 1.0 / 60.0,
            mouse_axis_sens: DEFAULT_SENS_WALK,
            mouse_axis_default_sens: DEFAULT_SENS_WALK,
            invert_y: false,
            has_focus: false,
            last_edge_qpc: 0,
        }
    }
}

impl Default for KbmCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl KbmCollector {
    pub fn new() -> Self {
        Self {
            seq: 0,
            last_qpc: 0,
            raw_kb_events: 0,
            raw_mouse_events: 0,
            raw_buffer_drained: 0,
            focus_loss_events: 0,
            focus_loss_keys_released: 0,
            device_unplug_events: 0,
            device_unplug_keys_released: 0,
            kb_held: [false; KEY_TABLE_LEN],
            kb_device: [0; KEY_TABLE_LEN],
            kb_win_vk: [0; KEY_TABLE_LEN],
            kb_rage_scan: [0; KEY_TABLE_LEN],
            kb_latch_io: [false; KEY_TABLE_LEN],
            kb_action_edge: [DigitalEdgeState::default(); KEY_TABLE_LEN],
            pending_e1_trail: false,
            mouse_buttons_held: 0,
            mouse_btn_edge: [DigitalEdgeState::default(); 5],
            mouse_device: 0,
            mouse_rel_dx: 0,
            mouse_rel_dy: 0,
            mouse_action_dx: 0,
            mouse_action_dy: 0,
            map_drag_dx: 0,
            map_drag_dy: 0,
            mouse_wheel: 0,
            mouse_hwheel: 0,
            mouse_wheel_up_pending: 0,
            mouse_wheel_down_pending: 0,
            mouse_wheel_delta_pending: 0,
            mouse_abs_prev: None,
            has_focus: true,
            last_edge_qpc: 0,
            recent_key_seq: Vec::new(),
        }
    }

    pub fn push_keyboard_packet(
        &mut self,
        device: usize,
        make_code: u16,
        flags: u16,
        raw_vkey: u16,
        qpc: i64,
        swallow_vk: Option<u16>,
    ) -> Option<DecodedKey> {
        let is_e1 = (flags & RI_KEY_E1 as u16) != 0;
        if self.pending_e1_trail && !is_e1 && make_code == 0x45 {
            self.pending_e1_trail = false;
            return None;
        }
        self.pending_e1_trail = is_e1 && make_code == 0x1D;

        let decoded = decode_raw_keyboard(make_code, flags, raw_vkey)?;
        self.seq = self.seq.wrapping_add(1);
        self.last_qpc = qpc;
        self.raw_kb_events = self.raw_kb_events.wrapping_add(1);
        if device != WND_KEY_DEVICE_ID {
            let minimized = WND_MINIMIZED.load(Ordering::Acquire);
            if crate::diag_f9_repro::should_record_key_event(
                self.has_focus,
                minimized,
                is_rebind_capturing(),
                is_capture_guard_active(),
                decoded.win_vk,
                false,
                swallow_vk,
            ) && crate::diag_f9_repro::should_record_key_event(
                self.has_focus,
                minimized,
                is_rebind_capturing(),
                is_capture_guard_active(),
                raw_vkey,
                false,
                swallow_vk,
            ) {
                crate::diag_f9_repro::record_key_raw(
                    make_code,
                    flags,
                    raw_vkey,
                    decoded.pressed,
                    qpc.max(0) as u64,
                );
            } else {
                crate::diag_f9_repro::note_filtered_input();
            }
        }

        if let Some(svk) = swallow_vk {
            if svk != 0 && (decoded.win_vk == svk || decoded.key == svk) {
                return Some(decoded);
            }
        }
        // Keep F10 (diagnostic OSD hotkey) isolated from game actions.
        if decoded.win_vk == 0x79 {
            return Some(decoded);
        }

        let idx = decoded.key as usize;
        if idx >= KEY_TABLE_LEN {
            return None;
        }
        if decoded.pressed {
            let was_held = self.kb_held[idx];
            if !was_held {
                note_kbm_activity("kb_press");
                if is_rebind_capturing() {
                    let is_esc = decoded.key == KEY_ESCAPE;
                    if try_consume_rebind_input(InputCond::Key(decoded.key), is_esc) {
                        return Some(decoded);
                    }
                }
            }
            if is_capture_guard_active() {
                return Some(decoded);
            }
            self.kb_held[idx] = true;
            self.kb_device[idx] = device;
            self.kb_win_vk[idx] = decoded.win_vk;
            self.kb_rage_scan[idx] = decoded.rage_scan;
            if self.kb_action_edge[idx].on_down() || !was_held {
                self.kb_latch_io[idx] = true;
                self.last_edge_qpc = qpc;
                if self.recent_key_seq.len() < 48 {
                    self.recent_key_seq.push(decoded.key);
                }
            }
        } else {
            self.kb_held[idx] = false;
            self.kb_device[idx] = 0;
            self.kb_action_edge[idx].on_up();
        }
        Some(decoded)
    }

    /// Translates a Win32 `WM_KEYDOWN`/`WM_KEYUP`/`WM_SYSKEYDOWN`/`WM_SYSKEYUP` message into
    /// hardware PS/2 Set 1 scan code + `E0` flags and feeds `push_keyboard_packet`.
    /// Because Windows suppresses `WM_KEYDOWN`/`WM_SYSKEYDOWN` whenever a `WH_KEYBOARD_LL` hook
    /// consumes a key, standard Win32 keyboard delivery automatically honors in-process overlays,
    /// trainers, and system hooks without any overlay-specific coupling.
    pub fn push_wnd_key_message(
        &mut self,
        msg: u32,
        wparam: usize,
        lparam: isize,
        qpc: i64,
        swallow_vk: Option<u16>,
    ) -> Option<DecodedKey> {
        let is_up = matches!(msg, WM_KEYUP | WM_SYSKEYUP);
        let lp = lparam as usize;
        let make_code = ((lp >> 16) & 0xFF) as u16;
        let is_e0 = ((lp >> 24) & 1) != 0;
        let is_repeat = !is_up && ((lp & (1 << 30)) != 0);
        let raw_vkey = (wparam & 0xFFFF) as u16;
        // Skip synthetic IME VK_PROCESSKEY events that carry no hardware scan code.
        if make_code == 0 && raw_vkey == 0xE5 {
            return None;
        }
        let is_sys = matches!(msg, WM_SYSKEYDOWN | WM_SYSKEYUP);
        if crate::diag_f9_repro::should_record_key_event(
            self.has_focus,
            WND_MINIMIZED.load(Ordering::Acquire),
            is_rebind_capturing(),
            is_capture_guard_active(),
            raw_vkey,
            is_sys,
            swallow_vk,
        ) {
            crate::diag_f9_repro::record_key_wnd(
                msg,
                raw_vkey,
                make_code,
                is_e0,
                is_up,
                is_repeat,
                lp as u32,
                qpc.max(0) as u64,
            );
        } else {
            crate::diag_f9_repro::note_filtered_input();
        }
        let flags = (if is_up { RI_KEY_BREAK as u16 } else { 0 })
            | (if is_e0 { RI_KEY_E0 as u16 } else { 0 });
        if is_repeat {
            if let Some(peek) = decode_raw_keyboard(make_code, flags, raw_vkey) {
                let idx = peek.key as usize;
                if idx < KEY_TABLE_LEN && self.kb_held[idx] {
                    return Some(peek);
                }
            }
        }
        self.push_keyboard_packet(WND_KEY_DEVICE_ID, make_code, flags, raw_vkey, qpc, swallow_vk)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_mouse_packet(
        &mut self,
        device: usize,
        us_flags: u16,
        button_flags: u16,
        button_data: u16,
        last_x: i32,
        last_y: i32,
        screen_w: i32,
        screen_h: i32,
        qpc: i64,
    ) {
        self.seq = self.seq.wrapping_add(1);
        self.last_qpc = qpc;
        self.raw_mouse_events = self.raw_mouse_events.wrapping_add(1);
        self.mouse_device = device;
        if crate::diag_f9_repro::should_record_mouse_event(
            self.has_focus,
            WND_MINIMIZED.load(Ordering::Acquire),
            is_rebind_capturing(),
            is_capture_guard_active(),
        ) {
            let wh = if (button_flags & RI_MOUSE_WHEEL as u16) != 0 {
                button_data as i16
            } else {
                0
            };
            let hwh = if (button_flags & RI_MOUSE_HWHEEL as u16) != 0 {
                button_data as i16
            } else {
                0
            };
            crate::diag_f9_repro::record_mouse_raw(
                last_x,
                last_y,
                button_flags,
                wh,
                hwh,
                us_flags,
                qpc.max(0) as u64,
            );
        } else {
            crate::diag_f9_repro::note_filtered_input();
        }

        let is_test_dev = device == TEST_DRIVER_DEVICE_ID;
        let mod_overlay_pause = should_pause_mouse_for_mod_overlay(
            COMMUNITY_MOD_OVERLAY_GUARD.load(Ordering::Relaxed),
            is_community_mod_overlay_mouse_active(),
            is_test_dev,
        );

        let mut frame_dx = 0i64;
        let mut frame_dy = 0i64;
        if (us_flags & MOUSE_MOVE_ABSOLUTE as u16) != 0 {
            let w = screen_w.max(1) as f64;
            let h = screen_h.max(1) as f64;
            let px = ((last_x as f64) * w / 65535.0).round() as i32;
            let py = ((last_y as f64) * h / 65535.0).round() as i32;
            if let Some((prev_x, prev_y)) = self.mouse_abs_prev {
                if !mod_overlay_pause {
                    frame_dx = (px - prev_x) as i64;
                    frame_dy = (py - prev_y) as i64;
                    self.mouse_rel_dx = self.mouse_rel_dx.saturating_add(frame_dx);
                    self.mouse_rel_dy = self.mouse_rel_dy.saturating_add(frame_dy);
                    self.mouse_action_dx = self.mouse_action_dx.saturating_add(frame_dx);
                    self.mouse_action_dy = self.mouse_action_dy.saturating_add(frame_dy);
                }
            }
            self.mouse_abs_prev = Some((px, py));
        } else {
            self.mouse_abs_prev = None;
            if !mod_overlay_pause && (last_x != 0 || last_y != 0) {
                frame_dx = last_x as i64;
                frame_dy = last_y as i64;
                self.mouse_rel_dx = self.mouse_rel_dx.saturating_add(frame_dx);
                self.mouse_rel_dy = self.mouse_rel_dy.saturating_add(frame_dy);
                self.mouse_action_dx = self.mouse_action_dx.saturating_add(frame_dx);
                self.mouse_action_dy = self.mouse_action_dy.saturating_add(frame_dy);
            }
        }
        if frame_dx.abs() + frame_dy.abs() >= 3 {
            note_kbm_activity("mouse_move");
        }
        let map_live = !mod_overlay_pause && is_map_canvas_live_fast();
        if (self.mouse_buttons_held & (MOUSE_BTN_LEFT | MOUSE_BTN_MIDDLE)) != 0
            && (frame_dx != 0 || frame_dy != 0)
        {
            self.map_drag_dx = self.map_drag_dx.saturating_add(frame_dx);
            self.map_drag_dy = self.map_drag_dy.saturating_add(frame_dy);
        }
        if map_live && (frame_dx != 0 || frame_dy != 0) {
            let cur_norm = if is_test_dev {
                advance_synthetic_map_cursor(frame_dx as i32, frame_dy as i32)
            } else {
                sync_cursor_from_registered_hwnd().unwrap_or_else(map_cursor_norm)
            };
            MAP_CURSOR_ACTIVE.store(true, Ordering::Relaxed);
            map_mouse()
                .lock()
                .on_move(frame_dx as i32, frame_dy as i32, cur_norm);
        }

        // Intercept mouse button / wheel press for active native Settings keybind capture
        if is_rebind_capturing() {
            let cap_btn = if (button_flags & RI_MOUSE_LEFT_BUTTON_DOWN as u16) != 0 {
                Some(InputCond::MouseBtn(MOUSE_BTN_LEFT))
            } else if (button_flags & RI_MOUSE_RIGHT_BUTTON_DOWN as u16) != 0 {
                Some(InputCond::MouseBtn(MOUSE_BTN_RIGHT))
            } else if (button_flags & RI_MOUSE_MIDDLE_BUTTON_DOWN as u16) != 0 {
                Some(InputCond::MouseBtn(MOUSE_BTN_MIDDLE))
            } else if (button_flags & RI_MOUSE_BUTTON_4_DOWN as u16) != 0 {
                Some(InputCond::MouseBtn(MOUSE_BTN_X1))
            } else if (button_flags & RI_MOUSE_BUTTON_5_DOWN as u16) != 0 {
                Some(InputCond::MouseBtn(MOUSE_BTN_X2))
            } else if (button_flags & RI_MOUSE_WHEEL as u16) != 0 {
                let delta = (button_data as i16) as i32;
                if delta > 0 {
                    Some(InputCond::WheelUp)
                } else if delta < 0 {
                    Some(InputCond::WheelDown)
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(cond) = cap_btn {
                if try_consume_rebind_input(cond, false) {
                    note_kbm_activity("mouse_rebind");
                    return;
                }
            }
        }

        let cursor_in_client = if is_test_dev {
            true
        } else if (button_flags
            & (RI_MOUSE_LEFT_BUTTON_DOWN
                | RI_MOUSE_RIGHT_BUTTON_DOWN
                | RI_MOUSE_MIDDLE_BUTTON_DOWN
                | RI_MOUSE_BUTTON_4_DOWN
                | RI_MOUSE_BUTTON_5_DOWN
                | RI_MOUSE_WHEEL) as u16)
            != 0
        {
            sync_cursor_from_registered_hwnd().is_some()
        } else {
            true
        };
        if (button_flags & RI_MOUSE_RIGHT_BUTTON_DOWN as u16) != 0 {
            LAST_RMB_IN_CLIENT.store(cursor_in_client, Ordering::Release);
        }

        let mut any_new_down = false;
        let btn_specs: [(usize, u8, u16, u16); 5] = [
            (0, MOUSE_BTN_LEFT, RI_MOUSE_LEFT_BUTTON_DOWN as u16, RI_MOUSE_LEFT_BUTTON_UP as u16),
            (1, MOUSE_BTN_RIGHT, RI_MOUSE_RIGHT_BUTTON_DOWN as u16, RI_MOUSE_RIGHT_BUTTON_UP as u16),
            (2, MOUSE_BTN_MIDDLE, RI_MOUSE_MIDDLE_BUTTON_DOWN as u16, RI_MOUSE_MIDDLE_BUTTON_UP as u16),
            (3, MOUSE_BTN_X1, RI_MOUSE_BUTTON_4_DOWN as u16, RI_MOUSE_BUTTON_4_UP as u16),
            (4, MOUSE_BTN_X2, RI_MOUSE_BUTTON_5_DOWN as u16, RI_MOUSE_BUTTON_5_UP as u16),
        ];
        for (slot, bit, down_mask, up_mask) in btn_specs {
            let down = !mod_overlay_pause && (button_flags & down_mask) != 0;
            let up = (button_flags & up_mask) != 0;
            if down {
                if self.mouse_btn_edge[slot].on_down() {
                    any_new_down = true;
                }
                self.mouse_buttons_held |= bit;
            }
            if up {
                self.mouse_btn_edge[slot].on_up();
                self.mouse_buttons_held &= !bit;
            }
        }
        if map_live {
            let now_us = map_clock_us();
            let norm = map_cursor_norm();
            let mut mm = map_mouse().lock();
            if (button_flags & RI_MOUSE_LEFT_BUTTON_DOWN as u16) != 0 && cursor_in_client {
                MAP_CURSOR_ACTIVE.store(true, Ordering::Relaxed);
                mm.on_btn_down(MapMouseBtn::Left, norm);
            }
            if (button_flags & RI_MOUSE_LEFT_BUTTON_UP as u16) != 0 {
                mm.on_btn_up(MapMouseBtn::Left, now_us);
            }
            if (button_flags & RI_MOUSE_MIDDLE_BUTTON_DOWN as u16) != 0 && cursor_in_client {
                MAP_CURSOR_ACTIVE.store(true, Ordering::Relaxed);
                mm.on_btn_down(MapMouseBtn::Middle, norm);
            }
            if (button_flags & RI_MOUSE_MIDDLE_BUTTON_UP as u16) != 0 {
                mm.on_btn_up(MapMouseBtn::Middle, now_us);
            }
            if (button_flags & RI_MOUSE_RIGHT_BUTTON_DOWN as u16) != 0 && cursor_in_client {
                mm.on_btn_down(MapMouseBtn::Right, norm);
                mm.on_rmb_press(now_us);
            }
            if (button_flags & RI_MOUSE_RIGHT_BUTTON_UP as u16) != 0 {
                mm.on_btn_up(MapMouseBtn::Right, now_us);
            }
            if (button_flags & RI_MOUSE_BUTTON_4_DOWN as u16) != 0 && cursor_in_client {
                mm.push_pulse(MapPulseKind::TabPrev, now_us);
            }
            if (button_flags & RI_MOUSE_BUTTON_5_DOWN as u16) != 0 && cursor_in_client {
                mm.push_pulse(MapPulseKind::TabNext, now_us);
            }
        }
        if any_new_down {
            self.last_edge_qpc = qpc;
            note_kbm_activity("mouse_btn");
        }
        if (self.mouse_buttons_held & (MOUSE_BTN_LEFT | MOUSE_BTN_MIDDLE)) == 0 {
            self.map_drag_dx = 0;
            self.map_drag_dy = 0;
        }

        if !mod_overlay_pause && (button_flags & RI_MOUSE_WHEEL as u16) != 0 {
            let delta = (button_data as i16) as i32;
            self.mouse_wheel = self.mouse_wheel.saturating_add(delta);
            self.mouse_wheel_delta_pending = self.mouse_wheel_delta_pending.saturating_add(delta);
            if map_live && cursor_in_client && delta != 0 {
                MAP_CURSOR_ACTIVE.store(true, Ordering::Relaxed);
                map_mouse().lock().queue_wheel(delta);
                self.last_edge_qpc = qpc;
                note_kbm_activity(if delta > 0 { "map_wheel_in" } else { "map_wheel_out" });
            } else if delta > 0 {
                let detents = ((delta + 119) / 120).max(1) as u32;
                self.mouse_wheel_up_pending =
                    self.mouse_wheel_up_pending.saturating_add(detents).min(6);
                self.last_edge_qpc = qpc;
                note_kbm_activity("wheel_up");
            } else if delta < 0 {
                let detents = (((-delta) + 119) / 120).max(1) as u32;
                self.mouse_wheel_down_pending =
                    self.mouse_wheel_down_pending.saturating_add(detents).min(6);
                self.last_edge_qpc = qpc;
                note_kbm_activity("wheel_dn");
            }
        }
        if (button_flags & RI_MOUSE_HWHEEL as u16) != 0 {
            let hdelta = (button_data as i16) as i32;
            self.mouse_hwheel = self.mouse_hwheel.saturating_add(hdelta);
        }
    }

    pub fn on_focus_lost(&mut self) {
        HAS_FOCUS_FAST.store(false, Ordering::Release);
        crate::diag_f9_repro::record_focus_device(
            crate::diag_f9_repro::FOCUS_SUB_LOST,
            0,
            query_qpc().max(0) as u64,
        );
        self.has_focus = false;
        let mut released = 0u64;
        for i in 0..KEY_TABLE_LEN {
            if self.kb_held[i] {
                self.kb_held[i] = false;
                self.kb_device[i] = 0;
                released += 1;
            }
            self.kb_latch_io[i] = false;
            self.kb_action_edge[i].reset();
        }
        if self.mouse_buttons_held != 0 {
            released += self.mouse_buttons_held.count_ones() as u64;
            self.mouse_buttons_held = 0;
        }
        for st in &mut self.mouse_btn_edge {
            st.reset();
        }
        self.mouse_rel_dx = 0;
        self.mouse_rel_dy = 0;
        self.mouse_action_dx = 0;
        self.mouse_action_dy = 0;
        self.map_drag_dx = 0;
        self.map_drag_dy = 0;
        self.mouse_wheel = 0;
        self.mouse_hwheel = 0;
        self.mouse_wheel_up_pending = 0;
        self.mouse_wheel_down_pending = 0;
        self.mouse_wheel_delta_pending = 0;
        self.mouse_abs_prev = None;
        self.pending_e1_trail = false;
        self.focus_loss_events = self.focus_loss_events.wrapping_add(1);
        self.focus_loss_keys_released = self.focus_loss_keys_released.wrapping_add(released);
    }

    pub fn on_focus_gained(&mut self) {
        HAS_FOCUS_FAST.store(true, Ordering::Release);
        crate::diag_f9_repro::record_focus_device(
            crate::diag_f9_repro::FOCUS_SUB_GAINED,
            0,
            query_qpc().max(0) as u64,
        );
        self.has_focus = true;
        self.mouse_rel_dx = 0;
        self.mouse_rel_dy = 0;
        self.mouse_action_dx = 0;
        self.mouse_action_dy = 0;
        self.map_drag_dx = 0;
        self.map_drag_dy = 0;
        self.mouse_wheel = 0;
        self.mouse_hwheel = 0;
        self.mouse_wheel_up_pending = 0;
        self.mouse_wheel_down_pending = 0;
        self.mouse_wheel_delta_pending = 0;
        self.mouse_abs_prev = None;
        self.pending_e1_trail = false;
    }

    pub fn on_device_removed(&mut self, device: usize) {
        crate::diag_f9_repro::record_focus_device(
            crate::diag_f9_repro::FOCUS_SUB_DEVICE_REMOVED,
            device,
            query_qpc().max(0) as u64,
        );
        let mut released = 0u64;
        for i in 0..KEY_TABLE_LEN {
            if self.kb_held[i] && (device == 0 || self.kb_device[i] == device) {
                self.kb_held[i] = false;
                self.kb_device[i] = 0;
                self.kb_latch_io[i] = false;
                self.kb_action_edge[i].reset();
                released += 1;
            }
        }
        if device == 0 || self.mouse_device == device {
            if self.mouse_buttons_held != 0 {
                released += self.mouse_buttons_held.count_ones() as u64;
                self.mouse_buttons_held = 0;
            }
            for st in &mut self.mouse_btn_edge {
                st.reset();
            }
            self.mouse_rel_dx = 0;
            self.mouse_rel_dy = 0;
            self.map_drag_dx = 0;
            self.map_drag_dy = 0;
            self.mouse_wheel = 0;
            self.mouse_hwheel = 0;
            self.mouse_wheel_up_pending = 0;
            self.mouse_wheel_down_pending = 0;
            self.mouse_wheel_delta_pending = 0;
            self.mouse_abs_prev = None;
        }
        self.device_unplug_events = self.device_unplug_events.wrapping_add(1);
        self.device_unplug_keys_released = self.device_unplug_keys_released.wrapping_add(released);
    }

    pub fn snapshot_for_io_keyboard(&mut self, out: &mut Vec<ActiveKeyEntry>) {
        out.clear();
        if is_capture_guard_active() {
            for i in 0..KEY_TABLE_LEN {
                self.kb_latch_io[i] = false;
            }
            return;
        }
        for i in 0..KEY_TABLE_LEN {
            let active = self.kb_held[i] || self.kb_latch_io[i];
            self.kb_latch_io[i] = false;
            if active && self.kb_win_vk[i] != 0 {
                out.push(ActiveKeyEntry {
                    key: i as u16,
                    win_vk: self.kb_win_vk[i],
                    rage_scan: self.kb_rage_scan[i],
                });
            }
        }
    }

    pub fn take_mouse_delta(&mut self) -> (i64, i64) {
        let dx = self.mouse_rel_dx;
        let dy = self.mouse_rel_dy;
        self.mouse_rel_dx = 0;
        self.mouse_rel_dy = 0;
        (dx, dy)
    }

    pub fn take_map_drag_delta(&mut self) -> (i64, i64) {
        let dx = self.map_drag_dx;
        let dy = self.map_drag_dy;
        self.map_drag_dx = 0;
        self.map_drag_dy = 0;
        (dx, dy)
    }

    pub fn snapshot_for_actions(&mut self) -> ActionInputSnapshot {
        let mut keys = [false; KEY_TABLE_LEN];
        for i in 0..KEY_TABLE_LEN {
            keys[i] = self.kb_action_edge[i].sample_tick();
        }
        let mut mouse_btns = 0u8;
        let btn_bits: [u8; 5] = [
            MOUSE_BTN_LEFT,
            MOUSE_BTN_RIGHT,
            MOUSE_BTN_MIDDLE,
            MOUSE_BTN_X1,
            MOUSE_BTN_X2,
        ];
        for (slot, bit) in btn_bits.iter().copied().enumerate() {
            if self.mouse_btn_edge[slot].sample_tick() {
                mouse_btns |= bit;
            }
        }
        let wheel_up = if self.mouse_wheel_up_pending > 0 {
            self.mouse_wheel_up_pending -= 1;
            true
        } else {
            false
        };
        let wheel_down = if self.mouse_wheel_down_pending > 0 {
            self.mouse_wheel_down_pending -= 1;
            true
        } else {
            false
        };
        let wheel_delta = self.mouse_wheel_delta_pending;
        self.mouse_wheel_delta_pending = 0;
        let mouse_dx = self.mouse_action_dx;
        let mouse_dy = self.mouse_action_dy;
        self.mouse_action_dx = 0;
        self.mouse_action_dy = 0;
        ActionInputSnapshot {
            keys,
            mouse_btns,
            wheel_up,
            wheel_down,
            _wheel_delta: wheel_delta,
            mouse_dx,
            mouse_dy,
            dt_sec: 1.0 / 60.0,
            mouse_axis_sens: DEFAULT_SENS_WALK,
            mouse_axis_default_sens: DEFAULT_SENS_WALK,
            invert_y: false,
            has_focus: self.has_focus,
            last_edge_qpc: self.last_edge_qpc,
        }
    }
}

static COLLECTOR: OnceLock<Mutex<KbmCollector>> = OnceLock::new();
static REGISTERED_HWND: AtomicUsize = AtomicUsize::new(0);
static RAW_INPUT_REGISTERED: AtomicBool = AtomicBool::new(false);

/// Client cursor position (from `WM_MOUSEMOVE`, `GetCursorPos`+`ScreenToClient`, or test `MAPCUR`).
static CLIENT_CURSOR_X: AtomicI32 = AtomicI32::new(-1);
static CLIENT_CURSOR_Y: AtomicI32 = AtomicI32::new(-1);
static CLIENT_W: AtomicI32 = AtomicI32::new(1920);
static CLIENT_H: AtomicI32 = AtomicI32::new(1080);
static MAP_CURSOR_NX_BITS: AtomicU32 = AtomicU32::new(0x3f00_0000); // 0.5f32
static MAP_CURSOR_NY_BITS: AtomicU32 = AtomicU32::new(0x3f00_0000); // 0.5f32
static MAP_CURSOR_ACTIVE: AtomicBool = AtomicBool::new(false);
static LAST_RMB_IN_CLIENT: AtomicBool = AtomicBool::new(true);

/// Live RAGE `MapInputHandler*` / `MapCam*` state observed directly on the map thread.
static LIVE_MAP_HANDLER: AtomicUsize = AtomicUsize::new(0);
static LIVE_MAP_CAM: AtomicUsize = AtomicUsize::new(0);
static LAST_MAP_UPDATE_QPC: AtomicI64 = AtomicI64::new(0);

#[inline]
fn map_cursor_norm() -> [f32; 2] {
    [
        f32::from_bits(MAP_CURSOR_NX_BITS.load(Ordering::Relaxed)).clamp(0.0, 1.0),
        f32::from_bits(MAP_CURSOR_NY_BITS.load(Ordering::Relaxed)).clamp(0.0, 1.0),
    ]
}

#[inline]
fn store_client_cursor(x: i32, y: i32, cw: i32, ch: i32) -> [f32; 2] {
    let w = cw.max(1);
    let h = ch.max(1);
    CLIENT_CURSOR_X.store(x, Ordering::Relaxed);
    CLIENT_CURSOR_Y.store(y, Ordering::Relaxed);
    CLIENT_W.store(w, Ordering::Relaxed);
    CLIENT_H.store(h, Ordering::Relaxed);
    let nx = (x as f32 / w as f32).clamp(0.0, 1.0);
    let ny = (y as f32 / h as f32).clamp(0.0, 1.0);
    MAP_CURSOR_NX_BITS.store(nx.to_bits(), Ordering::Relaxed);
    MAP_CURSOR_NY_BITS.store(ny.to_bits(), Ordering::Relaxed);
    [nx, ny]
}

/// Refreshes client dimensions & cursor position from the registered HWND.
/// Returns `Some([nx, ny])` iff the cursor is currently inside the game window client area.
fn sync_cursor_from_registered_hwnd() -> Option<[f32; 2]> {
    let hwnd = REGISTERED_HWND.load(Ordering::Acquire) as HWND;
    if hwnd.is_null() {
        return None;
    }
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if unsafe { GetClientRect(hwnd, &mut rect) } == 0 {
        return None;
    }
    let cw = rect.right - rect.left;
    let ch = rect.bottom - rect.top;
    if cw < 64 || ch < 64 {
        return None;
    }
    CLIENT_W.store(cw, Ordering::Relaxed);
    CLIENT_H.store(ch, Ordering::Relaxed);
    let mut pt = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut pt) } == 0 || unsafe { ScreenToClient(hwnd, &mut pt) } == 0 {
        return None;
    }
    if pt.x < 0 || pt.y < 0 || pt.x >= cw || pt.y >= ch {
        return None;
    }
    Some(store_client_cursor(pt.x, pt.y, cw, ch))
}

fn advance_synthetic_map_cursor(dx: i32, dy: i32) -> [f32; 2] {
    let cw = CLIENT_W.load(Ordering::Relaxed).max(1);
    let ch = CLIENT_H.load(Ordering::Relaxed).max(1);
    let cx = CLIENT_CURSOR_X.load(Ordering::Relaxed);
    let cy = CLIENT_CURSOR_Y.load(Ordering::Relaxed);
    let base_x = if cx >= 0 { cx } else { cw / 2 };
    let base_y = if cy >= 0 { cy } else { ch / 2 };
    let nx_px = (base_x + dx).clamp(0, cw - 1);
    let ny_px = (base_y + dy).clamp(0, ch - 1);
    store_client_cursor(nx_px, ny_px, cw, ch)
}

#[inline]
fn map_clock_us() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

#[inline]
fn ptr_ok_user(addr: usize) -> bool {
    addr >= 0x1_0000 && (addr >> 47) == 0 && (addr & 3) == 0
}

#[inline]
fn is_map_canvas_live_fast() -> bool {
    if is_settings_open() {
        return false;
    }
    let last = LAST_MAP_UPDATE_QPC.load(Ordering::Acquire);
    if last == 0 {
        return false;
    }
    let handler = LIVE_MAP_HANDLER.load(Ordering::Acquire);
    let cam = LIVE_MAP_CAM.load(Ordering::Acquire);
    if !ptr_ok_user(handler) || !ptr_ok_user(cam) {
        return false;
    }
    let elapsed = query_qpc().saturating_sub(last);
    let max_ticks = (qpc_freq_hz() * 0.25) as i64;
    elapsed >= 0 && elapsed <= max_ticks.max(1)
}

pub const WM_APP_KBM_CAPTURE_SYNC: u32 = WM_APP + 0x6B;

pub const CAP_REASON_3D_ACTIVE: u8 = 1;
pub const CAP_REASON_NO_FOCUS: u8 = 2;
pub const CAP_REASON_MINIMIZED: u8 = 3;
pub const CAP_REASON_SIZE_MOVE: u8 = 4;
pub const CAP_REASON_SYS_UI: u8 = 5;
pub const CAP_REASON_PAUSE: u8 = 6;
pub const CAP_REASON_MAP: u8 = 7;
#[allow(dead_code)]
pub const CAP_REASON_PHONE: u8 = 8;
pub const CAP_REASON_WHEEL: u8 = 9;
pub const CAP_REASON_CURSOR_UI: u8 = 10;
pub const CAP_REASON_NOT_3D: u8 = 11;
pub const CAP_REASON_LOOK_CTX_OFF: u8 = 12;
pub const CAP_REASON_CAM_IDLE: u8 = 13;
pub const CAP_REASON_CUTSCENE: u8 = 15;

static WND_MINIMIZED: AtomicBool = AtomicBool::new(false);
static HAS_FOCUS_FAST: AtomicBool = AtomicBool::new(false);

/// Lock-free foreground focus query for platform diagnostics (`true` only while focused & not minimized).
#[inline]
pub(crate) fn has_focus_fast() -> bool {
    HAS_FOCUS_FAST.load(Ordering::Acquire) && !WND_MINIMIZED.load(Ordering::Acquire)
}
static WND_IN_SIZE_MOVE: AtomicBool = AtomicBool::new(false);
static ENGINE_CAPTURE_ELIGIBLE: AtomicBool = AtomicBool::new(false);
static LAST_POSTED_CAPTURE: AtomicU8 = AtomicU8::new(0xFF);
static LAST_IN_VEHICLE: AtomicBool = AtomicBool::new(false);
static LAST_AIMING_RMB: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MouseCaptureInputs {
    pub has_focus: bool,
    pub minimized: bool,
    pub in_size_move: bool,
    pub in_3d_world: bool,
    pub cam_active: bool,
    pub look_ctx_active: bool,
    pub pause_open: bool,
    pub sys_ui_open: bool,
    pub map_open: bool,
    #[allow(dead_code)]
    pub phone_open: bool,
    pub wheel_open: bool,
    pub cursor_ui_active: bool,
    pub cutscene_active: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureDecision {
    pub should_capture: bool,
    pub reason_code: u8,
    pub reason_name: &'static str,
}

/// Pure, deterministic mouse-capture policy.
pub fn evaluate_mouse_capture(inp: MouseCaptureInputs) -> CaptureDecision {
    if !inp.has_focus {
        return CaptureDecision {
            should_capture: false,
            reason_code: CAP_REASON_NO_FOCUS,
            reason_name: "no_focus",
        };
    }
    if inp.minimized {
        return CaptureDecision {
            should_capture: false,
            reason_code: CAP_REASON_MINIMIZED,
            reason_name: "minimized",
        };
    }
    if inp.in_size_move {
        return CaptureDecision {
            should_capture: false,
            reason_code: CAP_REASON_SIZE_MOVE,
            reason_name: "size_move",
        };
    }
    if inp.sys_ui_open {
        return CaptureDecision {
            should_capture: false,
            reason_code: CAP_REASON_SYS_UI,
            reason_name: "sys_ui",
        };
    }
    if inp.pause_open {
        return CaptureDecision {
            should_capture: false,
            reason_code: CAP_REASON_PAUSE,
            reason_name: "pause",
        };
    }
    if inp.map_open {
        return CaptureDecision {
            should_capture: false,
            reason_code: CAP_REASON_MAP,
            reason_name: "map",
        };
    }
    if inp.cursor_ui_active {
        return CaptureDecision {
            should_capture: false,
            reason_code: CAP_REASON_CURSOR_UI,
            reason_name: "cursor_ui",
        };
    }
    if inp.wheel_open {
        // Keep OS cursor hidden & clipped while TAB Weapon Wheel is open so the OS arrow is never
        // pulled to the foreground; Raw Input deltas drive `WheelRadialSelector` directly.
        return CaptureDecision {
            should_capture: true,
            reason_code: CAP_REASON_WHEEL,
            reason_name: "wheel_active",
        };
    }
    if inp.cutscene_active {
        return CaptureDecision {
            should_capture: false,
            reason_code: CAP_REASON_CUTSCENE,
            reason_name: "cutscene",
        };
    }
    if !inp.in_3d_world {
        return CaptureDecision {
            should_capture: false,
            reason_code: CAP_REASON_NOT_3D,
            reason_name: "not_3d",
        };
    }
    if !inp.look_ctx_active {
        return CaptureDecision {
            should_capture: false,
            reason_code: CAP_REASON_LOOK_CTX_OFF,
            reason_name: "look_ctx_off",
        };
    }
    if !inp.cam_active {
        return CaptureDecision {
            should_capture: false,
            reason_code: CAP_REASON_CAM_IDLE,
            reason_name: "cam_idle",
        };
    }
    CaptureDecision {
        should_capture: true,
        reason_code: CAP_REASON_3D_ACTIVE,
        reason_name: "3d_active",
    }
}

fn post_capture_sync_if_changed(dec: CaptureDecision, diag_on: bool) {
    let want_u8 = u8::from(dec.should_capture);
    let prev = LAST_POSTED_CAPTURE.swap(want_u8, Ordering::AcqRel);
    if prev != want_u8 {
        if diag_on {
            let mut d = kbm_diag().lock();
            if dec.should_capture {
                d.cap_enter_cnt += 1;
            } else {
                d.cap_exit_cnt += 1;
            }
            d.cap_cur = dec.should_capture;
            d.cap_last_reason = dec.reason_name;
        }
        let hwnd = REGISTERED_HWND.load(Ordering::Acquire) as HWND;
        if !hwnd.is_null() {
            unsafe {
                let _ = PostMessageW(
                    hwnd,
                    WM_APP_KBM_CAPTURE_SYNC,
                    dec.should_capture as usize,
                    dec.reason_code as isize,
                );
            }
        }
    }
}

pub(crate) fn collector() -> &'static Mutex<KbmCollector> {
    COLLECTOR.get_or_init(|| Mutex::new(KbmCollector::new()))
}

#[inline]
pub(crate) fn query_qpc() -> i64 {
    let mut v: i64 = 0;
    unsafe {
        let _ = QueryPerformanceCounter(&mut v);
    }
    v
}

#[inline]
fn screen_metrics_for_mouse(us_flags: u16) -> (i32, i32) {
    unsafe {
        if (us_flags & MOUSE_VIRTUAL_DESKTOP as u16) != 0 {
            (
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        } else {
            (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN))
        }
    }
}

unsafe fn ingest_raw_input_struct(col: &mut KbmCollector, raw: &RAWINPUT, qpc: i64) {
    let dev = raw.header.hDevice as usize;
    match raw.header.dwType {
        t if t == RIM_TYPEKEYBOARD => {
            let kb = unsafe { raw.data.keyboard };
            let mark_on = native_user_mark_enabled();
            let swallow_vk = if mark_on {
                Some(native_user_mark_hotkey_vk() as u16)
            } else {
                None
            };
            static PREV_MARK_RAW_DOWN: AtomicBool = AtomicBool::new(false);
            if let Some(dec) = col.push_keyboard_packet(
                dev,
                kb.MakeCode,
                kb.Flags,
                kb.VKey,
                qpc,
                swallow_vk,
            ) {
                if let Some(svk) = swallow_vk {
                    if svk != 0 && (dec.win_vk == svk || dec.key == svk) {
                        let was = PREV_MARK_RAW_DOWN.swap(dec.pressed, Ordering::Relaxed);
                        if dec.pressed && !was {
                            let _ = trigger_native_user_mark;
                        }
                    }
                }
            }
        }
        t if t == RIM_TYPEMOUSE => {
            let m = unsafe { raw.data.mouse };
            let (btn_flags, btn_data) = unsafe {
                let anon = m.Anonymous.Anonymous;
                (anon.usButtonFlags, anon.usButtonData)
            };
            let (sw, sh) = if (m.usFlags & MOUSE_MOVE_ABSOLUTE as u16) != 0 {
                screen_metrics_for_mouse(m.usFlags)
            } else {
                (0, 0)
            };
            col.push_mouse_packet(
                dev,
                m.usFlags,
                btn_flags,
                btn_data,
                m.lLastX,
                m.lLastY,
                sw,
                sh,
                qpc,
            );
        }
        _ => {}
    }
}

#[inline]
fn align_up_8(n: usize) -> usize {
    (n + 7) & !7
}

unsafe fn process_wm_input(lparam: isize) {
    let hraw = lparam as HRAWINPUT;
    if hraw.is_null() {
        return;
    }
    let hdr_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
    let mut stack_buf = [0u64; 16];
    let mut cb_size: u32 = (stack_buf.len() * std::mem::size_of::<u64>()) as u32;
    let mut heap_buf: Vec<u64> = Vec::new();
    let ptr: *mut c_void = stack_buf.as_mut_ptr().cast();

    let got = unsafe { GetRawInputData(hraw, RID_INPUT, ptr, &mut cb_size, hdr_size) };
    let qpc = query_qpc();

    if got != u32::MAX && (got as usize) >= std::mem::size_of::<RAWINPUTHEADER>() {
        let raw_ref = unsafe { &*(stack_buf.as_ptr() as *const RAWINPUT) };
        let mut col = collector().lock();
        if !col.has_focus && !WND_MINIMIZED.load(Ordering::Acquire) {
            let hwnd = REGISTERED_HWND.load(Ordering::Acquire) as HWND;
            if !hwnd.is_null() && unsafe { GetForegroundWindow() } == hwnd {
                col.on_focus_gained();
            }
        }
        unsafe { ingest_raw_input_struct(&mut col, raw_ref, qpc) };
        drop(col);
    } else if got == u32::MAX {
        let mut needed: u32 = 0;
        if unsafe { GetRawInputData(hraw, RID_INPUT, std::ptr::null_mut(), &mut needed, hdr_size) }
            == 0
            && needed as usize >= std::mem::size_of::<RAWINPUTHEADER>()
            && needed <= 16384
        {
            heap_buf.resize(((needed as usize) + 7) / 8, 0u64);
            let mut sz = needed;
            let got2 = unsafe {
                GetRawInputData(
                    hraw,
                    RID_INPUT,
                    heap_buf.as_mut_ptr().cast(),
                    &mut sz,
                    hdr_size,
                )
            };
            if got2 != u32::MAX && (got2 as usize) >= std::mem::size_of::<RAWINPUTHEADER>() {
                let raw_ref = unsafe { &*(heap_buf.as_ptr() as *const RAWINPUT) };
                let mut col = collector().lock();
                unsafe { ingest_raw_input_struct(&mut col, raw_ref, qpc) };
            }
        }
    }

    let mut batch_buf = [0u64; 512];
    for _ in 0..4 {
        let mut buf_bytes: u32 = (batch_buf.len() * std::mem::size_of::<u64>()) as u32;
        let count = unsafe {
            GetRawInputBuffer(batch_buf.as_mut_ptr().cast(), &mut buf_bytes, hdr_size)
        };
        if count == 0 || count == u32::MAX {
            break;
        }
        let mut col = collector().lock();
        let base_ptr = batch_buf.as_ptr() as *const u8;
        let mut off = 0usize;
        let limit = buf_bytes as usize;
        for _ in 0..count {
            if off + std::mem::size_of::<RAWINPUTHEADER>() > limit {
                break;
            }
            let raw_ref = unsafe { &*(base_ptr.add(off) as *const RAWINPUT) };
            let pkt_sz = raw_ref.header.dwSize as usize;
            if pkt_sz < std::mem::size_of::<RAWINPUTHEADER>() || off + pkt_sz > limit {
                break;
            }
            unsafe { ingest_raw_input_struct(&mut col, raw_ref, qpc) };
            col.raw_buffer_drained = col.raw_buffer_drained.wrapping_add(1);
            off = align_up_8(off + pkt_sz);
        }
        if count < 16 {
            break;
        }
    }
}

pub(crate) fn replay_reset_collector_focus_gained() {
    let mut col = collector().lock();
    col.on_focus_lost();
    col.on_focus_gained();
    reset_state_machines_on_focus_lost();
}

pub(crate) fn replay_inject_key_wnd(msg: u32, wparam: usize, lparam: isize, qpc: i64) {
    let mut col = collector().lock();
    col.has_focus = true;
    let _ = col.push_wnd_key_message(msg, wparam, lparam, qpc, None);
}

pub(crate) fn replay_inject_key_raw(make_code: u16, flags: u16, raw_vkey: u16, qpc: i64) {
    let mut col = collector().lock();
    col.has_focus = true;
    let _ = col.push_keyboard_packet(TEST_DRIVER_DEVICE_ID, make_code, flags, raw_vkey, qpc, None);
}

pub(crate) fn replay_inject_mouse_raw(
    us_flags: u16,
    button_flags: u16,
    button_data: u16,
    dx: i32,
    dy: i32,
    qpc: i64,
) {
    let mut col = collector().lock();
    col.has_focus = true;
    col.push_mouse_packet(
        TEST_DRIVER_DEVICE_ID,
        us_flags,
        button_flags,
        button_data,
        dx,
        dy,
        0,
        0,
        qpc,
    );
}

pub(crate) fn replay_inject_mouse_map_pos(norm_x: f32, norm_y: f32, client_x: i32, client_y: i32) {
    CLIENT_CURSOR_X.store(client_x, Ordering::Relaxed);
    CLIENT_CURSOR_Y.store(client_y, Ordering::Relaxed);
    MAP_CURSOR_NX_BITS.store(norm_x.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    MAP_CURSOR_NY_BITS.store(norm_y.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    MAP_CURSOR_ACTIVE.store(true, Ordering::Relaxed);
}

pub(crate) fn replay_inject_focus_lost() {
    collector().lock().on_focus_lost();
    reset_state_machines_on_focus_lost();
}

pub(crate) fn replay_inject_focus_gained() {
    collector().lock().on_focus_gained();
}

pub(crate) fn replay_inject_device_removed(dev: usize) {
    collector().lock().on_device_removed(dev);
}

/// Probes current local-player vehicle occupancy & key RAGE scripted-scene / cutscene flags
/// using verified native RVAs (read-only diagnostic telemetry for F9 recording & `--replay`).
pub(crate) unsafe fn probe_vehicle_and_script_state(base: usize) -> (bool, i32, u32, bool) {
    if base == 0 {
        return (false, -1, 0, false);
    }
    let ped_ptr = unsafe { *((base + RVA_LOCAL_PLAYER_PED_PTR) as *const usize) };
    let (in_veh, veh_type) = match unsafe { local_ped_vehicle_info(base, ped_ptr) } {
        Some((vt, _is_sub)) => (true, vt as i32),
        None => (false, -1),
    };
    let get_id: unsafe extern "C" fn() -> u32 =
        unsafe { std::mem::transmute(base + RVA_ACTIVE_SCENE_ID) };
    let is_running: unsafe extern "C" fn(u32) -> u8 =
        unsafe { std::mem::transmute(base + RVA_ACTIVE_SCENE_IS_RUNNING) };
    let raw_id = unsafe { get_id() };
    let scene_id = if raw_id != 0 && unsafe { is_running(raw_id) != 0 } {
        raw_id
    } else {
        0
    };
    let cutscene_skip = unsafe { is_cutscene_skip_active(base) };
    (in_veh, veh_type, scene_id, cutscene_skip)
}

pub(crate) fn snapshot_for_io_keyboard(out: &mut Vec<ActiveKeyEntry>) {
    maybe_tick_kbm_test_script();
    let mut col = collector().lock();
    col.snapshot_for_io_keyboard(out);
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_register_hwnd(hwnd: *mut c_void) {
    if hwnd.is_null() {
        return;
    }
    let hwnd_val = hwnd as usize;
    REGISTERED_HWND.store(hwnd_val, Ordering::Release);
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if unsafe { GetClientRect(hwnd as HWND, &mut rect) } != 0 {
        let cw = rect.right - rect.left;
        let ch = rect.bottom - rect.top;
        if cw >= 64 && ch >= 64 {
            CLIENT_W.store(cw, Ordering::Relaxed);
            CLIENT_H.store(ch, Ordering::Relaxed);
        }
    }
    // Initialize live config eagerly on startup so logs show loaded source/path.
    let _ = live_config();
    let devices = [RAWINPUTDEVICE {
        usUsagePage: HID_USAGE_PAGE_GENERIC,
        usUsage: HID_USAGE_GENERIC_MOUSE,
        dwFlags: RIDEV_DEVNOTIFY,
        hwndTarget: hwnd as HWND,
    }];
    let ok = unsafe {
        RegisterRawInputDevices(
            devices.as_ptr(),
            devices.len() as u32,
            std::mem::size_of::<RAWINPUTDEVICE>() as u32,
        )
    };
    if ok != 0 {
        RAW_INPUT_REGISTERED.store(true, Ordering::Release);
        pc_log!(
            "[KBM] Raw Input registered on HWND={hwnd_val:#x} (mouse RIDEV_DEVNOTIFY + Win32 WM_KEY* keyboard)"
        );
    } else {
        let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        pc_log!(
            "[KBM] WARN: RegisterRawInputDevices failed on HWND={hwnd_val:#x} GetLastError={err}"
        );
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_on_wnd_msg(
    _hwnd: *mut c_void,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> i32 {
    // Isolate host physical keyboard/mouse/focus events completely during F9 `--replay` playback.
    if crate::diag_f9_replay::is_active()
        && matches!(
            msg,
            WM_KEYDOWN
                | WM_KEYUP
                | WM_SYSKEYDOWN
                | WM_SYSKEYUP
                | WM_INPUT
                | WM_MOUSEMOVE
                | WM_INPUT_DEVICE_CHANGE
                | WM_KILLFOCUS
                | WM_SETFOCUS
                | WM_ACTIVATE
                | WM_ACTIVATEAPP
        )
    {
        return 0;
    }
    match msg {
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            let is_up = matches!(msg, WM_KEYUP | WM_SYSKEYUP);
            if !is_up && COMMUNITY_MOD_OVERLAY_GUARD.load(Ordering::Relaxed) {
                let vk = (wparam & 0xFFFF) as i32;
                if vk > 0 && vk < 256 && is_get_async_key_state_hooked() {
                    let ks = unsafe { GetKeyState(vk) };
                    let aks = unsafe { GetAsyncKeyState(vk) };
                    if should_swallow_overlay_key_down(true, false, true, ks, aks) {
                        return 0;
                    }
                }
            }
            let qpc = query_qpc();
            let swallow_vk = if native_user_mark_enabled() {
                Some(native_user_mark_hotkey_vk() as u16)
            } else {
                None
            };
            let mut col = collector().lock();
            if !col.has_focus && !WND_MINIMIZED.load(Ordering::Acquire) {
                let hwnd = REGISTERED_HWND.load(Ordering::Acquire) as HWND;
                if !hwnd.is_null() && unsafe { GetForegroundWindow() } == hwnd {
                    col.on_focus_gained();
                }
            }
            let _ = col.push_wnd_key_message(msg, wparam, lparam, qpc, swallow_vk);
            // Windows omits the first WM_KEYUP when both LShift and RShift are held and one is
            // released; sync both Shift slots against GetKeyState on any VK_SHIFT key-up.
            if matches!(msg, WM_KEYUP | WM_SYSKEYUP) && (wparam & 0xFFFF) == 0x10 {
                if col.kb_held[KEY_LSHIFT as usize]
                    && (unsafe { GetKeyState(0xA0) } as u16 & 0x8000) == 0
                {
                    col.kb_held[KEY_LSHIFT as usize] = false;
                    col.kb_device[KEY_LSHIFT as usize] = 0;
                }
                if col.kb_held[KEY_RSHIFT as usize]
                    && (unsafe { GetKeyState(0xA1) } as u16 & 0x8000) == 0
                {
                    col.kb_held[KEY_RSHIFT as usize] = false;
                    col.kb_device[KEY_RSHIFT as usize] = 0;
                }
            }
            // Likewise sync LAlt (0xA4) / RAlt (0xA5) against GetKeyState on any VK_MENU key-up
            // so holding both Alts and releasing one never leaves Left Alt stuck held.
            if matches!(msg, WM_KEYUP | WM_SYSKEYUP) && (wparam & 0xFFFF) == 0x12 {
                if col.kb_held[KEY_LALT as usize]
                    && (unsafe { GetKeyState(0xA4) } as u16 & 0x8000) == 0
                {
                    col.kb_held[KEY_LALT as usize] = false;
                    col.kb_device[KEY_LALT as usize] = 0;
                    col.kb_action_edge[KEY_LALT as usize].on_up();
                }
                if col.kb_held[KEY_RALT as usize]
                    && (unsafe { GetKeyState(0xA5) } as u16 & 0x8000) == 0
                {
                    col.kb_held[KEY_RALT as usize] = false;
                    col.kb_device[KEY_RALT as usize] = 0;
                    col.kb_action_edge[KEY_RALT as usize].on_up();
                }
            }
            return 0;
        }
        WM_INPUT => {
            unsafe { process_wm_input(lparam) };
            return 0;
        }
        WM_MOUSEMOVE => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            let mut cw = CLIENT_W.load(Ordering::Relaxed).max(1);
            let mut ch = CLIENT_H.load(Ordering::Relaxed).max(1);
            if !_hwnd.is_null() {
                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                if unsafe { GetClientRect(_hwnd as HWND, &mut rect) } != 0 {
                    let rw = rect.right - rect.left;
                    let rh = rect.bottom - rect.top;
                    if rw >= 64 && rh >= 64 {
                        cw = rw;
                        ch = rh;
                    }
                }
            }
            let norm = store_client_cursor(x, y, cw, ch);
            if is_map_canvas_live_fast() {
                MAP_CURSOR_ACTIVE.store(true, Ordering::Relaxed);
                if crate::diag_f9_repro::should_record_mouse_event(
                    has_focus_fast(),
                    false,
                    is_rebind_capturing(),
                    is_capture_guard_active(),
                ) {
                    crate::diag_f9_repro::record_mouse_map_pos(
                        norm[0],
                        norm[1],
                        x,
                        y,
                        query_qpc().max(0) as u64,
                    );
                } else {
                    crate::diag_f9_repro::note_filtered_input();
                }
            }
            return 0;
        }
        WM_INPUT_DEVICE_CHANGE => {
            if wparam as u32 == GIDC_REMOVAL {
                collector().lock().on_device_removed(lparam as usize);
            }
            return 0;
        }
        WM_KILLFOCUS => {
            collector().lock().on_focus_lost();
            reset_state_machines_on_focus_lost();
            LAST_POSTED_CAPTURE.store(0, Ordering::Release);
        }
        WM_SETFOCUS => {
            collector().lock().on_focus_gained();
        }
        WM_ACTIVATE => {
            let state = (wparam & 0xFFFF) as u32;
            if state == WA_INACTIVE {
                collector().lock().on_focus_lost();
                reset_state_machines_on_focus_lost();
                LAST_POSTED_CAPTURE.store(0, Ordering::Release);
            } else {
                collector().lock().on_focus_gained();
            }
        }
        WM_ACTIVATEAPP => {
            if wparam == 0 {
                collector().lock().on_focus_lost();
                reset_state_machines_on_focus_lost();
                LAST_POSTED_CAPTURE.store(0, Ordering::Release);
            } else {
                collector().lock().on_focus_gained();
            }
        }
        WM_SIZE => {
            let is_min = wparam == SIZE_MINIMIZED as usize;
            WND_MINIMIZED.store(is_min, Ordering::Release);
            if is_min {
                collector().lock().on_focus_lost();
                reset_state_machines_on_focus_lost();
                LAST_POSTED_CAPTURE.store(0, Ordering::Release);
            } else {
                let cw = (lparam & 0xFFFF) as i32;
                let ch = ((lparam >> 16) & 0xFFFF) as i32;
                if cw >= 64 && ch >= 64 {
                    CLIENT_W.store(cw, Ordering::Relaxed);
                    CLIENT_H.store(ch, Ordering::Relaxed);
                }
            }
        }
        WM_ENTERSIZEMOVE => {
            WND_IN_SIZE_MOVE.store(true, Ordering::Release);
            LAST_POSTED_CAPTURE.store(0, Ordering::Release);
        }
        WM_EXITSIZEMOVE => {
            WND_IN_SIZE_MOVE.store(false, Ordering::Release);
        }
        _ => return 0,
    }
    let has_focus = collector().lock().has_focus;
    let want = has_focus
        && !WND_MINIMIZED.load(Ordering::Acquire)
        && !WND_IN_SIZE_MOVE.load(Ordering::Acquire)
        && ENGINE_CAPTURE_ELIGIBLE.load(Ordering::Acquire);
    if want {
        LAST_POSTED_CAPTURE.store(1, Ordering::Release);
        1
    } else {
        0
    }
}

// ============================================================================
// Native Keyboard Action Source, Progressive Vehicle Ramp, Mouse Look & Big Map
// ============================================================================

const RVA_MAIN_PLAYER_CONTROL: usize = 0x0ab7_78d0;
const RVA_ACTION_MAPPER: usize = RVA_MAIN_PLAYER_CONTROL + 0x2c0;
const RVA_ACTION_COUNT: usize = RVA_MAIN_PLAYER_CONTROL + 0x304;
const RVA_ACTION_NODES_PTR: usize = RVA_MAIN_PLAYER_CONTROL + 0x308;
const RVA_ACTION_TICK_BYTE: usize = 0x0ab7_a314;
const RVA_ACTION_GEN_BYTE: usize = RVA_MAIN_PLAYER_CONTROL + 0x2a45;
const RVA_ACTION_HANDLES: usize = RVA_MAIN_PLAYER_CONTROL + 0x2a50;
const RVA_ACTION_READ_FLAG: usize = 0x0a9b_3f50;
const RVA_LOCAL_PLAYER_PED_PTR: usize = 0x0ab5_6e38;
const RVA_PAUSED_A_FLAG: usize = 0x0abb_e2e0;
const RVA_PAUSED_B_FLAG: usize = 0x0abb_e2e1;
const RVA_PAUSED_REFLOCK_FLAG: usize = 0x0744_6278;
const RVA_GAME_TIME_MS: usize = 0x0abb_ef40;

const RVA_INPUT_TIME_MS: usize = 0x020b_6380;
const RVA_ACTION_LOOKUP: usize = 0x0501_bdd0;
const RVA_ACTION_STEP_TICK: usize = 0x00a0_4c00;
const RVA_ACTION_IS_ENABLED: usize = 0x00a0_4c90;
const RVA_ACTION_GET_CUR_VAL: usize = 0x04db_8640;
const RVA_ACTION_WRITE_VAL: usize = 0x043a_25f0;
const RVA_ACTION_ADD_CUR_DIRTY: usize = 0x041c_c100;
const RVA_ACTION_ADD_NEXT_DIRTY: usize = 0x0509_1e40;
const RVA_ACTION_COMMIT_DIRTY: usize = 0x0544_ac20;
/// `ActionNode::DispatchInputEvent(node, binding, event_type)` — invokes `[node + 0x34/+0x38]`
/// listeners (used by RAGE grapple/QTE struggle meter `0x04673eb0 -> 0x046558a0/0x046558c0` and
/// melee attack input buffer `0x05e6b720 -> 0x04639240`). Verified verbatim in `0x041c5e80`.
const RVA_ACTION_DISPATCH_INPUT_EVENT: usize = 0x041c_6040;
/// `SimpleBinding` dispatch table (`RTTI 0xc5c12ea1`, `UpdateState 0x00ee8c00 -> 0x00ee9340`):
/// `[binding + 0x08]` = `SimpleBindingDef*` (`+0x08` = arbitrate flag u8),
/// `[binding + 0x4c]` = trigger count, `[binding + 0x50]` = trigger array (`u32 mode` at `+0x00`).
const RVA_SIMPLE_BINDING_VT: usize = 0x065b_4c80;
/// `SequenceBinding` dispatch table (`RTTI 0x993529bb`, `UpdateState 0x00eea0e0`):
/// `[binding + 0x08]` = `SequenceBindingDef*` (`+0x08` = arbitrate flag u8, `+0x14` = step_cnt u32,
/// `+0x18` = `SequenceStepDef*` stride `0x30`: `+0x04` = trig_cnt u32, `+0x08` = `SeqTrigger*`
/// (`+0x04` = mode u32), `+0x28` = dur_ms u16, `+0x2b` = flags u8).
const RVA_SEQUENCE_BINDING_VT: usize = 0x065b_4e00;
/// RAGE trigger modes (`0x00ee9340` / `0x00eea177`):
const RAGE_TRIGGER_MODE_DOWN: u32 = 1;
const RAGE_TRIGGER_MODE_JUST_PRESSED: u32 = 3;
const RAGE_TRIGGER_MODE_JUST_RELEASED: u32 = 5;
/// RAGE trigger mode `6` (`0x00ee934a: cmp eax, 6`, `P.bin 0x96d04da8`) = continuous `WHILE_DOWN`.
const RAGE_TRIGGER_MODE_WHILE_DOWN: u32 = 6;
/// RAGE `g_PromptManager` singleton (`0x018ba5f0`, drives 12-slot bottom-right HUD prompts via
/// `0x0059d960` -> `0x056fb6a0` / `0x02260630`) and its re-entrant lock/unlock (`0x0059da98`/`0x0059dac8`).
const RVA_PROMPT_MGR_PTR: usize = 0x078a_ef30;
const RVA_PROMPT_MGR_LOCK: usize = 0x0000_4b40;
const RVA_PROMPT_MGR_UNLOCK: usize = 0x04d9_dab0;
/// RAGE 2-slot HUD contextual prompt widget (`0x07455f40 + 0x87a18`, verified `0x004bd68c` / `0x05727160`).
const RVA_HUD_PROMPT_WIDGET_2SLOT: usize = 0x074d_d958;
/// RAGE `g_PlayerActionPromptManager` (`0x0a9b3e18`), leaf lookup `CPlayerActionPromptManager::FindPrompt`
/// (`0x00040480`, locks/unlocks `[mgr + 0x40188]` internally), and `CPlayerActionPrompt::IsActive`
/// (`0x04f9fed0`, verified at `0x036b1875..0x036b1898` and `0x036b9134..0x036b915d`).
const RVA_PLAYER_ACTION_PROMPT_MGR: usize = 0x0a9b_3e18;
const RVA_PLAYER_ACTION_PROMPT_FIND: usize = 0x0004_0480;
const RVA_PLAYER_ACTION_PROMPT_IS_ACTIVE: usize = 0x04f9_fed0;
/// `prompts.meta` (`F444`) `KICK_DOOR` prompt hash (`action = 308`, label `0xfc97a913` "硬闯"/"Break Open",
/// `TriggerType = 1`, `DOOR_GROUP 0xbe138e1d`).
pub(crate) const HASH_PROMPT_KICK_DOOR: u32 = 0xbec8_7661;
/// `prompts.meta` (`F444`) Vehicle Break-In prompt hashes (verified in `game_scarlett_master.exe`
/// v1.0.2.1 `0x040f9c40..0x040fa8f1`, `0x037026b0`, `0x03703010`, `0x00d2215a`, `0x03702ac0`,
/// `0x03700f50`):
/// - `0x3d2c_2c78`: Slim Jim (`撬锁条`, `aid = 50 INPUT_ENTER`, spawns `T1 ltype 1/2`)
/// - `0xe2a0_2fc1`: Key Cloner (`复制钥匙`, `aid = 50 INPUT_ENTER`, spawns `T4 ltype 3`)
/// - `0x0e90_df14`: Scripted Key Cloner (`~BLIP~复制钥匙`, `aid = 694`, spawns `T4 ltype 3`)
/// - `0xb9f6_d487`: Smash Window during selection (`砸窗`, `aid = 211 INPUT_VEH_SMASH_WINDOW`)
/// - `0x4b43_269e`: Smash Window during active `T1`/`T4` (`砸窗`, `aid = 211 INPUT_VEH_SMASH_WINDOW`)
pub(crate) const HASH_PROMPT_VEH_SLIM_JIM: u32 = 0x3d2c_2c78;
pub(crate) const HASH_PROMPT_VEH_CLONE_KEY: u32 = 0xe2a0_2fc1;
pub(crate) const HASH_PROMPT_VEH_CLONE_KEY_694: u32 = 0x0e90_df14;
pub(crate) const HASH_PROMPT_VEH_SMASH_SELECT: u32 = 0xb9f6_d487;
pub(crate) const HASH_PROMPT_VEH_SMASH_ACTIVE: u32 = 0x4b43_269e;
/// Atomic prompt-mask bits published to `pc_kbm_icons.rs` so ONLY active vehicle break-in tool
/// prompts (`50` Slim Jim / Key Cloner, `694` Scripted Key Cloner) display `[R]`.
pub(crate) const VEH_BREAKIN_TOOL_50_BIT: u8 = 1 << 0;
pub(crate) const VEH_BREAKIN_TOOL_694_BIT: u8 = 1 << 1;
/// Hash-only `data.rpf` `P.bin`/`M.bin` live `ActionNode` hashes (allocated inside `ActionMapper`'s
/// `RVA_ACTION_NODES_PTR` pool outside the static `0..857` enum handle table):
/// - `0xbd38_566b`: Phone AI Peek / Camera (`DPAD_UP`, `SequenceBinding` 250ms sustained hold, `arb=1`)
/// - `0x8f87_bfd6`: Phone Camera Zoom (`DPAD_UP`, `SimpleBinding` `WHILE_DOWN`, `arb=0`)
/// - `0xc294_bf44`: Quick-Select Wheel LB sibling (`LB`, `SimpleBinding` `WHILE_DOWN`, `arb=0`)
pub(crate) const HASH_ACTION_PHONE_CAMERA: u32 = 0xbd38_566b;
pub(crate) const HASH_ACTION_CELLPHONE_ZOOM: u32 = 0x8f87_bfd6;
pub(crate) const HASH_ACTION_WHEEL_SIBLING_LB: u32 = 0xc294_bf44;

const RVA_IS_SYSTEM_UI_SHOWING: usize = 0x0507_1940;
/// `camInterface::IsScreenFadedOut()` (`[0x098c1444]`). Verified in EXE `0x04f862f0` / `0x0073d690`.
/// Never indicates Pause Menu; previously misidentified as `RVA_IS_PAUSE_MENU_ACTIVE`.
const RVA_IS_SCREEN_FADED_OUT: usize = 0x04f8_62f0;
/// Active scripted scene / interactive cutscene handle (`[0x08002edc]`, checked via `0x05171f20`).
/// Verified in EXE `0x04da3590` / `0x04da3560` / `0x01faf020` / `0x03cc9690` and live RX 9070.
/// Never indicates Pause Menu; previously misidentified as `RVA_PAUSE_MENU_ID/IS_OPEN`.
const RVA_ACTIVE_SCENE_ID: usize = 0x04da_3590;
const RVA_ACTIVE_SCENE_IS_RUNNING: usize = 0x04da_3560;
const RVA_UI_HUD_MGR: usize = 0x0999_abd8;
const RVA_UI_APP_MGR: usize = 0x09e2_4e10;
const RVA_UI_COMP_IS_VISIBLE: usize = 0x000e_87b0;
const RVA_UI_COMP_IS_OPEN: usize = 0x0006_e5d0;
const RVA_UI_COMP_GET_STATE: usize = 0x006a_ffb0;
const RVA_GET_PED_VEH_COMP: usize = 0x04dd_7540;
/// `IsSubmarineComponentActive(veh_entity_id) -> bool` (verified at `0x049fc65d -> 0x04dd09f0`).
const RVA_IS_VEH_SUBMARINE: usize = 0x04dd_09f0;
const RVA_GET_PED_WEAPON_MGR: usize = 0x050e_1520;
/// Active `CTaskItemInteraction` (Task ID `0x162`) lookup + `IsInspectingItem` predicate.
/// Verified verbatim in EXE `0x036ed8a0` (Stow), `0x036b3290` (Flip `[X]`), `0x036b0c00` (ShowText `[Y]`).
const RVA_GET_PED_ITEM_INTERACTION_TASK: usize = 0x04f3_e9a0;
const RVA_IS_ITEM_INTERACTION_INSPECTING: usize = 0x009c_ca30;
const WEAPON_HASH_UNARMED: u32 = 0xa271_9263;
/// `CWeaponInfoData + 0x2c` (`m_uGroup`) hashes verified in `CWeaponInfo::IsGroup` (`0x00fa3040`)
/// and weapon-group classifier `0x0049f1a0` (`GROUP_UNARMED` / `GROUP_MELEE`).
const WEAPON_GROUP_UNARMED: u32 = 0xa00f_c1e4;
const WEAPON_GROUP_MELEE: u32 = 0xd493_21d4;
/// Local player `CPed` model-info lookup globals (`EXE 0x04e59150` + `0x01d8e3df`:
/// `ped_ptr + 0x9c -> fwModelId -> CBaseModelInfo* -> +0x58 -> *(u32*)` model hash).
const RVA_MODEL_INDEX_STRIDE: usize = 0x0abb_eecc;
const RVA_MODEL_INDEX_TABLE: usize = 0x0abb_eed8;
const RVA_MODEL_INFO_POOL_MGR: usize = 0x0abb_eee8;
const OFFSET_PED_MODEL_ID: usize = 0x9c;
const OFFSET_MODEL_INFO_PED_META: usize = 0x58;
/// Partner manager native pointer (`EXE 0x045009e0 -> 0x045174b0` `GET_PARTNER_MODEL_HASH`:
/// `*(base + 0x0a94_b7a8) -> +0x138` holds the **partner's** model hash, i.e. the inverse of the
/// active protagonist). Used only as fallback when local `CPed` lookup is unavailable.
const RVA_PARTNER_MGR_PTR: usize = 0x0a94_b7a8;
const OFFSET_PARTNER_MODEL_HASH: usize = 0x138;
const HASH_PLAYER_JASON: u32 = 0x072b_3ff4;
const HASH_PLAYER_LUCIA: u32 = 0xd058_819f;

const RVA_CAM_LOOK_UPDATE_ORIG: usize = 0x00e4_e3d0;
const RVA_FRAME_DT: usize = 0x0a94_3774;
const RVA_LOCKPICK_READ_STICKS_ORIG: usize = 0x036f_1e10;
const RVA_LOCKPICK_UPDATE_PROGRESS_ORIG: usize = 0x036f_2920;
const RVA_LOCKPICK_SHOW_HUD_ORIG: usize = 0x036f_3660;
const RVA_LOCKPICK_UPDATE_HUD_ORIG: usize = 0x036f_36b0;
const RVA_HUD_LOCKPICK_MGR: usize = 0x09e2_4dd8;
const RVA_HUD_SHOW_HOLD_RING: usize = 0x0227_1f20;
const RVA_HUD_SET_POS_PRESET: usize = 0x0227_1ff0;
const RVA_HUD_SET_FULL_CIRCLE: usize = 0x0227_1350;
const RVA_HUD_UPDATE_RING: usize = 0x0227_2390;
const RVA_HUD_SET_ACTIVE_HIGHLIGHT: usize = 0x0227_2350;

// Big Map native camera, cursor & zoom RVAs (verified in `snap.exe` v1.0.2.1):
const RVA_MAP_MGR: usize = 0x074f_c260;
const RVA_MAP_INPUT_HANDLER_VTBL: usize = 0x061b_ae50;
const RVA_MAP_GET_CAM_ORIG: usize = 0x0232_4020;
const RVA_MAP_SET_CURSOR_ORIG: usize = 0x0232_46d0;
const RVA_MAP_INIT_CURSOR: usize = 0x0232_4060;
const RVA_MAP_SET_CURSOR_ACTIVE: usize = 0x0232_40c0;
const RVA_MAP_MARK_PANNED: usize = 0x0232_4120;
const RVA_MAP_ADD_TARGET_DELTA: usize = 0x022d_aac0;
const RVA_MAP_ZOOM_STEP_PIVOT: usize = 0x022d_af20;
const RVA_MAP_SCREEN_NORM_TO_WORLD: usize = 0x022d_a8c0;
const RVA_MAP_SET_INTERIOR_MODE: usize = 0x022d_a980;
const RVA_MAP_ON_DRAG_POST: usize = 0x022c_9be0;
const RVA_MAP_MGR_RESET_IDLE: usize = 0x022d_dfc0;

const HASH_UI_PAUSE_MENU: u32 = 0x01c4_6ad2;
const HASH_UI_SETTINGS_MENU: u32 = 0x7241_7e17;
const HASH_UI_PAUSE_APP_ALT: u32 = 0xbaab_6434;
const HASH_UI_HUD_QUICK_SELECT: u32 = 0x2c79_0e9c;
const HASH_UI_MAP: u32 = 0x8646_b488;
const HASH_UI_SHOP_MENU: u32 = 0x4ce0_2008;
const HASH_UI_CELLPHONE: u32 = 0xc44a_10d7;
const HASH_CELLPHONE_IDLE_STATE: u32 = 0x4aa6_7983;
/// Handheld Item Inspection Text Reader UI component (`LABEL_TYPE_INSPECTTEXT_*`, EXE `0x03084940`).
const HASH_UI_INSPECT_TEXT: u32 = 0xc2da_7498;

static CAM_LOOK_EPOCH: AtomicU64 = AtomicU64::new(0);
static LAST_SEEN_CAM_EPOCH: AtomicU64 = AtomicU64::new(0);
static CAM_IDLE_TICKS: AtomicU32 = AtomicU32::new(0);
static LAST_SEEN_GAME_TIME_MS: AtomicU32 = AtomicU32::new(0);
static GAME_CLOCK_IDLE_TICKS: AtomicU32 = AtomicU32::new(0);
static WHEEL_WAS_ACTIVE: AtomicBool = AtomicBool::new(false);
static PARTNER_MENU_ACTIVE: AtomicBool = AtomicBool::new(false);
static PARTNER_EMERGENCY_SWITCH_703: AtomicBool = AtomicBool::new(false);
static PARTNER_MOUSE_SELECT_ACTIVE: AtomicBool = AtomicBool::new(false);
static PARTNER_MOUSE_WAS_ACTIVE: AtomicBool = AtomicBool::new(false);
static LAST_ACTION_EVAL_QPC: AtomicI64 = AtomicI64::new(0);
/// Bitmask of `ActionNode[6..=11]` (`INPUT_LOOK_LR/UD` & `LOOK_*_ONLY`) written by KBM on the
/// current tick (bit `i` -> `aid = 6 + i`). Used to mask ONLY KBM's values across `0x00e4e3d0`
/// (`orig`) so `camThirdPersonCamera` / `camFirstPersonShooterCamera` never double-rotate while
/// `0x00b69ce0`, `0x04a20480` (7 other camera vtables), `0x007c8450`, and `.ysc` scripts read
/// live KBM look axes and Xbox gamepad right-stick stays 100% untouched.
static KBM_WROTE_LOOK_MASK: AtomicU8 = AtomicU8::new(0);
/// Packed `(f32::to_bits(lx) | (f32::to_bits(ly) << 32))` for the current tick's normalized KBM
/// look velocity, mirrored into `[look_state + 0x10/+0x14/+0x8c/+0x3c0]` when mouse moves.
static KBM_LOOK_NORM_XY_BITS: AtomicU64 = AtomicU64::new(0);

/// Per-tick multi-camera non-destructive mouse delta sharing for `gta6_pc_kbm_camera_look_update`.
///
/// Prevents a blocked background camera (`locked_or_zero != 0` or `scale == (0, 0)`) from stealing
/// and discarding the frame's Raw Input delta before an active blended aim camera updates in the
/// same `tick_byte`, and lets two distinct unlocked blending cameras in the same tick each receive
/// the frame delta once while preventing double-apply on the same `look_state` pointer.
#[derive(Default)]
struct CamFrameMouseShare {
    tick: u8,
    has_tick: bool,
    frame_dx: i64,
    frame_dy: i64,
    applied_ptrs: [usize; 8],
    applied_len: usize,
    multi_cam_logged: bool,
}

impl CamFrameMouseShare {
    fn reset(&mut self) {
        self.has_tick = false;
        self.frame_dx = 0;
        self.frame_dy = 0;
        self.applied_len = 0;
    }

    /// Returns `(deliver_dx, deliver_dy, prev_tick_discarded, is_multi_cam_share)`.
    fn resolve_for_camera(
        &mut self,
        cur_tick: u8,
        look_state_addr: usize,
        look_blocked: bool,
        fresh_delta: (i64, i64),
    ) -> (i64, i64, (i64, i64), bool) {
        let mut discarded = (0i64, 0i64);
        if !self.has_tick || cur_tick != self.tick {
            if self.has_tick && self.applied_len == 0 && (self.frame_dx != 0 || self.frame_dy != 0)
            {
                discarded = (self.frame_dx, self.frame_dy);
            }
            self.tick = cur_tick;
            self.has_tick = true;
            self.frame_dx = fresh_delta.0;
            self.frame_dy = fresh_delta.1;
            self.applied_len = 0;
        } else if fresh_delta.0 != 0 || fresh_delta.1 != 0 {
            self.frame_dx = self.frame_dx.saturating_add(fresh_delta.0);
            self.frame_dy = self.frame_dy.saturating_add(fresh_delta.1);
        }

        if look_blocked || look_state_addr == 0 {
            return (0, 0, discarded, false);
        }

        if self.applied_ptrs[..self.applied_len].contains(&look_state_addr) {
            // Same camera updated twice in one tick: deliver only any newly arrived mid-tick delta.
            return (fresh_delta.0, fresh_delta.1, discarded, false);
        }

        let is_multi = self.applied_len > 0 && (self.frame_dx != 0 || self.frame_dy != 0);
        if self.applied_len < self.applied_ptrs.len() {
            self.applied_ptrs[self.applied_len] = look_state_addr;
            self.applied_len += 1;
        }
        (self.frame_dx, self.frame_dy, discarded, is_multi)
    }
}

static CAM_FRAME_MOUSE: OnceLock<Mutex<CamFrameMouseShare>> = OnceLock::new();
fn cam_frame_mouse() -> &'static Mutex<CamFrameMouseShare> {
    CAM_FRAME_MOUSE.get_or_init(|| Mutex::new(CamFrameMouseShare::default()))
}

/// Default Raw Input mouse velocity (counts/sec at default sensitivity) mapped to full-scale `1.0`
/// analog `ActionNode` deflection. Dividing per-tick counts by `dt_sec` makes integrated rotation
/// `integral(axis * omega * dt)` proportional to total mouse counts and framerate-invariant.
pub const MOUSE_AXIS_FULL_COUNTS_PER_SEC: f32 = 900.0;

const MAX_ACTION_ID: u32 = 858;
const ACTION_ID_LOOK_LR: u32 = 6;
const ACTION_ID_LOOK_UD: u32 = 7;

#[allow(dead_code)]
pub const DEFAULT_MOUSE_SENS_DEG_PER_COUNT: f32 = 0.07;
pub const G_HOLD_THRESHOLD_MS: u32 = 350;
pub const H_HOLD_THRESHOLD_MS: u32 = 350;
/// `Esc` free-roam B-action hold onset (`120ms`): quick `< 120ms` taps open Pause Menu (`394`)
/// cleanly without pulsing 3D B/Quit actions; sustained holds drive active Hold-ESC prompts cleanly.
pub const ESC_B_HOLD_START_MS: u32 = 120;
/// `Esc` tap-vs-hold threshold in 3D: `< 250ms` tap on release pulses `394 INPUT_FRONTEND_PAUSE`,
/// while `>= 250ms` hold suppresses Pause Menu cleanly.
pub const ESC_HOLD_THRESHOLD_MS: u32 = 250;
/// Native Xbox `data.rpf P` hold modifier (`0xff7a7cb6`) duration for `460 INPUT_QUIT`.
pub const QUIT_460_HOLD_MS: u32 = 1000;
const ESC_TAP_PAUSE_TICKS: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InputCond {
    None,
    Key(u16),
    KeyNoAlt(u16),
    KeyNoShift(u16),
    ShiftPlus(u16),
    MouseBtn(u8),
    WheelUp,
    WheelDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MouseAxisMode {
    #[default]
    None,
    /// Horizontal Raw Input mouse delta: right (`+dx`) -> `+1.0`, left (`-dx`) -> `-1.0`.
    X,
    /// Vertical Raw Input mouse delta: down (`+dy`) -> `+1.0`, up (`-dy`) -> `-1.0`.
    Y,
    /// Vertical Raw Input mouse delta honoring the user's `invert_y` camera preference.
    YCamera,
}

/// Converts per-tick Raw Input mouse delta counts into a framerate-invariant normalized analog
/// `ActionNode` axis value in `[-1.0, +1.0]` with zero deadzone and zero stop-tail drift.
#[inline]
pub fn mouse_delta_to_analog_axis(
    delta_counts: i64,
    dt_sec: f32,
    sens: f32,
    default_sens: f32,
    invert: bool,
) -> f32 {
    if delta_counts == 0 {
        return 0.0;
    }
    let dt = dt_sec.clamp(1.0 / 240.0, 0.05);
    let sens_ratio = (sens / default_sens.max(0.001)).clamp(0.15, 6.0);
    let sign = if invert { -1.0 } else { 1.0 };
    let vel = (delta_counts as f32) / dt;
    (sign * (vel / MOUSE_AXIS_FULL_COUNTS_PER_SEC) * sens_ratio).clamp(-1.0, 1.0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextGate {
    Always,
    NotPause,
    NotUiOverlay,
    WheelOnly,
    World3D,
    World3DVehicle,
    World3DUnarmed,
    World3DAiming,
    World3DWeaponCycle,
    WheelNoQuickItem,
    /// Strictly Pause Menu or Big Map (e.g., Map POI/Zoom `517..526`/`422`, Pause Photo Mode `413`).
    PauseOrMap,
    /// Pause, Big Map, Settings, or Shop/Cursor UI (`565/566/571..573`); never fires in World3D aim.
    CursorOrOverlay,
    /// Pause, Map, interactive Phone, Weapon Wheel, Cursor/Shop UI, or non-pause 3D in-game menu
    /// (e.g., bed sleep `427`, phone reminders `427`, wheel heal/tabs, wardrobe/shop options/tabs).
    MenuAny,
    /// Same as `MenuAny`, except suppressed while Weapon Wheel is open so held `TAB`/`Wheel`/`E`
    /// Social-Club/Select/Scroll actions do not collide with Weapon Wheel controls (`74`/`775..777`).
    MenuNoWheel,
    /// Pause, Map, Cursor/Shop UI, or non-pause 3D menu with free-roam locomotion suppressed (for
    /// `WASD` menu stick/left-axis `439..442`/`451`/`452` so walking with phone or wheel stays clean).
    MenuExclusive,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct EvalCtx {
    pub pause_open: bool,
    pub map_open: bool,
    pub phone_open: bool,
    pub wheel_open: bool,
    pub cursor_ui_active: bool,
    pub in_3d_menu_ctx: bool,
    pub in_3d_menu_exclusive: bool,
    pub mouse_analog_ok: bool,
    pub in_vehicle: bool,
    pub aiming_rmb: bool,
    pub has_ranged_weapon_obj: bool,
    /// True iff RAGE's `51 INPUT_ATTACK` (firearm shoot) is disabled in the active context
    /// (e.g. armed pin-down / grapple / interrogation where the ped holds a pistol while RAGE
    /// disables shooting and enables `308..=312` melee/pressure prompts on LMB).
    pub firearm_attack_51_disabled: bool,
    pub wheel_776_enabled: bool,
}

/// Pure classification of non-pause 3D menu / inspection contexts from RAGE's live state:
/// - `menu_any`: allows `MenuAny` / `MenuNoWheel` actions (`X/Y` `398/399/427/428/385/386`,
///   tabs `Q/E`, page up/down, scroll, arrows) while preserving `WASD` locomotion / pan.
/// - `menu_exclusive`: also allows `MenuExclusive` (`WASD` menu stick `439..442`, `451..452`)
///   when RAGE has disabled normal locomotion & combat or enabled menu-exclusive actions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Menu3dCtx {
    pub menu_any: bool,
    pub menu_exclusive: bool,
}

/// Pure generic detector for non-pause 3D in-game menus & item inspection states based strictly on
/// RAGE's live engine state and enabled-action set:
/// 1. Skippable cutscenes (`cutscene_active`) return empty (`false/false`).
/// 2. Explicit menu-exclusive actions (`447..452`, `455`, `670..671`) -> `{menu_any: true, menu_exclusive: true}`.
/// 3. Non-vehicle, non-aiming, all locomotion+combat disabled (`!locomotion && !combat_or_jump`)
///    with core menu actions (`425..428`, `396..399`, `433..434`) enabled -> `{menu_any: true, menu_exclusive: true}`.
/// 4. Native handheld item inspection (`CTaskItemInteraction` `0x162` + `IsInspectingItem` `0x009cca30`,
///    or Inspect Text UI `0xc2da7498`), OR fixed-camera non-combat 3D inspection where stick pan
///    (`65/66`) stays active while jump/aim/attack (`49/51/52`) are disabled ->
///    `{menu_any: true, menu_exclusive: false}` so `[X] 翻转` / `[Y] 显示文字` / page controls work
///    even while 3D camera look and stick pan remain active (`reason=3d_active`).
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn eval_3d_menu_ctx_detail(
    cutscene_active: bool,
    in_vehicle: bool,
    aiming_rmb: bool,
    locomotion_active: bool,
    combat_or_jump_active: bool,
    cam_fixed: bool,
    inspect_active: bool,
    menu_core_enabled: bool,
    menu_exclusive_enabled: bool,
) -> Menu3dCtx {
    if cutscene_active {
        return Menu3dCtx::default();
    }
    if menu_exclusive_enabled {
        return Menu3dCtx {
            menu_any: true,
            menu_exclusive: true,
        };
    }
    let gameplay_active = locomotion_active || combat_or_jump_active;
    if !in_vehicle && !aiming_rmb && !gameplay_active && menu_core_enabled {
        return Menu3dCtx {
            menu_any: true,
            menu_exclusive: true,
        };
    }
    if inspect_active
        || (!in_vehicle
            && !aiming_rmb
            && !combat_or_jump_active
            && cam_fixed
            && menu_core_enabled)
    {
        return Menu3dCtx {
            menu_any: true,
            menu_exclusive: false,
        };
    }
    Menu3dCtx::default()
}

/// Pure legacy convenience wrapper over `eval_3d_menu_ctx_detail` when locomotion and combat are
/// combined into a single `gameplay_active` bit without handheld inspection.
#[allow(dead_code)]
#[inline]
pub fn eval_in_3d_menu_ctx(
    cutscene_active: bool,
    in_vehicle: bool,
    aiming_rmb: bool,
    gameplay_active: bool,
    menu_core_enabled: bool,
    menu_exclusive_enabled: bool,
) -> bool {
    eval_3d_menu_ctx_detail(
        cutscene_active,
        in_vehicle,
        aiming_rmb,
        gameplay_active,
        gameplay_active,
        false,
        false,
        menu_core_enabled,
        menu_exclusive_enabled,
    )
    .menu_any
}

impl EvalCtx {
    #[inline]
    pub fn allows(&self, gate: ContextGate) -> bool {
        let ui_overlay = self.pause_open || self.map_open;
        // Phone UI / incoming-call banner must NEVER block World3D / Vehicle driving / walking:
        // RAGE's own `ActionMapper` (`M[82]`) disables only genuinely conflicting actions while
        // keeping WASD driving, walking, exit, and camera look active.
        let blocking_ui = ui_overlay;
        let non_wheel_menu = ui_overlay || self.phone_open || self.cursor_ui_active || self.in_3d_menu_ctx;
        match gate {
            ContextGate::Always => true,
            ContextGate::NotPause => !blocking_ui,
            ContextGate::NotUiOverlay => !blocking_ui,
            ContextGate::WheelOnly => self.wheel_open && !blocking_ui,
            ContextGate::World3D => !blocking_ui && !self.wheel_open,
            ContextGate::World3DVehicle => !blocking_ui && !self.wheel_open && self.in_vehicle,
            ContextGate::World3DUnarmed => {
                !blocking_ui
                    && !self.wheel_open
                    && (!self.has_ranged_weapon_obj || self.firearm_attack_51_disabled)
            }
            ContextGate::World3DAiming => !blocking_ui && !self.wheel_open && self.aiming_rmb,
            ContextGate::World3DWeaponCycle => !blocking_ui && !self.wheel_open && !self.aiming_rmb,
            ContextGate::WheelNoQuickItem => self.wheel_open && !blocking_ui && !self.wheel_776_enabled,
            ContextGate::PauseOrMap => ui_overlay,
            ContextGate::CursorOrOverlay => ui_overlay || self.cursor_ui_active,
            ContextGate::MenuAny => non_wheel_menu || self.wheel_open,
            ContextGate::MenuNoWheel => non_wheel_menu && !self.wheel_open,
            ContextGate::MenuExclusive => {
                ui_overlay
                    || self.cursor_ui_active
                    || (self.in_3d_menu_exclusive && !self.wheel_open)
            }
        }
    }
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GDispatch {
    None,
    WheelDrop784,
    ContextSecondary(bool, bool),
    Detonate91,
    DropWeapon106,
    QuickThrow109,
}

/// Snapshot of active 3D `Esc`/B-button action context taken when `Esc` or `Backspace` is pressed.
/// Any transition in this signature while the key remains held immediately latches `require_release`
/// so a single hold (e.g. safehouse Hold-ESC to turn off TV) can NEVER bleed into a newly exposed
/// prompt (e.g. Hold-ESC to Rest).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EscContextSig {
    pub en_650: bool,
    pub en_460: bool,
    pub en_704: bool,
    pub en_ui_cancel: bool,
    pub en_unnamed_b_mask: u32,
    pub cam_fixed: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct EscDispatchInputs {
    pub esc_down: bool,
    pub bksp_down: bool,
    pub blocking_ui: bool,
    pub cursor_ui: bool,
    pub pause_uses_esc: bool,
    pub ctx: EscContextSig,
    pub now_ms: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EscDispatchOutput {
    pub emit_pause_394: bool,
    pub emit_ui_cancel: bool,
    pub emit_quit_460: bool,
    pub emit_minigame_quit_650: bool,
    pub emit_script_b_704: bool,
    pub emit_unnamed_b_mask: u32,
}

/// Pure, unit-testable state machine for shared-key disambiguation:
/// 1. `F` enter/exit vehicle transition edge guard.
/// 2. `G` tap/hold disambiguation (`>= 350ms` drop weapon vs short tap quick throw / context).
/// 3. `H` vehicle headlight tap vs convertible roof hold (`>= 350ms`).
/// 4. `Esc` / `Backspace` priority, `460` 1000ms native hold gate, and context-transition
///    release-required latch so safehouse TV quit and Rest never collide or chain on one hold,
///    while short-tap `Esc` opens Pause Menu (`394`) and closes Settings/Map/Pause cleanly.
#[derive(Clone, Debug, Default)]
pub struct SharedKeyLogic {
    pub prev_in_vehicle: bool,
    pub f_require_release: bool,
    pub g_held_start_ms: Option<u32>,
    pub g_long_fired: bool,
    pub h_held_start_ms: Option<u32>,
    pub h_long_fired: bool,
    pub esc_held_start_ms: Option<u32>,
    pub esc_long_fired: bool,
    pub esc_require_release: bool,
    pub esc_tap_pause_ticks: u8,
    pub esc_b_start_ms: Option<u32>,
    pub esc_b_started_by_esc: bool,
    pub esc_b_require_release: bool,
    pub esc_b_locked_ctx: Option<EscContextSig>,
    pub esc_460_pulse_ticks: u8,
}

/// Pure pause-overlay fallback guard: fixed-camera interactive scenes (TV, photo inspection,
/// apartment containers), interactive cutscenes / scripted scenes (`scene_active`), and screen
/// fadeouts (`faded_out`) halt `camOrbitOrientationComponent::Update` (`cam_idle_ticks >= 3`)
/// without opening Pause Menu. Requiring BOTH `game_clock_paused` AND `!other_non_pause_state`
/// (which includes Map/Phone/Wheel/Cutscene/ScriptedScene/FadeOut/SysUI) prevents falsely
/// classifying cutscenes or fixed-camera scenes as Pause Menu and locking out `World3D` keys.
#[inline]
pub fn eval_in_game_pause_open(
    ped_present: bool,
    cur_cam_epoch: u64,
    cam_idle_ticks: u32,
    game_clock_paused: bool,
    look_ctx_active: bool,
    other_non_pause_state: bool,
) -> bool {
    ped_present
        && cur_cam_epoch > 0
        && cam_idle_ticks >= 3
        && game_clock_paused
        && look_ctx_active
        && !other_non_pause_state
}

/// Pure combiner for final `pause_open`: true iff RAGE's real Pause/Settings UI component is open,
/// the native PC KBM settings page is open, or the conservative in-game pause fallback fired.
/// Interactive cutscenes / scripted scenes never set `raw_pause_ui_open` and suppress
/// `in_game_fallback`, while pressing `Esc` to open Pause Menu mid-cutscene sets
/// `raw_pause_ui_open = true` immediately on frame 0.
#[inline]
pub fn eval_pause_open(
    raw_pause_ui_open: bool,
    settings_open: bool,
    in_game_fallback: bool,
) -> bool {
    raw_pause_ui_open || settings_open || in_game_fallback
}

impl SharedKeyLogic {
    pub fn reset_on_focus_lost(&mut self) {
        self.f_require_release = false;
        self.g_held_start_ms = None;
        self.g_long_fired = false;
        self.h_held_start_ms = None;
        self.h_long_fired = false;
        self.esc_held_start_ms = None;
        self.esc_long_fired = false;
        self.esc_require_release = false;
        self.esc_tap_pause_ticks = 0;
        self.esc_b_start_ms = None;
        self.esc_b_started_by_esc = false;
        self.esc_b_require_release = false;
        self.esc_b_locked_ctx = None;
        self.esc_460_pulse_ticks = 0;
    }

    pub fn eval_f_enter_exit(&mut self, f_down: bool, in_vehicle: bool) -> (bool, bool) {
        if in_vehicle != self.prev_in_vehicle {
            self.prev_in_vehicle = in_vehicle;
            if f_down {
                self.f_require_release = true;
            }
        }
        if !f_down {
            self.f_require_release = false;
            return (false, false);
        }
        if self.f_require_release {
            return (false, false);
        }
        (!in_vehicle, in_vehicle)
    }

    /// Returns `(emit_headlight_168, emit_roof_191)` for `H` while inside a vehicle.
    pub fn eval_h_headlight_roof(&mut self, h_down: bool, now_ms: u32) -> (bool, bool) {
        if h_down {
            let start = *self.h_held_start_ms.get_or_insert(now_ms);
            if now_ms.wrapping_sub(start) >= H_HOLD_THRESHOLD_MS {
                self.h_long_fired = true;
                return (false, true);
            }
            return (false, false);
        }
        let was_held = self.h_held_start_ms.take().is_some();
        let was_long = std::mem::replace(&mut self.h_long_fired, false);
        if was_held && !was_long {
            (true, false)
        } else {
            (false, false)
        }
    }

    /// Returns `true` on the short-tap release pulse (`< ESC_HOLD_THRESHOLD_MS`) that should emit
    /// `394 INPUT_FRONTEND_PAUSE`. Holding `Esc` `>= 250ms` (e.g. TV / minigame Hold-to-Quit `460`)
    /// never emits `394`; releasing `Esc` right after closing a blocking UI (Pause/Map/Phone/Modal)
    /// also never re-opens Pause Menu.
    #[allow(dead_code)]
    pub fn eval_esc_pause_vs_quit(
        &mut self,
        esc_down: bool,
        blocking_ui: bool,
        now_ms: u32,
    ) -> bool {
        if blocking_ui {
            self.esc_tap_pause_ticks = 0;
            self.esc_held_start_ms = None;
            self.esc_long_fired = false;
            if esc_down {
                self.esc_require_release = true;
            }
            return false;
        }
        if self.esc_require_release {
            if !esc_down {
                self.esc_require_release = false;
            }
            return false;
        }
        if esc_down {
            self.esc_tap_pause_ticks = 0;
            let start = *self.esc_held_start_ms.get_or_insert(now_ms);
            if now_ms.wrapping_sub(start) >= ESC_HOLD_THRESHOLD_MS {
                self.esc_long_fired = true;
            }
            return false;
        }
        let was_held = self.esc_held_start_ms.take().is_some();
        let was_long = std::mem::replace(&mut self.esc_long_fired, false);
        if was_held && !was_long {
            self.esc_tap_pause_ticks = ESC_TAP_PAUSE_TICKS;
        }
        if self.esc_tap_pause_ticks > 0 {
            self.esc_tap_pause_ticks -= 1;
            true
        } else {
            false
        }
    }

    /// Unified `Esc` / `Backspace` arbiter for UI cancel, 3D Pause tap (`394`), active TV/minigame
    /// quit (`650`/`704`), `460 INPUT_QUIT` (`1000ms` native hold modifier `0xff7a7cb6`), and
    /// `UNNAMED_B` contextual prompts, with strict context-transition release-required latching.
    pub fn eval_esc_dispatch(&mut self, inp: EscDispatchInputs) -> EscDispatchOutput {
        let mut out = EscDispatchOutput::default();
        let b_down = inp.esc_down || inp.bksp_down;

        if inp.blocking_ui || inp.cursor_ui {
            self.esc_tap_pause_ticks = 0;
            self.esc_held_start_ms = None;
            self.esc_long_fired = false;
            self.esc_b_start_ms = None;
            self.esc_b_locked_ctx = None;
            self.esc_460_pulse_ticks = 0;
            if inp.esc_down {
                self.esc_require_release = true;
            }
            if b_down {
                self.esc_b_require_release = true;
                out.emit_ui_cancel = true;
            } else {
                self.esc_require_release = false;
                self.esc_b_require_release = false;
            }
            return out;
        }

        // 1. Evaluate 3D B / Quit / Minigame-Quit hold with context-transition latch
        if !b_down {
            self.esc_b_require_release = false;
            self.esc_b_start_ms = None;
            self.esc_b_started_by_esc = false;
            self.esc_b_locked_ctx = None;
            self.esc_460_pulse_ticks = 0;
        } else if self.esc_b_require_release {
            if self.esc_460_pulse_ticks > 0 {
                self.esc_460_pulse_ticks -= 1;
                out.emit_quit_460 = true;
            }
        } else {
            let start_ms = *self.esc_b_start_ms.get_or_insert_with(|| {
                self.esc_b_started_by_esc = inp.esc_down && !inp.bksp_down;
                self.esc_b_locked_ctx = Some(inp.ctx);
                inp.now_ms
            });
            let start_sig = self.esc_b_locked_ctx.unwrap_or(inp.ctx);
            if inp.ctx != start_sig {
                // Active context / enabled prompt set transitioned mid-hold (e.g. TV turned off
                // and couch/bed Rest prompt appeared): latch until physically released!
                self.esc_b_require_release = true;
                self.esc_require_release = true;
                self.esc_long_fired = true;
                self.esc_tap_pause_ticks = 0;
            } else {
                let elapsed = inp.now_ms.wrapping_sub(start_ms);
                // When pressed via `Esc` in free-roam 3D, delay generic B-action onset by 120ms so
                // a quick `< 120ms` Pause Menu tap never emits stray 3D B pulses. Dedicated fixed-cam
                // scenes (TV/inspect), dedicated minigames (`650` without `460`), and `Backspace`
                // respond immediately at `t = 0ms`.
                let b_active = !self.esc_b_started_by_esc
                    || start_sig.cam_fixed
                    || (start_sig.en_650 && !start_sig.en_460)
                    || elapsed >= ESC_B_HOLD_START_MS;

                if b_active {
                    // Pure `Backspace` (never opens Pause `394`) also drives `426`/`397`/`387`
                    // whenever any non-pause in-game menu/submenu enables `426` or `397`.
                    if !self.esc_b_started_by_esc && start_sig.en_ui_cancel {
                        out.emit_ui_cancel = true;
                    }
                    if start_sig.en_650 {
                        out.emit_minigame_quit_650 = true;
                        if start_sig.en_704 {
                            out.emit_script_b_704 = true;
                        }
                        if !start_sig.cam_fixed {
                            out.emit_unnamed_b_mask = start_sig.en_unnamed_b_mask;
                        }
                    } else if start_sig.en_704 {
                        out.emit_script_b_704 = true;
                        if !start_sig.cam_fixed {
                            out.emit_unnamed_b_mask = start_sig.en_unnamed_b_mask;
                        }
                    } else if start_sig.en_unnamed_b_mask != 0 {
                        out.emit_unnamed_b_mask = start_sig.en_unnamed_b_mask;
                    }

                    // Honor `460 INPUT_QUIT`'s native `1000ms` hold modifier (`0xff7a7cb6`) so it
                    // never fires prematurely on frame 1 ahead of shorter Hold-B prompts, and latch
                    // release-required once pulsed so it never chains into a second action.
                    if start_sig.en_460 && elapsed >= QUIT_460_HOLD_MS {
                        out.emit_quit_460 = true;
                        self.esc_460_pulse_ticks = 1;
                        self.esc_b_require_release = true;
                        self.esc_require_release = true;
                        self.esc_long_fired = true;
                        self.esc_tap_pause_ticks = 0;
                    }
                }
            }
        }

        // 2. Evaluate short-tap `Esc` -> `394 INPUT_FRONTEND_PAUSE` (never fires after hold or latch)
        if inp.pause_uses_esc {
            if self.esc_require_release {
                if !inp.esc_down {
                    self.esc_require_release = false;
                }
                self.esc_held_start_ms = None;
                self.esc_long_fired = false;
            } else if inp.esc_down {
                self.esc_tap_pause_ticks = 0;
                let start = *self.esc_held_start_ms.get_or_insert(inp.now_ms);
                if inp.now_ms.wrapping_sub(start) >= ESC_HOLD_THRESHOLD_MS {
                    self.esc_long_fired = true;
                }
            } else {
                let was_held = self.esc_held_start_ms.take().is_some();
                let was_long = std::mem::replace(&mut self.esc_long_fired, false);
                if was_held && !was_long {
                    self.esc_tap_pause_ticks = ESC_TAP_PAUSE_TICKS;
                }
                if self.esc_tap_pause_ticks > 0 {
                    self.esc_tap_pause_ticks -= 1;
                    out.emit_pause_394 = true;
                }
            }
        }

        out
    }

    #[allow(dead_code, clippy::too_many_arguments)]
    pub fn eval_g_priority(
        &mut self,
        g_down: bool,
        now_ms: u32,
        wheel_784_en: bool,
        ctx_102_en: bool,
        ctx_832_en: bool,
        detonate_91_en: bool,
        drop_106_en: bool,
        quick_throw_109_en: bool,
    ) -> GDispatch {
        if wheel_784_en {
            if !g_down {
                self.g_held_start_ms = None;
                self.g_long_fired = false;
            }
            return if g_down {
                GDispatch::WheelDrop784
            } else {
                GDispatch::None
            };
        }
        if ctx_102_en || ctx_832_en {
            if !g_down {
                self.g_held_start_ms = None;
                self.g_long_fired = false;
            }
            return if g_down {
                GDispatch::ContextSecondary(ctx_102_en, ctx_832_en)
            } else {
                GDispatch::None
            };
        }
        if detonate_91_en {
            if !g_down {
                self.g_held_start_ms = None;
                self.g_long_fired = false;
            }
            return if g_down {
                GDispatch::Detonate91
            } else {
                GDispatch::None
            };
        }
        if drop_106_en && quick_throw_109_en {
            if g_down {
                let start = *self.g_held_start_ms.get_or_insert(now_ms);
                if now_ms.wrapping_sub(start) >= G_HOLD_THRESHOLD_MS {
                    self.g_long_fired = true;
                    return GDispatch::DropWeapon106;
                }
                return GDispatch::None;
            }
            let was_held = self.g_held_start_ms.take().is_some();
            let was_long = std::mem::replace(&mut self.g_long_fired, false);
            return if was_held && !was_long {
                GDispatch::QuickThrow109
            } else {
                GDispatch::None
            };
        }
        self.g_held_start_ms = None;
        self.g_long_fired = false;
        if drop_106_en && g_down {
            GDispatch::DropWeapon106
        } else if quick_throw_109_en && g_down {
            GDispatch::QuickThrow109
        } else {
            GDispatch::None
        }
    }
}

static SHARED_KEY_LOGIC: OnceLock<Mutex<SharedKeyLogic>> = OnceLock::new();
fn shared_key_logic() -> &'static Mutex<SharedKeyLogic> {
    SHARED_KEY_LOGIC.get_or_init(|| Mutex::new(SharedKeyLogic::default()))
}

static VEH_RAMP: OnceLock<Mutex<(VehicleKeyboardRamp, i64)>> = OnceLock::new();
fn veh_ramp() -> &'static Mutex<(VehicleKeyboardRamp, i64)> {
    VEH_RAMP.get_or_init(|| Mutex::new((VehicleKeyboardRamp::default(), 0)))
}

#[derive(Clone, Debug, Default)]
pub struct WheelRadialSelector {
    pub active: bool,
    pub x: f32,
    pub y: f32,
}

impl WheelRadialSelector {
    pub const MOUSE_COUNTS_PER_UNIT: f32 = 80.0;
    pub const DEADZONE: f32 = 0.05;

    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &mut self,
        wheel_open: bool,
        dx: i64,
        dy: i64,
        arrow_left: bool,
        arrow_right: bool,
        arrow_up: bool,
        arrow_down: bool,
    ) -> Option<(f32, f32, &'static str)> {
        if !wheel_open {
            self.active = false;
            self.x = 0.0;
            self.y = 0.0;
            return None;
        }
        if !self.active {
            self.active = true;
            self.x = 0.0;
            self.y = 0.0;
        }
        let ax = (i32::from(arrow_right) - i32::from(arrow_left)) as f32;
        let ay = (i32::from(arrow_down) - i32::from(arrow_up)) as f32;
        let mut src = "mouse";
        if ax != 0.0 || ay != 0.0 {
            let len = (ax * ax + ay * ay).sqrt();
            self.x = ax / len;
            self.y = ay / len;
            src = "keyboard";
        } else if dx != 0 || dy != 0 {
            self.x += (dx as f32) / Self::MOUSE_COUNTS_PER_UNIT;
            self.y += (dy as f32) / Self::MOUSE_COUNTS_PER_UNIT;
            let len = (self.x * self.x + self.y * self.y).sqrt();
            if len > 1.0 {
                self.x /= len;
                self.y /= len;
            }
        }
        let mag2 = self.x * self.x + self.y * self.y;
        if mag2 >= Self::DEADZONE * Self::DEADZONE {
            Some((self.x, self.y, src))
        } else {
            None
        }
    }
}

static WHEEL_RADIAL: OnceLock<Mutex<WheelRadialSelector>> = OnceLock::new();
fn wheel_radial() -> &'static Mutex<WheelRadialSelector> {
    WHEEL_RADIAL.get_or_init(|| Mutex::new(WheelRadialSelector::default()))
}

// ============================================================================
// Unified Lockpick & Car Hotwire Hold-to-Rise / Release-to-Fall Gauge
// ============================================================================

// ============================================================================
// Native Vehicle Hold-R Lockpick State Machines:
// - Exterior Vehicle Break-In: Slim Jim (`type 1 / 2`) & Key Cloner (`type 3`)
// - Interior Car Hotwire: `CTaskHotwireVehicle` (`type 5 / 6`)
// Non-Vehicle World Door / Safe Lockpick (`type 7 / 9`) stays untouched on
// `SingleStickLockpickController` (Mouse 2D / keyboard directional).
// ============================================================================

/// `Lockpick + 0x78` type IDs spawned by Exterior Vehicle Break-In tasks ONLY:
/// - `1` / `2`: Traditional Vehicle Door Slim Jim (`0x036f43e0` / `0x04303bc0`)
/// - `3`: Keyless / Keycard Vehicle Key Cloner (`0x036f5ee0` / `CTaskCloneVehicleKey 0x046b5220`)
/// Strictly disjoint from Interior Car Hotwire (`5/6`) and non-vehicle world door/safe (`7/9`).
pub const LOCKPICK_TYPE_VEH_SLIM_JIM: u32 = 1;
pub const LOCKPICK_TYPE_VEH_SLIM_JIM_SIMPLE: u32 = 2;
pub const LOCKPICK_TYPE_VEH_KEY_CLONER: u32 = 3;
/// `Lockpick + 0x78` type IDs spawned exclusively by `CTaskHotwireVehicle` (`0x020c4187` -> `0x036f4b00`):
/// `5` = normal dual-stick hotwire, `6` = accessibility single-stick hotwire.
pub const LOCKPICK_TYPE_CAR_HOTWIRE_DUAL: u32 = 5;
pub const LOCKPICK_TYPE_CAR_HOTWIRE_SIMPLE: u32 = 6;
/// Continuous `R` hold duration (seconds) required to complete Exterior Vehicle Lockpick / Key Cloner (`2000 ms`).
pub const VEH_LOCKPICK_HOLD_DURATION_SEC: f32 = 2.00;
/// Continuous `R` hold duration (seconds) required to complete Interior Car Hotwire ignition (`1800 ms`).
pub const HOTWIRE_HOLD_DURATION_SEC: f32 = 1.80;
/// Progress decay rate (`1/s`) when `R` is released early (matches RAGE `0x0615d484 = 2.5f`).
pub const HOTWIRE_DECAY_PER_SEC: f32 = 2.50;
/// RAGE action ID passed into native `0x02271f20(action_id)` Hold-Button circular HUD ring
/// (resolves via single-source-of-truth `pc_kbm_icons` to `PC_ICON_KEY_R` = `[R]`).
pub const HOTWIRE_HUD_ACTION_ID: u32 = 351;

#[inline]
pub fn is_veh_breakin_lockpick_type(ltype: u32) -> bool {
    matches!(
        ltype,
        LOCKPICK_TYPE_VEH_SLIM_JIM
            | LOCKPICK_TYPE_VEH_SLIM_JIM_SIMPLE
            | LOCKPICK_TYPE_VEH_KEY_CLONER
    )
}

#[inline]
pub fn is_car_hotwire_type(ltype: u32) -> bool {
    matches!(
        ltype,
        LOCKPICK_TYPE_CAR_HOTWIRE_DUAL | LOCKPICK_TYPE_CAR_HOTWIRE_SIMPLE
    )
}

/// Returns `true` iff `ltype` uses native Hold-`R` in PC KBM mode (vehicles ONLY: exterior
/// Slim Jim `1/2`, Key Cloner `3`, and interior Car Hotwire `5/6`). Non-vehicle world door/safe
/// lockpicks (`7/9`) return `false` and stay on `SingleStickLockpickController`.
#[inline]
pub fn is_hold_r_lockpick_type(ltype: u32) -> bool {
    is_veh_breakin_lockpick_type(ltype) || is_car_hotwire_type(ltype)
}

/// Pure device-arbitration predicate for Car Hotwire: returns `true` when Xbox Gamepad must
/// own the hotwire state machine (100% untouched original RAGE dual-stick logic & HUD).
#[inline]
pub fn hotwire_should_use_gamepad(device: ActiveInputDevice, pad_mag1: f32, pad_mag2: f32) -> bool {
    device == ActiveInputDevice::Gamepad || pad_mag1 > 0.05 || pad_mag2 > 0.05
}

/// Pure KBM Hold-`R` input predicate for Car Hotwire: strictly accepts keyboard `R` (without `Alt`
/// and while no blocking UI/focus-loss/Partner Menu is active). Legacy `LMB` / `Space` / `Enter` are NOT read.
#[inline]
pub fn hotwire_eval_kbm_hold_r(keys: &[bool], ui_blocked: bool) -> bool {
    if ui_blocked || keys.len() <= KEY_RALT as usize || is_partner_menu_active() {
        return false;
    }
    let alt = keys[KEY_LALT as usize] || keys[KEY_RALT as usize];
    !alt && keys[b'R' as usize]
}

// ============================================================================
// Left-Alt Character Switch & Partner Menu Controller (`ctx[480]`/`ctx[306]`/`ctx[8]`)
// ============================================================================

/// Deadzone (in Raw Input horizontal counts) before mouse movement arms a protagonist switch.
pub const PARTNER_MOUSE_DEADZONE_COUNTS: i64 = 36;
/// Clamp for accumulated horizontal mouse counts so sliding back toward self cancels responsively.
pub const PARTNER_MOUSE_ACCUM_CLAMP: i64 = 96;
/// Number of gameplay ticks `42` stays held on release while `41`/`706`/`703` pulses cleanly
/// (`ticks 3..2`: both `42` + target; `tick 1`: `42` only so `JustReleased` fires while `42` is active).
const PARTNER_CONFIRM_HOLD42_TICKS: u8 = 3;

pub const PM_KEY_E: u8 = 1 << 0;
pub const PM_KEY_Q: u8 = 1 << 1;
pub const PM_KEY_R: u8 = 1 << 2;
pub const PM_KEY_F: u8 = 1 << 3;
pub const PM_KEY_LMB: u8 = 1 << 4;
pub const PM_KEY_ALL: u8 = PM_KEY_E | PM_KEY_Q | PM_KEY_R | PM_KEY_F | PM_KEY_LMB;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtagonistSlot {
    /// Left side of the character switch UI (`player_jason`, `0x072b_3ff4`).
    Jason,
    /// Right side of the character switch UI (`player_lucia`, `0xd058_819f`).
    Lucia,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchConfirmTarget {
    /// Standard `41 INPUT_SWITCH_CHARACTER` (`ctx[480]` / `ctx[306]` / `ctx[8]`).
    Switch41,
    /// Scripted `706 INPUT_SCRIPT_RB` switch fallback when `!en_41 && en_706`.
    Switch706,
    /// Scene 6 partner-in-danger emergency switch (`703 INPUT_SCRIPT_RLEFT`, merged into mouse channel).
    Emergency703,
}

impl SwitchConfirmTarget {
    #[inline]
    pub fn action_id_and_name(self) -> (u32, &'static str) {
        match self {
            Self::Switch41 => (41, "INPUT_SWITCH_CHARACTER"),
            Self::Switch706 => (706, "INPUT_SCRIPT_RB"),
            Self::Emergency703 => (703, "INPUT_SCRIPT_RLEFT"),
        }
    }
}

/// Pure lock-free query for `pc_kbm_icons.rs` and hotwire conflict gating.
#[inline]
pub fn is_partner_menu_active() -> bool {
    PARTNER_MENU_ACTIVE.load(Ordering::Acquire)
}

/// Pure lock-free query for `pc_kbm_icons.rs` (`703` -> mouse icon in Scene 6 emergency switch).
#[inline]
pub fn is_partner_emergency_switch_703() -> bool {
    PARTNER_EMERGENCY_SWITCH_703.load(Ordering::Acquire)
}

/// Pure classifier for Scene 6 partner-in-danger emergency switch (`703 INPUT_SCRIPT_RLEFT`).
/// Triggers ONLY when `42` and `703` are enabled AND either:
/// - `41` (`INPUT_SWITCH_CHARACTER`) is disabled (`!en_41`), OR
/// - no visible prompt is registered on `41` while a visible prompt on `703` is a switch prompt.
/// Guarantees normal `Q`-slot partner commands (Wait In Vehicle / Speed Up / Follow Me / Check In /
/// Hand Over Item) are NEVER misclassified as emergency switch.
#[inline]
pub fn detect_emergency_switch_703(
    en_41: bool,
    en_42: bool,
    en_703: bool,
    prompt_41_visible: bool,
    prompt_703_is_switch: bool,
) -> bool {
    if !en_42 || !en_703 {
        return false;
    }
    !en_41 || (!prompt_41_visible && prompt_703_is_switch)
}

/// Returns `true` if a localized `g_PromptManager` label on `703` represents a character-switch
/// emergency prompt rather than a normal Partner Menu X-slot command.
#[inline]
pub fn is_switch_prompt_label(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("switch") || trimmed.contains("切换")
}

/// Single-source-of-truth conflict suppression table for Partner Menu (`ctx[480]` + post-exit key
/// release latch). Only suppresses conflicting world actions whose key bit is set in `suppress_mask`.
#[inline]
pub fn is_suppressed_in_partner_menu(action_id: u32, suppress_mask: u8) -> bool {
    if suppress_mask == 0 {
        return false;
    }
    if (suppress_mask & PM_KEY_F) != 0
        && matches!(action_id, 50 | 150 | 169 | 211 | 537 | 701 | 830 | 831)
    {
        return true;
    }
    if (suppress_mask & PM_KEY_E) != 0
        && matches!(
            action_id,
            706 | 77
                | 101
                | 147
                | 153
                | 533
                | 535
                | 542
                | 108
                | 177
                | 261
                | 236
                | 344
                | 754
                | 757
                | 809
                | 401
                | 408
                | 434
                | 454
        )
    {
        return true;
    }
    if (suppress_mask & PM_KEY_Q) != 0
        && matches!(
            action_id,
            86 | 87
                | 148
                | 532
                | 541
                | 547
                | 208
                | 235
                | 343
                | 705
                | 733
                | 753
                | 755
                | 400
                | 433
                | 453
        )
    {
        return true;
    }
    if (suppress_mask & PM_KEY_R) != 0
        && matches!(
            action_id,
            89 | 164
                | 149
                | 311
                | 324
                | 836
                | 765
                | 667
                | 703
                | 729
                | 732
                | 749
                | 755
                | 413
        )
    {
        return true;
    }
    if (suppress_mask & PM_KEY_LMB) != 0
        && matches!(
            action_id,
            51 | 53
                | 152
                | 708
                | 308
                | 309
                | 310
                | 312
                | 313
                | 317
                | 321
                | 322
                | 323
                | 163
                | 187
                | 296
                | 282
                | 230
                | 232
                | 348
                | 750
                | 517
                | 565
        )
    {
        return true;
    }
    false
}

/// Returns `true` if an `UNNAMED_P_DIGITAL_FALLBACKS` group tag conflicts with a suppressed Partner
/// Menu key bit in `suppress_mask`.
#[inline]
pub fn is_unnamed_group_suppressed_in_partner_menu(tag: &str, suppress_mask: u8) -> bool {
    if suppress_mask == 0 {
        return false;
    }
    match tag {
        "UNNAMED_RB" => (suppress_mask & PM_KEY_E) != 0,
        "UNNAMED_LB" => (suppress_mask & PM_KEY_Q) != 0,
        "UNNAMED_X" => (suppress_mask & PM_KEY_R) != 0,
        "UNNAMED_Y" => (suppress_mask & PM_KEY_F) != 0,
        "UNNAMED_RT" => (suppress_mask & PM_KEY_LMB) != 0,
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PartnerMenuInputs {
    pub trigger_held: bool,
    pub context_aborted: bool,
    pub partner_menu_active: bool,
    pub en_41: bool,
    pub en_42: bool,
    pub en_706: bool,
    pub emergency_switch_703: bool,
    /// True once native `UiHudDataProvider._characterSwitchData` highlight binding is live.
    /// In `story000#r366`, `41` (`0x08eee6`) only toggles `_jasonHighlighted`/`_luciaHighlighted`
    /// while `42` release (`0x30fb27`) reads those exact bools to execute the switch (and `0x258150`
    /// natively clears them). When true, `Switch41` confirms cleanly by releasing `42` with the
    /// target highlight set — NEVER pulsing `41` (which would invert the highlight back to self!).
    pub char_switch_highlight_bound: bool,
    pub current_protagonist: Option<ProtagonistSlot>,
    pub mouse_dx: i64,
    pub key_e: bool,
    pub key_q: bool,
    pub key_r: bool,
    pub key_f: bool,
    pub mouse_lmb: bool,
    pub cancel_key_down: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PortraitHighlightCmd {
    /// Idle / gamepad / post-reset: do not touch vanilla `UiHudDataProvider` fields.
    #[default]
    Inactive,
    /// Highlight Jason (`_jasonHighlighted = true, _luciaHighlighted = false`).
    HighlightJason,
    /// Highlight Lucia (`_jasonHighlighted = false, _luciaHighlighted = true`).
    HighlightLucia,
    /// One-shot clear back to `(_jasonHighlighted = false, _luciaHighlighted = false)`
    /// on back-slide cancel, command/cancel key, overlay abort, focus loss, or switch completion.
    Clear,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PartnerMenuOutputs {
    pub emit_show_42: bool,
    pub emit_switch_pulse: Option<SwitchConfirmTarget>,
    /// True on the release tick when `Switch41` confirms natively via `story000#r366` `0x30fb27`
    /// (target `_jasonHighlighted`/`_luciaHighlighted` committed + `42` released cleanly, zero `41` pulse).
    pub confirm_via_highlight_release: bool,
    pub capture_mouse_select: bool,
    pub selected_protagonist: Option<ProtagonistSlot>,
    pub portrait_highlight: PortraitHighlightCmd,
    pub armed_to_switch: bool,
    pub suppress_world_key_mask: u8,
    pub emit_701_e: bool,
    pub emit_703_q: bool,
    pub emit_702_802_r: bool,
    pub emit_704_f: bool,
    pub emit_705_lmb: bool,
}

#[derive(Clone, Debug, Default)]
pub struct PartnerMenuController {
    prev_trigger_held: bool,
    accum_dx: i64,
    selected: Option<ProtagonistSlot>,
    action_used: bool,
    ever_opened_switch_ctx: bool,
    last_switch_target: Option<SwitchConfirmTarget>,
    last_protagonist: Option<ProtagonistSlot>,
    confirm_ticks: u8,
    confirm_target: Option<SwitchConfirmTarget>,
    confirm_highlight_slot: Option<ProtagonistSlot>,
    highlight_override_active: bool,
    release_latch: u8,
}

impl PartnerMenuController {
    /// Resets session state. Returns `true` if a live portrait highlight override was active
    /// and callers must schedule a `PortraitHighlightCmd::Clear` on the Main Update Thread.
    pub fn reset(&mut self) -> bool {
        let had_highlight = self.highlight_override_active;
        self.prev_trigger_held = false;
        self.accum_dx = 0;
        self.selected = None;
        self.action_used = false;
        self.ever_opened_switch_ctx = false;
        self.last_switch_target = None;
        self.last_protagonist = None;
        self.confirm_ticks = 0;
        self.confirm_target = None;
        self.confirm_highlight_slot = None;
        self.highlight_override_active = false;
        self.release_latch = 0;
        had_highlight
    }

    #[inline]
    fn slot_to_highlight_cmd(slot: ProtagonistSlot) -> PortraitHighlightCmd {
        match slot {
            ProtagonistSlot::Jason => PortraitHighlightCmd::HighlightJason,
            ProtagonistSlot::Lucia => PortraitHighlightCmd::HighlightLucia,
        }
    }

    pub fn step(&mut self, inp: PartnerMenuInputs) -> PartnerMenuOutputs {
        let mut out = PartnerMenuOutputs::default();

        // Update post-exit release latch so releasing Left Alt before E/Q/R/F/LMB never leaks
        // into world actions (Enter/Exit Vehicle, Cover, Reload, Shoot, Horn).
        if !inp.key_e {
            self.release_latch &= !PM_KEY_E;
        }
        if !inp.key_q {
            self.release_latch &= !PM_KEY_Q;
        }
        if !inp.key_r {
            self.release_latch &= !PM_KEY_R;
        }
        if !inp.key_f {
            self.release_latch &= !PM_KEY_F;
        }
        if !inp.mouse_lmb {
            self.release_latch &= !PM_KEY_LMB;
        }
        if inp.partner_menu_active && !inp.context_aborted {
            if inp.key_e {
                self.release_latch |= PM_KEY_E;
            }
            if inp.key_q {
                self.release_latch |= PM_KEY_Q;
            }
            if inp.key_r {
                self.release_latch |= PM_KEY_R;
            }
            if inp.key_f {
                self.release_latch |= PM_KEY_F;
            }
            if inp.mouse_lmb {
                self.release_latch |= PM_KEY_LMB;
            }
            out.suppress_world_key_mask = PM_KEY_ALL;
        } else {
            out.suppress_world_key_mask = self.release_latch;
        }

        // KBM1-M1: UI overlay interruption (Map / Phone / Wheel / Pause) must abort the active
        // session cleanly without treating interruption as a Left-Alt release confirmation pulse,
        // while preserving `release_latch` so still-held partner keys never leak to world actions.
        if inp.context_aborted {
            if self.highlight_override_active {
                out.portrait_highlight = PortraitHighlightCmd::Clear;
                self.highlight_override_active = false;
            }
            self.prev_trigger_held = false;
            self.accum_dx = 0;
            self.selected = None;
            self.action_used = false;
            self.ever_opened_switch_ctx = false;
            self.last_switch_target = None;
            self.last_protagonist = None;
            self.confirm_ticks = 0;
            self.confirm_target = None;
            self.confirm_highlight_slot = None;
            return out;
        }

        // Switch-capable contexts: ctx[480], ctx[306], ctx[8] (all enable 42); minigame ctx[314]
        // enables 41 WITHOUT 42 and is strictly excluded!
        let switch_ctx_open =
            inp.en_42 && (inp.en_41 || inp.partner_menu_active || inp.emergency_switch_703);
        let switch_target_now = if !inp.en_42 {
            None
        } else if inp.emergency_switch_703 {
            Some(SwitchConfirmTarget::Emergency703)
        } else if inp.en_41 {
            Some(SwitchConfirmTarget::Switch41)
        } else if inp.en_706 && inp.partner_menu_active {
            Some(SwitchConfirmTarget::Switch706)
        } else {
            None
        };

        // Ongoing release-confirmation pulse (keeps 42 held 1 tick longer than target pulse so
        // RAGE sees both JustPressed and JustReleased of 41/706/703 while 42 stays active).
        if self.confirm_ticks > 0 && !inp.trigger_held {
            if !inp.en_42 {
                self.confirm_ticks = 0;
                self.confirm_target = None;
                self.confirm_highlight_slot = None;
                if self.highlight_override_active {
                    out.portrait_highlight = PortraitHighlightCmd::Clear;
                    self.highlight_override_active = false;
                }
            } else {
                let rem = self.confirm_ticks;
                self.confirm_ticks -= 1;
                out.emit_show_42 = true;
                if rem >= 2 {
                    out.emit_switch_pulse = self.confirm_target;
                }
                if self.confirm_ticks == 0 {
                    self.confirm_target = None;
                    self.confirm_highlight_slot = None;
                    if self.highlight_override_active {
                        out.portrait_highlight = PortraitHighlightCmd::Clear;
                        self.highlight_override_active = false;
                    }
                } else if let Some(slot) = self.confirm_highlight_slot {
                    out.portrait_highlight = Self::slot_to_highlight_cmd(slot);
                }
            }
        } else {
            if inp.trigger_held && self.confirm_ticks > 0 {
                self.confirm_ticks = 0;
                self.confirm_target = None;
                self.confirm_highlight_slot = None;
            }

            if inp.trigger_held && !self.prev_trigger_held {
                self.accum_dx = 0;
                self.selected = None;
                self.action_used = false;
                self.ever_opened_switch_ctx = switch_ctx_open;
                self.last_switch_target = switch_target_now;
                self.last_protagonist = inp.current_protagonist;
            }

            if inp.trigger_held {
                if inp.current_protagonist.is_some() {
                    self.last_protagonist = inp.current_protagonist;
                }
                if switch_ctx_open {
                    self.ever_opened_switch_ctx = true;
                }
                if switch_target_now.is_some() {
                    self.last_switch_target = switch_target_now;
                }
                let partner_cmd_down = inp.partner_menu_active
                    && (inp.key_e
                        || (inp.key_q && !inp.emergency_switch_703)
                        || inp.key_r
                        || inp.key_f
                        || inp.mouse_lmb);
                if partner_cmd_down || inp.cancel_key_down {
                    self.action_used = true;
                    self.selected = None;
                    self.accum_dx = 0;
                }
                if switch_ctx_open && !self.action_used {
                    out.capture_mouse_select = true;
                    self.accum_dx = self
                        .accum_dx
                        .saturating_add(inp.mouse_dx)
                        .clamp(-PARTNER_MOUSE_ACCUM_CLAMP, PARTNER_MOUSE_ACCUM_CLAMP);
                    if self.accum_dx <= -PARTNER_MOUSE_DEADZONE_COUNTS {
                        self.selected = Some(ProtagonistSlot::Jason);
                    } else if self.accum_dx >= PARTNER_MOUSE_DEADZONE_COUNTS {
                        self.selected = Some(ProtagonistSlot::Lucia);
                    } else if (self.selected == Some(ProtagonistSlot::Lucia) && self.accum_dx <= 0)
                        || (self.selected == Some(ProtagonistSlot::Jason) && self.accum_dx >= 0)
                    {
                        self.selected = None;
                    }
                }
                let cur = inp.current_protagonist.or(self.last_protagonist);
                let is_other = match (self.selected, cur) {
                    (Some(sel), Some(c)) => sel != c,
                    (Some(_), None) => true,
                    _ => false,
                };
                out.selected_protagonist = self.selected;
                if !self.action_used {
                    if let Some(slot) = self.selected {
                        out.portrait_highlight = Self::slot_to_highlight_cmd(slot);
                        self.highlight_override_active = true;
                    } else if self.highlight_override_active {
                        out.portrait_highlight = PortraitHighlightCmd::Clear;
                        self.highlight_override_active = false;
                    }
                } else if self.highlight_override_active {
                    out.portrait_highlight = PortraitHighlightCmd::Clear;
                    self.highlight_override_active = false;
                }
                out.armed_to_switch =
                    !self.action_used && is_other && self.last_switch_target.is_some();
                out.emit_show_42 = inp.en_42;
            } else if self.prev_trigger_held {
                let cur = inp.current_protagonist.or(self.last_protagonist);
                let is_other = match (self.selected, cur) {
                    (Some(sel), Some(c)) => sel != c,
                    (Some(_), None) => true,
                    _ => false,
                };
                let target = switch_target_now.or(self.last_switch_target);
                let mut confirming_switch = false;
                if inp.en_42 && !self.action_used && self.ever_opened_switch_ctx && is_other {
                    if let Some(t) = target {
                        if t == SwitchConfirmTarget::Switch41 && inp.char_switch_highlight_bound {
                            // Native `story000#r366` switch path (`0x30fb27` on `42` release):
                            // Commit target highlight byte before `42` drops and hand ownership back
                            // to RAGE (which executes the switch and resets both highlights in `0x258150`).
                            // Do NOT pulse `41` (`0x08eee6` would invert the highlight back to self!)
                            // and do NOT emit `Clear` before `42` releases.
                            if let Some(slot) = self.selected {
                                out.portrait_highlight = Self::slot_to_highlight_cmd(slot);
                            }
                            out.emit_show_42 = false;
                            out.emit_switch_pulse = None;
                            out.confirm_via_highlight_release = true;
                            self.highlight_override_active = false;
                            self.confirm_highlight_slot = None;
                            confirming_switch = true;
                        } else {
                            self.confirm_target = Some(t);
                            self.confirm_ticks = PARTNER_CONFIRM_HOLD42_TICKS.saturating_sub(1);
                            self.confirm_highlight_slot = self.selected;
                            out.emit_show_42 = true;
                            out.emit_switch_pulse = Some(t);
                            confirming_switch = true;
                            if self.confirm_ticks > 0 {
                                if let Some(slot) = self.selected {
                                    out.portrait_highlight = Self::slot_to_highlight_cmd(slot);
                                    self.highlight_override_active = true;
                                }
                            } else if self.highlight_override_active {
                                out.portrait_highlight = PortraitHighlightCmd::Clear;
                                self.highlight_override_active = false;
                                self.confirm_highlight_slot = None;
                            }
                        }
                    }
                }
                if !confirming_switch && self.highlight_override_active {
                    out.portrait_highlight = PortraitHighlightCmd::Clear;
                    self.highlight_override_active = false;
                    self.confirm_highlight_slot = None;
                }
                self.accum_dx = 0;
                self.selected = None;
                self.action_used = false;
                self.ever_opened_switch_ctx = false;
                self.last_switch_target = None;
                self.last_protagonist = None;
            } else if self.highlight_override_active {
                out.portrait_highlight = PortraitHighlightCmd::Clear;
                self.highlight_override_active = false;
                self.confirm_highlight_slot = None;
            }
        }

        // Scoped ctx[480] Partner Menu slot bindings (works in both Hold and Toggle modes;
        // global 701..705 outside ctx[480] remain 100% untouched).
        if inp.partner_menu_active {
            out.emit_701_e = inp.key_e;
            out.emit_703_q = inp.key_q && !inp.emergency_switch_703;
            out.emit_702_802_r = inp.key_r;
            out.emit_704_f = inp.key_f;
            out.emit_705_lmb = inp.mouse_lmb;
        }

        self.prev_trigger_held = inp.trigger_held;
        out
    }
}

static PARTNER_MENU_CTRL: OnceLock<Mutex<PartnerMenuController>> = OnceLock::new();
fn partner_menu_ctrl() -> &'static Mutex<PartnerMenuController> {
    PARTNER_MENU_CTRL.get_or_init(|| Mutex::new(PartnerMenuController::default()))
}

#[inline]
pub fn protagonist_from_player_model_hash(hash: u32) -> Option<ProtagonistSlot> {
    match hash {
        HASH_PLAYER_JASON => Some(ProtagonistSlot::Jason),
        HASH_PLAYER_LUCIA => Some(ProtagonistSlot::Lucia),
        _ => None,
    }
}

/// Converts `GET_PARTNER_MODEL_HASH` (`EXE 0x045174b0`: `*(base + 0x0a94_b7a8) -> +0x138`) into the
/// currently controlled protagonist (partner Lucia => player Jason; partner Jason => player Lucia).
#[inline]
pub fn protagonist_from_partner_model_hash(partner_hash: u32) -> Option<ProtagonistSlot> {
    match partner_hash {
        HASH_PLAYER_LUCIA => Some(ProtagonistSlot::Jason),
        HASH_PLAYER_JASON => Some(ProtagonistSlot::Lucia),
        _ => None,
    }
}

/// Reads the currently controlled protagonist directly from native RAGE state:
/// 1. Primary (`EXE 0x01d8e3df` + `0x04e59150`): local player `CPed + 0x9c` (`fwModelId`) ->
///    `CBaseModelInfo* + 0x58` -> `*(u32*)` (`0x072b_3ff4` Jason vs `0xd058_819f` Lucia).
/// 2. Fallback (`EXE 0x045009e0 -> 0x045174b0`): `g_PartnerManager + 0x138` (`GET_PARTNER_MODEL_HASH`),
///    inverted because it stores the **partner's** model hash rather than the active player's.
unsafe fn read_current_protagonist(base: usize, ped_ptr: usize) -> Option<ProtagonistSlot> {
    if base == 0 {
        return None;
    }
    if ped_ptr >= 0x10000 {
        let model_id = unsafe { *((ped_ptr + OFFSET_PED_MODEL_ID) as *const u32) };
        if (model_id & 0x3e_0000) == 0x6_0000 {
            let slot = model_id & 0x1_ffff;
            let stride = unsafe { *((base + RVA_MODEL_INDEX_STRIDE) as *const u32) };
            let idx_table = unsafe { *((base + RVA_MODEL_INDEX_TABLE) as *const *const u16) };
            let pool_mgr = unsafe { *((base + RVA_MODEL_INFO_POOL_MGR) as *const usize) };
            if !idx_table.is_null() && pool_mgr >= 0x10000 && stride > 0 {
                let table_idx = slot.wrapping_mul(stride).wrapping_add(0x12) as usize;
                let pool_idx = unsafe { *idx_table.add(table_idx) };
                if pool_idx != 0xffff {
                    let elem_stride = unsafe { *((pool_mgr + 0x128) as *const usize) };
                    let elem_base = unsafe { *((pool_mgr + 0x120) as *const usize) };
                    if elem_base >= 0x10000 && elem_stride > 0 {
                        let model_info = elem_base
                            .wrapping_add((pool_idx as usize).wrapping_mul(elem_stride));
                        let ped_meta =
                            unsafe { *((model_info + OFFSET_MODEL_INFO_PED_META) as *const usize) };
                        if ped_meta >= 0x10000 {
                            let model_hash = unsafe { *(ped_meta as *const u32) };
                            if let Some(slot) = protagonist_from_player_model_hash(model_hash) {
                                return Some(slot);
                            }
                        }
                    }
                }
            }
        }
    }
    let partner_mgr = unsafe { *((base + RVA_PARTNER_MGR_PTR) as *const usize) };
    if partner_mgr < 0x10000 {
        return None;
    }
    let partner_hash = unsafe { *((partner_mgr + OFFSET_PARTNER_MODEL_HASH) as *const u32) };
    protagonist_from_partner_model_hash(partner_hash)
}

/// Inspects visible enabled `g_PromptManager` prompts to distinguish Scene 6 partner-in-danger
/// emergency switch (`703`) from normal `Q`-slot partner commands. Returns
/// `(prompt_41_visible, prompt_703_is_switch)`.
unsafe fn scan_partner_switch_prompts(base: usize) -> (bool, bool) {
    if base == 0 {
        return (false, false);
    }
    let mut items = [PromptSnapshotItem {
        hash_d4: 0,
        idx_d0: 0,
        gen_d2: 0,
        en_10: 0,
        text_len: 0,
        text: [0u8; 64],
    }; 16];
    let mut item_cnt = 0usize;
    let mgr = unsafe { *((base + RVA_PROMPT_MGR_PTR) as *const *mut u8) };
    if !mgr.is_null() {
        let lock_fn: unsafe extern "C" fn(*mut u8) =
            unsafe { std::mem::transmute(base + RVA_PROMPT_MGR_LOCK) };
        let unlock_fn: unsafe extern "C" fn(*mut u8) =
            unsafe { std::mem::transmute(base + RVA_PROMPT_MGR_UNLOCK) };
        let cs_ptr = unsafe { mgr.add(0x58) };
        unsafe { lock_fn(cs_ptr) };
        let maps: [(usize, usize); 2] = [(0x08, 0x10), (0x40, 0x48)];
        for (buckets_off, count_off) in maps {
            if item_cnt >= items.len() {
                break;
            }
            let buckets = unsafe { *(mgr.add(buckets_off) as *const *const *const u8) };
            let nbuckets = (unsafe { *(mgr.add(count_off) as *const u32) }).min(256) as usize;
            if buckets.is_null() || nbuckets == 0 {
                continue;
            }
            for b in 0..nbuckets {
                let mut node = unsafe { *buckets.add(b) };
                let mut chain_guard = 0usize;
                while !node.is_null() && chain_guard < 32 && item_cnt < items.len() {
                    chain_guard += 1;
                    let group = unsafe { *(node.add(0x08) as *const *const u8) };
                    node = unsafe { *(node.add(0x10) as *const *const u8) };
                    if group.is_null() {
                        continue;
                    }
                    let sub_arr = unsafe { *(group.add(0x08) as *const *const u8) };
                    let sub_cnt = unsafe { *(group.add(0x10) as *const u16) } as usize;
                    if sub_arr.is_null() || sub_cnt == 0 || sub_cnt > 64 {
                        continue;
                    }
                    let top = unsafe { sub_arr.add((sub_cnt - 1) * 0x18) };
                    let filter_hash = unsafe { *(top as *const u32) };
                    let prompt_ptrs = unsafe { *(top.add(0x08) as *const *const *const u8) };
                    let prompt_cnt =
                        (unsafe { *(top.add(0x10) as *const u16) } as usize).min(32);
                    if prompt_ptrs.is_null() || prompt_cnt == 0 {
                        continue;
                    }
                    for j in 0..prompt_cnt {
                        if item_cnt >= items.len() {
                            break;
                        }
                        let p = unsafe { *prompt_ptrs.add(j) };
                        if p.is_null() {
                            continue;
                        }
                        if filter_hash != 0
                            && unsafe { *(p.add(0x0c) as *const u32) } != filter_hash
                        {
                            continue;
                        }
                        let vis = unsafe { *p.add(0xdc) };
                        let first_ch = unsafe { *p.add(0x1a) };
                        if vis != 1 || first_ch == 0 {
                            continue;
                        }
                        let en_10 = unsafe { *p.add(0x10) };
                        let mut text = [0u8; 64];
                        let mut tlen = 0usize;
                        while tlen < text.len() {
                            let c = unsafe { *p.add(0x1a + tlen) };
                            if c == 0 {
                                break;
                            }
                            text[tlen] = c;
                            tlen += 1;
                        }
                        items[item_cnt] = PromptSnapshotItem {
                            hash_d4: unsafe { *(p.add(0xd4) as *const u32) },
                            idx_d0: unsafe { *(p.add(0xd0) as *const u16) },
                            gen_d2: unsafe { *p.add(0xd2) },
                            en_10,
                            text_len: tlen as u8,
                            text,
                        };
                        item_cnt += 1;
                    }
                }
            }
        }
        unsafe { unlock_fn(cs_ptr) };
    }
    let mut prompt_41_visible = false;
    let mut prompt_703_is_switch = false;
    for it in &items[..item_cnt] {
        if it.en_10 != 1 {
            continue;
        }
        let resolved_aid = if it.hash_d4 != 0 {
            crate::pc_kbm_icons::lookup_action_id_by_hash(it.hash_d4)
        } else if it.idx_d0 != 0 && it.gen_d2 != 0 {
            unsafe { resolve_action_id_from_handle(base, it.idx_d0, it.gen_d2) }
        } else {
            None
        };
        match resolved_aid {
            Some(41) => prompt_41_visible = true,
            Some(703) => {
                if let Ok(s) = std::str::from_utf8(&it.text[..it.text_len as usize]) {
                    if is_switch_prompt_label(s) {
                        prompt_703_is_switch = true;
                    }
                }
            }
            _ => {}
        }
    }
    (prompt_41_visible, prompt_703_is_switch)
}

/// Pure native Hold-`R` progress step shared by Exterior Vehicle Lockpick (`2.00 s`) and
/// Interior Car Hotwire (`1.80 s`).
/// Returns `(next_progress, completed)`:
/// - While `hold_r` is true, advances linearly at `1.0 / duration_sec`.
/// - While `hold_r` is false, decays back to `0.0` at `HOTWIRE_DECAY_PER_SEC` (`2.50 / s`).
/// - Short taps (`< duration_sec`) never complete and decay cleanly to `0.0` on release.
#[inline]
pub fn step_lockpick_hold_r(
    cur_progress: f32,
    hold_r: bool,
    dt_sec: f32,
    duration_sec: f32,
) -> (f32, bool) {
    let dt = dt_sec.clamp(0.0, 0.05);
    let cur = cur_progress.clamp(0.0, 1.0);
    let dur = duration_sec.max(0.10);
    if hold_r {
        let next = (cur + dt / dur).min(1.0);
        let done = next >= 1.0 - 1e-4;
        (if done { 1.0 } else { next }, done)
    } else {
        ((cur - HOTWIRE_DECAY_PER_SEC * dt).max(0.0), false)
    }
}

/// Pure native Interior Car Hotwire Hold-`R` progress step (`1.80 s` full hold, `2.50 / s` decay).
#[inline]
pub fn step_car_hotwire_hold_r(cur_progress: f32, hold_r: bool, dt_sec: f32) -> (f32, bool) {
    step_lockpick_hold_r(cur_progress, hold_r, dt_sec, HOTWIRE_HOLD_DURATION_SEC)
}

/// Pure native Exterior Vehicle Lockpick / Key Cloner Hold-`R` progress step (`2.00 s` full hold, `2.50 / s` decay).
#[inline]
pub fn step_veh_breakin_hold_r(cur_progress: f32, hold_r: bool, dt_sec: f32) -> (f32, bool) {
    step_lockpick_hold_r(cur_progress, hold_r, dt_sec, VEH_LOCKPICK_HOLD_DURATION_SEC)
}

/// Timestamp (`QPC`) of the latest active KBM Interior Car Hotwire tick (`ltype 5/6`) so
/// `eval_and_commit` suppresses conflicting vehicle `R`-bound actions (`164/765/149/299`)
/// strictly while hotwiring in KBM mode.
static HOTWIRE_KBM_ACTIVE_QPC: AtomicI64 = AtomicI64::new(0);

#[inline]
fn mark_car_hotwire_kbm_active() {
    HOTWIRE_KBM_ACTIVE_QPC.store(query_qpc(), Ordering::Release);
}

#[inline]
fn clear_car_hotwire_kbm_active() {
    HOTWIRE_KBM_ACTIVE_QPC.store(0, Ordering::Release);
}

#[inline]
fn is_car_hotwire_kbm_active() -> bool {
    let last = HOTWIRE_KBM_ACTIVE_QPC.load(Ordering::Acquire);
    if last <= 0 {
        return false;
    }
    let now = query_qpc();
    let elapsed_ms = (((now.saturating_sub(last)) as f64) * 1000.0) / qpc_freq_hz();
    elapsed_ms <= 120.0
}

/// Separate timestamp (`QPC`) of the latest active Exterior Vehicle Lockpick / Key Cloner tick
/// (`ltype 1/2/3`, strictly distinct from Interior Car Hotwire `ltype 5/6` and world doors/safes
/// `ltype 7/9`) used by `eval_and_commit`, `pc_kbm_icons`, and `pc_settings_ui`.
static VEH_BREAKIN_LOCKPICK_KBM_ACTIVE_QPC: AtomicI64 = AtomicI64::new(0);

#[inline]
fn mark_veh_breakin_lockpick_kbm_active() {
    VEH_BREAKIN_LOCKPICK_KBM_ACTIVE_QPC.store(query_qpc(), Ordering::Release);
}

#[inline]
fn clear_veh_breakin_lockpick_kbm_active() {
    VEH_BREAKIN_LOCKPICK_KBM_ACTIVE_QPC.store(0, Ordering::Release);
}

#[inline]
pub fn is_veh_breakin_lockpick_kbm_active() -> bool {
    let last = VEH_BREAKIN_LOCKPICK_KBM_ACTIVE_QPC.load(Ordering::Acquire);
    if last <= 0 {
        return false;
    }
    let now = query_qpc();
    let elapsed_ms = (((now.saturating_sub(last)) as f64) * 1000.0) / qpc_freq_hz();
    elapsed_ms <= 120.0
}

#[derive(Default)]
struct HotwireRuntimeState {
    hud_instance: usize,
    hud_ltype: u32,
    hud_is_kbm: bool,
    last_hold_r: bool,
    diag_ticks: u32,
    legacy_ignored_logged: bool,
    gamepad_logged: bool,
}

impl HotwireRuntimeState {
    fn reset(&mut self) {
        self.hud_instance = 0;
        self.hud_ltype = 0;
        self.hud_is_kbm = false;
        self.last_hold_r = false;
        self.diag_ticks = 0;
        self.legacy_ignored_logged = false;
        self.gamepad_logged = false;
    }
}

static HOTWIRE_RT: OnceLock<Mutex<HotwireRuntimeState>> = OnceLock::new();
fn hotwire_rt() -> &'static Mutex<HotwireRuntimeState> {
    HOTWIRE_RT.get_or_init(|| Mutex::new(HotwireRuntimeState::default()))
}

/// Timestamp (`QPC`) of the latest active KBM single-stick Lockpick / Key Cloner tick so
/// `eval_and_commit` freezes 3D camera look, suppresses conflicting `LMB` melee/kick (`309/310/312`)
/// and `WASD` locomotion while the lockpick ring is active, and drains residual mouse delta on exit.
static SINGLE_LOCKPICK_KBM_ACTIVE_QPC: AtomicI64 = AtomicI64::new(0);
static LOCKPICK_MOUSE_WAS_ACTIVE: AtomicBool = AtomicBool::new(false);

#[inline]
fn mark_single_lockpick_kbm_active() {
    SINGLE_LOCKPICK_KBM_ACTIVE_QPC.store(query_qpc(), Ordering::Release);
}

#[inline]
fn clear_single_lockpick_kbm_active() {
    SINGLE_LOCKPICK_KBM_ACTIVE_QPC.store(0, Ordering::Release);
}

#[inline]
fn is_single_lockpick_kbm_active() -> bool {
    let last = SINGLE_LOCKPICK_KBM_ACTIVE_QPC.load(Ordering::Acquire);
    if last <= 0 {
        return false;
    }
    let now = query_qpc();
    let elapsed_ms = (((now.saturating_sub(last)) as f64) * 1000.0) / qpc_freq_hz();
    elapsed_ms <= 120.0
}

/// Pure suppression predicate for single-stick Lockpick / Key Cloner sessions:
/// - `suppress_locomotion == true` (active `Lockpick::ReadSticks` ring): blocks both `LMB`
///   combat/melee/grapple (`51/53/308..313/317..324`) AND `WASD` locomotion (`65..70/697..698`).
/// - `suppress_locomotion == false` (`840/841` enabled pre-ring): blocks ONLY `LMB`
///   combat/melee/grapple so clicking `LMB` near a vehicle never kicks the car or trips its alarm.
#[inline]
pub fn is_action_suppressed_in_single_lockpick(action_id: u32, suppress_locomotion: bool) -> bool {
    let is_lmb_combat = matches!(
        action_id,
        51 | 53 | 308 | 309 | 310 | 311 | 312 | 313 | 317 | 321 | 322 | 323 | 324
    );
    let is_locomotion = suppress_locomotion && matches!(action_id, 65..=70 | 697 | 698);
    is_lmb_combat || is_locomotion
}

#[inline]
pub fn is_unnamed_group_suppressed_in_single_lockpick(tag: &str) -> bool {
    tag == "UNNAMED_RT"
}

/// Pure, unit-testable directional 2D stick controller for non-hotwire single-stick Lockpick /
/// Key Cloner (`!is_car_hotwire_type(ltype)` and `*(this + 0x7c) != 2`):
/// - **Mouse 2D**: Raw Input `(dx, dy)` steers `(vx, vy)` inside the unit circle (`+vx = RIGHT`,
///   `+vy = UP`), matching RAGE `0x036f25c7` (`atan2(-x, y)`) and `UpdateHud` (`0x036f36fe`) 1:1.
///   Stopping the mouse holds the exact angle steady while the sweet-spot ring fills.
/// - **Keyboard (`WASD` / `IJKL` / Arrows)**: Snaps onto the rim from center and smoothly rotates
///   at `SINGLE_LOCKPICK_KB_TURN_RAD_PER_SEC` so keyboard-only players can dial and hold any
///   exact angle around 360°.
/// - Zero target peeking, zero fake sweep, and zero `LMB` requirement.
pub const SINGLE_LOCKPICK_MOUSE_SENS: f32 = 1.0 / 90.0;
pub const SINGLE_LOCKPICK_KB_TURN_RAD_PER_SEC: f32 = 2.6;
pub const SINGLE_LOCKPICK_ACTIVE_MAG: f32 = 0.25;

#[derive(Clone, Copy, Debug, Default)]
pub struct SingleStickLockpickInputs {
    pub instance: usize,
    pub stage: u32,
    pub dt_sec: f32,
    pub mouse_dx: i64,
    pub mouse_dy: i64,
    pub kb_x: i8,
    pub kb_y: i8,
    pub ui_blocked: bool,
}

#[derive(Clone, Debug)]
pub struct SingleStickLockpickController {
    pub vx: f32,
    pub vy: f32,
    pub last_instance: usize,
    pub last_stage: u32,
    pub last_qpc: i64,
    pub diag_samples: u32,
}

impl Default for SingleStickLockpickController {
    fn default() -> Self {
        Self {
            vx: 0.0,
            vy: 0.0,
            last_instance: 0,
            last_stage: u32::MAX,
            last_qpc: 0,
            diag_samples: 0,
        }
    }
}

#[inline]
pub fn wrap_2pi(rad: f32) -> f32 {
    let tau = std::f32::consts::TAU;
    let r = rad % tau;
    if r < 0.0 { r + tau } else { r }
}

/// Exact inverse of RAGE `0x036f1e10` / `0x036f382f`: `atan2(-x, y) == angle`.
#[inline]
pub fn lockpick_stick_xy(angle: f32, mag: f32) -> (f32, f32) {
    (-mag * angle.sin(), mag * angle.cos())
}

impl SingleStickLockpickController {
    pub fn reset(&mut self) {
        self.vx = 0.0;
        self.vy = 0.0;
        self.last_instance = 0;
        self.last_stage = u32::MAX;
        self.last_qpc = 0;
    }

    /// Evaluates one tick of single-stick Lockpick / Key Cloner directional control.
    /// Returns `Some((x1, y1, mag, angle))` matching RAGE `Lockpick::ReadSticks` (`+0x108/+0x10c/
    /// +0x100/+0x104`), or `None` when idle at center or UI-blocked.
    pub fn step(&mut self, inp: SingleStickLockpickInputs) -> Option<(f32, f32, f32, f32)> {
        if inp.instance != self.last_instance || inp.stage != self.last_stage || inp.dt_sec > 0.5 {
            self.vx = 0.0;
            self.vy = 0.0;
            self.last_instance = inp.instance;
            self.last_stage = inp.stage;
        }
        if inp.ui_blocked {
            return None;
        }
        if inp.mouse_dx != 0 || inp.mouse_dy != 0 {
            self.vx += (inp.mouse_dx as f32) * SINGLE_LOCKPICK_MOUSE_SENS;
            self.vy -= (inp.mouse_dy as f32) * SINGLE_LOCKPICK_MOUSE_SENS;
            let r = (self.vx * self.vx + self.vy * self.vy).sqrt();
            if r > 1.0 {
                self.vx /= r;
                self.vy /= r;
            }
        }
        if inp.kb_x != 0 || inp.kb_y != 0 {
            let kx = inp.kb_x.clamp(-1, 1) as f32;
            let ky = inp.kb_y.clamp(-1, 1) as f32;
            let klen = (kx * kx + ky * ky).sqrt().max(1e-5);
            let tx = kx / klen;
            let ty = ky / klen;
            let tgt_ang = wrap_2pi((-tx).atan2(ty));
            let r = (self.vx * self.vx + self.vy * self.vy).sqrt();
            if r < SINGLE_LOCKPICK_ACTIVE_MAG {
                self.vx = tx;
                self.vy = ty;
            } else {
                let cur_ang = wrap_2pi((-self.vx).atan2(self.vy));
                let mut diff = tgt_ang - cur_ang;
                let pi = std::f32::consts::PI;
                let tau = std::f32::consts::TAU;
                if diff > pi {
                    diff -= tau;
                } else if diff <= -pi {
                    diff += tau;
                }
                if (diff.abs() - pi).abs() < 0.01 {
                    diff = pi;
                }
                let max_step = SINGLE_LOCKPICK_KB_TURN_RAD_PER_SEC * inp.dt_sec.clamp(0.0, 0.05);
                let next_ang = if diff.abs() <= max_step {
                    tgt_ang
                } else {
                    wrap_2pi(cur_ang + diff.signum() * max_step)
                };
                let (nx, ny) = lockpick_stick_xy(next_ang, 1.0);
                self.vx = nx;
                self.vy = ny;
            }
        }
        let mag = (self.vx * self.vx + self.vy * self.vy).sqrt();
        if mag <= 0.005 {
            return None;
        }
        let angle = wrap_2pi((-self.vx).atan2(self.vy));
        Some((self.vx, self.vy, mag, angle))
    }
}

static SINGLE_LOCKPICK_CTRL: OnceLock<Mutex<SingleStickLockpickController>> = OnceLock::new();
fn single_lockpick_ctrl() -> &'static Mutex<SingleStickLockpickController> {
    SINGLE_LOCKPICK_CTRL.get_or_init(|| Mutex::new(SingleStickLockpickController::default()))
}

// ============================================================================
// Pure Native Big Map Mouse & Menu Scroll / Back State Machines
// ============================================================================

/// Squared pixel movement threshold (`5 px`) before a Big Map button press becomes a drag-pan.
const MAP_DRAG_THRESHOLD_SQ: i32 = 25;
const MAP_PULSE_MIN_US: u64 = 65_000;
const MAP_PULSE_MIN_POLLS: u32 = 2;
const MAP_PULSE_MAX_US: u64 = 160_000;
const DEFAULT_MAP_DRAG_SENS: f32 = 2.5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapMouseBtn {
    Left,
    Middle,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapPulseKind {
    Accept,
    Cancel,
    Poi,
    TabPrev,
    TabNext,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MapPulseOutputs {
    pub accept: bool,
    pub cancel: bool,
    pub poi: bool,
    pub tab_prev: bool,
    pub tab_next: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MapDragStep {
    pub prev_norm: [f32; 2],
    pub cur_norm: [f32; 2],
    pub dx_px: i32,
    pub dy_px: i32,
}

#[derive(Clone, Copy, Debug)]
struct MapBtnHeld {
    last_norm: [f32; 2],
    acc_dx: i32,
    acc_dy: i32,
    dragged: bool,
}

#[derive(Clone, Copy, Debug)]
struct MapPulse {
    kind: MapPulseKind,
    start_us: u64,
    polls: u32,
}

/// Pure, unit-testable state machine separating Big Map short clicks (Waypoint / POI / Back)
/// from click-and-drag panning, plus cursor-pivot scroll zoom accumulation.
#[derive(Debug, Default)]
pub struct MapMouseState {
    pub active: bool,
    lmb: Option<MapBtnHeld>,
    mmb: Option<MapBtnHeld>,
    swallow_lmb: bool,
    swallow_mmb: bool,
    swallow_rmb: bool,
    drag_step: Option<MapDragStep>,
    pending_wheel_delta: i32,
    pulses: Vec<MapPulse>,
}

impl MapMouseState {
    pub fn sync_active(&mut self, map_live: bool, held_btns_mask: u8) {
        if map_live == self.active {
            return;
        }
        self.active = map_live;
        self.lmb = None;
        self.mmb = None;
        self.drag_step = None;
        self.pending_wheel_delta = 0;
        self.pulses.clear();
        if map_live {
            // Any mouse button already held as the map opens must be released before clicking.
            self.swallow_lmb = (held_btns_mask & MOUSE_BTN_LEFT) != 0;
            self.swallow_rmb = (held_btns_mask & MOUSE_BTN_RIGHT) != 0;
            self.swallow_mmb = (held_btns_mask & MOUSE_BTN_MIDDLE) != 0;
        } else {
            self.swallow_lmb = false;
            self.swallow_rmb = false;
            self.swallow_mmb = false;
        }
    }

    pub fn on_focus_lost(&mut self) {
        self.lmb = None;
        self.mmb = None;
        self.swallow_lmb = false;
        self.swallow_mmb = false;
        self.swallow_rmb = false;
        self.drag_step = None;
        self.pending_wheel_delta = 0;
        self.pulses.clear();
    }

    pub fn on_btn_down(&mut self, btn: MapMouseBtn, norm: [f32; 2]) {
        if !self.active {
            return;
        }
        let held = Some(MapBtnHeld {
            last_norm: norm,
            acc_dx: 0,
            acc_dy: 0,
            dragged: false,
        });
        match btn {
            MapMouseBtn::Left => {
                if !self.swallow_lmb {
                    self.lmb = held;
                }
            }
            MapMouseBtn::Middle => {
                if !self.swallow_mmb {
                    self.mmb = held;
                }
            }
            MapMouseBtn::Right => {}
        }
    }

    pub fn on_rmb_press(&mut self, now_us: u64) {
        if self.active && !self.swallow_rmb {
            self.push_pulse(MapPulseKind::Cancel, now_us);
        }
    }

    pub fn on_move(&mut self, dx: i32, dy: i32, cur_norm: [f32; 2]) {
        if !self.active || (dx == 0 && dy == 0) {
            return;
        }
        let mut emitted: Option<(i32, i32, [f32; 2])> = None;
        for slot in [self.lmb.as_mut(), self.mmb.as_mut()].into_iter().flatten() {
            slot.acc_dx = slot.acc_dx.saturating_add(dx);
            slot.acc_dy = slot.acc_dy.saturating_add(dy);
            let step = if slot.dragged {
                Some((dx, dy, slot.last_norm))
            } else {
                let d2 = slot.acc_dx.saturating_mul(slot.acc_dx)
                    .saturating_add(slot.acc_dy.saturating_mul(slot.acc_dy));
                if d2 >= MAP_DRAG_THRESHOLD_SQ {
                    slot.dragged = true;
                    Some((slot.acc_dx, slot.acc_dy, slot.last_norm))
                } else {
                    None
                }
            };
            if slot.dragged {
                slot.last_norm = cur_norm;
            }
            if emitted.is_none() {
                emitted = step;
            }
        }
        if let Some((sdx, sdy, prev_norm)) = emitted {
            match self.drag_step.as_mut() {
                Some(existing) => {
                    existing.cur_norm = cur_norm;
                    existing.dx_px = existing.dx_px.saturating_add(sdx);
                    existing.dy_px = existing.dy_px.saturating_add(sdy);
                }
                None => {
                    self.drag_step = Some(MapDragStep {
                        prev_norm,
                        cur_norm,
                        dx_px: sdx,
                        dy_px: sdy,
                    });
                }
            }
        }
    }

    pub fn on_btn_up(&mut self, btn: MapMouseBtn, now_us: u64) {
        match btn {
            MapMouseBtn::Left => {
                self.swallow_lmb = false;
                if let Some(held) = self.lmb.take() {
                    if self.active && !held.dragged {
                        self.push_pulse(MapPulseKind::Accept, now_us);
                    }
                }
            }
            MapMouseBtn::Middle => {
                self.swallow_mmb = false;
                if let Some(held) = self.mmb.take() {
                    if self.active && !held.dragged {
                        self.push_pulse(MapPulseKind::Poi, now_us);
                    }
                }
            }
            MapMouseBtn::Right => {
                self.swallow_rmb = false;
            }
        }
    }

    pub fn push_pulse(&mut self, kind: MapPulseKind, now_us: u64) {
        self.pulses.retain(|p| p.kind != kind);
        self.pulses.push(MapPulse {
            kind,
            start_us: now_us,
            polls: 0,
        });
    }

    pub fn queue_wheel(&mut self, delta: i32) {
        if self.active && delta != 0 {
            self.pending_wheel_delta = self.pending_wheel_delta.saturating_add(delta);
        }
    }

    pub fn take_cam_inputs(&mut self) -> (Option<MapDragStep>, i32) {
        let drag = self.drag_step.take();
        let wheel = self.pending_wheel_delta;
        self.pending_wheel_delta = 0;
        (drag, wheel)
    }

    pub fn poll_pulses(&mut self, now_us: u64) -> MapPulseOutputs {
        let mut out = MapPulseOutputs::default();
        if !self.active {
            self.pulses.clear();
            return out;
        }
        self.pulses.retain(|p| {
            let age = now_us.saturating_sub(p.start_us);
            age < MAP_PULSE_MAX_US && (age < MAP_PULSE_MIN_US || p.polls < MAP_PULSE_MIN_POLLS)
        });
        for p in &mut self.pulses {
            p.polls = p.polls.saturating_add(1);
            match p.kind {
                MapPulseKind::Accept => out.accept = true,
                MapPulseKind::Cancel => out.cancel = true,
                MapPulseKind::Poi => out.poi = true,
                MapPulseKind::TabPrev => out.tab_prev = true,
                MapPulseKind::TabNext => out.tab_next = true,
            }
        }
        out
    }
}

/// Pure, unit-testable Pause / Settings / Menu mouse wheel stepper (inserts a 1-tick release gap
/// between consecutive detents so RAGE `fwui` moves exactly 1 row per notch) & RMB Back edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuWheelDir {
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MenuMouseOutputs {
    pub wheel_dir: Option<MenuWheelDir>,
    pub rmb_back: bool,
}

#[derive(Debug, Default)]
pub struct MenuMouseState {
    in_menu: bool,
    rmb_prev_down: bool,
    rmb_swallow: bool,
    rmb_pulse_ticks: u8,
    pending_up: u32,
    pending_down: u32,
    wheel_gap_tick: bool,
}

impl MenuMouseState {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn step(
        &mut self,
        menu_active: bool,
        wheel_up: bool,
        wheel_down: bool,
        rmb_down: bool,
        rmb_in_client: bool,
    ) -> MenuMouseOutputs {
        if !menu_active {
            self.in_menu = false;
            self.rmb_prev_down = rmb_down;
            self.rmb_swallow = false;
            self.rmb_pulse_ticks = 0;
            self.pending_up = 0;
            self.pending_down = 0;
            self.wheel_gap_tick = false;
            return MenuMouseOutputs::default();
        }
        if !self.in_menu {
            self.in_menu = true;
            // Entering a menu while RMB was already held (e.g. aiming in 3D) must not auto-back.
            self.rmb_swallow = rmb_down;
            self.rmb_prev_down = rmb_down;
            self.rmb_pulse_ticks = 0;
            self.pending_up = 0;
            self.pending_down = 0;
            self.wheel_gap_tick = false;
        }

        if wheel_up {
            self.pending_up = self.pending_up.saturating_add(1).min(6);
            self.pending_down = 0;
        } else if wheel_down {
            self.pending_down = self.pending_down.saturating_add(1).min(6);
            self.pending_up = 0;
        }

        let wheel_dir = if self.wheel_gap_tick {
            self.wheel_gap_tick = false;
            None
        } else if self.pending_up > 0 {
            self.pending_up -= 1;
            self.wheel_gap_tick = true;
            Some(MenuWheelDir::Up)
        } else if self.pending_down > 0 {
            self.pending_down -= 1;
            self.wheel_gap_tick = true;
            Some(MenuWheelDir::Down)
        } else {
            None
        };

        if !rmb_down {
            self.rmb_swallow = false;
        }
        if rmb_down && !self.rmb_prev_down && !self.rmb_swallow && rmb_in_client {
            self.rmb_pulse_ticks = 2;
        }
        self.rmb_prev_down = rmb_down;

        let rmb_back = if self.rmb_pulse_ticks > 0 {
            self.rmb_pulse_ticks -= 1;
            true
        } else {
            false
        };

        MenuMouseOutputs {
            wheel_dir,
            rmb_back,
        }
    }
}

static MAP_MOUSE: OnceLock<Mutex<MapMouseState>> = OnceLock::new();
fn map_mouse() -> &'static Mutex<MapMouseState> {
    MAP_MOUSE.get_or_init(|| Mutex::new(MapMouseState::default()))
}

static MENU_MOUSE: OnceLock<Mutex<MenuMouseState>> = OnceLock::new();
fn menu_mouse() -> &'static Mutex<MenuMouseState> {
    MENU_MOUSE.get_or_init(|| Mutex::new(MenuMouseState::default()))
}

fn reset_state_machines_on_focus_lost() {
    shared_key_logic().lock().reset_on_focus_lost();
    key_gesture_arbiter().lock().reset();
    cover_prompt_suppressor().lock().reset();
    kick_door_r_suppressor().lock().reset();
    KICK_DOOR_PROMPT_ACTIVE.store(false, Ordering::Release);
    veh_breakin_guard().lock().reset();
    VEH_BREAKIN_TOOL_PROMPT_MASK.store(0, Ordering::Release);
    clear_veh_breakin_lockpick_kbm_active();
    map_mouse().lock().on_focus_lost();
    menu_mouse().lock().reset();
    let mut wr = wheel_radial().lock();
    wr.active = false;
    wr.x = 0.0;
    wr.y = 0.0;
    drop(wr);
    WHEEL_WAS_ACTIVE.store(false, Ordering::Release);
    if partner_menu_ctrl().lock().reset() {
        crate::pc_phone_probe::request_character_switch_highlight_clear();
    }
    PARTNER_MENU_ACTIVE.store(false, Ordering::Release);
    PARTNER_EMERGENCY_SWITCH_703.store(false, Ordering::Release);
    PARTNER_MOUSE_SELECT_ACTIVE.store(false, Ordering::Release);
    PARTNER_MOUSE_WAS_ACTIVE.store(false, Ordering::Release);
    veh_ramp().lock().0.reset();
    single_lockpick_ctrl().lock().reset();
    clear_single_lockpick_kbm_active();
    LOCKPICK_MOUSE_WAS_ACTIVE.store(false, Ordering::Release);
    clear_car_hotwire_kbm_active();
    hotwire_rt().lock().reset();
    cam_frame_mouse().lock().reset();
    KBM_WROTE_LOOK_MASK.store(0, Ordering::Release);
    KBM_LOOK_NORM_XY_BITS.store(0, Ordering::Release);
}

#[inline]
pub fn eval_input_cond(cond: InputCond, snap: &ActionInputSnapshot) -> bool {
    let keys = &snap.keys;
    let shift = keys[KEY_LSHIFT as usize] || keys[KEY_RSHIFT as usize];
    let alt = keys[KEY_LALT as usize] || keys[KEY_RALT as usize];
    match cond {
        InputCond::None => false,
        InputCond::Key(k) => (k as usize) < KEY_TABLE_LEN && keys[k as usize],
        InputCond::KeyNoAlt(k) => !alt && (k as usize) < KEY_TABLE_LEN && keys[k as usize],
        InputCond::KeyNoShift(k) => !shift && (k as usize) < KEY_TABLE_LEN && keys[k as usize],
        InputCond::ShiftPlus(k) => shift && (k as usize) < KEY_TABLE_LEN && keys[k as usize],
        InputCond::MouseBtn(bit) => (snap.mouse_btns & bit) != 0,
        InputCond::WheelUp => snap.wheel_up,
        InputCond::WheelDown => snap.wheel_down,
    }
}

#[inline]
fn cond_source_tag(c: InputCond) -> &'static str {
    match c {
        InputCond::MouseBtn(_) | InputCond::WheelUp | InputCond::WheelDown => "mouse",
        _ => "keyboard",
    }
}

#[allow(dead_code)]
#[inline]
pub fn eval_live_digital(b: &LiveDigitalBinding, snap: &ActionInputSnapshot, ctx: &EvalCtx) -> (f32, &'static str) {
    if !ctx.allows(b.gate) {
        return (0.0, "keyboard");
    }
    if eval_input_cond(b.primary, snap) {
        (1.0, cond_source_tag(b.primary))
    } else if eval_input_cond(b.secondary, snap) {
        (1.0, cond_source_tag(b.secondary))
    } else {
        (0.0, "keyboard")
    }
}

#[inline]
pub fn eval_live_axis(b: &LiveAxisBinding, snap: &ActionInputSnapshot, ctx: &EvalCtx) -> (f32, &'static str) {
    if !ctx.allows(b.gate) {
        return (0.0, "keyboard");
    }
    let neg_p = eval_input_cond(b.neg_primary, snap);
    let neg_s = eval_input_cond(b.neg_secondary, snap);
    let pos_p = eval_input_cond(b.pos_primary, snap);
    let pos_s = eval_input_cond(b.pos_secondary, snap);
    let neg = neg_p || neg_s;
    let pos = pos_p || pos_s;
    let kb_val = (i32::from(pos) - i32::from(neg)) as f32;
    let kb_src = if pos_p {
        cond_source_tag(b.pos_primary)
    } else if neg_p {
        cond_source_tag(b.neg_primary)
    } else {
        "keyboard"
    };

    let mouse_val = if b.mouse_axis != MouseAxisMode::None && ctx.mouse_analog_ok {
        match b.mouse_axis {
            MouseAxisMode::None => 0.0,
            MouseAxisMode::X => mouse_delta_to_analog_axis(
                snap.mouse_dx,
                snap.dt_sec,
                snap.mouse_axis_sens,
                snap.mouse_axis_default_sens,
                false,
            ),
            MouseAxisMode::Y => mouse_delta_to_analog_axis(
                snap.mouse_dy,
                snap.dt_sec,
                snap.mouse_axis_sens,
                snap.mouse_axis_default_sens,
                false,
            ),
            MouseAxisMode::YCamera => mouse_delta_to_analog_axis(
                snap.mouse_dy,
                snap.dt_sec,
                snap.mouse_axis_sens,
                snap.mouse_axis_default_sens,
                snap.invert_y,
            ),
        }
    } else {
        0.0
    };

    if mouse_val.abs() > kb_val.abs() {
        (mouse_val, "mouse")
    } else {
        (kb_val, kb_src)
    }
}

/// Pure linear mouse look formula: ZERO `dt`, ZERO deadzone, ZERO acceleration.
#[inline]
pub fn compute_mouse_look_rad(
    sum_dx: i64,
    sum_dy: i64,
    sens_deg_per_count: f32,
    invert_y: bool,
) -> (f32, f32) {
    let dyaw_deg = -(sum_dx as f32) * sens_deg_per_count;
    let dpitch_deg = if invert_y {
        (sum_dy as f32) * sens_deg_per_count
    } else {
        -(sum_dy as f32) * sens_deg_per_count
    };
    (dyaw_deg.to_radians(), dpitch_deg.to_radians())
}

// ============================================================================
// Default-OFF Diagnostics (`GTA6_KBM_DIAG=1`)
// ============================================================================

static KBM_DIAG_FLAG: AtomicU8 = AtomicU8::new(0);

#[inline]
pub(crate) fn kbm_diag_enabled() -> bool {
    match KBM_DIAG_FLAG.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => init_kbm_diag_flag(),
    }
}

#[cold]
fn init_kbm_diag_flag() -> bool {
    let on = std::env::var("GTA6_KBM_DIAG")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"));
    KBM_DIAG_FLAG.store(if on { 2 } else { 1 }, Ordering::Release);
    on
}

static KBM_DIAG_VERBOSE_FLAG: AtomicU8 = AtomicU8::new(0);

/// Default-OFF verbose KBM probe (`GTA6_KBM_DIAG_VERBOSE=1`): dumps full enabled ActionNode diffs,
/// `ContextGate` blocks on active keys, camera-look block reasons, and deduplicated prompt icon resolves.
#[inline]
pub(crate) fn kbm_diag_verbose_enabled() -> bool {
    let f = KBM_DIAG_VERBOSE_FLAG.load(Ordering::Relaxed);
    if f != 0 {
        return f == 2;
    }
    let on = std::env::var("GTA6_KBM_DIAG_VERBOSE")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"));
    KBM_DIAG_VERBOSE_FLAG.store(if on { 2 } else { 1 }, Ordering::Release);
    on
}

struct KbmDiagVerboseState {
    t0: Instant,
    last_enabled_mask: [u64; 14],
    has_dumped_full: bool,
    last_scan_ms: u64,
    last_full_ms: u64,
    prev_watch_keys: u32,
    last_gate_block_ms: BTreeMap<u32, u64>,
    last_cam_block_ms: u64,
    last_eval_discard_ms: u64,
}

impl KbmDiagVerboseState {
    fn new() -> Self {
        Self {
            t0: Instant::now(),
            last_enabled_mask: [0u64; 14],
            has_dumped_full: false,
            last_scan_ms: 0,
            last_full_ms: 0,
            prev_watch_keys: 0,
            last_gate_block_ms: BTreeMap::new(),
            last_cam_block_ms: 0,
            last_eval_discard_ms: 0,
        }
    }
}

static KBM_DIAG_V: OnceLock<Mutex<KbmDiagVerboseState>> = OnceLock::new();
fn kbm_diag_v() -> &'static Mutex<KbmDiagVerboseState> {
    KBM_DIAG_V.get_or_init(|| Mutex::new(KbmDiagVerboseState::new()))
}

#[cold]
unsafe fn diag_v_scan_enabled_actions(base: usize, ped_present: bool, force: bool) {
    let now_ms = kbm_diag_v().lock().t0.elapsed().as_millis() as u64;
    {
        let v = kbm_diag_v().lock();
        if !force && v.has_dumped_full && now_ms < v.last_scan_ms.saturating_add(150) {
            return;
        }
    }
    let mut cur = [0u64; 14];
    let mut total = 0usize;
    for aid in 0..858u32 {
        if unsafe { is_action_enabled(base, aid) } {
            cur[(aid / 64) as usize] |= 1u64 << (aid % 64);
            total += 1;
        }
    }
    let mut v = kbm_diag_v().lock();
    v.last_scan_ms = now_ms;
    let do_full = (!v.has_dumped_full && ped_present)
        || (ped_present && now_ms >= v.last_full_ms.saturating_add(4000))
        || force;
    if do_full {
        v.has_dumped_full = true;
        v.last_full_ms = now_ms;
        v.last_enabled_mask = cur;
        drop(v);
        let mut all = Vec::with_capacity(total);
        for aid in 0..858u32 {
            if (cur[(aid / 64) as usize] & (1u64 << (aid % 64))) != 0 {
                all.push(aid.to_string());
            }
        }
        pc_log!("[KBM_DIAG_V] enabled_all(n={total})=[{}]", all.join(","));
    } else if cur != v.last_enabled_mask {
        let prev = v.last_enabled_mask;
        v.last_enabled_mask = cur;
        drop(v);
        let mut added = Vec::new();
        let mut removed = Vec::new();
        for aid in 0..858u32 {
            let b = 1u64 << (aid % 64);
            let w = (aid / 64) as usize;
            let now_on = (cur[w] & b) != 0;
            let was_on = (prev[w] & b) != 0;
            if now_on && !was_on {
                added.push(aid.to_string());
            } else if !now_on && was_on {
                removed.push(aid.to_string());
            }
        }
        pc_log!(
            "[KBM_DIAG_V] enabled_diff(n={total}) +[{}] -[{}]",
            added.join(","),
            removed.join(",")
        );
    }
}

#[inline]
pub(crate) fn qpc_freq_hz() -> f64 {
    static FREQ: OnceLock<f64> = OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut f = 1i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut f);
        }
        (f as f64).max(1.0)
    })
}

#[derive(Clone, Debug)]
struct ActionStat {
    name: &'static str,
    writes: u64,
    peak_abs: f32,
    source: &'static str,
}

struct KbmDiagState {
    t0: Instant,
    action_eval_ticks: u64,
    cam_look_ticks: u64,
    walk_look_ticks: u64,
    aim_look_ticks: u64,
    drive_look_ticks: u64,
    aim_fire_ray_samples: u32,
    veh_ramp_samples: u32,
    map_cursor_writes: u64,
    map_drag_pans: u64,
    map_wheel_zooms: u64,
    map_wp_pulses: u64,
    menu_wheel_steps: u64,
    menu_rmb_backs: u64,
    kb_action_writes: u64,
    input_event_dispatches: u64,
    per_action_events: BTreeMap<u32, u64>,
    pad_action_wins: u64,
    blocked_inactive_ctx: u64,
    blocked_disabled: u64,
    first_action_writes: Vec<(u32, &'static str, f32, &'static str)>,
    seen_action_ids: Vec<u32>,
    per_action: BTreeMap<u32, ActionStat>,
    latency_samples: u64,
    latency_min_ms: f64,
    latency_max_ms: f64,
    latency_sum_ms: f64,
    last_latency_edge_qpc: i64,
    mouse_applied_ticks: u64,
    mouse_sum_dx: i64,
    mouse_sum_dy: i64,
    mouse_sum_dyaw_deg: f64,
    mouse_sum_dpitch_deg: f64,
    mouse_discard_count: u64,
    mouse_discard_dx: i64,
    mouse_discard_dy: i64,
    last_cam_scale_xy: (f32, f32),
    last_ui_mask: u32,
    logged_3d_active_ctx: bool,
    cap_enter_cnt: u64,
    cap_exit_cnt: u64,
    cap_cur: bool,
    cap_last_reason: &'static str,
    flushed: bool,
}

impl KbmDiagState {
    fn new() -> Self {
        Self {
            t0: Instant::now(),
            action_eval_ticks: 0,
            cam_look_ticks: 0,
            walk_look_ticks: 0,
            aim_look_ticks: 0,
            drive_look_ticks: 0,
            aim_fire_ray_samples: 0,
            veh_ramp_samples: 0,
            map_cursor_writes: 0,
            map_drag_pans: 0,
            map_wheel_zooms: 0,
            map_wp_pulses: 0,
            menu_wheel_steps: 0,
            menu_rmb_backs: 0,
            kb_action_writes: 0,
            input_event_dispatches: 0,
            per_action_events: BTreeMap::new(),
            pad_action_wins: 0,
            blocked_inactive_ctx: 0,
            blocked_disabled: 0,
            first_action_writes: Vec::new(),
            seen_action_ids: Vec::new(),
            per_action: BTreeMap::new(),
            latency_samples: 0,
            latency_min_ms: f64::INFINITY,
            latency_max_ms: 0.0,
            latency_sum_ms: 0.0,
            last_latency_edge_qpc: 0,
            mouse_applied_ticks: 0,
            mouse_sum_dx: 0,
            mouse_sum_dy: 0,
            mouse_sum_dyaw_deg: 0.0,
            mouse_sum_dpitch_deg: 0.0,
            mouse_discard_count: 0,
            mouse_discard_dx: 0,
            mouse_discard_dy: 0,
            last_cam_scale_xy: (0.0, 0.0),
            last_ui_mask: u32::MAX,
            logged_3d_active_ctx: false,
            cap_enter_cnt: 0,
            cap_exit_cnt: 0,
            cap_cur: false,
            cap_last_reason: "init",
            flushed: false,
        }
    }

    fn note_action_write(
        &mut self,
        id: u32,
        name: &'static str,
        val: f32,
        source: &'static str,
        edge_qpc: i64,
    ) {
        let entry = self.per_action.entry(id).or_insert(ActionStat {
            name,
            writes: 0,
            peak_abs: 0.0,
            source,
        });
        entry.writes += 1;
        let av = val.abs();
        if av > entry.peak_abs {
            entry.peak_abs = av;
        }
        if edge_qpc > 0 && edge_qpc != self.last_latency_edge_qpc {
            let now_qpc = query_qpc();
            if now_qpc >= edge_qpc {
                let lat_ms = ((now_qpc - edge_qpc) as f64 * 1000.0) / qpc_freq_hz();
                if lat_ms >= 0.0 && lat_ms < 5000.0 {
                    self.last_latency_edge_qpc = edge_qpc;
                    self.latency_samples += 1;
                    self.latency_sum_ms += lat_ms;
                    if lat_ms < self.latency_min_ms {
                        self.latency_min_ms = lat_ms;
                    }
                    if lat_ms > self.latency_max_ms {
                        self.latency_max_ms = lat_ms;
                    }
                }
            }
        }
        self.note_first_action(id, name, val, source);
    }

    fn note_first_action(&mut self, id: u32, name: &'static str, val: f32, source: &'static str) {
        if !self.seen_action_ids.contains(&id) {
            self.seen_action_ids.push(id);
            if self.first_action_writes.len() < 128 {
                self.first_action_writes.push((id, name, val, source));
            }
            pc_log!(
                "[KBM_DIAG] first_action id={id} name={name} val={val:.3} source={source}"
            );
        }
    }
}

static KBM_DIAG: OnceLock<Mutex<KbmDiagState>> = OnceLock::new();
fn kbm_diag() -> &'static Mutex<KbmDiagState> {
    KBM_DIAG.get_or_init(|| Mutex::new(KbmDiagState::new()))
}

pub(crate) fn flush_diag_on_exit(reason_code: u32) {
    if !kbm_diag_enabled() {
        return;
    }
    let mut d = kbm_diag().lock();
    if d.flushed {
        return;
    }
    d.flushed = true;
    let col = collector().lock();
    let elapsed_s = d.t0.elapsed().as_secs_f64().max(0.001);
    let total_raw = col.raw_kb_events + col.raw_mouse_events;
    let raw_hz = (total_raw as f64) / elapsed_s;
    let key_seq: Vec<String> = col
        .recent_key_seq
        .iter()
        .take(36)
        .map(|k| format!("{k:#x}"))
        .collect();
    let first_acts: Vec<String> = d
        .first_action_writes
        .iter()
        .map(|(id, name, val, src)| format!("{id}:{name}={val:.2}({src})"))
        .collect();
    let per_act_str: Vec<String> = d
        .per_action
        .iter()
        .map(|(id, st)| format!("{id}:{}:{}({:.2},{})", st.name, st.writes, st.peak_abs, st.source))
        .collect();
    let cnt = |ids: &[u32]| -> u64 {
        ids.iter()
            .filter_map(|id| d.per_action.get(id).map(|s| s.writes))
            .sum()
    };
    let (lat_min, lat_avg, lat_max) = if d.latency_samples > 0 {
        (
            d.latency_min_ms,
            d.latency_sum_ms / (d.latency_samples as f64),
            d.latency_max_ms,
        )
    } else {
        (0.0, 0.0, 0.0)
    };
    let (pc_ic, xb_ic, pc_sym, dev_sw, last_dev, pmode) = icon_diag_counts();
    let per_ev_str: Vec<String> = d
        .per_action_events
        .iter()
        .map(|(id, c)| format!("{id}:{c}"))
        .collect();
    pc_log!(
        "[KBM_DIAG_SUMMARY] reason={reason_code} reg={} hwnd={:#x} raw_kb={} raw_mouse={} raw_buf_drain={} raw_hz={:.1} eval_ticks={} cam_ticks={} look=(w:{},a:{},d:{}) kb_writes={} ev_disp={} pad_wins={} blocked_ctx={} blocked_dis={} mouse_applied_ticks={} sum_dx={} sum_dy={} sum_dyaw_deg={:.2} sum_dpitch_deg={:.2} discard_cnt={} discard_d=({},{}) focus_loss={}({}) unplug={}({}) cap=(in:{},out:{},cur:{},last:{}) key_to_act_ms=(n:{},min:{:.2},avg:{:.2},max:{:.2}) cam_scale=({:.2},{:.2}) map=(cur:{},pan:{},zoom:{},wp:{}) menu=(whl:{},rmb:{}) icons=(pc:{},xbox:{},sym:{},sw:{},dev:{:?},mode:{}) veh_ac=({}) cats=(aim:{},atk:{},rld:{},wsw:{},whl:{},mel:{},veh:{},air:{},boat:{},skip:{},ent:{},pku:{},ctx:{},cov:{},dck:{},phn:{},map:{}) keys=[{}] first_actions=[{}]",
        RAW_INPUT_REGISTERED.load(Ordering::Relaxed),
        REGISTERED_HWND.load(Ordering::Relaxed),
        col.raw_kb_events,
        col.raw_mouse_events,
        col.raw_buffer_drained,
        raw_hz,
        d.action_eval_ticks,
        d.cam_look_ticks,
        d.walk_look_ticks,
        d.aim_look_ticks,
        d.drive_look_ticks,
        d.kb_action_writes,
        d.input_event_dispatches,
        d.pad_action_wins,
        d.blocked_inactive_ctx,
        d.blocked_disabled,
        d.mouse_applied_ticks,
        d.mouse_sum_dx,
        d.mouse_sum_dy,
        d.mouse_sum_dyaw_deg,
        d.mouse_sum_dpitch_deg,
        d.mouse_discard_count,
        d.mouse_discard_dx,
        d.mouse_discard_dy,
        col.focus_loss_events,
        col.focus_loss_keys_released,
        col.device_unplug_events,
        col.device_unplug_keys_released,
        d.cap_enter_cnt,
        d.cap_exit_cnt,
        u8::from(d.cap_cur),
        d.cap_last_reason,
        d.latency_samples,
        lat_min,
        lat_avg,
        lat_max,
        d.last_cam_scale_xy.0,
        d.last_cam_scale_xy.1,
        d.map_cursor_writes,
        d.map_drag_pans,
        d.map_wheel_zooms,
        d.map_wp_pulses,
        d.menu_wheel_steps,
        d.menu_rmb_backs,
        pc_ic,
        xb_ic,
        pc_sym,
        dev_sw,
        last_dev,
        pmode.as_str(),
        veh_auto_center_diag_summary(),
        cnt(&[52]),
        cnt(&[51, 53]),
        cnt(&[89]),
        cnt(&[36, 37, 466, 467, 364, 365, 366, 367, 368, 369, 370, 371, 372]),
        cnt(&[72, 73, 74, 75, HASH_ACTION_WHEEL_SIBLING_LB, 25, 24, 13, 14, 773, 774, 775, 776, 777, 778, 779, 780, 781, 784, 789, 793, 794, 795, 796]),
        cnt(&[
            307, 308, 309, 310, 311, 312, 313, 314, 315, 316, 317, 318, 319, 320, 321, 322, 323,
            324, 325,
        ]),
        cnt(&[154, 155, 165, 166, 167, 168, 170, 173, 174, 177, 191, 290, 293, 294, 295, 296, 297]),
        cnt(&[178, 179, 180, 181, 182, 183, 218, 221, 224, 227, 230, 232, 337, 340]),
        cnt(&[274, 277, 280, 281, 282, 243, 246, 249, 250]),
        cnt(&[38, 39, 460, 650, 830, 831]),
        cnt(&[50, 169]),
        cnt(&[77]),
        cnt(&[101, 102, 832, 147, 148, 149, 150, 151, 152, 153, 528, 529, 532, 533]),
        cnt(&[86, 87]),
        cnt(&[71]),
        cnt(&[56, 58, 375, HASH_ACTION_PHONE_CAMERA, HASH_ACTION_CELLPHONE_ZOOM]),
        cnt(&[362, 517, 518, 519, 520, 521, 522, 523, 524, 525, 526, 422]),
        key_seq.join(","),
        first_acts.join(","),
    );
    if !per_act_str.is_empty() {
        pc_log!("[KBM_DIAG_ACTIONS] {}", per_act_str.join(" "));
    }
    if !per_ev_str.is_empty() {
        pc_log!("[KBM_DIAG_EVENTS] {}", per_ev_str.join(" "));
    }
}

#[inline]
fn exe_base() -> usize {
    unsafe { GetModuleHandleW(std::ptr::null()) as usize }
}

#[inline]
unsafe fn is_system_ui_showing(base: usize) -> bool {
    let f: unsafe extern "C" fn() -> u8 =
        unsafe { std::mem::transmute(base + RVA_IS_SYSTEM_UI_SHOWING) };
    unsafe { f() != 0 }
}

#[inline]
unsafe fn is_screen_faded_out(base: usize) -> bool {
    let f: unsafe extern "C" fn() -> u8 =
        unsafe { std::mem::transmute(base + RVA_IS_SCREEN_FADED_OUT) };
    unsafe { f() != 0 }
}

#[inline]
unsafe fn is_scripted_scene_active(base: usize) -> bool {
    let get_id: unsafe extern "C" fn() -> u32 =
        unsafe { std::mem::transmute(base + RVA_ACTIVE_SCENE_ID) };
    let is_running: unsafe extern "C" fn(u32) -> u8 =
        unsafe { std::mem::transmute(base + RVA_ACTIVE_SCENE_IS_RUNNING) };
    let id = unsafe { get_id() };
    id != 0 && unsafe { is_running(id) != 0 }
}

/// RAGE's true Pause Menu / Settings UI predicate (verified in EXE `0x0073d340`, `0x027899b0`,
/// `0x00a78400`, `0x02356330` and live RX 9070): queries `HASH_UI_PAUSE_MENU` (`0x01c46ad2`) and
/// `HASH_UI_SETTINGS_MENU` (`0x72417e17`) in `RVA_UI_HUD_MGR` (`0x0999abd8`).
/// Never returns `true` for screen fadeouts (`0x04f862f0`) or active scripted scenes/cutscenes
/// (`0x04da3590`/`0x04da3560`).
#[inline]
unsafe fn is_pause_menu_open(base: usize) -> bool {
    unsafe {
        is_ui_component_open(base, RVA_UI_HUD_MGR, HASH_UI_PAUSE_MENU)
            || is_ui_component_visible(base, RVA_UI_HUD_MGR, HASH_UI_PAUSE_MENU)
            || is_ui_component_open(base, RVA_UI_HUD_MGR, HASH_UI_SETTINGS_MENU)
            || is_ui_component_visible(base, RVA_UI_HUD_MGR, HASH_UI_SETTINGS_MENU)
    }
}

#[inline]
unsafe fn resolve_action_node(base: usize, action_id: u32) -> Option<(*mut u8, u32)> {
    if action_id >= MAX_ACTION_ID {
        return None;
    }
    let count = unsafe { *((base + RVA_ACTION_COUNT) as *const u32) };
    let nodes_ptr = unsafe { *((base + RVA_ACTION_NODES_PTR) as *const *mut u8) };
    if count == 0 || nodes_ptr.is_null() {
        return None;
    }
    let handle_u32 =
        unsafe { *((base + RVA_ACTION_HANDLES + (action_id as usize) * 4) as *const u32) };
    let idx = (handle_u32 & 0xFFFF) as u16;
    let handle_gen = ((handle_u32 >> 16) & 0xFF) as u8;
    if idx == 0 || handle_gen == 0 || (idx as u32) >= count {
        return None;
    }
    let mapper_gen = unsafe { *((base + RVA_ACTION_GEN_BYTE) as *const u8) };
    let lookup: unsafe extern "C" fn(*mut u8, u8, u16, u8) -> *mut u8 =
        unsafe { std::mem::transmute(base + RVA_ACTION_LOOKUP) };
    let node = unsafe { lookup(nodes_ptr, mapper_gen, idx, handle_gen) };
    if node.is_null() {
        None
    } else {
        Some((node, handle_u32 & 0x00FF_FFFF))
    }
}

#[inline]
unsafe fn is_action_enabled(base: usize, action_id: u32) -> bool {
    let Some((node, _)) = (unsafe { resolve_action_node(base, action_id) }) else {
        return false;
    };
    let flags = unsafe { *node.add(0x158) };
    if (flags & 2) == 0 {
        return false;
    }
    let is_en: unsafe extern "C" fn(*const u8) -> u8 =
        unsafe { std::mem::transmute(base + RVA_ACTION_IS_ENABLED) };
    unsafe { is_en(node.add(0xd0)) != 0 }
}

#[inline]
unsafe fn is_ui_component_visible(base: usize, mgr_rva: usize, comp_hash: u32) -> bool {
    let mgr = unsafe { *((base + mgr_rva) as *const *const u8) };
    if mgr.is_null() {
        return false;
    }
    let entries = unsafe { *(mgr.add(0x20) as *const *const u8) };
    let count = unsafe { *(mgr.add(0x28) as *const u16) };
    if entries.is_null() || count == 0 {
        return false;
    }
    let check: unsafe extern "C" fn(*const u8, u16, u32) -> u8 =
        unsafe { std::mem::transmute(base + RVA_UI_COMP_IS_VISIBLE) };
    unsafe { check(entries, count, comp_hash) != 0 }
}

#[inline]
unsafe fn is_ui_component_open(base: usize, mgr_rva: usize, comp_hash: u32) -> bool {
    let mgr = unsafe { *((base + mgr_rva) as *const *const u8) };
    if mgr.is_null() {
        return false;
    }
    let entries = unsafe { *(mgr.add(0x20) as *const *const u8) };
    let count = unsafe { *(mgr.add(0x28) as *const u16) };
    if entries.is_null() || count == 0 {
        return false;
    }
    let check: unsafe extern "C" fn(*const u8, u16, u32) -> u8 =
        unsafe { std::mem::transmute(base + RVA_UI_COMP_IS_OPEN) };
    unsafe { check(entries, count, comp_hash) != 0 }
}

#[inline]
unsafe fn is_map_handler_bound(base: usize, handler: usize) -> bool {
    if base == 0 || !ptr_ok_user(handler) {
        return false;
    }
    unsafe {
        if (handler as *const usize).read_unaligned() != base + RVA_MAP_INPUT_HANDLER_VTBL {
            return false;
        }
        if ((handler + 0x3c) as *const u8).read() == 0 {
            return false;
        }
        ptr_ok_user(((handler + 0x48) as *const usize).read_unaligned())
    }
}

#[inline]
unsafe fn is_map_widget_visible(cam: usize) -> bool {
    if !ptr_ok_user(cam) || (cam & 0x0f) != 0 {
        return false;
    }
    unsafe {
        let vtbl = (cam as *const usize).read_unaligned();
        if !ptr_ok_user(vtbl) {
            return false;
        }
        let flags = ((cam + 0x148) as *const u32).read_unaligned();
        (flags & 0x400) == 0
            && ((cam + 0x153) as *const u8).read() == 1
            && ((cam + 0x155) as *const u8).read() == 1
            && ptr_ok_user(((cam + 0x1c0) as *const usize).read_unaligned())
    }
}

#[inline]
unsafe fn is_live_map_canvas_active(base: usize) -> bool {
    if !is_map_canvas_live_fast() {
        return false;
    }
    let handler = LIVE_MAP_HANDLER.load(Ordering::Acquire);
    let cam = LIVE_MAP_CAM.load(Ordering::Acquire);
    unsafe { is_map_handler_bound(base, handler) && is_map_widget_visible(cam) }
}

#[inline]
unsafe fn is_map_menu_active(base: usize) -> bool {
    unsafe {
        is_live_map_canvas_active(base)
            || is_action_enabled(base, 517)
            || is_action_enabled(base, 518)
            || is_ui_component_visible(base, RVA_UI_HUD_MGR, HASH_UI_MAP)
    }
}

#[inline]
unsafe fn is_wheel_menu_active(base: usize) -> bool {
    unsafe {
        is_action_enabled(base, 775)
            || is_action_enabled(base, 776)
            || is_action_enabled(base, 777)
            || is_ui_component_visible(base, RVA_UI_HUD_MGR, HASH_UI_HUD_QUICK_SELECT)
    }
}

#[inline]
unsafe fn is_cursor_ui_active(base: usize) -> bool {
    unsafe {
        is_pause_menu_open(base)
            || is_map_menu_active(base)
            || is_ui_component_visible(base, RVA_UI_HUD_MGR, HASH_UI_SHOP_MENU)
    }
}

#[inline]
unsafe fn get_ui_component_state(base: usize, mgr_rva: usize, comp_hash: u32) -> u32 {
    let mgr = unsafe { *((base + mgr_rva) as *const *const u8) };
    if mgr.is_null() {
        return 0;
    }
    let entries = unsafe { *(mgr.add(0x20) as *const *const u8) };
    let count = unsafe { *(mgr.add(0x28) as *const u16) };
    if entries.is_null() || count == 0 {
        return 0;
    }
    let mut out_state: u32 = 0;
    let query: unsafe extern "C" fn(*const u8, u16, *mut u32, u32) =
        unsafe { std::mem::transmute(base + RVA_UI_COMP_GET_STATE) };
    unsafe { query(entries, count, &mut out_state, comp_hash) };
    out_state
}

/// Pure phone-UIApp predicate mirroring RAGE `0x023bf947..0x023bf98d`:
/// returns `true` iff `HASH_UI_CELLPHONE` is open AND not in passive idle/incoming-call state
/// `HASH_CELLPHONE_IDLE_STATE` (`0x4aa67983`).
#[inline]
pub fn eval_phone_ui_active(comp_open: bool, comp_state: u32) -> bool {
    comp_open && comp_state != HASH_CELLPHONE_IDLE_STATE
}

/// Pure interactive-phone predicate combining RAGE `0x023bf947..0x023bf98d` (`CELLPHONE` UIApp
/// open and not in passive incoming-call banner `0x4aa67983`) with RAGE's native Phone
/// `ActionMapper` input context (`M.bin 0x3ec0..0x4560`: actions `46`, `47`, or hash-only
/// `0x8f87bfd6` `INPUT_CELLPHONE_ZOOM`).
///
/// When a protagonist spawns in an ambient idle animation holding their physical 3D phone prop
/// (or rests in bed), RAGE opens `HASH_UI_CELLPHONE` (`state == 0xc44a10d7`) to render the live
/// 3D prop screen WITHOUT activating any Phone `ActionMapper` context (`46=0, 47=0, zoom=0`,
/// full 303 on-foot World3D actions including `41/42/51/52/309` stay enabled). Requiring
/// `phone_input_ctx_active` keeps ambient 3D phone props from falsely blocking Left-Alt character
/// switch, aiming/shooting/melee, and Esc pause, while still detecting every interactive Phone
/// screen (Home, Apps, Camera / AI Peek, Scrollable lists, on-foot & in-vehicle).
#[inline]
pub fn eval_phone_input_interactive(
    comp_open: bool,
    comp_state: u32,
    phone_input_ctx_active: bool,
) -> bool {
    eval_phone_ui_active(comp_open, comp_state) && phone_input_ctx_active
}

#[inline]
unsafe fn is_phone_ui_app_open(base: usize) -> bool {
    let open = unsafe { is_ui_component_open(base, RVA_UI_APP_MGR, HASH_UI_CELLPHONE) };
    if !open {
        return false;
    }
    let st = unsafe { get_ui_component_state(base, RVA_UI_APP_MGR, HASH_UI_CELLPHONE) };
    eval_phone_ui_active(open, st)
}

#[inline]
unsafe fn is_phone_input_ctx_active(base: usize) -> bool {
    unsafe {
        is_action_enabled(base, 46)
            || is_action_enabled(base, 47)
            || resolve_action_node_by_hash(base, HASH_ACTION_CELLPHONE_ZOOM)
                .is_some_and(|(node, _)| is_action_node_enabled(base, node))
    }
}

#[inline]
unsafe fn is_phone_ui_active(base: usize) -> bool {
    // Mirrors RAGE `0x023bf947..0x023bf98d` AND gates on RAGE's native Phone `ActionMapper`
    // input context (`M.bin 0x3ec0..0x4560`: actions `46`/`47`/`0x8f87bfd6`) so:
    // - Passive incoming-call banner (`0x4aa67983`) -> `false`
    // - Ambient 3D handheld phone prop (`open=1, st=0xc44a10d7`, no Phone `ActionMapper` context) -> `false`
    // - Real interactive Phone Home / Apps / Camera / Scrollable UI -> `true`
    let open = unsafe { is_ui_component_open(base, RVA_UI_APP_MGR, HASH_UI_CELLPHONE) };
    if !open {
        return false;
    }
    let st = unsafe { get_ui_component_state(base, RVA_UI_APP_MGR, HASH_UI_CELLPHONE) };
    if !eval_phone_ui_active(open, st) {
        return false;
    }
    let input_ctx = unsafe { is_phone_input_ctx_active(base) };
    eval_phone_input_interactive(open, st, input_ctx)
}

/// RAGE's native Handheld Item Inspection predicate (mirrors EXE `0x036ed8a0`, `0x036b3290` Flip
/// `[X]`, `0x036b0c00` ShowText `[Y]`, and `0x03084940` InspectText UI `0xc2da7498` byte-for-byte):
/// returns `true` iff the Inspect Text reader overlay (`0xc2da7498`) is open OR the local ped's
/// active `CTaskItemInteraction` (Task ID `0x162`, via `0x04f3e9a0`) reports `IsInspectingItem`
/// (`0x009cca30 != 0`).
#[inline]
unsafe fn is_item_inspect_active(base: usize, ped_ptr: usize) -> bool {
    if unsafe {
        is_ui_component_open(base, RVA_UI_HUD_MGR, HASH_UI_INSPECT_TEXT)
            || is_ui_component_open(base, RVA_UI_APP_MGR, HASH_UI_INSPECT_TEXT)
    } {
        return true;
    }
    if ped_ptr == 0 {
        return false;
    }
    let entity_id = unsafe { *((ped_ptr + 0x9c) as *const u32) };
    if entity_id == 0 {
        return false;
    }
    let get_task: unsafe extern "C" fn(u32, u8, i32) -> *const u8 =
        unsafe { std::mem::transmute(base + RVA_GET_PED_ITEM_INTERACTION_TASK) };
    let task = unsafe { get_task(entity_id, 0u8, -1i32) };
    if task.is_null() {
        return false;
    }
    let arg0 = unsafe { *(task.add(0x1e0) as *const *const u8) };
    let arg1 = unsafe { *(task.add(0x3f0) as *const *const u8) };
    let is_inspecting: unsafe extern "C" fn(*const u8, *const u8) -> u8 =
        unsafe { std::mem::transmute(base + RVA_IS_ITEM_INTERACTION_INSPECTING) };
    unsafe { is_inspecting(arg0, arg1) != 0 }
}

/// Reverse-resolves a RAGE `(idx, gen)` action handle back to its `action_id` (`0..858`) by
/// scanning `base + RVA_ACTION_HANDLES` (`0x0ab7a320`). Used by the handle-based prompt icon hooks.
#[inline]
pub(crate) unsafe fn resolve_action_id_from_handle(base: usize, idx: u16, hgen: u8) -> Option<u32> {
    if base == 0 || idx == 0 || hgen == 0 {
        return None;
    }
    let want = (idx as u32) | ((hgen as u32) << 16);
    let tbl = (base + RVA_ACTION_HANDLES) as *const u32;
    for aid in 0..MAX_ACTION_ID {
        let h = unsafe { *tbl.add(aid as usize) };
        if (h & 0x00FF_FFFF) == want {
            return Some(aid);
        }
    }
    None
}

/// Resolves a RAGE `(idx, gen)` action handle to its live `[ActionNode + 0x128]` JOAAT name hash
/// via RAGE's own `0x0501bdd0` lookup (covers hash-only nodes outside the `0..857` enum table).
#[inline]
pub(crate) unsafe fn resolve_action_hash_from_handle(
    base: usize,
    idx: u16,
    hgen: u8,
) -> Option<u32> {
    if base == 0 || idx == 0 || hgen == 0 {
        return None;
    }
    let count = unsafe { *((base + RVA_ACTION_COUNT) as *const u32) };
    let nodes_ptr = unsafe { *((base + RVA_ACTION_NODES_PTR) as *const *mut u8) };
    if count == 0 || nodes_ptr.is_null() || (idx as u32) >= count {
        return None;
    }
    let mapper_gen = unsafe { *((base + RVA_ACTION_GEN_BYTE) as *const u8) };
    let lookup: unsafe extern "C" fn(*mut u8, u8, u16, u8) -> *mut u8 =
        unsafe { std::mem::transmute(base + RVA_ACTION_LOOKUP) };
    let node = unsafe { lookup(nodes_ptr, mapper_gen, idx, hgen) };
    if node.is_null() {
        return None;
    }
    let hash = unsafe { *(node.add(0x128) as *const u32) };
    if hash != 0 { Some(hash) } else { None }
}

/// Generation-cached lookup from `[ActionNode + 0x128]` JOAAT name hash -> `(node, handle_u32)`
/// inside RAGE's live `RVA_ACTION_NODES_PTR` pool (stride `0x160`, verified `0x01405380` / `0x014054c5`).
#[derive(Default)]
struct HashActionNodeCache {
    nodes_addr: usize,
    count: u32,
    mapper_gen: u8,
    by_hash: HashMap<u32, u32>,
}

static HASH_ACTION_NODE_CACHE: OnceLock<Mutex<HashActionNodeCache>> = OnceLock::new();
fn hash_action_node_cache() -> &'static Mutex<HashActionNodeCache> {
    HASH_ACTION_NODE_CACHE.get_or_init(|| Mutex::new(HashActionNodeCache::default()))
}

unsafe fn resolve_action_node_by_hash(base: usize, name_hash: u32) -> Option<(*mut u8, u32)> {
    if base == 0 || name_hash == 0 {
        return None;
    }
    let count = unsafe { *((base + RVA_ACTION_COUNT) as *const u32) };
    let nodes_ptr = unsafe { *((base + RVA_ACTION_NODES_PTR) as *const *mut u8) };
    if count == 0 || nodes_ptr.is_null() {
        return None;
    }
    let mapper_gen = unsafe { *((base + RVA_ACTION_GEN_BYTE) as *const u8) };
    let handle_u32 = {
        let mut cache = hash_action_node_cache().lock();
        if cache.nodes_addr != (nodes_ptr as usize)
            || cache.count != count
            || cache.mapper_gen != mapper_gen
        {
            cache.by_hash.clear();
            let lim = (count as usize).min(4096);
            for i in 1..lim {
                let n = unsafe { nodes_ptr.add(i * 0x160) };
                let nh = unsafe { *(n.add(0x128) as *const u32) };
                let idx = unsafe { *(n.add(0x12c) as *const u16) };
                let hgen = unsafe { *n.add(0x12e) };
                if nh != 0 && idx != 0 && hgen != 0 && (idx as u32) < count {
                    let h = (idx as u32) | ((hgen as u32) << 16);
                    cache.by_hash.entry(nh).or_insert(h);
                }
            }
            cache.nodes_addr = nodes_ptr as usize;
            cache.count = count;
            cache.mapper_gen = mapper_gen;
        }
        *cache.by_hash.get(&name_hash)?
    };
    let idx = (handle_u32 & 0xFFFF) as u16;
    let hgen = ((handle_u32 >> 16) & 0xFF) as u8;
    let lookup: unsafe extern "C" fn(*mut u8, u8, u16, u8) -> *mut u8 =
        unsafe { std::mem::transmute(base + RVA_ACTION_LOOKUP) };
    let node = unsafe { lookup(nodes_ptr, mapper_gen, idx, hgen) };
    if node.is_null() {
        None
    } else {
        Some((node, handle_u32 & 0x00FF_FFFF))
    }
}

#[inline]
unsafe fn is_action_node_enabled(base: usize, node: *const u8) -> bool {
    if node.is_null() {
        return false;
    }
    let flags = unsafe { *node.add(0x158) };
    if (flags & 2) == 0 {
        return false;
    }
    let is_en: unsafe extern "C" fn(*const u8) -> u8 =
        unsafe { std::mem::transmute(base + RVA_ACTION_IS_ENABLED) };
    unsafe { is_en(node.add(0xd0)) != 0 }
}

#[inline]
unsafe fn is_cutscene_skip_active(base: usize) -> bool {
    unsafe {
        !is_action_enabled(base, ACTION_ID_LOOK_LR)
            && (is_action_enabled(base, 39) || is_action_enabled(base, 38))
    }
}

/// Returns `true` iff the weapon info `(whash, wgroup)` represents a ranged/firearm/thrown weapon
/// (anything other than empty-handed `WEAPON_UNARMED` / `GROUP_UNARMED` or melee `GROUP_MELEE`).
#[inline]
pub fn is_ranged_weapon_info(whash: u32, wgroup: u32) -> bool {
    if whash == 0 || whash == WEAPON_HASH_UNARMED {
        return false;
    }
    wgroup != WEAPON_GROUP_UNARMED && wgroup != WEAPON_GROUP_MELEE
}

/// Returns `true` iff the local ped currently holds a non-melee (firearm/thrown/ranged) weapon
/// object in hand. Unarmed fists AND melee weapons (`GROUP_MELEE`, e.g. knife/bat/bottle/crowbar)
/// return `false` so melee attacks/blocks/counters/resist QTEs stay active on `World3DUnarmed`.
/// Proven in `game_scarlett_master.exe` at `0x00c170f7..0x00c171fb`, `0x024ab485..0x024ab4a4`,
/// `0x00fa3040` (`CWeaponInfo::IsGroup`), and `0x0049f1a0`:
/// - `0x050e1520(entity_id)` -> `CPedWeaponManager`
/// - `[wmgr + 0x90]` -> `CWeaponObject*` -> `+0x20` (`CWeapon*`) -> `+0x28` (`CWeaponInfo*`)
/// - `[winfo + 0x20]` -> `m_Name` hash (`0xa2719263 == WEAPON_UNARMED`)
/// - `[[winfo + 0x10] + 0x2c]` -> `m_uGroup` (`0xa00fc1e4 == GROUP_UNARMED`, `0xd49321d4 == GROUP_MELEE`).
#[inline]
unsafe fn local_ped_has_ranged_weapon_obj(base: usize, ped_ptr: usize) -> bool {
    if ped_ptr == 0 {
        return false;
    }
    let entity_id = unsafe { *((ped_ptr + 0x9c) as *const u32) };
    let get_wmgr: unsafe extern "C" fn(u32) -> *const u8 =
        unsafe { std::mem::transmute(base + RVA_GET_PED_WEAPON_MGR) };
    let wmgr = unsafe { get_wmgr(entity_id) };
    if wmgr.is_null() {
        return false;
    }
    let weapon_obj = unsafe { *(wmgr.add(0x90) as *const *const u8) };
    if weapon_obj.is_null() {
        return false;
    }
    let cweapon = unsafe { *(weapon_obj.add(0x20) as *const *const u8) };
    if cweapon.is_null() {
        return false;
    }
    let winfo = unsafe { *(cweapon.add(0x28) as *const *const u8) };
    if winfo.is_null() {
        return false;
    }
    let whash = unsafe { *(winfo.add(0x20) as *const u32) };
    let winfo_data = unsafe { *(winfo.add(0x10) as *const *const u8) };
    let wgroup = if winfo_data.is_null() {
        0
    } else {
        unsafe { *(winfo_data.add(0x2c) as *const u32) }
    };
    is_ranged_weapon_info(whash, wgroup)
}

/// Returns `Some((veh_type, is_submarine))` when the local ped is currently seated inside a
/// `CVehicle`, where `veh_type = *(CVehicle + 0xfa)` (`0`=Car, `1/5/6`=Plane/Heli/Blimp,
/// `8`=Pushbike, `9/10/11`=Boat/Watercraft — verified from RAGE tables `0x00bed7f0`/`0x00bed810`
/// & bitmasks `0x62`/`0xe00`) and `is_submarine` comes from RAGE `0x04dd09f0(veh_entity_id)`.
#[inline]
unsafe fn local_ped_vehicle_info(base: usize, ped_ptr: usize) -> Option<(u8, bool)> {
    if ped_ptr == 0 {
        return None;
    }
    let entity_id = unsafe { *((ped_ptr + 0x9c) as *const u32) };
    let get_comp: unsafe extern "C" fn(u32) -> *const u8 =
        unsafe { std::mem::transmute(base + RVA_GET_PED_VEH_COMP) };
    let comp = unsafe { get_comp(entity_id) };
    if comp.is_null() {
        return None;
    }
    let flags = unsafe { *comp.add(0x10) };
    let veh_ptr = unsafe { *(comp.add(0x898) as *const usize) };
    if (flags & 0x20) == 0 || veh_ptr == 0 {
        return None;
    }
    let veh_type = unsafe { *((veh_ptr + 0xfa) as *const u8) };
    let veh_entity_id = unsafe { *((veh_ptr + 0x9c) as *const u32) };
    let is_sub_fn: unsafe extern "C" fn(u32) -> u8 =
        unsafe { std::mem::transmute(base + RVA_IS_VEH_SUBMARINE) };
    let is_sub = unsafe { is_sub_fn(veh_entity_id) } != 0;
    Some((veh_type, is_sub))
}

#[cold]
unsafe fn diag_log_active_actions(base: usize, tag: &str) {
    const PROBE_IDS: &[u32] = &[
        13, 14, 24, 25, 36, 37, 38, 39, 48, 49, 50, 51, 52, 53, 55, 56, 57, 58, 59, 71, 72, 73,
        74, 75, 77, 79, 86, 87, 89, 101, 129, 130, 148, 154, 162, 163, 165, 166, 168, 169, 170,
        173, 177, 178, 191, 218, 224, 230, 274, 277, 280, 290, 293, 294, 309, 362, 375, 400, 401,
        422, 460, 517, 518, 526, 532, 541, 560, 705, 746, 747, 773, 774, 775, 776, 777,
    ];
    let mut active = Vec::new();
    for &id in PROBE_IDS {
        if unsafe { is_action_enabled(base, id) } {
            active.push(id.to_string());
        }
    }
    for &(h, lbl) in &[
        (HASH_ACTION_PHONE_CAMERA, "h:0xbd38566b"),
        (HASH_ACTION_CELLPHONE_ZOOM, "h:0x8f87bfd6"),
        (HASH_ACTION_WHEEL_SIBLING_LB, "h:0xc294bf44"),
    ] {
        if let Some((node, _)) = unsafe { resolve_action_node_by_hash(base, h) } {
            if unsafe { is_action_node_enabled(base, node) } {
                let spec = unsafe { read_node_native_binding_spec(base, node) };
                active.push(format!("{lbl}({:?},arb={})", spec.kind, u8::from(spec.arbitrate)));
            }
        }
    }
    pc_log!("[KBM_DIAG] active_actions[{tag}]=[{}]", active.join(","));
}

/// Pure predicate deciding whether `apply_native_kbm_action` should dispatch RAGE's native
/// `[ActionNode + 0x34 / +0x38]` input-event listeners (`0x041c6040(node, null, 1)`), matching
/// `native_write_action` (`0x041c5e80`) + `trigger_eval` (`0x00ee9340`) semantics:
/// - `listener_count == 0` or `!wrote_any` or `|kbm_val| <= 1e-4` -> `false` (fast skip).
/// - `continuous_trigger == true` (`SimpleBinding` mode `6` `WHILE_DOWN`, e.g. hold-accessibility
///   `322/314/320/48`) -> `true` on every active tick so holding drives hold-QTE smoothly.
/// - `continuous_trigger == false` (edge-triggered `mode == 3` `ON_PRESS`, tap, heavy, e.g.
///   `321/313/317/309/310/311`) -> `true` ONLY on rising edges (`prev_was_zero &&
///   existing_before_write_zero`) so rapid mashing fires once per click while holding never
///   auto-completes tap-mash QTEs.
#[inline]
pub fn should_dispatch_action_input_event(
    listener_count: u32,
    continuous_trigger: bool,
    wrote_any: bool,
    kbm_val: f32,
    prev_was_zero: bool,
    existing_before_write_zero: bool,
) -> bool {
    if listener_count == 0 || !wrote_any || kbm_val.abs() <= 1e-4 {
        return false;
    }
    if continuous_trigger {
        true
    } else {
        prev_was_zero && existing_before_write_zero
    }
}

/// Inspects RAGE's own native binding list at `[ActionNode + 0x04 / +0x08]` (verified in
/// `0x0198c943` / `0x014f37c0` / `0x00ee8c00` / `0x00ee9340`) to determine whether this
/// `ActionNode` uses a continuous `WHILE_DOWN` trigger (`mode == 6`, `0x96d04da8`) vs an
/// edge/tap/hold-threshold trigger (`mode == 3`, `0x7a235616`, etc.). Zero hardcoded action IDs.
#[inline]
unsafe fn is_action_node_continuous_trigger(base: usize, node: *const u8) -> bool {
    let binding_cnt = unsafe { *(node.add(0x04) as *const u32) }.min(16);
    if binding_cnt == 0 {
        return false;
    }
    let bindings_ptr = unsafe { *(node.add(0x08) as *const *const *const u8) };
    if bindings_ptr.is_null() {
        return false;
    }
    let simple_vt = base + RVA_SIMPLE_BINDING_VT;
    for i in 0..(binding_cnt as usize) {
        let binding = unsafe { *bindings_ptr.add(i) };
        if binding.is_null() {
            continue;
        }
        let vt = unsafe { *(binding as *const usize) };
        if vt == simple_vt {
            let trig_cnt = unsafe { *(binding.add(0x4c) as *const u32) };
            let trig_ptr = unsafe { *(binding.add(0x50) as *const *const u32) };
            if trig_cnt > 0 && !trig_ptr.is_null() {
                let mode = unsafe { *trig_ptr };
                if mode == RAGE_TRIGGER_MODE_WHILE_DOWN {
                    return true;
                }
            }
        }
    }
    false
}

/// Pure classification of a RAGE `ActionNode`'s live `[node + 0x04 / +0x08]` trigger semantics,
/// read directly from RAGE's own `SimpleBinding` (`0x065b4c80`) and `SequenceBinding` (`0x065b4e00`)
/// definitions with ZERO hardcoded action IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeTriggerKind {
    /// Immediate passthrough while pressed (`SimpleBinding` `DOWN`/`JUST_PRESSED`/`WHILE_DOWN`,
    /// menu auto-repeat sequences, or 0 ms sequences).
    Immediate,
    /// Pure release-edge trigger (`SimpleBinding` `mode == 5 JUST_RELEASED`).
    JustReleased,
    /// Short-tap release trigger (`SequenceBinding`: `step[0]=JUST_PRESSED`,
    /// `step[1]=JUST_RELEASED` with `dur_ms > 0`, e.g. `72/73/347` 200ms, `310/323` 300ms).
    TapRelease { max_tap_ms: u16 },
    /// Hold-threshold trigger (`SequenceBinding`: `step[0]=JUST_PRESSED` + `step[1]=DOWN(dur_ms)`
    /// or 1-step `DOWN(dur_ms)`, e.g. `INPUT_PHONE_CAMERA 0xbd38566b` 250ms, `74` 150ms, `130` 250ms,
    /// `747` 200ms, `311/324` 300ms).
    Hold { hold_ms: u16, sustained: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeBindingSpec {
    pub kind: NativeTriggerKind,
    /// RAGE `[BindingDef + 0x08] != 0`: participates in `0x00eeae10` per-input priority arbitration.
    pub arbitrate: bool,
}

impl Default for NativeBindingSpec {
    fn default() -> Self {
        Self {
            kind: NativeTriggerKind::Immediate,
            arbitrate: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawSeqStep {
    pub mode: u32,
    pub dur_ms: u16,
    pub flags_2b: u8,
}

/// Pure, unit-testable classifier decoding RAGE's `SequenceStepDef` array (`stride 0x30`,
/// verified in `0x00eea0e0..0x00eea1f0`) into `NativeTriggerKind`.
#[inline]
pub fn classify_sequence_steps(steps: &[RawSeqStep]) -> NativeTriggerKind {
    if steps.len() >= 2 {
        let s0 = steps[0];
        let s1 = steps[1];
        // Checking `(s0.flags_2b & 0x04) == 0` keeps menu auto-repeat (`0x63e25320`, `s0.flags_2b == 0x04`)
        // and 0ms aim sequences (`0x254b1c19`, `s1.dur_ms == 0`) on 0 ms `Immediate` passthrough.
        if s0.mode == RAGE_TRIGGER_MODE_JUST_PRESSED
            && (s0.flags_2b & 0x04) == 0
            && s1.dur_ms > 0
        {
            if s1.mode == RAGE_TRIGGER_MODE_JUST_RELEASED {
                return NativeTriggerKind::TapRelease {
                    max_tap_ms: s1.dur_ms,
                };
            }
            if s1.mode == RAGE_TRIGGER_MODE_DOWN {
                return NativeTriggerKind::Hold {
                    hold_ms: s1.dur_ms,
                    sustained: (s1.flags_2b & 0x04) != 0,
                };
            }
        }
    } else if steps.len() == 1 {
        let s0 = steps[0];
        if s0.mode == RAGE_TRIGGER_MODE_DOWN && (s0.flags_2b & 0x04) == 0 && s0.dur_ms > 0 {
            return NativeTriggerKind::Hold {
                hold_ms: s0.dur_ms,
                sustained: (s0.flags_2b & 0x04) != 0,
            };
        }
    }
    NativeTriggerKind::Immediate
}

#[inline]
fn trigger_kind_rank(k: NativeTriggerKind) -> u8 {
    match k {
        NativeTriggerKind::Immediate => 0,
        NativeTriggerKind::JustReleased => 1,
        NativeTriggerKind::TapRelease { .. } => 2,
        NativeTriggerKind::Hold { .. } => 3,
    }
}

/// Reads an `ActionNode`'s live native binding spec directly from `[node + 0x04 / +0x08]`
/// (`SimpleBinding 0x065b4c80` & `SequenceBinding 0x065b4e00`). Zero hardcoded action IDs.
unsafe fn read_node_native_binding_spec(base: usize, node: *const u8) -> NativeBindingSpec {
    if base == 0 || node.is_null() {
        return NativeBindingSpec::default();
    }
    let binding_cnt = unsafe { *(node.add(0x04) as *const u32) }.min(16);
    if binding_cnt == 0 {
        return NativeBindingSpec::default();
    }
    let bindings_ptr = unsafe { *(node.add(0x08) as *const *const *const u8) };
    if bindings_ptr.is_null() {
        return NativeBindingSpec::default();
    }
    let simple_vt = base + RVA_SIMPLE_BINDING_VT;
    let seq_vt = base + RVA_SEQUENCE_BINDING_VT;
    let mut best = NativeBindingSpec::default();
    for i in 0..(binding_cnt as usize) {
        let binding = unsafe { *bindings_ptr.add(i) };
        if binding.is_null() {
            continue;
        }
        let vt = unsafe { *(binding as *const usize) };
        let cand = if vt == simple_vt {
            let def = unsafe { *(binding.add(0x08) as *const *const u8) };
            let arb = !def.is_null() && unsafe { *def.add(0x08) != 0 };
            let trig_cnt = unsafe { *(binding.add(0x4c) as *const u32) };
            let trig_ptr = unsafe { *(binding.add(0x50) as *const *const u32) };
            let kind = if trig_cnt > 0 && !trig_ptr.is_null() {
                let mode = unsafe { *trig_ptr };
                if mode == RAGE_TRIGGER_MODE_JUST_RELEASED {
                    NativeTriggerKind::JustReleased
                } else {
                    NativeTriggerKind::Immediate
                }
            } else {
                NativeTriggerKind::Immediate
            };
            NativeBindingSpec {
                kind,
                arbitrate: arb,
            }
        } else if vt == seq_vt {
            let def = unsafe { *(binding.add(0x08) as *const *const u8) };
            if def.is_null() {
                continue;
            }
            let arb = unsafe { *def.add(0x08) != 0 };
            let step_cnt = (unsafe { *(def.add(0x14) as *const u32) }).min(4) as usize;
            let steps_ptr = unsafe { *(def.add(0x18) as *const *const u8) };
            let kind = if step_cnt > 0 && !steps_ptr.is_null() {
                let mut raw = [RawSeqStep {
                    mode: 0,
                    dur_ms: 0,
                    flags_2b: 0,
                }; 4];
                for (s, dst) in raw.iter_mut().enumerate().take(step_cnt) {
                    let step = unsafe { steps_ptr.add(s * 0x30) };
                    let tcnt = unsafe { *(step.add(0x04) as *const u32) };
                    let tptr = unsafe { *(step.add(0x08) as *const *const u8) };
                    let mode = if tcnt > 0 && !tptr.is_null() {
                        unsafe { *(tptr.add(0x04) as *const u32) }
                    } else {
                        0
                    };
                    dst.mode = mode;
                    dst.dur_ms = unsafe { *(step.add(0x28) as *const u16) };
                    dst.flags_2b = unsafe { *step.add(0x2b) };
                }
                classify_sequence_steps(&raw[..step_cnt])
            } else {
                NativeTriggerKind::Immediate
            };
            NativeBindingSpec {
                kind,
                arbitrate: arb,
            }
        } else {
            continue;
        };
        if trigger_kind_rank(cand.kind) > trigger_kind_rank(best.kind) {
            best.kind = cand.kind;
            best.arbitrate |= cand.arbitrate;
        } else if trigger_kind_rank(cand.kind) == trigger_kind_rank(best.kind) {
            best.arbitrate |= cand.arbitrate;
        }
    }
    best
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GestureCandidate {
    pub node_key: u32,
    pub spec: NativeBindingSpec,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GestureEvent {
    None,
    LatchStart,
    HoldWin,
    TapRelease,
    JustReleased,
}

#[derive(Clone, Debug, Default)]
struct ActiveKeyGesture {
    pressed_since_ms: u32,
    arb_engaged: bool,
    hold_won: bool,
    saw_just_released: bool,
    latched_taps: Vec<(u32, u16)>,
    fired_oneshot_holds: Vec<u32>,
}

/// Pure, unit-testable per-key gesture arbiter mirroring RAGE's native `0x00eeae10` per-input
/// priority arbitration driven 100% by each `ActionNode`'s live `NativeBindingSpec`:
/// - When a PC key has BOTH an active `arb=true Hold` and at least one other active `arb=true`
///   competitor (`Immediate` / `TapRelease`) on the SAME PC key (e.g. `KEY_UP`: `0xbd38566b` 250ms
///   Hold vs `56` Phone; `Tab`: `74` 150ms Hold vs `72/73` Tap 200ms; `Z`: `130` 250ms vs `129`;
///   `Q`: `747` 200ms vs `746`), latches the tap competitor until release while timing the hold:
///   - Release before `hold_ms` -> emits latched tap cleanly on release (`TapRelease`), hold never fires.
///   - Held `>= hold_ms` -> wipes latched taps (`HoldWin`), emits hold sustained until physical release
///     (even if the competitor disables mid-hold when Phone Camera / Weapon Wheel opens).
/// - When PC separated Xbox-shared bindings onto different keys (no competing `arb=true Hold` on the
///   same PC key, e.g. `LMB` melee vs `R` heavy melee, or `56` alone in missions), passes through at
///   0 ms latency.
/// - Pure `JustReleased` (`SimpleBinding mode == 5`) always fires strictly on physical falling edge.
#[derive(Clone, Debug, Default)]
pub struct KbmKeyGestureArbiter {
    active: BTreeMap<InputCond, ActiveKeyGesture>,
}

impl KbmKeyGestureArbiter {
    pub fn reset(&mut self) {
        self.active.clear();
    }

    pub fn tracked_keys(&self, out: &mut [InputCond; 16]) -> usize {
        let mut n = 0usize;
        for &k in self.active.keys() {
            if n >= out.len() {
                break;
            }
            out[n] = k;
            n += 1;
        }
        n
    }

    pub fn eval_key(
        &mut self,
        key: InputCond,
        phys_down: bool,
        now_ms: u32,
        candidates: &[GestureCandidate],
        out_emit: &mut Vec<u32>,
    ) -> (GestureEvent, u32) {
        out_emit.clear();
        if !phys_down {
            let Some(entry) = self.active.remove(&key) else {
                return (GestureEvent::None, 0);
            };
            let elapsed = now_ms.wrapping_sub(entry.pressed_since_ms);
            let mut ev = GestureEvent::None;
            if entry.saw_just_released {
                for c in candidates {
                    if c.spec.kind == NativeTriggerKind::JustReleased
                        && !out_emit.contains(&c.node_key)
                    {
                        out_emit.push(c.node_key);
                        ev = GestureEvent::JustReleased;
                    }
                }
            }
            if entry.arb_engaged && !entry.hold_won {
                for &(latched_key, max_tap_ms) in &entry.latched_taps {
                    let still_valid = candidates.iter().any(|c| c.node_key == latched_key);
                    if still_valid
                        && (max_tap_ms == 0 || elapsed <= (max_tap_ms as u32))
                        && !out_emit.contains(&latched_key)
                    {
                        out_emit.push(latched_key);
                        ev = GestureEvent::TapRelease;
                    }
                }
            }
            return (ev, elapsed);
        }

        let has_arb_hold = candidates.iter().any(|c| {
            c.spec.arbitrate && matches!(c.spec.kind, NativeTriggerKind::Hold { .. })
        });
        let has_arb_comp = candidates.iter().any(|c| {
            c.spec.arbitrate && !matches!(c.spec.kind, NativeTriggerKind::Hold { .. })
        });
        let has_just_rel = candidates
            .iter()
            .any(|c| c.spec.kind == NativeTriggerKind::JustReleased);
        let arb_now = has_arb_hold && has_arb_comp;

        let is_new = !self.active.contains_key(&key);
        if is_new && !arb_now && !has_just_rel {
            for c in candidates {
                if !out_emit.contains(&c.node_key) {
                    out_emit.push(c.node_key);
                }
            }
            return (GestureEvent::None, 0);
        }

        let entry = self.active.entry(key).or_insert_with(|| ActiveKeyGesture {
            pressed_since_ms: now_ms,
            arb_engaged: arb_now,
            hold_won: false,
            saw_just_released: has_just_rel,
            latched_taps: Vec::new(),
            fired_oneshot_holds: Vec::new(),
        });
        if has_just_rel {
            entry.saw_just_released = true;
        }
        if arb_now {
            entry.arb_engaged = true;
        }
        let mut ev = if is_new && arb_now {
            GestureEvent::LatchStart
        } else {
            GestureEvent::None
        };
        if entry.arb_engaged && !entry.hold_won && !has_arb_hold {
            // Competing hold disabled mid-press before winning: drop arbitration and pass through.
            entry.arb_engaged = false;
            entry.latched_taps.clear();
        }
        let elapsed = now_ms.wrapping_sub(entry.pressed_since_ms);

        if entry.arb_engaged {
            for c in candidates {
                if c.spec.arbitrate {
                    if let NativeTriggerKind::Hold { hold_ms, .. } = c.spec.kind {
                        if elapsed >= (hold_ms as u32) && !entry.hold_won {
                            entry.hold_won = true;
                            entry.latched_taps.clear();
                            ev = GestureEvent::HoldWin;
                        }
                    }
                }
            }
        }

        for c in candidates {
            if c.spec.kind == NativeTriggerKind::JustReleased {
                continue;
            }
            if !entry.arb_engaged || !c.spec.arbitrate {
                if !out_emit.contains(&c.node_key) {
                    out_emit.push(c.node_key);
                }
                continue;
            }
            match c.spec.kind {
                NativeTriggerKind::Hold { hold_ms, sustained } => {
                    if elapsed >= (hold_ms as u32) {
                        if sustained {
                            if !out_emit.contains(&c.node_key) {
                                out_emit.push(c.node_key);
                            }
                        } else if !entry.fired_oneshot_holds.contains(&c.node_key) {
                            entry.fired_oneshot_holds.push(c.node_key);
                            if !out_emit.contains(&c.node_key) {
                                out_emit.push(c.node_key);
                            }
                        }
                    }
                }
                NativeTriggerKind::Immediate => {
                    if !entry.hold_won
                        && !entry.latched_taps.iter().any(|&(k, _)| k == c.node_key)
                    {
                        entry.latched_taps.push((c.node_key, 0));
                    }
                }
                NativeTriggerKind::TapRelease { max_tap_ms } => {
                    if !entry.hold_won
                        && !entry.latched_taps.iter().any(|&(k, _)| k == c.node_key)
                    {
                        entry.latched_taps.push((c.node_key, max_tap_ms));
                    }
                }
                NativeTriggerKind::JustReleased => {}
            }
        }
        (ev, elapsed)
    }
}

static KEY_GESTURE_ARBITER: OnceLock<Mutex<KbmKeyGestureArbiter>> = OnceLock::new();
fn key_gesture_arbiter() -> &'static Mutex<KbmKeyGestureArbiter> {
    KEY_GESTURE_ARBITER.get_or_init(|| Mutex::new(KbmKeyGestureArbiter::default()))
}

/// Pure, unit-testable release-required latch suppressing `86 INPUT_COVER` whenever an active
/// on-screen contextual prompt shares `86`'s PC key (`Q` by default).
///
/// Guarantees:
/// 1. When no conflicting on-screen prompt is visible, `Q` triggers `86 INPUT_COVER` at 0 ms.
/// 2. When a conflicting prompt (e.g. Gun Shop Weapon Locker `[Q] 装备`) IS visible on screen,
///    pressing/holding `Q` suppresses `86` AND latches `require_release = true` until `Q` is
///    physically released — so even after `[Q] 装备`'s hold ring completes and disappears while
///    `Q` is still held, the ped never snaps into cover.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CoverPromptSuppressor {
    pub require_release: bool,
}

impl CoverPromptSuppressor {
    #[inline]
    pub fn reset(&mut self) {
        self.require_release = false;
    }

    #[inline]
    pub fn should_suppress(
        &mut self,
        cover_key_down: bool,
        conflicting_prompt_visible: bool,
    ) -> bool {
        if !cover_key_down {
            self.require_release = false;
            return false;
        }
        if conflicting_prompt_visible {
            self.require_release = true;
            return true;
        }
        self.require_release
    }
}

static COVER_PROMPT_SUPPRESSOR: OnceLock<Mutex<CoverPromptSuppressor>> = OnceLock::new();
fn cover_prompt_suppressor() -> &'static Mutex<CoverPromptSuppressor> {
    COVER_PROMPT_SUPPRESSOR.get_or_init(|| Mutex::new(CoverPromptSuppressor::default()))
}

/// Pure, unit-testable release-required latch suppressing conflicting `R`-bound actions
/// (`89 INPUT_RELOAD`, `311 INPUT_MELEE_ATTACK_HEAVY`, `324 INPUT_MELEE_GRAPPLE_ATTACK_HEAVY`,
/// `836 INPUT_SHOVE`, and `UNNAMED_X`) while `KICK_DOOR` (`0xbec87661`) is active and until `R`
/// is physically released — mirroring RAGE's Xbox `X` arbitration (`0x036b1840` / `0x036b90c0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KickDoorRKeySuppressor {
    pub require_release: bool,
}

impl KickDoorRKeySuppressor {
    #[inline]
    pub fn reset(&mut self) {
        self.require_release = false;
    }

    #[inline]
    pub fn should_suppress(&mut self, r_key_down: bool, kick_door_active: bool) -> bool {
        if !r_key_down {
            self.require_release = false;
            return false;
        }
        if kick_door_active {
            self.require_release = true;
            return true;
        }
        self.require_release
    }
}

/// Returns `true` iff `action_id` is an `R`-bound action that must yield to `KICK_DOOR` (`308`)
/// while `kick_door_r_suppressed` is latched. Custom non-`R` rebinds (e.g. `89` rebound to `T`)
/// are never suppressed.
#[inline]
pub fn is_kick_door_r_suppressed_action(
    action_id: u32,
    active_cond: InputCond,
    kick_door_r_suppressed: bool,
) -> bool {
    kick_door_r_suppressed
        && active_cond == InputCond::Key(b'R' as u16)
        && matches!(action_id, 89 | 311 | 324 | 836)
}

static KICK_DOOR_R_SUPPRESSOR: OnceLock<Mutex<KickDoorRKeySuppressor>> = OnceLock::new();
fn kick_door_r_suppressor() -> &'static Mutex<KickDoorRKeySuppressor> {
    KICK_DOOR_R_SUPPRESSOR.get_or_init(|| Mutex::new(KickDoorRKeySuppressor::default()))
}

static KICK_DOOR_PROMPT_ACTIVE: AtomicBool = AtomicBool::new(false);

#[inline]
pub fn is_kick_door_prompt_active() -> bool {
    KICK_DOOR_PROMPT_ACTIVE.load(Ordering::Acquire)
}

/// Pure, unit-testable release-latch guard for Exterior Vehicle Break-In (`Slim Jim` / `Key Cloner`
/// + `Smash Window`), ensuring:
/// 1. Holding `F` from Step 1 (door-handle check) into the break-in choice screen NEVER fires
///    `211 INPUT_VEH_SMASH_WINDOW` (`F`) until `F` is physically released first.
/// 2. Holding `R` to select & run Slim Jim / Key Cloner suppresses conflicting `R`-bound world
///    actions (`89/149/164/311/324/703/765/836` & `UNNAMED_X`) until `R` is physically released.
/// 3. Completing Exterior Vehicle Lockpick (`ltype 1/2/3`) arms `hotwire_require_r_release` until
///    `R` is physically released so entering the driver seat NEVER auto-starts Interior Car Hotwire
///    (`ltype 5/6`) on the same unbroken `R` press.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VehBreakinGuardState {
    pub prev_breakin_prompt_active: bool,
    pub smash_f_require_release: bool,
    pub r_suppress_require_release: bool,
    pub hotwire_require_r_release: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VehBreakinGuardOut {
    pub suppress_smash_f: bool,
    pub suppress_r_conflicts: bool,
    pub block_hotwire_until_r_release: bool,
}

impl VehBreakinGuardState {
    #[inline]
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    #[inline]
    pub fn arm_hotwire_release_latch(&mut self) {
        self.hotwire_require_r_release = true;
    }

    #[inline]
    pub fn step(
        &mut self,
        any_breakin_prompt_active: bool,
        r_owned_by_veh_breakin: bool,
        f_down: bool,
        r_down: bool,
    ) -> VehBreakinGuardOut {
        if any_breakin_prompt_active && !self.prev_breakin_prompt_active && f_down {
            self.smash_f_require_release = true;
        }
        if !f_down {
            self.smash_f_require_release = false;
        }
        self.prev_breakin_prompt_active = any_breakin_prompt_active;

        if !r_down {
            self.r_suppress_require_release = false;
            self.hotwire_require_r_release = false;
        } else if r_owned_by_veh_breakin {
            self.r_suppress_require_release = true;
        }

        VehBreakinGuardOut {
            suppress_smash_f: self.smash_f_require_release && f_down,
            suppress_r_conflicts: r_down
                && (r_owned_by_veh_breakin || self.r_suppress_require_release),
            block_hotwire_until_r_release: self.hotwire_require_r_release,
        }
    }
}

/// Returns `true` iff `action_id` is an `R`-bound world/vehicle action that must yield to
/// Vehicle Break-In Hold-`R` (`Slim Jim` / `Key Cloner`) while `veh_breakin_r_suppressed` is latched.
/// Custom non-`R` user rebinds are never suppressed.
#[inline]
pub fn is_veh_breakin_r_suppressed_action(
    action_id: u32,
    active_cond: InputCond,
    veh_breakin_r_suppressed: bool,
) -> bool {
    veh_breakin_r_suppressed
        && active_cond == InputCond::Key(b'R' as u16)
        && matches!(action_id, 89 | 149 | 164 | 311 | 324 | 703 | 765 | 836)
}

static VEH_BREAKIN_GUARD: OnceLock<Mutex<VehBreakinGuardState>> = OnceLock::new();
fn veh_breakin_guard() -> &'static Mutex<VehBreakinGuardState> {
    VEH_BREAKIN_GUARD.get_or_init(|| Mutex::new(VehBreakinGuardState::default()))
}

static VEH_BREAKIN_TOOL_PROMPT_MASK: AtomicU8 = AtomicU8::new(0);

#[inline]
pub fn veh_breakin_tool_prompt_mask() -> u8 {
    VEH_BREAKIN_TOOL_PROMPT_MASK.load(Ordering::Acquire)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct VehBreakinPrompts {
    tool_50: bool,
    tool_694: bool,
    smash_211: bool,
}

/// Read-only self-locking lookup against RAGE's native `g_PlayerActionPromptManager` (`0x0a9b3e18`).
/// Guarded by `module_covers_rva` for unit-test safety.
unsafe fn query_player_action_prompt_active(base: usize, prompt_hash: u32) -> bool {
    if !unsafe { crate::pc_kbm_icons::module_covers_rva(base, RVA_PLAYER_ACTION_PROMPT_MGR + 8) } {
        return false;
    }
    let mgr = unsafe { *((base + RVA_PLAYER_ACTION_PROMPT_MGR) as *const *mut u8) };
    if mgr.is_null() {
        return false;
    }
    let find_fn: unsafe extern "C" fn(*mut u8, u32) -> *const u8 =
        unsafe { std::mem::transmute(base + RVA_PLAYER_ACTION_PROMPT_FIND) };
    let prompt = unsafe { find_fn(mgr, prompt_hash) };
    if prompt.is_null() {
        return false;
    }
    let is_active_fn: unsafe extern "C" fn(*const u8) -> u8 =
        unsafe { std::mem::transmute(base + RVA_PLAYER_ACTION_PROMPT_IS_ACTIVE) };
    unsafe { is_active_fn(prompt) != 0 }
}

/// Queries RAGE's native `g_PlayerActionPromptManager` (`0x0a9b3e18`) via self-locking leaf
/// `0x00040480(mgr, 0xbec87661)` + `0x04f9fed0(prompt)` to check whether `KICK_DOOR` ("硬闯")
/// is currently active. Guarded by `module_covers_rva` for unit-test safety.
unsafe fn query_kick_door_prompt_active(base: usize) -> bool {
    unsafe { query_player_action_prompt_active(base, HASH_PROMPT_KICK_DOOR) }
}

/// Queries RAGE's native `g_PlayerActionPromptManager` (`0x0a9b3e18`) for all 5 Vehicle Break-In
/// prompts (`Slim Jim`, `Key Cloner`, `Scripted Key Cloner`, `Smash Window` select/active).
unsafe fn query_veh_breakin_prompts(base: usize) -> VehBreakinPrompts {
    if !unsafe { crate::pc_kbm_icons::module_covers_rva(base, RVA_PLAYER_ACTION_PROMPT_MGR + 8) } {
        return VehBreakinPrompts::default();
    }
    let mgr = unsafe { *((base + RVA_PLAYER_ACTION_PROMPT_MGR) as *const *mut u8) };
    if mgr.is_null() {
        return VehBreakinPrompts::default();
    }
    let find_fn: unsafe extern "C" fn(*mut u8, u32) -> *const u8 =
        unsafe { std::mem::transmute(base + RVA_PLAYER_ACTION_PROMPT_FIND) };
    let is_active_fn: unsafe extern "C" fn(*const u8) -> u8 =
        unsafe { std::mem::transmute(base + RVA_PLAYER_ACTION_PROMPT_IS_ACTIVE) };
    let active = |h: u32| -> bool {
        let p = unsafe { find_fn(mgr, h) };
        !p.is_null() && unsafe { is_active_fn(p) != 0 }
    };
    VehBreakinPrompts {
        tool_50: active(HASH_PROMPT_VEH_SLIM_JIM) || active(HASH_PROMPT_VEH_CLONE_KEY),
        tool_694: active(HASH_PROMPT_VEH_CLONE_KEY_694),
        smash_211: active(HASH_PROMPT_VEH_SMASH_SELECT) || active(HASH_PROMPT_VEH_SMASH_ACTIVE),
    }
}

#[inline]
fn action_matches_cond(cfg: &KbmConfig, aid: u32, target: InputCond) -> bool {
    if target == InputCond::None {
        return false;
    }
    if let Some(&idx) = cfg.action_index.get(&aid) {
        let b = &cfg.digital[idx];
        return b.primary == target || b.secondary == target;
    }
    for grp in UNNAMED_P_DIGITAL_FALLBACKS {
        if grp.ids.contains(&aid) {
            return grp.primary == target || grp.secondary == target;
        }
    }
    false
}

#[derive(Clone, Copy, Debug)]
struct PromptSnapshotItem {
    hash_d4: u32,
    idx_d0: u16,
    gen_d2: u8,
    en_10: u8,
    text_len: u8,
    text: [u8; 64],
}

/// Parses `~INPUT_...~` / `~INPUTHC_0x...~` tokens from a prompt label and returns the first
/// resolved `action_id` not in `exclude_aids` whose live PC binding matches `target_cond`.
fn match_prompt_text_tokens_with<F>(
    cfg: &KbmConfig,
    text: &[u8],
    target_cond: InputCond,
    exclude_aids: &[u32],
    resolve_hash: F,
) -> Option<u32>
where
    F: Fn(u32) -> Option<u32>,
{
    let mut i = 0usize;
    while i < text.len() {
        if text[i] != b'~' {
            i += 1;
            continue;
        }
        let start = i + 1;
        let mut end = start;
        while end < text.len() && text[end] != b'~' && text[end] != 0 {
            end += 1;
        }
        if end < text.len() && text[end] == b'~' && end > start {
            if let Ok(tok) = std::str::from_utf8(&text[start..end]) {
                let t = tok.split('|').next().unwrap_or("").trim();
                let hash = if t.len() > 10 && t[..10].eq_ignore_ascii_case("INPUTHC_0x") {
                    u32::from_str_radix(&t[10..], 16).ok()
                } else if t.len() > 6 && t[..6].eq_ignore_ascii_case("INPUT_") {
                    Some(crate::pc_kbm_icons::joaat_lower_bytes(t.as_bytes()))
                } else {
                    None
                };
                if let Some(h) = hash {
                    if let Some(aid) = resolve_hash(h) {
                        if !exclude_aids.contains(&aid) && action_matches_cond(cfg, aid, target_cond)
                        {
                            return Some(aid);
                        }
                    }
                }
            }
            i = end + 1;
        } else {
            break;
        }
    }
    None
}

fn match_prompt_text_tokens(
    cfg: &KbmConfig,
    text: &[u8],
    target_cond: InputCond,
    exclude_aids: &[u32],
) -> Option<u32> {
    match_prompt_text_tokens_with(
        cfg,
        text,
        target_cond,
        exclude_aids,
        crate::pc_kbm_icons::lookup_action_id_by_hash,
    )
}

/// Inspects RAGE's native active on-screen contextual prompt state ONLY when `cover_key_down` is
/// true:
/// 1. `g_PromptManager` (`0x078aef30`, locked briefly via `0x00004b40` / `0x04d9dab0` as a pure leaf
///    lock with zero nested `ActionMapper` calls) — checks top layer of every group in both `atMap`
///    tables matching `0x0059d960` / `0x056fb6a0` (`visible == 1 && text[0] != 0`).
/// 2. 2-slot HUD prompt widget (`0x074dd958`, verified `0x05727160`, visible iff `[+0x165] == 1`).
/// 3. Script LB fallback (`705 INPUT_SCRIPT_LB`, which is disabled in normal free roam).
/// Returns `Some((source_tag, matched_aid))` iff any visible prompt (`!exclude_aids.contains(&aid)`)
/// shares `target_cond`.
unsafe fn find_active_prompt_sharing_cond(
    base: usize,
    cfg: &KbmConfig,
    target_cond: InputCond,
    exclude_aids: &[u32],
    log_diag: bool,
) -> Option<(&'static str, u32)> {
    if base == 0 || target_cond == InputCond::None {
        return None;
    }

    // 1. Copy visible prompts out of `g_PromptManager` under its leaf lock (zero calls into
    //    `ActionMapper` while holding `mgr + 0x58` to guarantee zero lock-order inversion).
    let mut items = [PromptSnapshotItem {
        hash_d4: 0,
        idx_d0: 0,
        gen_d2: 0,
        en_10: 0,
        text_len: 0,
        text: [0u8; 64],
    }; 16];
    let mut item_cnt = 0usize;
    let mgr = unsafe { *((base + RVA_PROMPT_MGR_PTR) as *const *mut u8) };
    if !mgr.is_null() {
        let lock_fn: unsafe extern "C" fn(*mut u8) =
            unsafe { std::mem::transmute(base + RVA_PROMPT_MGR_LOCK) };
        let unlock_fn: unsafe extern "C" fn(*mut u8) =
            unsafe { std::mem::transmute(base + RVA_PROMPT_MGR_UNLOCK) };
        let cs_ptr = unsafe { mgr.add(0x58) };
        unsafe { lock_fn(cs_ptr) };
        let maps: [(usize, usize); 2] = [(0x08, 0x10), (0x40, 0x48)];
        for (buckets_off, count_off) in maps {
            if item_cnt >= items.len() {
                break;
            }
            let buckets = unsafe { *(mgr.add(buckets_off) as *const *const *const u8) };
            let nbuckets = (unsafe { *(mgr.add(count_off) as *const u32) }).min(256) as usize;
            if buckets.is_null() || nbuckets == 0 {
                continue;
            }
            for b in 0..nbuckets {
                let mut node = unsafe { *buckets.add(b) };
                let mut chain_guard = 0usize;
                while !node.is_null() && chain_guard < 32 && item_cnt < items.len() {
                    chain_guard += 1;
                    let group = unsafe { *(node.add(0x08) as *const *const u8) };
                    node = unsafe { *(node.add(0x10) as *const *const u8) };
                    if group.is_null() {
                        continue;
                    }
                    let sub_arr = unsafe { *(group.add(0x08) as *const *const u8) };
                    let sub_cnt = unsafe { *(group.add(0x10) as *const u16) } as usize;
                    if sub_arr.is_null() || sub_cnt == 0 || sub_cnt > 64 {
                        continue;
                    }
                    // Top active layer (`0x00cabcc0`: `top = sub_arr + (sub_cnt - 1) * 0x18`)
                    let top = unsafe { sub_arr.add((sub_cnt - 1) * 0x18) };
                    let filter_hash = unsafe { *(top as *const u32) };
                    let prompt_ptrs = unsafe { *(top.add(0x08) as *const *const *const u8) };
                    let prompt_cnt =
                        (unsafe { *(top.add(0x10) as *const u16) } as usize).min(32);
                    if prompt_ptrs.is_null() || prompt_cnt == 0 {
                        continue;
                    }
                    for j in 0..prompt_cnt {
                        if item_cnt >= items.len() {
                            break;
                        }
                        let p = unsafe { *prompt_ptrs.add(j) };
                        if p.is_null() {
                            continue;
                        }
                        if filter_hash != 0 && unsafe { *(p.add(0x0c) as *const u32) } != filter_hash
                        {
                            continue;
                        }
                        // Exact HUD filter (`0x056fb6af..0x056fb6bd`): `visible == 1 && text[0] != 0`
                        let vis = unsafe { *p.add(0xdc) };
                        let first_ch = unsafe { *p.add(0x1a) };
                        if vis != 1 || first_ch == 0 {
                            continue;
                        }
                        let en_10 = unsafe { *p.add(0x10) };
                        let mut text = [0u8; 64];
                        let mut tlen = 0usize;
                        while tlen < text.len() {
                            let c = unsafe { *p.add(0x1a + tlen) };
                            if c == 0 {
                                break;
                            }
                            text[tlen] = c;
                            tlen += 1;
                        }
                        items[item_cnt] = PromptSnapshotItem {
                            hash_d4: unsafe { *(p.add(0xd4) as *const u32) },
                            idx_d0: unsafe { *(p.add(0xd0) as *const u16) },
                            gen_d2: unsafe { *p.add(0xd2) },
                            en_10,
                            text_len: tlen as u8,
                            text,
                        };
                        item_cnt += 1;
                    }
                }
            }
        }
        unsafe { unlock_fn(cs_ptr) };
    }

    if log_diag {
        let mut desc = Vec::new();
        for it in &items[..item_cnt] {
            let txt = std::str::from_utf8(&it.text[..it.text_len as usize])
                .unwrap_or("")
                .replace('\n', " ");
            let aid_h = if it.hash_d4 != 0 {
                crate::pc_kbm_icons::lookup_action_id_by_hash(it.hash_d4)
            } else if it.idx_d0 != 0 && it.gen_d2 != 0 {
                unsafe { resolve_action_id_from_handle(base, it.idx_d0, it.gen_d2) }
            } else {
                None
            };
            desc.push(format!(
                "(d4={:#x},h={}:{:#x},en={},aid={:?},txt='{}')",
                it.hash_d4, it.idx_d0, it.gen_d2, it.en_10, aid_h, txt
            ));
        }
        let w2 = (base + RVA_HUD_PROMPT_WIDGET_2SLOT) as *const u8;
        let w2_vis = unsafe { *w2.add(0x165) };
        let w2_k0 = unsafe { *(w2.add(0x1d4) as *const u32) };
        let w2_k1 = unsafe { *(w2.add(0x204) as *const u32) };
        pc_log!(
            "[KBM_DIAG] prompt_scan target={target_cond:?} mgr_vis_cnt={item_cnt} items=[{}] w2=(vis={w2_vis},k0={w2_k0},k1={w2_k1}) en705={}",
            desc.join(";"),
            u8::from(unsafe { is_action_enabled(base, 705) })
        );
    }

    for it in &items[..item_cnt] {
        // Require enabled (`en_10 == 1`, verified in `0x02254fd5`) so greyed-out/inactive prompts
        // never lock out Cover.
        if it.en_10 != 1 {
            continue;
        }
        let resolved_aid = if it.hash_d4 != 0 {
            crate::pc_kbm_icons::lookup_action_id_by_hash(it.hash_d4)
        } else if it.idx_d0 != 0 && it.gen_d2 != 0 {
            unsafe { resolve_action_id_from_handle(base, it.idx_d0, it.gen_d2) }
        } else {
            None
        };
        if let Some(aid) = resolved_aid {
            if !exclude_aids.contains(&aid)
                && action_matches_cond(cfg, aid, target_cond)
                && unsafe { is_action_enabled(base, aid) }
            {
                return Some(("prompt_mgr", aid));
            }
        }
        if let Some(aid) = match_prompt_text_tokens(
            cfg,
            &it.text[..it.text_len as usize],
            target_cond,
            exclude_aids,
        ) {
            if unsafe { is_action_enabled(base, aid) } {
                return Some(("prompt_mgr_tok", aid));
            }
        }
    }

    // 2. RAGE 2-slot HUD contextual prompt widget (`0x074dd958`, verified `0x05727160`):
    let widget = (base + RVA_HUD_PROMPT_WIDGET_2SLOT) as *const u8;
    if unsafe { *widget.add(0x165) } == 1 {
        let slots: [(usize, usize, usize, usize); 2] = [
            (0x1d4, 0x1ac, 0x1c8, 0x1d0),
            (0x204, 0x1dc, 0x1f8, 0x200),
        ];
        for (kind_off, list_off, hash_off, aid_off) in slots {
            let kind = unsafe { *(widget.add(kind_off) as *const u32) };
            match kind {
                1 => {
                    let list = unsafe { widget.add(list_off) };
                    let cnt = (unsafe { *(list.add(0x18) as *const i32) }).clamp(0, 6) as usize;
                    for k in 0..cnt {
                        let idx = unsafe { *(list.add(k * 4) as *const u16) };
                        let hgen = unsafe { *list.add(k * 4 + 2) };
                        if let Some(aid) = unsafe { resolve_action_id_from_handle(base, idx, hgen) }
                        {
                            if !exclude_aids.contains(&aid)
                                && action_matches_cond(cfg, aid, target_cond)
                                && unsafe { is_action_enabled(base, aid) }
                            {
                                return Some(("hud_2slot_list", aid));
                            }
                        }
                    }
                }
                2 => {
                    let hash = unsafe { *(widget.add(hash_off) as *const u32) };
                    if let Some(aid) = crate::pc_kbm_icons::lookup_action_id_by_hash(hash) {
                        if !exclude_aids.contains(&aid)
                            && action_matches_cond(cfg, aid, target_cond)
                            && unsafe { is_action_enabled(base, aid) }
                        {
                            return Some(("hud_2slot_hash", aid));
                        }
                    }
                }
                4 => {
                    let aid = unsafe { *(widget.add(aid_off) as *const u32) };
                    if aid < MAX_ACTION_ID
                        && !exclude_aids.contains(&aid)
                        && action_matches_cond(cfg, aid, target_cond)
                        && unsafe { is_action_enabled(base, aid) }
                    {
                        return Some(("hud_2slot_id", aid));
                    }
                }
                _ => {}
            }
        }
    }

    // 3. Script LB fallback (`705 INPUT_SCRIPT_LB`, strictly disabled in normal free roam).
    if !exclude_aids.contains(&705)
        && action_matches_cond(cfg, 705, target_cond)
        && unsafe { is_action_enabled(base, 705) }
    {
        return Some(("script_lb_705", 705));
    }

    None
}

#[allow(clippy::too_many_arguments)]
unsafe fn apply_native_kbm_action(
    base: usize,
    action_id: u32,
    name: &'static str,
    kbm_val: f32,
    source_tag: &'static str,
    tick_byte: u8,
    read_flag: u32,
    edge_qpc: i64,
    diag_on: bool,
) -> bool {
    let Some((node, handle_u32)) = (unsafe { resolve_action_node(base, action_id) }) else {
        return false;
    };
    unsafe {
        apply_native_kbm_node(
            base,
            node,
            handle_u32,
            action_id,
            name,
            kbm_val,
            source_tag,
            tick_byte,
            read_flag,
            edge_qpc,
            diag_on,
        )
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn apply_native_kbm_node(
    base: usize,
    node: *mut u8,
    handle_u32: u32,
    diag_id: u32,
    name: &'static str,
    kbm_val: f32,
    source_tag: &'static str,
    tick_byte: u8,
    read_flag: u32,
    edge_qpc: i64,
    diag_on: bool,
) -> bool {
    if node.is_null() {
        return false;
    }
    let flags = unsafe { *node.add(0x158) };
    if (flags & 2) == 0 {
        if diag_on {
            kbm_diag().lock().blocked_inactive_ctx += 1;
        }
        return false;
    }

    let val_state = unsafe { node.add(0xd0) };
    let is_en: unsafe extern "C" fn(*const u8) -> u8 =
        unsafe { std::mem::transmute(base + RVA_ACTION_IS_ENABLED) };
    if unsafe { is_en(val_state) } == 0 {
        if diag_on {
            kbm_diag().lock().blocked_disabled += 1;
        }
        return false;
    }

    let node_tick = unsafe { *node.add(0x114) };
    let num_channels = unsafe { *(val_state.add(4) as *const u32) }.clamp(1, 8);
    let channels_ptr = unsafe { *(val_state.add(8) as *const *mut u8) };
    let (prev_was_zero, existing_before_write_zero) = if node_tick != tick_byte {
        // Before `step_tick(tick_byte)`, the previous tick's value lives in `ch[0].cur (+0x04)`
        // iff `node_tick + 1 == tick_byte`; otherwise the node was idle on the previous tick.
        let prev_zero = if channels_ptr.is_null() || node_tick.wrapping_add(1) != tick_byte {
            true
        } else {
            unsafe { *(channels_ptr.add(0x04) as *const f32) }.abs() <= 1e-4
        };
        (prev_zero, true)
    } else if channels_ptr.is_null() {
        (true, true)
    } else {
        let prev_v = unsafe { *(channels_ptr.add(0x0c) as *const f32) };
        let cur_v = unsafe { *(channels_ptr.add(0x04) as *const f32) };
        (prev_v.abs() <= 1e-4, cur_v.abs() <= 1e-4)
    };
    let get_cur: unsafe extern "C" fn(*const u8, u32, u32) -> f32 =
        unsafe { std::mem::transmute(base + RVA_ACTION_GET_CUR_VAL) };
    let write_val: unsafe extern "C" fn(*mut u8, u32, f32, u32) =
        unsafe { std::mem::transmute(base + RVA_ACTION_WRITE_VAL) };
    let mut wrote_any = false;
    let mut pad_won_val = 0.0f32;

    if node_tick != tick_byte {
        // Write into each channel's pending slot (+0x10 src, +0x14 val) BEFORE calling `step_tick`
        // (`0x00a04c00` -> `0x00a04d40`). This lets RAGE's history ring (`0x00a04ed0`) merge
        // sustained holds in-place instead of pushing a 0.0 gap every frame, preserving native
        // `IsHeldForDuration` (`0x043a2560`) across arbitrary hold durations (e.g., modal
        // confirmation Hold-ENTER `670`, Settings Restore-All Hold-Y `399`, Cutscene Skip `39`).
        if !channels_ptr.is_null() {
            for ch in 0..num_channels {
                let ch_ptr = unsafe { channels_ptr.add((ch as usize) * 0x30) };
                let pending_val = unsafe { *(ch_ptr.add(0x14) as *const f32) };
                if kbm_val.abs() > pending_val.abs() {
                    unsafe {
                        *(ch_ptr.add(0x10) as *mut u32) = 0u32;
                        *(ch_ptr.add(0x14) as *mut f32) = kbm_val;
                    }
                    wrote_any = true;
                } else if pending_val != 0.0 && pad_won_val == 0.0 {
                    pad_won_val = pending_val;
                }
            }
        }
        let step_tick: unsafe extern "C" fn(*mut u8, u8) =
            unsafe { std::mem::transmute(base + RVA_ACTION_STEP_TICK) };
        unsafe {
            step_tick(val_state, tick_byte);
            *node.add(0x158) &= !1u8;
        }
        if !wrote_any {
            // Fallback if channels_ptr was null or pad already held higher value: check live value.
            for ch in 0..num_channels {
                let existing = unsafe { get_cur(val_state, ch, read_flag | 8) };
                if kbm_val.abs() > existing.abs() {
                    unsafe { write_val(val_state, ch, kbm_val, 0u32) };
                    wrote_any = true;
                } else if existing != 0.0 && pad_won_val == 0.0 {
                    pad_won_val = existing;
                }
            }
        }
    } else {
        for ch in 0..num_channels {
            let existing = unsafe { get_cur(val_state, ch, read_flag | 8) };
            if kbm_val.abs() > existing.abs() {
                unsafe {
                    write_val(val_state, ch, kbm_val, 0u32);
                }
                wrote_any = true;
            } else if existing != 0.0 && pad_won_val == 0.0 {
                pad_won_val = existing;
            }
        }
    }
    if wrote_any {
        let add_cur_dirty: unsafe extern "C" fn(*const u32) =
            unsafe { std::mem::transmute(base + RVA_ACTION_ADD_CUR_DIRTY) };
        let add_next_dirty: unsafe extern "C" fn(*mut u8, *const u32) =
            unsafe { std::mem::transmute(base + RVA_ACTION_ADD_NEXT_DIRTY) };
        let mapper = (base + RVA_ACTION_MAPPER) as *mut u8;
        unsafe {
            *node.add(0x158) |= 1u8;
            add_cur_dirty(&handle_u32);
            add_next_dirty(mapper, &handle_u32);
        }
        // Dispatch RAGE's native `[ActionNode + 0x34 / +0x38]` input-event listeners (`0x041c6040`),
        // matching `native_write_action` (`0x041c5e80`). Only nodes with registered listeners pay
        // this path (grapple/QTE struggle meter `0x046558a0/0x046558c0`, melee buffer `0x04639240`).
        let listener_cnt = unsafe { *(node.add(0x34) as *const u32) };
        let continuous = if listener_cnt != 0 {
            unsafe { is_action_node_continuous_trigger(base, node) }
        } else {
            false
        };
        if should_dispatch_action_input_event(
            listener_cnt,
            continuous,
            wrote_any,
            kbm_val,
            prev_was_zero,
            existing_before_write_zero,
        ) {
            let dispatch_ev: unsafe extern "C" fn(*mut u8, *const u8, u32) =
                unsafe { std::mem::transmute(base + RVA_ACTION_DISPATCH_INPUT_EVENT) };
            unsafe { dispatch_ev(node, std::ptr::null(), 1u32) };
            if diag_on {
                let mut d = kbm_diag().lock();
                d.input_event_dispatches += 1;
                let ec = d.per_action_events.entry(diag_id).or_insert(0);
                *ec += 1;
                let ec_val = *ec;
                drop(d);
                if kbm_diag_verbose_enabled() && (ec_val <= 12 || ec_val % 25 == 0) {
                    pc_log!(
                        "[KBM_DIAG_V] INPUT_EVENT aid={diag_id} name={name} cnt={listener_cnt} cont={} prev0={} ev#={ec_val}",
                        u8::from(continuous),
                        u8::from(prev_was_zero),
                    );
                }
            }
        }
        if diag_on {
            let mut d = kbm_diag().lock();
            d.kb_action_writes += 1;
            d.note_action_write(diag_id, name, kbm_val, source_tag, edge_qpc);
        }
    } else if diag_on && pad_won_val != 0.0 {
        let mut d = kbm_diag().lock();
        d.pad_action_wins += 1;
        d.note_first_action(diag_id, name, pad_won_val, "pad");
    }
    wrote_any
}

/// Compile-time static fallback table for unnamed contextual / script / inspect / minigame digital
/// actions extracted offline from `data.rpf` `P`, matching `pc_icon_id_for_xbox_fallback` 1:1.
/// Excludes all named actions bound in `pc_kbm_config.rs` (`308..313/315..317/321..324` live in
/// `pc_kbm_config.rs` with atomic mirroring; LT/RT melee/grapple triggers `307/314/318..320` live
/// in `UNNAMED_LT`/`UNNAMED_RT` below so stealth grab `[LMB] 抓住` and grapple combat work with
/// 1:1 icon parity without leaking Esc).
/// Every write is gated by `apply_native_kbm_action` (`flags & 2 != 0 && is_action_enabled`),
/// so only actions actively enabled by RAGE's current scene context receive input.
#[derive(Clone, Copy)]
struct UnnamedFallbackGroup {
    primary: InputCond,
    secondary: InputCond,
    gate: ContextGate,
    tag: &'static str,
    ids: &'static [u32],
}

const UNNAMED_B_IDS: &[u32] = &[
    22, 64, 107, 118, 209, 214, 216, 289, 545, 551, 595, 598, 608, 652, 653, 734, 764, 839, 846,
];

const UNNAMED_P_DIGITAL_FALLBACKS: &[UnnamedFallbackGroup] = &[
    // Y -> F (e.g. apartment inspect / container check `677`, `536`, `605`, `599/600`, `680/694/696`)
    UnnamedFallbackGroup {
        primary: InputCond::Key(b'F' as u16),
        secondary: InputCond::None,
        gate: ContextGate::World3D,
        tag: "UNNAMED_Y",
        ids: &[
            19, 76, 78, 119, 122, 213, 217, 336, 527, 536, 554, 599, 600, 605, 638, 663, 677, 680,
            694, 696, 763, 771, 845,
        ],
    },
    // A -> Enter (never Spacebar in World3D so Jump never triggers contextual A prompts)
    UnnamedFallbackGroup {
        primary: InputCond::KeyNoAlt(KEY_ENTER),
        secondary: InputCond::None,
        gate: ContextGate::World3D,
        tag: "UNNAMED_A",
        ids: &[
            20, 120, 242, 278, 279, 302, 335, 553, 594, 635, 654, 668, 678, 688, 691, 761, 769,
            833,
        ],
    },
    // X -> R (verified against `data.rpf P` default preset `0xf130222b`; includes `299/683` moved out of UNNAMED_B)
    UnnamedFallbackGroup {
        primary: InputCond::Key(b'R' as u16),
        secondary: InputCond::None,
        gate: ContextGate::World3D,
        tag: "UNNAMED_X",
        ids: &[
            21, 44, 88, 172, 195, 196, 212, 283, 284, 287, 288, 299, 303, 304, 359, 360, 552, 589,
            590, 597, 601, 607, 648, 649, 651, 669, 679, 681, 682, 683, 695, 728, 748, 762, 816,
            838,
        ],
    },
    // B -> Esc / Backspace (dispatched through `SharedKeyLogic::eval_esc_dispatch` for priority &
    // context-transition release-required latching; excludes melee & non-B IDs `123/172/833` and
    // named `211 INPUT_VEH_SMASH_WINDOW`).
    UnnamedFallbackGroup {
        primary: InputCond::Key(KEY_ESCAPE),
        secondary: InputCond::Key(KEY_BACKSPACE),
        gate: ContextGate::World3D,
        tag: "UNNAMED_B",
        ids: UNNAMED_B_IDS,
    },
    // LB -> Q (verified against `data.rpf P` default preset `0xf130222b` `LB = 0x74a40aee`;
    // `72/73/75` moved to `pc_kbm_config.rs` synced with `74` Tab so Q never opens Weapon Wheel blur)
    UnnamedFallbackGroup {
        primary: InputCond::Key(b'Q' as u16),
        secondary: InputCond::None,
        gate: ContextGate::World3D,
        tag: "UNNAMED_LB",
        ids: &[127, 139, 347, 560, 636, 738, 746, 747, 825, 842, 843, 855],
    },
    // RB -> E (verified against `data.rpf P` default preset `0xf130222b` `RB = 0x6b3df5f2`)
    UnnamedFallbackGroup {
        primary: InputCond::Key(b'E' as u16),
        secondary: InputCond::None,
        gate: ContextGate::World3D,
        tag: "UNNAMED_RB",
        ids: &[
            54, 60, 110, 126, 136, 305, 546, 549, 613, 640, 692, 693, 721, 737, 826, 854,
        ],
    },
    // LT -> RMB (verified against `data.rpf P` standard preset `0x864eae43` = LT; includes melee LT `307`)
    UnnamedFallbackGroup {
        primary: InputCond::MouseBtn(MOUSE_BTN_RIGHT),
        secondary: InputCond::None,
        gate: ContextGate::World3D,
        tag: "UNNAMED_LT",
        ids: &[16, 46, 286, 307, 550, 661, 684, 690, 718, 726, 735, 744, 818],
    },
    // RT -> LMB (verified against `data.rpf P` standard preset `0x846d2850` = RT; includes melee/grapple RT `314/318/319/320`)
    UnnamedFallbackGroup {
        primary: InputCond::MouseBtn(MOUSE_BTN_LEFT),
        secondary: InputCond::None,
        gate: ContextGate::World3D,
        tag: "UNNAMED_RT",
        ids: &[
            15, 47, 114, 115, 135, 285, 314, 318, 319, 320, 610, 655, 662, 689, 719, 736, 743, 745,
            772, 819,
        ],
    },
    // LS -> Ctrl (verified against `data.rpf P` `12298` = L3; includes `123`; `201..=203` vehicle
    // quick-ability L3 siblings and `261` Bike Bell moved to `pc_kbm_config` synced with `177` = `E`)
    UnnamedFallbackGroup {
        primary: InputCond::Key(KEY_LCTRL),
        secondary: InputCond::Key(KEY_RCTRL),
        gate: ContextGate::World3D,
        tag: "UNNAMED_LS",
        ids: &[123, 355, 727],
    },
    // RS -> C (verified against `data.rpf P` `12301` = R3)
    UnnamedFallbackGroup {
        primary: InputCond::Key(b'C' as u16),
        secondary: InputCond::None,
        gate: ContextGate::World3D,
        tag: "UNNAMED_RS",
        ids: &[61, 62, 63, 113, 140, 141, 356, 361, 614, 742, 798, 801],
    },
    // View -> Tab
    UnnamedFallbackGroup {
        primary: InputCond::Key(KEY_TAB),
        secondary: InputCond::None,
        gate: ContextGate::World3D,
        tag: "UNNAMED_VIEW",
        ids: &[45, 125, 134, 363, 637, 687],
    },
    // D-Pad -> Arrows (3D scene prompts)
    UnnamedFallbackGroup {
        primary: InputCond::Key(KEY_UP),
        secondary: InputCond::None,
        gate: ContextGate::World3D,
        tag: "UNNAMED_DUP",
        ids: &[57, 82, 84, 543, 641],
    },
    UnnamedFallbackGroup {
        primary: InputCond::Key(KEY_DOWN),
        secondary: InputCond::None,
        gate: ContextGate::World3D,
        tag: "UNNAMED_DDOWN",
        ids: &[83, 131, 544, 561],
    },
    UnnamedFallbackGroup {
        primary: InputCond::Key(KEY_LEFT),
        secondary: InputCond::None,
        gate: ContextGate::World3D,
        tag: "UNNAMED_DLEFT",
        ids: &[96, 97, 194, 197, 298, 376, 612, 647, 722, 811, 835, 837, 849, 852, 853],
    },
    UnnamedFallbackGroup {
        primary: InputCond::Key(KEY_RIGHT),
        secondary: InputCond::None,
        gate: ContextGate::World3D,
        tag: "UNNAMED_DRIGHT",
        ids: &[5, 90, 100, 193, 210, 215, 377, 562, 606, 611, 646, 720, 723, 760, 817, 850],
    },
    // Quick-Select Wheel unnamed actions (`782..792`, gated strictly to WheelOnly)
    UnnamedFallbackGroup {
        primary: InputCond::KeyNoAlt(KEY_ENTER),
        secondary: InputCond::Key(KEY_SPACE),
        gate: ContextGate::WheelOnly,
        tag: "UNNAMED_WHEEL_A",
        ids: &[782, 786],
    },
    UnnamedFallbackGroup {
        primary: InputCond::Key(KEY_ESCAPE),
        secondary: InputCond::Key(KEY_BACKSPACE),
        gate: ContextGate::WheelOnly,
        tag: "UNNAMED_WHEEL_B",
        ids: &[783, 785],
    },
    UnnamedFallbackGroup {
        primary: InputCond::Key(b'R' as u16),
        secondary: InputCond::None,
        gate: ContextGate::WheelOnly,
        tag: "UNNAMED_WHEEL_X",
        ids: &[788, 790],
    },
    UnnamedFallbackGroup {
        primary: InputCond::Key(KEY_UP),
        secondary: InputCond::None,
        gate: ContextGate::WheelOnly,
        tag: "UNNAMED_WHEEL_DUP",
        ids: &[787],
    },
    UnnamedFallbackGroup {
        primary: InputCond::Key(KEY_LEFT),
        secondary: InputCond::None,
        gate: ContextGate::WheelOnly,
        tag: "UNNAMED_WHEEL_DLEFT",
        ids: &[791],
    },
    UnnamedFallbackGroup {
        primary: InputCond::Key(KEY_RIGHT),
        secondary: InputCond::None,
        gate: ContextGate::WheelOnly,
        tag: "UNNAMED_WHEEL_DRIGHT",
        ids: &[792],
    },
    // Frontend/Menu unnamed D-Pad navigation (`418..421`, `456..462`, gated to MenuAny)
    UnnamedFallbackGroup {
        primary: InputCond::Key(KEY_UP),
        secondary: InputCond::None,
        gate: ContextGate::MenuAny,
        tag: "UNNAMED_MENU_DUP",
        ids: &[418],
    },
    UnnamedFallbackGroup {
        primary: InputCond::Key(KEY_DOWN),
        secondary: InputCond::None,
        gate: ContextGate::MenuAny,
        tag: "UNNAMED_MENU_DDOWN",
        ids: &[419],
    },
    UnnamedFallbackGroup {
        primary: InputCond::Key(KEY_LEFT),
        secondary: InputCond::None,
        gate: ContextGate::MenuAny,
        tag: "UNNAMED_MENU_DLEFT",
        ids: &[420, 457, 459, 461],
    },
    UnnamedFallbackGroup {
        primary: InputCond::Key(KEY_RIGHT),
        secondary: InputCond::None,
        gate: ContextGate::MenuAny,
        tag: "UNNAMED_MENU_DRIGHT",
        ids: &[421, 456, 458, 462],
    },
];

/// Compile-time static fallback table for scene-exclusive unnamed analog stick actions extracted
/// offline from `data.rpf` `P.bin` standard preset `0xf130222b` (excluding World3D-always-enabled
/// unknown slots `12/332` and unused `639`; `142/145` cinematic cam & `642..645` minigame aim/move
/// axes are included). Shares the exact same `eval_live_axis` keyboard + mouse-delta analog
/// pathway and single-source-of-truth icon lookup as `cfg.axes`.
#[derive(Clone, Copy)]
struct UnnamedAnalogGroup {
    neg_primary: InputCond,
    neg_secondary: InputCond,
    pos_primary: InputCond,
    pos_secondary: InputCond,
    mouse_axis: MouseAxisMode,
    gate: ContextGate,
    tag: &'static str,
    ids: &'static [u32],
}

const UNNAMED_P_ANALOG_FALLBACKS: &[UnnamedAnalogGroup] = &[
    // Scene-exclusive & cinematic/minigame Left Stick X (`0x651b699d`, incl. `145` cinematic cam LR & `644` P@0x7710) -> A/D (+ Left/Right)
    UnnamedAnalogGroup {
        neg_primary: InputCond::Key(b'A' as u16),
        neg_secondary: InputCond::Key(KEY_LEFT),
        pos_primary: InputCond::Key(b'D' as u16),
        pos_secondary: InputCond::Key(KEY_RIGHT),
        mouse_axis: MouseAxisMode::None,
        gate: ContextGate::World3D,
        tag: "UNNAMED_LS_X",
        ids: &[116, 145, 424, 644, 656, 751, 758, 812, 823],
    },
    // Scene-exclusive & minigame Left Stick Y (`0x9278c457`, incl. `645` P@0x771c) -> W/S (+ Up/Down)
    UnnamedAnalogGroup {
        neg_primary: InputCond::Key(b'W' as u16),
        neg_secondary: InputCond::Key(KEY_UP),
        pos_primary: InputCond::Key(b'S' as u16),
        pos_secondary: InputCond::Key(KEY_DOWN),
        mouse_axis: MouseAxisMode::None,
        gate: ContextGate::World3D,
        tag: "UNNAMED_LS_Y",
        ids: &[117, 306, 423, 645, 657, 752, 759, 813, 822],
    },
    // Scene-exclusive & minigame aim Right Stick X (`0x61d26503`, incl. `642` P@0x76f8 / M@0x4d7c) -> Mouse X (+ Left/Right)
    UnnamedAnalogGroup {
        neg_primary: InputCond::Key(KEY_LEFT),
        neg_secondary: InputCond::None,
        pos_primary: InputCond::Key(KEY_RIGHT),
        pos_secondary: InputCond::None,
        mouse_axis: MouseAxisMode::X,
        gate: ContextGate::World3D,
        tag: "UNNAMED_RS_X",
        ids: &[642, 658, 717, 814, 821],
    },
    // Scene-exclusive Right Stick Y (`0x93afc8bd`) -> Mouse Y (+ Up/Down)
    UnnamedAnalogGroup {
        neg_primary: InputCond::Key(KEY_UP),
        neg_secondary: InputCond::None,
        pos_primary: InputCond::Key(KEY_DOWN),
        pos_secondary: InputCond::None,
        mouse_axis: MouseAxisMode::Y,
        gate: ContextGate::World3D,
        tag: "UNNAMED_RS_Y",
        ids: &[463, 514, 659, 716, 815, 820],
    },
    // Camera/minigame-aim Right Stick Y honoring `invert_y` (`142` cinematic cam UD read by `0x04a20480` & `643` P@0x7704 / M@0x4d7c)
    UnnamedAnalogGroup {
        neg_primary: InputCond::Key(KEY_UP),
        neg_secondary: InputCond::None,
        pos_primary: InputCond::Key(KEY_DOWN),
        pos_secondary: InputCond::None,
        mouse_axis: MouseAxisMode::YCamera,
        gate: ContextGate::World3D,
        tag: "UNNAMED_RS_Y_CAM",
        ids: &[142, 643],
    },
];

/// Single-source-of-truth lookup for unnamed analog fallback bindings (`UNNAMED_P_ANALOG_FALLBACKS`),
/// consumed by `pc_kbm_icons::resolve_pc_icon_for_action_id_with_cfg` so prompt icons match runtime
/// dispatch 1:1 with zero drift.
pub fn lookup_unnamed_analog_fallback(action_id: u32) -> Option<(InputCond, InputCond, MouseAxisMode)> {
    for grp in UNNAMED_P_ANALOG_FALLBACKS {
        if grp.ids.contains(&action_id) {
            return Some((grp.neg_primary, grp.pos_primary, grp.mouse_axis));
        }
    }
    None
}

#[cfg(test)]
pub(crate) fn unnamed_analog_fallback_entries(
) -> Vec<(u32, InputCond, InputCond, MouseAxisMode, ContextGate, &'static str)> {
    let mut out = Vec::with_capacity(32);
    for grp in UNNAMED_P_ANALOG_FALLBACKS {
        for &aid in grp.ids {
            out.push((
                aid,
                grp.neg_primary,
                grp.pos_primary,
                grp.mouse_axis,
                grp.gate,
                grp.tag,
            ));
        }
    }
    out
}

/// Single-source-of-truth lookup for unnamed fallback bindings (`UNNAMED_P_DIGITAL_FALLBACKS`),
/// consumed by `pc_kbm_icons::resolve_pc_icon_for_action_id` so displayed keycaps match runtime
/// dispatch 1:1 with zero drift.
pub fn lookup_unnamed_fallback_cond(action_id: u32) -> Option<InputCond> {
    for grp in UNNAMED_P_DIGITAL_FALLBACKS {
        if grp.ids.contains(&action_id) {
            return Some(if grp.primary != InputCond::None {
                grp.primary
            } else {
                grp.secondary
            });
        }
    }
    None
}

#[cfg(test)]
pub(crate) fn unnamed_fallback_entries() -> Vec<(u32, InputCond, InputCond, ContextGate, &'static str)> {
    let mut out = Vec::with_capacity(256);
    for grp in UNNAMED_P_DIGITAL_FALLBACKS {
        for &aid in grp.ids {
            out.push((aid, grp.primary, grp.secondary, grp.gate, grp.tag));
        }
    }
    out
}

/// Digital actions handled by `SharedKeyLogic` or `VehicleKeyboardRamp` directly.
#[inline]
fn is_custom_dispatched_digital(aid: u32, in_vehicle: bool) -> bool {
    if matches!(aid, 41 | 42 | 50 | 169 | 109 | 168 | 191 | 851) {
        return true;
    }
    if in_vehicle
        && matches!(
            aid,
            165 | 166 | 259 | 293 | 294 | 277 | 280 | 178 | 179 | 180 | 181 | 158 | 159 | 291 | 292
                | 275 | 276
        )
    {
        return true;
    }
    false
}

/// Replaces `0x041cb948` (`call 0x0544ac20` inside `0x041cb8e0`, with `ActionMapper` lock held).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_eval_and_commit() {
    let base = exe_base();
    if base == 0 {
        return;
    }

    let mut snap = {
        let mut col = collector().lock();
        col.snapshot_for_actions()
    };
    let eval_now_qpc = query_qpc();
    let prev_eval_qpc = LAST_ACTION_EVAL_QPC.swap(eval_now_qpc, Ordering::AcqRel);
    snap.dt_sec = if let Some(rep_dt) = crate::diag_f9_replay::current_injected_dt_sec() {
        rep_dt
    } else if prev_eval_qpc > 0 && eval_now_qpc > prev_eval_qpc {
        (((eval_now_qpc - prev_eval_qpc) as f64) / qpc_freq_hz()) as f32
    } else {
        1.0 / 60.0
    };
    let diag_on = kbm_diag_enabled();
    let verbose_on = kbm_diag_verbose_enabled();
    if diag_on {
        kbm_diag().lock().action_eval_ticks += 1;
    }

    // Drain any keybind capture UI refresh posted from the WndProc Raw Input thread on the UI thread.
    poll_ui_refresh_on_game_thread();

    let raw_pause_open = unsafe { is_pause_menu_open(base) };
    let faded_out = unsafe { is_screen_faded_out(base) };
    let scene_active = unsafe { is_scripted_scene_active(base) };
    let sys_ui = unsafe { is_system_ui_showing(base) };
    let map_canvas_live = unsafe { is_live_map_canvas_active(base) };
    let map_open = map_canvas_live || unsafe { is_map_menu_active(base) };
    let phone_app_open = unsafe { is_phone_ui_app_open(base) };
    let phone_open = phone_app_open && unsafe { is_phone_input_ctx_active(base) };
    // Native Phase 3 Phone "Mod" app tile injection & Settings deep-link launch on the Main Update Thread
    // (1 relaxed atomic fast-path when phone UIApp is closed).
    crate::pc_phone_probe::poll_on_game_thread(phone_app_open);
    let wheel_open = unsafe { is_wheel_menu_active(base) };
    let cutscene_active = unsafe { is_cutscene_skip_active(base) };
    let mut settings_open = is_settings_open();
    let capture_guard = is_capture_guard_active();

    let ped_ptr = unsafe { *((base + RVA_LOCAL_PLAYER_PED_PTR) as *const usize) };
    let inspect_open = unsafe { is_item_inspect_active(base, ped_ptr) };
    let veh_info = unsafe { local_ped_vehicle_info(base, ped_ptr) };
    let in_vehicle = veh_info.is_some();
    LAST_IN_VEHICLE.store(in_vehicle, Ordering::Relaxed);
    let aiming_rmb = (snap.mouse_btns & MOUSE_BTN_RIGHT) != 0;
    LAST_AIMING_RMB.store(aiming_rmb, Ordering::Relaxed);

    let cur_cam_epoch = CAM_LOOK_EPOCH.load(Ordering::Acquire);
    let prev_cam_epoch = LAST_SEEN_CAM_EPOCH.swap(cur_cam_epoch, Ordering::AcqRel);
    let cam_idle_ticks = if cur_cam_epoch != prev_cam_epoch {
        CAM_IDLE_TICKS.store(0, Ordering::Release);
        0
    } else {
        CAM_IDLE_TICKS.fetch_add(1, Ordering::AcqRel).saturating_add(1)
    };
    if settings_open
        && ped_ptr != 0
        && cur_cam_epoch > 0
        && cam_idle_ticks < 2
        && !raw_pause_open
        && !map_open
        && !sys_ui
    {
        crate::pc_settings_ui::auto_close_on_world_resume();
        settings_open = false;
    }
    let look_ctx_active = unsafe {
        is_action_enabled(base, ACTION_ID_LOOK_LR) && is_action_enabled(base, ACTION_ID_LOOK_UD)
    };
    // GTA VI's in-game ESC Pause Menu halts BOTH the 3D camera update (`cam_idle_ticks >= 3`) AND
    // the simulation clock (`fwTimer` latched pause flags `0x0abbe2e0/e1` or frozen `RVA_GAME_TIME_MS`
    // across >= 3 ticks; note `RVA_GAME_TIME_MS+0x0c` retains the last frame step while paused),
    // whereas fixed-camera interactive scenes (TV, photo inspection, apartment containers) halt only
    // the orbit camera while `RVA_GAME_TIME_MS` keeps advancing. Requiring `game_clock_paused` avoids
    // locking out `World3D` keys there while still detecting the real Pause Menu.
    let cur_game_ms =
        unsafe { std::ptr::read_volatile((base + RVA_GAME_TIME_MS) as *const u32) };
    let prev_game_ms = LAST_SEEN_GAME_TIME_MS.swap(cur_game_ms, Ordering::AcqRel);
    let game_clock_idle_ticks = if cur_game_ms != prev_game_ms {
        GAME_CLOCK_IDLE_TICKS.store(0, Ordering::Release);
        0
    } else {
        GAME_CLOCK_IDLE_TICKS
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1)
    };
    let fw_paused_flag = unsafe {
        std::ptr::read_volatile((base + RVA_PAUSED_A_FLAG) as *const u8) != 0
            || std::ptr::read_volatile((base + RVA_PAUSED_B_FLAG) as *const u8) != 0
            || (std::ptr::read_volatile((base + RVA_PAUSED_REFLOCK_FLAG) as *const u8) & 1) != 0
    };
    let game_clock_paused = fw_paused_flag || game_clock_idle_ticks >= 3;
    let in_game_pause_open = eval_in_game_pause_open(
        ped_ptr != 0,
        cur_cam_epoch,
        cam_idle_ticks,
        game_clock_paused,
        look_ctx_active,
        map_open
            || phone_open
            || wheel_open
            || cutscene_active
            || scene_active
            || faded_out
            || sys_ui,
    );
    let pause_open = eval_pause_open(raw_pause_open, settings_open, in_game_pause_open);
    // Keep front-end / landing-page cursor & menu navigation active whenever no local 3D ped exists
    // or an in-process layered community mod overlay (e.g. Direct2D UpdateLayeredWindow UI) is visible.
    let mod_overlay_active = is_community_mod_overlay_mouse_active();
    let cursor_ui_active = pause_open
        || settings_open
        || mod_overlay_active
        || ped_ptr == 0
        || unsafe { is_cursor_ui_active(base) };
    let wheel_active_for_mouse =
        wheel_open && !pause_open && !map_open && !sys_ui && !settings_open && !cursor_ui_active;
    let single_lockpick_ring_active = is_single_lockpick_kbm_active()
        && !pause_open
        && !map_open
        && !sys_ui
        && !settings_open
        && !cursor_ui_active
        && !phone_open
        && !wheel_open;
    let veh_breakin_lp_active = is_veh_breakin_lockpick_kbm_active()
        && !pause_open
        && !map_open
        && !sys_ui
        && !settings_open
        && !cursor_ui_active
        && !phone_open
        && !wheel_open;
    let single_lockpick_lmb_guard = single_lockpick_ring_active
        || veh_breakin_lp_active
        || (last_input_device() != ActiveInputDevice::Gamepad
            && !is_car_hotwire_kbm_active()
            && !pause_open
            && !map_open
            && !phone_open
            && !wheel_open
            && unsafe { is_action_enabled(base, 840) || is_action_enabled(base, 841) });
    let engine_capture_ok = (wheel_active_for_mouse
        || single_lockpick_ring_active
        || (ped_ptr != 0 && cam_idle_ticks < 2 && look_ctx_active && !cutscene_active))
        && !pause_open
        && !sys_ui
        && !map_open
        && !cursor_ui_active
        && !settings_open;
    ENGINE_CAPTURE_ELIGIBLE.store(engine_capture_ok, Ordering::Release);

    let cap_dec = evaluate_mouse_capture(MouseCaptureInputs {
        has_focus: snap.has_focus,
        minimized: WND_MINIMIZED.load(Ordering::Acquire),
        in_size_move: WND_IN_SIZE_MOVE.load(Ordering::Acquire),
        in_3d_world: ped_ptr != 0,
        cam_active: cam_idle_ticks < 2 || single_lockpick_ring_active,
        look_ctx_active: look_ctx_active || single_lockpick_ring_active,
        pause_open,
        sys_ui_open: sys_ui,
        map_open,
        phone_open,
        wheel_open,
        cursor_ui_active,
        cutscene_active,
    });
    post_capture_sync_if_changed(cap_dec, diag_on);

    // Update PUBG-style contextual right-side Keybind Guide HUD state from live RAGE contexts.
    {
        let hud_ui_blocked = pause_open
            || settings_open
            || map_open
            || phone_open
            || wheel_open
            || cutscene_active
            || scene_active
            || faded_out
            || sys_ui
            || inspect_open
            || cursor_ui_active;
        let hud_inputs = if ped_ptr != 0 && cam_idle_ticks < 20 && look_ctx_active && !hud_ui_blocked
        {
            let (fly_ctx_active, sub_ctx_active, bike_ctx_active, boat_ctx_active) = match veh_info
            {
                Some((vt, is_sub)) => (
                    matches!(vt, 1 | 5 | 6),
                    is_sub,
                    vt == 8,
                    matches!(vt, 9 | 10 | 11),
                ),
                None => (false, false, false, false),
            };
            unsafe {
                crate::pc_keybind_hud::HudContextInputs {
                    in_3d_world: true,
                    cam_active: true,
                    look_ctx_active: true,
                    ui_blocked: false,
                    in_vehicle,
                    aiming_rmb,
                    fly_ctx_active,
                    sub_ctx_active,
                    bike_ctx_active,
                    boat_ctx_active,
                    parachute_ctx_active: !in_vehicle && is_action_enabled(base, 338),
                    swim_ctx_active: !in_vehicle
                        && (is_action_enabled(base, 724) || is_action_enabled(base, 105)),
                    jump_ctx_active: !in_vehicle && is_action_enabled(base, 49),
                }
            }
        } else {
            crate::pc_keybind_hud::HudContextInputs::default()
        };
        crate::pc_keybind_hud::update_gameplay_context(hud_inputs);
    }

    if diag_on {
        let ui_mask = (u32::from(pause_open) << 0)
            | (u32::from(map_open) << 1)
            | (u32::from(phone_open) << 2)
            | (u32::from(wheel_open) << 3)
            | (u32::from(cursor_ui_active) << 4)
            | (u32::from(look_ctx_active) << 5)
            | (u32::from(in_vehicle) << 6)
            | (u32::from(ped_ptr != 0) << 7)
            | (u32::from(cutscene_active) << 8)
            | (u32::from(settings_open) << 9)
            | (u32::from(scene_active) << 10)
            | (u32::from(inspect_open) << 11);
        let mut dump_tag: Option<&'static str> = None;
        {
            let mut d = kbm_diag().lock();
            if d.last_ui_mask != ui_mask {
                d.last_ui_mask = ui_mask;
                let ph_open_raw = unsafe { is_ui_component_open(base, RVA_UI_APP_MGR, HASH_UI_CELLPHONE) };
                let ph_vis_raw = if ph_open_raw {
                    unsafe { is_ui_component_visible(base, RVA_UI_APP_MGR, HASH_UI_CELLPHONE) }
                } else {
                    false
                };
                let ph_st = if ph_open_raw {
                    unsafe { get_ui_component_state(base, RVA_UI_APP_MGR, HASH_UI_CELLPHONE) }
                } else {
                    0
                };
                let ph_c46 = ph_open_raw && unsafe { is_action_enabled(base, 46) };
                let ph_c47 = ph_open_raw && unsafe { is_action_enabled(base, 47) };
                let ph_czm = ph_open_raw
                    && unsafe {
                        resolve_action_node_by_hash(base, HASH_ACTION_CELLPHONE_ZOOM)
                            .is_some_and(|(n, _)| is_action_node_enabled(base, n))
                    };
                if verbose_on {
                    let scene_id_fn: unsafe extern "C" fn() -> u32 =
                        unsafe { std::mem::transmute(base + RVA_ACTIVE_SCENE_ID) };
                    let v_sid = unsafe { scene_id_fn() };
                    let v_pm_open = unsafe { is_ui_component_open(base, RVA_UI_HUD_MGR, HASH_UI_PAUSE_MENU) };
                    let v_pm_vis = unsafe { is_ui_component_visible(base, RVA_UI_HUD_MGR, HASH_UI_PAUSE_MENU) };
                    let v_pm_st = if v_pm_open {
                        unsafe { get_ui_component_state(base, RVA_UI_HUD_MGR, HASH_UI_PAUSE_MENU) }
                    } else {
                        0
                    };
                    let v_set_hud = unsafe { is_ui_component_open(base, RVA_UI_HUD_MGR, HASH_UI_SETTINGS_MENU) };
                    let v_set_app = unsafe { is_ui_component_open(base, RVA_UI_APP_MGR, HASH_UI_SETTINGS_MENU) };
                    let v_baab_hud = unsafe { is_ui_component_open(base, RVA_UI_HUD_MGR, HASH_UI_PAUSE_APP_ALT) };
                    let v_baab_app = unsafe { is_ui_component_open(base, RVA_UI_APP_MGR, HASH_UI_PAUSE_APP_ALT) };
                    let v_insp_ui = unsafe {
                        is_ui_component_open(base, RVA_UI_HUD_MGR, HASH_UI_INSPECT_TEXT)
                            || is_ui_component_open(base, RVA_UI_APP_MGR, HASH_UI_INSPECT_TEXT)
                    };
                    let v_fw_pa = unsafe { std::ptr::read_volatile((base + RVA_PAUSED_A_FLAG) as *const u8) };
                    let v_fw_pb = unsafe { std::ptr::read_volatile((base + RVA_PAUSED_B_FLAG) as *const u8) };
                    let v_fw_rl = unsafe { std::ptr::read_volatile((base + RVA_PAUSED_REFLOCK_FLAG) as *const u8) };
                    pc_log!(
                        "[KBM_DIAG_V] PAUSE_DETAIL raw={} ig={} faded={} sid={:#x} scene={} insp={} insp_ui={} pm_open={} pm_vis={} pm_st={:#x} set=(h:{},a:{}) baab=(h:{},a:{}) fw=(pa:{},pb:{},rl:{:#x}) clk_idle={} cam_idle={} game_ms={}",
                        u8::from(raw_pause_open),
                        u8::from(in_game_pause_open),
                        u8::from(faded_out),
                        v_sid,
                        u8::from(scene_active),
                        u8::from(inspect_open),
                        u8::from(v_insp_ui),
                        u8::from(v_pm_open),
                        u8::from(v_pm_vis),
                        v_pm_st,
                        u8::from(v_set_hud),
                        u8::from(v_set_app),
                        u8::from(v_baab_hud),
                        u8::from(v_baab_app),
                        v_fw_pa,
                        v_fw_pb,
                        v_fw_rl,
                        game_clock_idle_ticks,
                        cam_idle_ticks,
                        cur_game_ms,
                    );
                }
                pc_log!(
                    "[KBM_DIAG] ui_ctx pause={} map={} phone={} (raw={} vis={} st=0x{:08x} ctx={}/{}/{}) wheel={} cursor={} cut={} scene={} insp={} settings={} look={} in_veh={} ped={} cap={}({})",
                    u8::from(pause_open),
                    u8::from(map_open),
                    u8::from(phone_open),
                    u8::from(ph_open_raw),
                    u8::from(ph_vis_raw),
                    ph_st,
                    u8::from(ph_c46),
                    u8::from(ph_c47),
                    u8::from(ph_czm),
                    u8::from(wheel_open),
                    u8::from(cursor_ui_active),
                    u8::from(cutscene_active),
                    u8::from(scene_active),
                    u8::from(inspect_open),
                    u8::from(settings_open),
                    u8::from(look_ctx_active),
                    u8::from(in_vehicle),
                    u8::from(ped_ptr != 0),
                    u8::from(cap_dec.should_capture),
                    cap_dec.reason_name,
                );
                if ped_ptr != 0 && !d.logged_3d_active_ctx && look_ctx_active {
                    d.logged_3d_active_ctx = true;
                    dump_tag = Some("3d_enter");
                } else if in_vehicle {
                    dump_tag = Some("vehicle");
                } else if cutscene_active {
                    dump_tag = Some("cutscene");
                } else if wheel_open {
                    dump_tag = Some("wheel");
                } else if phone_open {
                    dump_tag = Some("phone");
                } else if map_open {
                    dump_tag = Some("map");
                } else if pause_open {
                    dump_tag = Some("pause");
                }
            }
        }
        if let Some(tag) = dump_tag {
            unsafe { diag_log_active_actions(base, tag) };
        }
    }

    let wheel_was_active = WHEEL_WAS_ACTIVE.swap(wheel_active_for_mouse, Ordering::AcqRel);
    if verbose_on {
        let watch_bits: u32 = (u32::from(snap.keys[b'X' as usize]) << 0)
            | (u32::from(snap.keys[b'R' as usize]) << 1)
            | (u32::from(snap.keys[b'E' as usize]) << 2)
            | (u32::from(snap.keys[b'F' as usize]) << 3)
            | (u32::from(snap.keys[KEY_ENTER as usize]) << 4)
            | (u32::from(snap.keys[KEY_SPACE as usize]) << 5)
            | (u32::from(snap.keys[KEY_ESCAPE as usize]) << 6)
            | (u32::from(snap.keys[KEY_BACKSPACE as usize]) << 7)
            | (u32::from((snap.mouse_btns & MOUSE_BTN_LEFT) != 0) << 8)
            | (u32::from((snap.mouse_btns & MOUSE_BTN_RIGHT) != 0) << 9)
            | (u32::from(snap.keys[b'W' as usize]) << 10)
            | (u32::from(snap.keys[b'A' as usize]) << 11)
            | (u32::from(snap.keys[b'S' as usize]) << 12)
            | (u32::from(snap.keys[b'D' as usize]) << 13)
            | (u32::from(snap.keys[KEY_LEFT as usize]) << 14)
            | (u32::from(snap.keys[KEY_RIGHT as usize]) << 15)
            | (u32::from(snap.keys[b'Y' as usize]) << 16)
            | (u32::from(snap.keys[b'Q' as usize]) << 17)
            | (u32::from(snap.keys[KEY_UP as usize]) << 18)
            | (u32::from(snap.keys[KEY_TAB as usize]) << 19)
            | (u32::from(snap.keys[b'Z' as usize]) << 20)
            | (u32::from(snap.keys[KEY_LALT as usize]) << 21)
            | (u32::from(snap.keys[KEY_RALT as usize]) << 22);
        let rising = {
            let mut v = kbm_diag_v().lock();
            let r = watch_bits & !v.prev_watch_keys;
            v.prev_watch_keys = watch_bits;
            r
        };
        if rising != 0 {
            const NAMES: [&str; 23] = [
                "X", "R", "E", "F", "ENTER", "SPACE", "ESC", "BKSP", "LMB", "RMB", "W", "A", "S",
                "D", "LEFT", "RIGHT", "Y", "Q", "UP", "TAB", "Z", "LALT", "RALT",
            ];
            let mut hit = Vec::new();
            for (i, nm) in NAMES.iter().enumerate() {
                if (rising & (1u32 << i)) != 0 {
                    hit.push(*nm);
                }
            }
            let (disc_cnt, app_cnt) = {
                let d = kbm_diag().lock();
                (d.mouse_discard_count, d.mouse_applied_ticks)
            };
            let v_gp_bits: u8 = unsafe {
                (u8::from(is_action_enabled(base, 65)) << 0)
                    | (u8::from(is_action_enabled(base, 66)) << 1)
                    | (u8::from(is_action_enabled(base, 49)) << 2)
                    | (u8::from(is_action_enabled(base, 51)) << 3)
                    | (u8::from(is_action_enabled(base, 52)) << 4)
            };
            let v_mc_bits: u16 = unsafe {
                (u16::from(is_action_enabled(base, 425)) << 0)
                    | (u16::from(is_action_enabled(base, 426)) << 1)
                    | (u16::from(is_action_enabled(base, 427)) << 2)
                    | (u16::from(is_action_enabled(base, 428)) << 3)
                    | (u16::from(is_action_enabled(base, 396)) << 4)
                    | (u16::from(is_action_enabled(base, 397)) << 5)
                    | (u16::from(is_action_enabled(base, 398)) << 6)
                    | (u16::from(is_action_enabled(base, 399)) << 7)
                    | (u16::from(is_action_enabled(base, 433)) << 8)
                    | (u16::from(is_action_enabled(base, 434)) << 9)
            };
            pc_log!(
                "[KBM_DIAG_V] KEY_EDGE keys=[{}] pause={}(raw={},ig={},clk={}) map={} phone={} wheel={} cur={} cut={} look={} cam_idle={} cap_ok={} cap={}({}) gp={:#04x} mc={:#05x} disc={} app={}",
                hit.join("+"),
                u8::from(pause_open),
                u8::from(raw_pause_open),
                u8::from(in_game_pause_open),
                u8::from(game_clock_paused),
                u8::from(map_open),
                u8::from(phone_open),
                u8::from(wheel_open),
                u8::from(cursor_ui_active),
                u8::from(cutscene_active),
                u8::from(look_ctx_active),
                cam_idle_ticks,
                u8::from(engine_capture_ok),
                u8::from(cap_dec.should_capture),
                cap_dec.reason_name,
                v_gp_bits,
                v_mc_bits,
                disc_cnt,
                app_cnt,
            );
        }
        unsafe { diag_v_scan_enabled_actions(base, ped_ptr != 0, (rising & 0b1_0000_0011_0000_1111) != 0) };
    }
    let lp_mouse_was =
        LOCKPICK_MOUSE_WAS_ACTIVE.swap(single_lockpick_ring_active, Ordering::AcqRel);
    if lp_mouse_was && !single_lockpick_ring_active {
        cam_frame_mouse().lock().reset();
        let _ = collector().lock().take_mouse_delta();
    }
    let wheel_mouse_delta = if wheel_active_for_mouse {
        // Weapon wheel keeps mouse capture active (OS cursor hidden/clipped) while `camera_look_update`
        // leaves Raw Input deltas intact so 100% of relative mouse motion drives `WheelRadialSelector`.
        cam_frame_mouse().lock().reset();
        collector().lock().take_mouse_delta()
    } else if single_lockpick_ring_active {
        // Single-stick Lockpick / Key Cloner keeps Raw Input deltas intact for `gta6_pc_kbm_lockpick_read_sticks`.
        cam_frame_mouse().lock().reset();
        (0, 0)
    } else if wheel_was_active || !engine_capture_ok {
        // On the exact tick TAB closes (`wheel_was_active && !wheel_active_for_mouse`), drain any
        // residual wheel delta once so returning to 3D look produces zero camera whip.
        cam_frame_mouse().lock().reset();
        let (dx, dy) = collector().lock().take_mouse_delta();
        if diag_on && (dx != 0 || dy != 0) {
            let mut d = kbm_diag().lock();
            d.mouse_discard_count += 1;
            d.mouse_discard_dx = d.mouse_discard_dx.saturating_add(dx);
            d.mouse_discard_dy = d.mouse_discard_dy.saturating_add(dy);
        }
        if verbose_on && (dx != 0 || dy != 0) {
            let mut v = kbm_diag_v().lock();
            let now_ms = v.t0.elapsed().as_millis() as u64;
            if now_ms >= v.last_eval_discard_ms.saturating_add(250) {
                v.last_eval_discard_ms = now_ms;
                drop(v);
                pc_log!(
                    "[KBM_DIAG_V] MOUSE_DISCARD_EVAL d=({dx},{dy}) wheel_was={} cap_ok={} ped={} cam_idle={} look={} cut={} pause={} map={} cur={}",
                    u8::from(wheel_was_active),
                    u8::from(engine_capture_ok),
                    u8::from(ped_ptr != 0),
                    cam_idle_ticks,
                    u8::from(look_ctx_active),
                    u8::from(cutscene_active),
                    u8::from(pause_open),
                    u8::from(map_open),
                    u8::from(cursor_ui_active),
                );
            }
        }
        (0, 0)
    } else {
        (0, 0)
    };
    let wheel_radial_out = wheel_radial().lock().update(
        wheel_active_for_mouse,
        wheel_mouse_delta.0,
        wheel_mouse_delta.1,
        snap.keys[KEY_LEFT as usize],
        snap.keys[KEY_RIGHT as usize],
        snap.keys[KEY_UP as usize],
        snap.keys[KEY_DOWN as usize],
    );

    KBM_WROTE_LOOK_MASK.store(0, Ordering::Release);
    KBM_LOOK_NORM_XY_BITS.store(0, Ordering::Release);

    if sys_ui || capture_guard {
        if partner_menu_ctrl().lock().reset() {
            crate::pc_phone_probe::request_character_switch_highlight_clear();
        }
        crate::pc_phone_probe::poll_character_switch_highlight_on_game_thread(
            PortraitHighlightCmd::Inactive,
            diag_on,
        );
        PARTNER_MENU_ACTIVE.store(false, Ordering::Release);
        PARTNER_EMERGENCY_SWITCH_703.store(false, Ordering::Release);
        PARTNER_MOUSE_SELECT_ACTIVE.store(false, Ordering::Release);
        PARTNER_MOUSE_WAS_ACTIVE.store(false, Ordering::Release);
        kick_door_r_suppressor().lock().reset();
        KICK_DOOR_PROMPT_ACTIVE.store(false, Ordering::Release);
        veh_breakin_guard().lock().reset();
        VEH_BREAKIN_TOOL_PROMPT_MASK.store(0, Ordering::Release);
        clear_veh_breakin_lockpick_kbm_active();
        single_lockpick_ctrl().lock().reset();
        clear_single_lockpick_kbm_active();
        LOCKPICK_MOUSE_WAS_ACTIVE.store(false, Ordering::Release);
    }

    if !sys_ui && !capture_guard {
        let tick_byte = unsafe { *((base + RVA_ACTION_TICK_BYTE) as *const u8) };
        let read_flag = unsafe { *((base + RVA_ACTION_READ_FLAG) as *const u32) };
        let get_time_ms: unsafe extern "C" fn() -> u32 =
            unsafe { std::mem::transmute(base + RVA_INPUT_TIME_MS) };
        let timestamp_ms = unsafe { get_time_ms() };

        let has_ranged_weapon_obj = unsafe { local_ped_has_ranged_weapon_obj(base, ped_ptr) };
        let attack_51_enabled = unsafe { is_action_enabled(base, 51) };
        let locomotion_active = unsafe {
            is_action_enabled(base, 65) || is_action_enabled(base, 66)
        };
        let combat_or_jump_active = unsafe {
            is_action_enabled(base, 49) || attack_51_enabled || is_action_enabled(base, 52)
        };
        let menu_core_enabled = unsafe {
            is_action_enabled(base, 425)
                || is_action_enabled(base, 426)
                || is_action_enabled(base, 427)
                || is_action_enabled(base, 428)
                || is_action_enabled(base, 396)
                || is_action_enabled(base, 397)
                || is_action_enabled(base, 398)
                || is_action_enabled(base, 399)
                || is_action_enabled(base, 433)
                || is_action_enabled(base, 434)
        };
        let menu_exclusive_enabled = unsafe {
            is_action_enabled(base, 447)
                || is_action_enabled(base, 448)
                || is_action_enabled(base, 449)
                || is_action_enabled(base, 450)
                || is_action_enabled(base, 451)
                || is_action_enabled(base, 452)
                || is_action_enabled(base, 455)
                || is_action_enabled(base, 670)
                || is_action_enabled(base, 671)
        };
        let menu_3d = eval_3d_menu_ctx_detail(
            cutscene_active,
            in_vehicle,
            aiming_rmb,
            locomotion_active,
            combat_or_jump_active,
            ped_ptr != 0 && cam_idle_ticks >= 2,
            inspect_open,
            menu_core_enabled,
            menu_exclusive_enabled,
        );
        let mouse_analog_ok = snap.has_focus
            && !pause_open
            && !map_open
            && !settings_open
            && !sys_ui
            && !wheel_open
            && !cursor_ui_active
            && !cutscene_active;
        let eval_ctx = EvalCtx {
            pause_open,
            map_open,
            phone_open,
            wheel_open,
            cursor_ui_active,
            in_3d_menu_ctx: menu_3d.menu_any,
            in_3d_menu_exclusive: menu_3d.menu_exclusive,
            mouse_analog_ok,
            in_vehicle,
            aiming_rmb,
            has_ranged_weapon_obj,
            firearm_attack_51_disabled: !attack_51_enabled,
            wheel_776_enabled: unsafe { is_action_enabled(base, 776) },
        };

        // 1. Wheel radial mouse/arrow selector
        if let Some((wx, wy, wsrc)) = wheel_radial_out {
            if wx.abs() > 0.01 {
                for &(aid, nm) in &[
                    (773u32, "INPUT_HUD_QUICK_SELECT_AXIS_X"),
                    (14u32, "INPUT_WHEEL_AXIS_X"),
                ] {
                    unsafe {
                        apply_native_kbm_action(
                            base, aid, nm, wx, wsrc, tick_byte, read_flag, snap.last_edge_qpc,
                            diag_on,
                        );
                    }
                }
            }
            if wy.abs() > 0.01 {
                for &(aid, nm) in &[
                    (774u32, "INPUT_HUD_QUICK_SELECT_AXIS_Y"),
                    (13u32, "INPUT_WHEEL_AXIS_Y"),
                ] {
                    unsafe {
                        apply_native_kbm_action(
                            base, aid, nm, wy, wsrc, tick_byte, read_flag, snap.last_edge_qpc,
                            diag_on,
                        );
                    }
                }
            }
        }

        // 2. Snapshot live rebindable config under brief shared read lock
        let cfg_guard = live_config().read();
        let cfg: &KbmConfig = &cfg_guard;
        let (ax_sens, ax_def_sens) = if aiming_rmb {
            (cfg.sens_aim, DEFAULT_SENS_AIM)
        } else if in_vehicle {
            (cfg.sens_drive, DEFAULT_SENS_DRIVE)
        } else {
            (cfg.sens_walk, DEFAULT_SENS_WALK)
        };
        snap.mouse_axis_sens = ax_sens;
        snap.mouse_axis_default_sens = ax_def_sens;
        snap.invert_y = cfg.invert_y;

        // 2b. Left-Alt Character Switch & Partner Menu Controller (`ctx[480]`/`ctx[306]`/`ctx[8]`).
        //     Strictly ignores Right Alt by default; holds 42 while LAlt is down, captures
        //     horizontal mouse motion for Left=Jason / Right=Lucia selection without spinning
        //     camera look, cancels switch if any Partner Menu key (E/Q/R/F/LMB) is used, and
        //     scoping `ctx[480]` (`en_802`) remaps E->701, Q->703, R->702+802, F->704, LMB->705
        //     while suppressing conflicting world actions.
        let partner_ctx_allowed =
            eval_ctx.allows(ContextGate::NotUiOverlay) && !wheel_open && !phone_open;
        let pm_en_41 = partner_ctx_allowed && unsafe { is_action_enabled(base, 41) };
        let pm_en_42 = partner_ctx_allowed && unsafe { is_action_enabled(base, 42) };
        let pm_en_703 = partner_ctx_allowed && unsafe { is_action_enabled(base, 703) };
        let pm_en_706 = partner_ctx_allowed && unsafe { is_action_enabled(base, 706) };
        let pm_en_802 = partner_ctx_allowed && unsafe { is_action_enabled(base, 802) };
        let partner_menu_active = pm_en_802;
        let emergency_switch_703 = if pm_en_42 && pm_en_703 {
            let (p41_vis, p703_sw) = unsafe { scan_partner_switch_prompts(base) };
            detect_emergency_switch_703(pm_en_41, pm_en_42, pm_en_703, p41_vis, p703_sw)
        } else {
            false
        };
        PARTNER_MENU_ACTIVE.store(partner_menu_active, Ordering::Release);
        PARTNER_EMERGENCY_SWITCH_703.store(emergency_switch_703, Ordering::Release);

        // Live `KICK_DOOR` (`0xbec87661`, "硬闯"/"Break Open") prompt detection for 1:1 `[R]` icon
        // & `ActionNode 308` routing in both armed and unarmed states (never active in UI/vehicle/partner menu).
        let kick_door_active = if pause_open
            || map_open
            || phone_open
            || wheel_open
            || in_vehicle
            || partner_menu_active
            || ped_ptr == 0
        {
            false
        } else {
            unsafe { query_kick_door_prompt_active(base) }
        };
        let prev_kick_door = KICK_DOOR_PROMPT_ACTIVE.swap(kick_door_active, Ordering::AcqRel);
        if diag_on && kick_door_active != prev_kick_door {
            pc_log!(
                "[KBM_DIAG] kick_door_prompt active={} (0xbec87661->308) ranged={} en51={}",
                u8::from(kick_door_active),
                u8::from(has_ranged_weapon_obj),
                u8::from(attack_51_enabled),
            );
        }

        // Live Vehicle Break-In prompt detection (`Slim Jim` 0x3d2c2c78, `Key Cloner` 0xe2a02fc1 /
        // `0x0e90df14`, `Smash Window` 0xb9f6d487 / 0x4b43269e): routes vehicle break-in tool prompts
        // (`50`/`694`) to Hold-`R` (`[R]`) and `Smash Window` (`211`) to tap `F` (`[F]`), leaving
        // normal Enter Vehicle (`50` = `[F]`), non-vehicle door/safe lockpick, and Gamepad untouched.
        let veh_breakin_prompts = if pause_open
            || map_open
            || phone_open
            || wheel_open
            || in_vehicle
            || partner_menu_active
            || ped_ptr == 0
        {
            VehBreakinPrompts::default()
        } else {
            unsafe { query_veh_breakin_prompts(base) }
        };
        let veh_tool_mask = (u8::from(veh_breakin_prompts.tool_50) * VEH_BREAKIN_TOOL_50_BIT)
            | (u8::from(veh_breakin_prompts.tool_694) * VEH_BREAKIN_TOOL_694_BIT);
        let prev_veh_tool_mask = VEH_BREAKIN_TOOL_PROMPT_MASK.swap(veh_tool_mask, Ordering::AcqRel);
        if diag_on && veh_tool_mask != prev_veh_tool_mask {
            pc_log!(
                "[KBM_DIAG] veh_breakin_prompts tool50={} tool694={} smash211={} lp_active={}",
                u8::from(veh_breakin_prompts.tool_50),
                u8::from(veh_breakin_prompts.tool_694),
                u8::from(veh_breakin_prompts.smash_211),
                u8::from(veh_breakin_lp_active),
            );
        }

        let switch_trigger_held = partner_ctx_allowed
            && cfg.action_index.get(&42).is_some_and(|&i| {
                let b = &cfg.digital[i];
                eval_input_cond(b.primary, &snap) || eval_input_cond(b.secondary, &snap)
            });
        let switch_ctx_open_now =
            pm_en_42 && (pm_en_41 || partner_menu_active || emergency_switch_703);
        let pm_mouse_dx =
            if switch_trigger_held && switch_ctx_open_now && !wheel_active_for_mouse {
                cam_frame_mouse().lock().reset();
                let (rdx, _rdy) = collector().lock().take_mouse_delta();
                if rdx != 0 { rdx } else { snap.mouse_dx }
            } else {
                0
            };
        let cur_protag = if switch_ctx_open_now || switch_trigger_held {
            unsafe { read_current_protagonist(base, ped_ptr) }
        } else {
            None
        };
        let char_switch_hl_bound = if switch_ctx_open_now || switch_trigger_held {
            crate::pc_phone_probe::ensure_character_switch_highlight_bound_on_game_thread(diag_on)
        } else {
            crate::pc_phone_probe::is_character_switch_highlight_bound()
        };
        let pm_out = partner_menu_ctrl().lock().step(PartnerMenuInputs {
            trigger_held: switch_trigger_held,
            context_aborted: !partner_ctx_allowed,
            partner_menu_active,
            en_41: pm_en_41,
            en_42: pm_en_42,
            en_706: pm_en_706,
            emergency_switch_703,
            char_switch_highlight_bound: char_switch_hl_bound,
            current_protagonist: cur_protag,
            mouse_dx: pm_mouse_dx,
            key_e: snap.keys[b'E' as usize],
            key_q: snap.keys[b'Q' as usize],
            key_r: snap.keys[b'R' as usize],
            key_f: snap.keys[b'F' as usize],
            mouse_lmb: (snap.mouse_btns & MOUSE_BTN_LEFT) != 0,
            cancel_key_down: snap.keys[KEY_TAB as usize]
                || snap.keys[KEY_ESCAPE as usize]
                || snap.keys[KEY_ENTER as usize]
                || snap.keys[KEY_NUMPAD_ENTER as usize],
        });
        let pm_mouse_was =
            PARTNER_MOUSE_WAS_ACTIVE.swap(pm_out.capture_mouse_select, Ordering::AcqRel);
        PARTNER_MOUSE_SELECT_ACTIVE.store(pm_out.capture_mouse_select, Ordering::Release);
        if pm_mouse_was && !pm_out.capture_mouse_select {
            cam_frame_mouse().lock().reset();
            let _ = collector().lock().take_mouse_delta();
        }
        if pm_out.capture_mouse_select || single_lockpick_ring_active {
            snap.mouse_dx = 0;
            snap.mouse_dy = 0;
        }
        crate::pc_phone_probe::poll_character_switch_highlight_on_game_thread(
            pm_out.portrait_highlight,
            diag_on,
        );
        if diag_on {
            static LAST_PM_SIG: AtomicU32 = AtomicU32::new(0);
            let sel_bits: u32 = match pm_out.selected_protagonist {
                None => 0,
                Some(ProtagonistSlot::Jason) => 1,
                Some(ProtagonistSlot::Lucia) => 2,
            };
            let pulse_bits: u32 = match pm_out.emit_switch_pulse {
                None => 0,
                Some(SwitchConfirmTarget::Switch41) => 1,
                Some(SwitchConfirmTarget::Switch706) => 2,
                Some(SwitchConfirmTarget::Emergency703) => 3,
            };
            let pm_sig = (u32::from(partner_menu_active) << 0)
                | (u32::from(emergency_switch_703) << 1)
                | (u32::from(switch_trigger_held) << 2)
                | (u32::from(pm_out.capture_mouse_select) << 3)
                | (u32::from(pm_out.armed_to_switch) << 4)
                | (sel_bits << 5)
                | (pulse_bits << 7)
                | (u32::from(pm_out.emit_show_42) << 9)
                | (u32::from(pm_out.confirm_via_highlight_release) << 10);
            if LAST_PM_SIG.swap(pm_sig, Ordering::AcqRel) != pm_sig
                || pm_out.emit_switch_pulse.is_some()
                || pm_out.confirm_via_highlight_release
            {
                pc_log!(
                    "[KBM_DIAG] partner_menu active={} emerg703={} trig={} cap_mouse={} cur={:?} sel={:?} armed={} emit42={} pulse={:?} hl_rel={} hl_bnd={} en=(41:{},42:{},703:{},706:{},802:{}) dx={pm_mouse_dx} sup={:#04x}",
                    u8::from(partner_menu_active),
                    u8::from(emergency_switch_703),
                    u8::from(switch_trigger_held),
                    u8::from(pm_out.capture_mouse_select),
                    cur_protag,
                    pm_out.selected_protagonist,
                    u8::from(pm_out.armed_to_switch),
                    u8::from(pm_out.emit_show_42),
                    pm_out.emit_switch_pulse,
                    u8::from(pm_out.confirm_via_highlight_release),
                    u8::from(char_switch_hl_bound),
                    u8::from(pm_en_41),
                    u8::from(pm_en_42),
                    u8::from(pm_en_703),
                    u8::from(pm_en_706),
                    u8::from(pm_en_802),
                    pm_out.suppress_world_key_mask,
                );
            }
        }
        if pm_out.emit_show_42 {
            unsafe {
                apply_native_kbm_action(
                    base,
                    42,
                    "INPUT_SHOW_SWITCH_CHARACTER",
                    1.0,
                    "keyboard",
                    tick_byte,
                    read_flag,
                    snap.last_edge_qpc,
                    diag_on,
                );
            }
        }
        if let Some(target) = pm_out.emit_switch_pulse {
            let (aid, nm) = target.action_id_and_name();
            unsafe {
                apply_native_kbm_action(
                    base,
                    aid,
                    nm,
                    1.0,
                    "mouse",
                    tick_byte,
                    read_flag,
                    snap.last_edge_qpc,
                    diag_on,
                );
            }
        }

        // 3. Progressive Keyboard Vehicle Ramp (ONLY when in vehicle & gameplay active)
        let veh_active = eval_ctx.allows(ContextGate::World3DVehicle);
        let now_qpc = query_qpc();
        let (ramp_steer, ramp_thr, ramp_brk, ramp_roll, ramp_pitch) = {
            let mut vr = veh_ramp().lock();
            let dt_sec = if vr.1 > 0 && now_qpc > vr.1 {
                (((now_qpc - vr.1) as f64) / qpc_freq_hz()) as f32
            } else {
                1.0 / 60.0
            };
            vr.1 = now_qpc;
            if !veh_active {
                vr.0.reset();
                (0.0, 0.0, 0.0, 0.0, 0.0)
            } else {
                let eval_id = |aid: u32| -> bool {
                    cfg.action_index.get(&aid).is_some_and(|&i| {
                        let b = &cfg.digital[i];
                        eval_input_cond(b.primary, &snap) || eval_input_cond(b.secondary, &snap)
                    })
                };
                let steer_t = (i32::from(eval_id(159)) - i32::from(eval_id(158))) as f32;
                let thr_t = f32::from(u8::from(eval_id(165)));
                let brk_t = f32::from(u8::from(eval_id(166)));
                let roll_t = (i32::from(eval_id(220)) - i32::from(eval_id(219))) as f32;
                let pitch_t = (i32::from(eval_id(225)) - i32::from(eval_id(226))) as f32;
                (
                    vr.0.step_bipolar(RAMP_CH_STEER, steer_t, dt_sec),
                    vr.0.step_unipolar(RAMP_CH_THROTTLE, thr_t, dt_sec),
                    vr.0.step_unipolar(RAMP_CH_BRAKE, brk_t, dt_sec),
                    vr.0.step_bipolar(RAMP_CH_ROLL, roll_t, dt_sec),
                    vr.0.step_bipolar(RAMP_CH_PITCH, pitch_t, dt_sec),
                )
            }
        };

        if veh_active {
            if diag_on
                && (ramp_steer.abs() > 0.01 || ramp_thr > 0.01 || ramp_brk > 0.01)
                && kbm_diag().lock().veh_ramp_samples < 30
            {
                let mut d = kbm_diag().lock();
                d.veh_ramp_samples += 1;
                let sn = d.veh_ramp_samples;
                drop(d);
                if sn <= 15 || sn % 3 == 0 {
                    pc_log!(
                        "[KBM_DIAG] veh_ramp #{sn}: steer={ramp_steer:.3} thr={ramp_thr:.3} brk={ramp_brk:.3} roll={ramp_roll:.3} pitch={ramp_pitch:.3}"
                    );
                }
            }
            // Write smooth progressive throttle & brake
            if ramp_thr > 0.001 {
                for &(aid, nm) in &[
                    (165u32, "INPUT_VEH_ACCELERATE"),
                    (293, "INPUT_VEH_CAR_ACCELERATE"),
                    (277, "INPUT_VEH_BOAT_ACCELERATE"),
                    (178, "INPUT_VEH_FLY_THROTTLE_UP"),
                    (180, "INPUT_VEH_PLANE_THROTTLE_UP"),
                    (249, "INPUT_VEH_SUB_THROTTLE_UP"),
                ] {
                    unsafe {
                        apply_native_kbm_action(
                            base, aid, nm, ramp_thr, "keyboard", tick_byte, read_flag,
                            snap.last_edge_qpc, diag_on,
                        );
                    }
                }
            }
            if ramp_brk > 0.001 {
                for &(aid, nm) in &[
                    (166u32, "INPUT_VEH_BRAKE"),
                    (259, "INPUT_VEH_PUSHBIKE_FRONT_BRAKE"),
                    (294, "INPUT_VEH_CAR_BRAKE"),
                    (280, "INPUT_VEH_BOAT_BRAKE"),
                    (179, "INPUT_VEH_FLY_THROTTLE_DOWN"),
                    (181, "INPUT_VEH_PLANE_THROTTLE_DOWN"),
                    (250, "INPUT_VEH_SUB_THROTTLE_DOWN"),
                ] {
                    unsafe {
                        apply_native_kbm_action(
                            base, aid, nm, ramp_brk, "keyboard", tick_byte, read_flag,
                            snap.last_edge_qpc, diag_on,
                        );
                    }
                }
            }
            // Write smooth directional steer-only nodes
            if ramp_steer < -0.001 {
                let mag = -ramp_steer;
                for &(aid, nm) in &[
                    (158u32, "INPUT_VEH_MOVE_LEFT_ONLY"),
                    (291, "INPUT_VEH_CAR_TURN_LEFT_ONLY"),
                    (275, "INPUT_VEH_BOAT_TURN_LEFT_ONLY"),
                ] {
                    unsafe {
                        apply_native_kbm_action(
                            base, aid, nm, mag, "keyboard", tick_byte, read_flag,
                            snap.last_edge_qpc, diag_on,
                        );
                    }
                }
            } else if ramp_steer > 0.001 {
                for &(aid, nm) in &[
                    (159u32, "INPUT_VEH_MOVE_RIGHT_ONLY"),
                    (292, "INPUT_VEH_CAR_TURN_RIGHT_ONLY"),
                    (276, "INPUT_VEH_BOAT_TURN_RIGHT_ONLY"),
                ] {
                    unsafe {
                        apply_native_kbm_action(
                            base, aid, nm, ramp_steer, "keyboard", tick_byte, read_flag,
                            snap.last_edge_qpc, diag_on,
                        );
                    }
                }
            }
        }

        // 4. Unified native digital dispatch across `cfg.digital`, `UNNAMED_P_DIGITAL_FALLBACKS`,
        //    and hash-only `ActionNode`s (`0xbd38566b`, `0x8f87bfd6`, `0xc294bf44`), routed through
        //    `KbmKeyGestureArbiter` (100% driven by live RAGE `[ActionNode + 0x04/+0x08]` trigger
        //    specs) and `CoverPromptSuppressor` (native `g_PromptManager` + 2-slot widget).
        // Strictly during active KBM Car Hotwire (`CTaskHotwireVehicle`), keep `R` exclusive to
        // native Hold-R ignition so holding `R` never leaks into `164/765/149/299` vehicle actions;
        // on-foot/combat/post-ignition `R` bindings remain 100% untouched.
        let mut snap = snap;
        if in_vehicle && is_car_hotwire_kbm_active() && !pause_open && !map_open && !phone_open {
            snap.keys[b'R' as usize] = false;
        }
        let is_esc_or_bksp_pair = |b: &LiveDigitalBinding| -> bool {
            let is_eb = |c: InputCond| {
                matches!(c, InputCond::Key(KEY_ESCAPE) | InputCond::Key(KEY_BACKSPACE) | InputCond::None)
            };
            is_eb(b.primary)
                && is_eb(b.secondary)
                && (b.primary != InputCond::None || b.secondary != InputCond::None)
        };
        let pause_uses_esc = cfg.action_index.get(&394).is_some_and(|&i| {
            let b = &cfg.digital[i];
            b.primary == InputCond::Key(KEY_ESCAPE) && b.secondary == InputCond::None
        });
        let esc_managed_id = |b: &LiveDigitalBinding| -> bool {
            matches!(b.action_id, 387 | 397 | 426 | 460 | 650 | 704) && is_esc_or_bksp_pair(b)
        };

        // 4a. Native Cover (`86 INPUT_COVER` + `87 INPUT_COVER_AIM`) suppression when an active
        //     on-screen contextual prompt shares `86`'s live PC key (`Q`), with release-required latch.
        let cover_86_suppressed = {
            static PREV_COVER_KEY_DOWN: AtomicBool = AtomicBool::new(false);
            let cover_cond = cfg.action_index.get(&86).and_then(|&i| {
                let b = &cfg.digital[i];
                if !eval_ctx.allows(b.gate) {
                    None
                } else if eval_input_cond(b.primary, &snap) {
                    Some(b.primary)
                } else if eval_input_cond(b.secondary, &snap) {
                    Some(b.secondary)
                } else {
                    None
                }
            });
            let cover_down = cover_cond.is_some();
            let prev_down = PREV_COVER_KEY_DOWN.swap(cover_down, Ordering::AcqRel);
            let hit_prompt = if let Some(cc) = cover_cond {
                unsafe {
                    find_active_prompt_sharing_cond(
                        base,
                        cfg,
                        cc,
                        &[86, 87],
                        diag_on && !prev_down,
                    )
                }
            } else {
                None
            };
            let mut sup = cover_prompt_suppressor().lock();
            let was_latched = sup.require_release;
            let suppressed = sup.should_suppress(cover_down, hit_prompt.is_some());
            drop(sup);
            if diag_on && suppressed && !was_latched {
                if let Some((psrc, paid)) = hit_prompt {
                    pc_log!(
                        "[KBM_DIAG] cover_86_suppressed cond={:?} prompt_src={psrc} prompt_aid={paid}",
                        cover_cond.unwrap_or(InputCond::None)
                    );
                }
            }
            suppressed
        };

        // 4a-1. Release-required `R`-key suppression for `KICK_DOOR` (`0xbec87661`): prevents
        //       half-empty gun reload (`89`), delayed heavy melee (`311/324`), shove (`836`), and
        //       `UNNAMED_X` from firing when pressing `R` to breach a door, staying latched until
        //       physical release of `R` even after the prompt clears on frame 1 of task `0x6c`.
        let kick_door_r_suppressed = {
            let r_down = eval_input_cond(InputCond::Key(b'R' as u16), &snap);
            let mut sup = kick_door_r_suppressor().lock();
            let was_latched = sup.require_release;
            let suppressed = sup.should_suppress(r_down, kick_door_active);
            drop(sup);
            if diag_on && suppressed && !was_latched {
                pc_log!(
                    "[KBM_DIAG] kick_door_r_suppressed=1 active={} ranged={} en51={}",
                    u8::from(kick_door_active),
                    u8::from(has_ranged_weapon_obj),
                    u8::from(attack_51_enabled),
                );
            }
            suppressed
        };

        // 4a-1b. Vehicle Break-In release-latch guard (`Smash Window F` after Step 1 door check,
        //        conflicting `R`-key world suppression during Slim Jim / Key Cloner, and
        //        exterior-lockpick -> interior-hotwire `R` release-latch separation).
        let veh_breakin_out = {
            let f_enter_down = eval_input_cond(cfg.special.enter_exit_veh, &snap)
                || eval_input_cond(cfg.special.enter_exit_veh_alt, &snap);
            let alt_down = snap.keys[KEY_LALT as usize] || snap.keys[KEY_RALT as usize];
            let r_down = !alt_down && eval_input_cond(InputCond::Key(b'R' as u16), &snap);
            let any_breakin_prompt = veh_breakin_prompts.tool_50
                || veh_breakin_prompts.tool_694
                || veh_breakin_prompts.smash_211;
            let r_owned_by_veh_breakin = veh_breakin_prompts.tool_50
                || veh_breakin_prompts.tool_694
                || veh_breakin_lp_active;
            veh_breakin_guard().lock().step(
                any_breakin_prompt,
                r_owned_by_veh_breakin,
                f_enter_down,
                r_down,
            )
        };

        #[derive(Clone, Copy)]
        struct DigitalCandidate {
            cond: InputCond,
            node: *mut u8,
            handle_u32: u32,
            diag_id: u32,
            name: &'static str,
            src: &'static str,
            spec: NativeBindingSpec,
        }

        let mut tracked_keys = [InputCond::None; 16];
        let tracked_len = key_gesture_arbiter().lock().tracked_keys(&mut tracked_keys);
        let is_tracked = |c: InputCond| -> bool {
            c != InputCond::None && tracked_len > 0 && tracked_keys[..tracked_len].contains(&c)
        };
        let mut digital_cands: Vec<DigitalCandidate> = Vec::new();

        for b in &cfg.digital {
            if is_custom_dispatched_digital(b.action_id, in_vehicle)
                || (b.action_id == 394 && pause_uses_esc)
                || esc_managed_id(b)
                || (matches!(b.action_id, 86 | 87) && cover_86_suppressed)
                || (b.action_id == 308 && kick_door_active)
                || (partner_menu_active
                    && matches!(b.action_id, 701 | 702 | 703 | 704 | 705 | 706 | 802))
                || is_suppressed_in_partner_menu(b.action_id, pm_out.suppress_world_key_mask)
                || (single_lockpick_lmb_guard
                    && is_action_suppressed_in_single_lockpick(
                        b.action_id,
                        single_lockpick_ring_active,
                    ))
            {
                continue;
            }
            // When interactive phone UI is open, yield LMB/RMB weapon/melee/grapple clicks to phone accept/cancel
            if phone_open
                && matches!(
                    b.action_id,
                    51 | 52
                        | 53
                        | 162
                        | 163
                        | 186
                        | 187
                        | 295
                        | 296
                        | 308
                        | 309
                        | 310
                        | 311
                        | 312
                        | 313
                        | 315
                        | 316
                        | 317
                        | 321
                        | 322
                        | 323
                        | 324
                )
            {
                continue;
            }
            let active_cond = if eval_input_cond(b.primary, &snap) {
                Some((b.primary, true))
            } else if eval_input_cond(b.secondary, &snap) {
                Some((b.secondary, true))
            } else if is_tracked(b.primary) {
                Some((b.primary, false))
            } else if is_tracked(b.secondary) {
                Some((b.secondary, false))
            } else {
                None
            };
            let Some((cond, phys_down)) = active_cond else {
                continue;
            };
            if is_kick_door_r_suppressed_action(b.action_id, cond, kick_door_r_suppressed)
                || is_veh_breakin_r_suppressed_action(
                    b.action_id,
                    cond,
                    veh_breakin_out.suppress_r_conflicts,
                )
            {
                continue;
            }
            // Prevent holding `F` from Step 1 (door-handle check) from auto-firing `211` Smash Window
            // on the first frame break-in options appear; custom non-`F` rebinds on `211` pass through.
            if b.action_id == 211
                && veh_breakin_out.suppress_smash_f
                && (cond == cfg.special.enter_exit_veh || cond == cfg.special.enter_exit_veh_alt)
            {
                continue;
            }
            // On the live Big Map canvas, LMB/MMB click-vs-drag arbitration owns 517/526 so
            // dragging the map never triggers an accidental waypoint or POI on button-down.
            if map_canvas_live
                && ((b.action_id == 517 && matches!(cond, InputCond::MouseBtn(MOUSE_BTN_LEFT)))
                    || (b.action_id == 526 && matches!(cond, InputCond::MouseBtn(MOUSE_BTN_MIDDLE))))
            {
                continue;
            }
            if !eval_ctx.allows(b.gate) {
                if verbose_on && phys_down && unsafe { is_action_enabled(base, b.action_id) } {
                    let mut v = kbm_diag_v().lock();
                    let now_ms = v.t0.elapsed().as_millis() as u64;
                    let prev = v.last_gate_block_ms.get(&b.action_id).copied().unwrap_or(0);
                    if now_ms >= prev.saturating_add(500) {
                        v.last_gate_block_ms.insert(b.action_id, now_ms);
                        drop(v);
                        pc_log!(
                            "[KBM_DIAG_V] GATE_BLOCKED_DIGITAL aid={} name={} gate={:?} pause={} map={} phone={} wheel={} cur={} m3d={} in_veh={} aiming={} ranged={} en51={}",
                            b.action_id,
                            b.name,
                            b.gate,
                            u8::from(eval_ctx.pause_open),
                            u8::from(eval_ctx.map_open),
                            u8::from(eval_ctx.phone_open),
                            u8::from(eval_ctx.wheel_open),
                            u8::from(eval_ctx.cursor_ui_active),
                            u8::from(eval_ctx.in_3d_menu_ctx),
                            u8::from(eval_ctx.in_vehicle),
                            u8::from(eval_ctx.aiming_rmb),
                            u8::from(eval_ctx.has_ranged_weapon_obj),
                            u8::from(!eval_ctx.firearm_attack_51_disabled),
                        );
                    }
                }
                continue;
            }
            if let Some((node, handle_u32)) = unsafe { resolve_action_node(base, b.action_id) } {
                if unsafe { is_action_node_enabled(base, node) } {
                    let spec = unsafe { read_node_native_binding_spec(base, node) };
                    digital_cands.push(DigitalCandidate {
                        cond,
                        node,
                        handle_u32,
                        diag_id: b.action_id,
                        name: b.name,
                        src: cond_source_tag(cond),
                        spec,
                    });
                } else if diag_on && phys_down {
                    let flags = unsafe { *node.add(0x158) };
                    let mut d = kbm_diag().lock();
                    if (flags & 2) == 0 {
                        d.blocked_inactive_ctx += 1;
                    } else {
                        d.blocked_disabled += 1;
                    }
                }
            }
        }

        // 4a-2. Scoped `ctx[480]` Partner Menu slot bindings (E->701, Q->703 [unless emergency
        //       switch], R->702+802, F->704, LMB->705). Global 701..705 outside `ctx[480]` remain
        //       100% untouched. Routed through `digital_cands` so native RAGE hold/tap specs work.
        if partner_menu_active {
            let scoped_partner: &[(u32, &'static str, InputCond, bool)] = &[
                (701, "INPUT_SCRIPT_RUP", InputCond::Key(b'E' as u16), pm_out.emit_701_e),
                (703, "INPUT_SCRIPT_RLEFT", InputCond::Key(b'Q' as u16), pm_out.emit_703_q),
                (702, "INPUT_SCRIPT_RDOWN", InputCond::Key(b'R' as u16), pm_out.emit_702_802_r),
                (802, "ACT_802_PARTNER_A", InputCond::Key(b'R' as u16), pm_out.emit_702_802_r),
                (704, "INPUT_SCRIPT_RRIGHT", InputCond::Key(b'F' as u16), pm_out.emit_704_f),
                (
                    705,
                    "INPUT_SCRIPT_LB",
                    InputCond::MouseBtn(MOUSE_BTN_LEFT),
                    pm_out.emit_705_lmb,
                ),
            ];
            for &(aid, nm, cond, down) in scoped_partner {
                if !down && !is_tracked(cond) {
                    continue;
                }
                if aid == 703 && emergency_switch_703 {
                    continue;
                }
                if let Some((node, handle_u32)) = unsafe { resolve_action_node(base, aid) } {
                    if unsafe { is_action_node_enabled(base, node) } {
                        let spec = unsafe { read_node_native_binding_spec(base, node) };
                        digital_cands.push(DigitalCandidate {
                            cond,
                            node,
                            handle_u32,
                            diag_id: aid,
                            name: nm,
                            src: cond_source_tag(cond),
                            spec,
                        });
                    }
                }
            }
        }

        // 4a-3. Scoped `KICK_DOOR` (`0xbec87661`, "硬闯"/"Break Open") routing: RAGE consumes
        //       `ActionNode 308` while allowing armed peds (`51 INPUT_ATTACK` remains enabled on
        //       `LMB`). Route `308` to `R` (`World3D`, 0 ms latency) strictly while `0xbec87661` is
        //       active so both armed and unarmed/holstered door breaching match the `[R] ● 硬闯`
        //       prompt icon without firing guns (`51`), drawing holstered weapons (`53`), throwing
        //       melee punches (`309`), or breaking Ch1 Finale QTE / pin-down / stealth grab (`LMB`).
        if kick_door_active && !partner_menu_active && !in_vehicle && eval_ctx.allows(ContextGate::World3D) {
            let kick_cond = InputCond::Key(b'R' as u16);
            let kick_down = eval_input_cond(kick_cond, &snap);
            if kick_down || is_tracked(kick_cond) {
                if let Some((node, handle_u32)) = unsafe { resolve_action_node(base, 308) } {
                    if unsafe { is_action_node_enabled(base, node) } {
                        let spec = unsafe { read_node_native_binding_spec(base, node) };
                        digital_cands.push(DigitalCandidate {
                            cond: kick_cond,
                            node,
                            handle_u32,
                            diag_id: 308,
                            name: "INPUT_KICK_DOOR_308",
                            src: cond_source_tag(kick_cond),
                            spec,
                        });
                    } else if diag_on && kick_down {
                        let flags = unsafe { *node.add(0x158) };
                        pc_log!("[KBM_DIAG] kick_door_308_node_disabled flags=0x{flags:02x}");
                    }
                }
            }
        }

        // 4a-4. Scoped Vehicle Break-In tool prompt routing (`0x3d2c2c78` Slim Jim / `0xe2a02fc1`
        //       Key Cloner on `ActionNode 50`; `0x0e90df14` Scripted Key Cloner on `ActionNode 694`):
        //       routes strictly to `R` (`KeyNoAlt('R')`, `World3D`, 0 ms latency) so pressing and
        //       continuously holding `R` both selects the tool AND seamlessly fills the native
        //       360-degree `[R]` lockpick/cloner ring without ever lifting `R`, while tapping `F`
        //       remains dedicated exclusively to `211 INPUT_VEH_SMASH_WINDOW`.
        if (veh_breakin_prompts.tool_50 || veh_breakin_prompts.tool_694)
            && !partner_menu_active
            && !in_vehicle
            && eval_ctx.allows(ContextGate::World3D)
        {
            let tool_cond = InputCond::KeyNoAlt(b'R' as u16);
            let tool_down = eval_input_cond(tool_cond, &snap);
            if tool_down || is_tracked(tool_cond) {
                if veh_breakin_prompts.tool_50 {
                    if let Some((node, handle_u32)) = unsafe { resolve_action_node(base, 50) } {
                        if unsafe { is_action_node_enabled(base, node) } {
                            let spec = unsafe { read_node_native_binding_spec(base, node) };
                            digital_cands.push(DigitalCandidate {
                                cond: tool_cond,
                                node,
                                handle_u32,
                                diag_id: 50,
                                name: "INPUT_VEH_BREAKIN_TOOL_50",
                                src: cond_source_tag(tool_cond),
                                spec,
                            });
                        }
                    }
                }
                if veh_breakin_prompts.tool_694 {
                    if let Some((node, handle_u32)) = unsafe { resolve_action_node(base, 694) } {
                        if unsafe { is_action_node_enabled(base, node) } {
                            let spec = unsafe { read_node_native_binding_spec(base, node) };
                            digital_cands.push(DigitalCandidate {
                                cond: tool_cond,
                                node,
                                handle_u32,
                                diag_id: 694,
                                name: "INPUT_VEH_BREAKIN_TOOL_694",
                                src: cond_source_tag(tool_cond),
                                spec,
                            });
                        }
                    }
                }
            }
        }

        // 4b. Unified `Esc` / `Backspace` arbiter (`394` Pause tap, UI cancel `397/426/387`,
        // `650` Minigame/TV Quit, `704` Script B, `460` 1000ms Hold Quit, and `UNNAMED_B`) with
        // context-transition release-required latching so safehouse TV quit and Rest never collide.
        let esc_down = eval_input_cond(InputCond::Key(KEY_ESCAPE), &snap);
        let bksp_down = eval_input_cond(InputCond::Key(KEY_BACKSPACE), &snap);
        let esc_blocking_ui = pause_open
            || map_open
            || phone_open
            || settings_open
            || unsafe { is_action_enabled(base, 671) };
        let en_650 = unsafe { is_action_enabled(base, 650) };
        let en_460 = unsafe { is_action_enabled(base, 460) };
        let en_704 = !partner_menu_active && unsafe { is_action_enabled(base, 704) };
        let en_ui_cancel =
            unsafe { is_action_enabled(base, 426) || is_action_enabled(base, 397) };
        let mut en_unnamed_b_mask: u32 = 0;
        if eval_ctx.allows(ContextGate::World3D) {
            for (bit, &aid) in UNNAMED_B_IDS.iter().enumerate() {
                if bit < 32 && unsafe { is_action_enabled(base, aid) } {
                    en_unnamed_b_mask |= 1u32 << bit;
                }
            }
        }
        let esc_out = shared_key_logic().lock().eval_esc_dispatch(EscDispatchInputs {
            esc_down,
            bksp_down,
            blocking_ui: esc_blocking_ui,
            cursor_ui: cursor_ui_active,
            pause_uses_esc,
            ctx: EscContextSig {
                en_650,
                en_460,
                en_704,
                en_ui_cancel,
                en_unnamed_b_mask,
                cam_fixed: ped_ptr != 0 && cam_idle_ticks >= 2 && !esc_blocking_ui && !wheel_open,
            },
            now_ms: timestamp_ms,
        });
        if esc_out.emit_pause_394 && eval_ctx.allows(ContextGate::NotPause) {
            unsafe {
                apply_native_kbm_action(
                    base,
                    394,
                    "INPUT_FRONTEND_PAUSE",
                    1.0,
                    "keyboard",
                    tick_byte,
                    read_flag,
                    snap.last_edge_qpc,
                    diag_on,
                );
            }
        }
        if esc_out.emit_ui_cancel {
            for &(aid, nm) in &[
                (397u32, "INPUT_FRONTEND_CANCEL"),
                (426u32, "INPUT_GAME_MENU_CANCEL"),
                (387u32, "INPUT_FRONTEND_RRIGHT"),
            ] {
                if cfg.action_index.get(&aid).is_some_and(|&i| esc_managed_id(&cfg.digital[i])) {
                    unsafe {
                        apply_native_kbm_action(
                            base, aid, nm, 1.0, "keyboard", tick_byte, read_flag,
                            snap.last_edge_qpc, diag_on,
                        );
                    }
                }
            }
        }
        if esc_out.emit_minigame_quit_650
            && cfg.action_index.get(&650).is_some_and(|&i| esc_managed_id(&cfg.digital[i]))
        {
            unsafe {
                apply_native_kbm_action(
                    base, 650, "INPUT_MINIGAME_QUIT", 1.0, "keyboard", tick_byte, read_flag,
                    snap.last_edge_qpc, diag_on,
                );
            }
        }
        if esc_out.emit_script_b_704
            && !partner_menu_active
            && eval_ctx.allows(ContextGate::World3D)
            && cfg.action_index.get(&704).is_some_and(|&i| esc_managed_id(&cfg.digital[i]))
        {
            unsafe {
                apply_native_kbm_action(
                    base, 704, "INPUT_SCRIPT_RRIGHT", 1.0, "keyboard", tick_byte, read_flag,
                    snap.last_edge_qpc, diag_on,
                );
            }
        }
        if esc_out.emit_quit_460
            && cfg.action_index.get(&460).is_some_and(|&i| esc_managed_id(&cfg.digital[i]))
        {
            unsafe {
                apply_native_kbm_action(
                    base, 460, "INPUT_QUIT", 1.0, "keyboard", tick_byte, read_flag,
                    snap.last_edge_qpc, diag_on,
                );
            }
        }
        if esc_out.emit_unnamed_b_mask != 0 && eval_ctx.allows(ContextGate::World3D) {
            for (bit, &aid) in UNNAMED_B_IDS.iter().enumerate() {
                if bit < 32 && (esc_out.emit_unnamed_b_mask & (1u32 << bit)) != 0 {
                    unsafe {
                        apply_native_kbm_action(
                            base, aid, "UNNAMED_B", 1.0, "keyboard", tick_byte, read_flag,
                            snap.last_edge_qpc, diag_on,
                        );
                    }
                }
            }
        }

        // 4c. Unnamed contextual/script/minigame/inspect `data.rpf P` fallback actions + hash-only
        //     live `ActionNode`s (`0xbd38566b`, `0x8f87bfd6`, `0xc294bf44`), arbitrated together
        //     with `cfg.digital` per `InputCond` via `KbmKeyGestureArbiter`.
        for grp in UNNAMED_P_DIGITAL_FALLBACKS {
            if grp.tag == "UNNAMED_B" {
                continue;
            }
            if is_unnamed_group_suppressed_in_partner_menu(grp.tag, pm_out.suppress_world_key_mask)
                || (single_lockpick_lmb_guard
                    && is_unnamed_group_suppressed_in_single_lockpick(grp.tag))
                || ((kick_door_r_suppressed || veh_breakin_out.suppress_r_conflicts)
                    && grp.tag == "UNNAMED_X")
            {
                continue;
            }
            // Yield unnamed LT/RT mouse triggers while interactive phone UI is open
            if phone_open && matches!(grp.tag, "UNNAMED_LT" | "UNNAMED_RT") {
                continue;
            }
            let active_cond = if eval_input_cond(grp.primary, &snap) {
                Some((grp.primary, true))
            } else if eval_input_cond(grp.secondary, &snap) {
                Some((grp.secondary, true))
            } else if is_tracked(grp.primary) {
                Some((grp.primary, false))
            } else if is_tracked(grp.secondary) {
                Some((grp.secondary, false))
            } else {
                None
            };
            let Some((cond, phys_down)) = active_cond else {
                continue;
            };
            if !eval_ctx.allows(grp.gate) {
                if verbose_on && phys_down {
                    for &aid in grp.ids {
                        if unsafe { is_action_enabled(base, aid) } {
                            let mut v = kbm_diag_v().lock();
                            let now_ms = v.t0.elapsed().as_millis() as u64;
                            let prev = v.last_gate_block_ms.get(&aid).copied().unwrap_or(0);
                            if now_ms >= prev.saturating_add(500) {
                                v.last_gate_block_ms.insert(aid, now_ms);
                                drop(v);
                                pc_log!(
                                    "[KBM_DIAG_V] GATE_BLOCKED_UNNAMED aid={} tag={} gate={:?} pause={} map={} phone={} wheel={} ranged={}",
                                    aid,
                                    grp.tag,
                                    grp.gate,
                                    u8::from(eval_ctx.pause_open),
                                    u8::from(eval_ctx.map_open),
                                    u8::from(eval_ctx.phone_open),
                                    u8::from(eval_ctx.wheel_open),
                                    u8::from(eval_ctx.has_ranged_weapon_obj),
                                );
                            }
                        }
                    }
                }
                continue;
            }
            let src = cond_source_tag(cond);
            for &aid in grp.ids {
                if aid == 694 && veh_breakin_prompts.tool_694 {
                    continue;
                }
                if let Some((node, handle_u32)) = unsafe { resolve_action_node(base, aid) } {
                    if unsafe { is_action_node_enabled(base, node) } {
                        let spec = unsafe { read_node_native_binding_spec(base, node) };
                        digital_cands.push(DigitalCandidate {
                            cond,
                            node,
                            handle_u32,
                            diag_id: aid,
                            name: grp.tag,
                            src,
                            spec,
                        });
                    }
                }
            }
        }

        // 4d. Hash-only `data.rpf` live `ActionNode`s following their parent rebindable actions
        //     (`56` Phone -> `0xbd38566b` Phone AI Peek/Camera & `0x8f87bfd6` Zoom; `74` Wheel ->
        //     `0xc294bf44` Wheel LB sibling) so rebinding `56` or `74` moves them atomically.
        let hash_bindings: &[(u32, &'static str, u32, ContextGate)] = &[
            (HASH_ACTION_PHONE_CAMERA, "INPUT_PHONE_CAMERA", 56, ContextGate::World3D),
            (HASH_ACTION_CELLPHONE_ZOOM, "INPUT_CELLPHONE_ZOOM", 56, ContextGate::World3D),
            (
                HASH_ACTION_WHEEL_SIBLING_LB,
                "INPUT_OPEN_WHEEL_MENU_SIBLING",
                74,
                ContextGate::NotUiOverlay,
            ),
        ];
        for &(nhash, hname, parent_aid, hgate) in hash_bindings {
            if !eval_ctx.allows(hgate) {
                continue;
            }
            let Some(&pidx) = cfg.action_index.get(&parent_aid) else {
                continue;
            };
            let pb = &cfg.digital[pidx];
            let active_cond = if eval_input_cond(pb.primary, &snap) {
                Some(pb.primary)
            } else if eval_input_cond(pb.secondary, &snap) {
                Some(pb.secondary)
            } else if is_tracked(pb.primary) {
                Some(pb.primary)
            } else if is_tracked(pb.secondary) {
                Some(pb.secondary)
            } else {
                None
            };
            let Some(cond) = active_cond else {
                continue;
            };
            if let Some((node, handle_u32)) = unsafe { resolve_action_node_by_hash(base, nhash) } {
                if unsafe { is_action_node_enabled(base, node) } {
                    let spec = unsafe { read_node_native_binding_spec(base, node) };
                    digital_cands.push(DigitalCandidate {
                        cond,
                        node,
                        handle_u32,
                        diag_id: nhash,
                        name: hname,
                        src: cond_source_tag(cond),
                        spec,
                    });
                }
            }
        }

        // 4e. Arbitrate per active/tracked `InputCond` and commit winning actions to RAGE.
        if !digital_cands.is_empty() || tracked_len > 0 {
            let mut active_conds: [InputCond; 24] = [InputCond::None; 24];
            let mut active_cond_cnt = 0usize;
            for &tk in &tracked_keys[..tracked_len] {
                if tk != InputCond::None
                    && !active_conds[..active_cond_cnt].contains(&tk)
                    && active_cond_cnt < active_conds.len()
                {
                    active_conds[active_cond_cnt] = tk;
                    active_cond_cnt += 1;
                }
            }
            for c in &digital_cands {
                if !active_conds[..active_cond_cnt].contains(&c.cond)
                    && active_cond_cnt < active_conds.len()
                {
                    active_conds[active_cond_cnt] = c.cond;
                    active_cond_cnt += 1;
                }
            }
            let mut g_cands: Vec<GestureCandidate> = Vec::with_capacity(16);
            let mut emit_keys: Vec<u32> = Vec::with_capacity(16);
            for &cond in &active_conds[..active_cond_cnt] {
                let phys_down = eval_input_cond(cond, &snap);
                g_cands.clear();
                for c in &digital_cands {
                    if c.cond == cond {
                        g_cands.push(GestureCandidate {
                            node_key: c.diag_id,
                            spec: c.spec,
                        });
                    }
                }
                let (gev, elapsed_ms) = key_gesture_arbiter().lock().eval_key(
                    cond,
                    phys_down,
                    timestamp_ms,
                    &g_cands,
                    &mut emit_keys,
                );
                if diag_on && gev != GestureEvent::None {
                    let em_str: Vec<String> = emit_keys
                        .iter()
                        .map(|&k| {
                            if k >= MAX_ACTION_ID {
                                format!("{k:#010x}")
                            } else {
                                k.to_string()
                            }
                        })
                        .collect();
                    let sp_str: Vec<String> = g_cands
                        .iter()
                        .filter(|g| g.spec.arbitrate || g.spec.kind != NativeTriggerKind::Immediate)
                        .map(|g| {
                            let id_s = if g.node_key >= MAX_ACTION_ID {
                                format!("{:#010x}", g.node_key)
                            } else {
                                g.node_key.to_string()
                            };
                            format!(
                                "{id_s}:{:?}(arb={})",
                                g.spec.kind,
                                u8::from(g.spec.arbitrate)
                            )
                        })
                        .collect();
                    pc_log!(
                        "[KBM_DIAG] gesture cond={cond:?} ev={gev:?} elapsed_ms={elapsed_ms} emit=[{}] specs=[{}]",
                        em_str.join(","),
                        sp_str.join(",")
                    );
                }
                for &ek in &emit_keys {
                    if let Some(dc) = digital_cands.iter().find(|c| c.cond == cond && c.diag_id == ek)
                    {
                        unsafe {
                            apply_native_kbm_node(
                                base,
                                dc.node,
                                dc.handle_u32,
                                dc.diag_id,
                                dc.name,
                                1.0,
                                dc.src,
                                tick_byte,
                                read_flag,
                                snap.last_edge_qpc,
                                diag_on,
                            );
                        }
                    }
                }
            }
        }

        // 5. Phone mouse shortcuts when phone UI is open (LMB accept, RMB cancel, WASD nav)
        if phone_open && !pause_open && !map_open {
            if (snap.mouse_btns & MOUSE_BTN_LEFT) != 0 {
                for &(aid, nm) in &[
                    (396u32, "INPUT_FRONTEND_ACCEPT"),
                    (425, "INPUT_GAME_MENU_ACCEPT"),
                ] {
                    unsafe {
                        apply_native_kbm_action(
                            base, aid, nm, 1.0, "mouse", tick_byte, read_flag, snap.last_edge_qpc,
                            diag_on,
                        );
                    }
                }
            }
            if (snap.mouse_btns & MOUSE_BTN_RIGHT) != 0 {
                for &(aid, nm) in &[
                    (375u32, "INPUT_CELLPHONE_CANCEL"),
                    (397, "INPUT_FRONTEND_CANCEL"),
                    (426, "INPUT_GAME_MENU_CANCEL"),
                ] {
                    unsafe {
                        apply_native_kbm_action(
                            base, aid, nm, 1.0, "mouse", tick_byte, read_flag, snap.last_edge_qpc,
                            diag_on,
                        );
                    }
                }
            }
        }

        // 5b. Native PC Big Map mouse click pulses (short LMB = Waypoint/Select A, short MMB = POI X,
        //     RMB = Back B, X1/X2 = Prev/Next Tab LB/RB). Dragging LMB/MMB pans cleanly with zero click.
        let map_pulses = {
            let mut mm = map_mouse().lock();
            mm.sync_active(map_canvas_live, snap.mouse_btns);
            if !map_canvas_live {
                MAP_CURSOR_ACTIVE.store(false, Ordering::Relaxed);
            }
            mm.poll_pulses(map_clock_us())
        };
        if map_canvas_live && !is_rebind_capturing() && !capture_guard {
            if map_pulses.accept {
                for &(aid, nm) in &[
                    (517u32, "INPUT_MAP_MENU_ACCEPT"),
                    (396, "INPUT_FRONTEND_ACCEPT"),
                    (425, "INPUT_GAME_MENU_ACCEPT"),
                    (384, "INPUT_FRONTEND_RDOWN"),
                ] {
                    unsafe {
                        apply_native_kbm_action(
                            base, aid, nm, 1.0, "mouse", tick_byte, read_flag, snap.last_edge_qpc,
                            diag_on,
                        );
                    }
                }
                if diag_on {
                    kbm_diag().lock().map_wp_pulses += 1;
                }
            }
            if map_pulses.cancel {
                for &(aid, nm) in &[
                    (518u32, "INPUT_MAP_MENU_CANCEL"),
                    (397, "INPUT_FRONTEND_CANCEL"),
                    (426, "INPUT_GAME_MENU_CANCEL"),
                    (387, "INPUT_FRONTEND_RRIGHT"),
                ] {
                    unsafe {
                        apply_native_kbm_action(
                            base, aid, nm, 1.0, "mouse", tick_byte, read_flag, snap.last_edge_qpc,
                            diag_on,
                        );
                    }
                }
            }
            if map_pulses.poi {
                for &(aid, nm) in &[
                    (526u32, "INPUT_MAP_POI"),
                    (519, "INPUT_MAP_MENU_OPTION"),
                    (398, "INPUT_FRONTEND_X"),
                    (427, "INPUT_GAME_MENU_OPTION"),
                    (386, "INPUT_FRONTEND_RLEFT"),
                ] {
                    unsafe {
                        apply_native_kbm_action(
                            base, aid, nm, 1.0, "mouse", tick_byte, read_flag, snap.last_edge_qpc,
                            diag_on,
                        );
                    }
                }
            }
            if map_pulses.tab_prev {
                for &(aid, nm) in &[
                    (400u32, "INPUT_FRONTEND_LB"),
                    (433, "INPUT_GAME_MENU_TAB_LEFT"),
                ] {
                    unsafe {
                        apply_native_kbm_action(
                            base, aid, nm, 1.0, "mouse", tick_byte, read_flag, snap.last_edge_qpc,
                            diag_on,
                        );
                    }
                }
            }
            if map_pulses.tab_next {
                for &(aid, nm) in &[
                    (401u32, "INPUT_FRONTEND_RB"),
                    (434, "INPUT_GAME_MENU_TAB_RIGHT"),
                ] {
                    unsafe {
                        apply_native_kbm_action(
                            base, aid, nm, 1.0, "mouse", tick_byte, read_flag, snap.last_edge_qpc,
                            diag_on,
                        );
                    }
                }
            }
        }

        // 5c. Native PC Pause / Settings / Menu mouse wheel list scroll & RMB Back
        //     (strictly outside Big Map, Phone, Weapon Wheel, Cutscenes, and Keybind Capture).
        let menu_mouse_active = !map_canvas_live
            && !phone_open
            && !wheel_open
            && !cutscene_active
            && !is_rebind_capturing()
            && !capture_guard
            && (pause_open || settings_open || cursor_ui_active);
        let menu_out = menu_mouse().lock().step(
            menu_mouse_active,
            snap.wheel_up,
            snap.wheel_down,
            (snap.mouse_btns & MOUSE_BTN_RIGHT) != 0,
            LAST_RMB_IN_CLIENT.load(Ordering::Acquire),
        );
        if menu_mouse_active {
            match menu_out.wheel_dir {
                Some(MenuWheelDir::Up) => {
                    for &(aid, nm) in &[
                        (381u32, "INPUT_FRONTEND_UP"),
                        (414, "INPUT_FRONTEND_NAV_UP"),
                        (429, "INPUT_GAME_MENU_UP"),
                        (805, "INPUT_GAME_MENU_UP_ALT"),
                    ] {
                        unsafe {
                            apply_native_kbm_action(
                                base, aid, nm, 1.0, "mouse", tick_byte, read_flag,
                                snap.last_edge_qpc, diag_on,
                            );
                        }
                    }
                    if diag_on {
                        kbm_diag().lock().menu_wheel_steps += 1;
                    }
                }
                Some(MenuWheelDir::Down) => {
                    for &(aid, nm) in &[
                        (380u32, "INPUT_FRONTEND_DOWN"),
                        (415, "INPUT_FRONTEND_NAV_DOWN"),
                        (430, "INPUT_GAME_MENU_DOWN"),
                        (806, "INPUT_GAME_MENU_DOWN_ALT"),
                    ] {
                        unsafe {
                            apply_native_kbm_action(
                                base, aid, nm, 1.0, "mouse", tick_byte, read_flag,
                                snap.last_edge_qpc, diag_on,
                            );
                        }
                    }
                    if diag_on {
                        kbm_diag().lock().menu_wheel_steps += 1;
                    }
                }
                None => {}
            }
            if menu_out.rmb_back {
                for &(aid, nm) in &[
                    (397u32, "INPUT_FRONTEND_CANCEL"),
                    (426, "INPUT_GAME_MENU_CANCEL"),
                    (387, "INPUT_FRONTEND_RRIGHT"),
                    (671, "INPUT_WARNING_CANCEL"),
                ] {
                    unsafe {
                        apply_native_kbm_action(
                            base, aid, nm, 1.0, "mouse", tick_byte, read_flag, snap.last_edge_qpc,
                            diag_on,
                        );
                    }
                }
                if diag_on {
                    kbm_diag().lock().menu_rmb_backs += 1;
                }
            }
        }

        // 6. All live axis bindings (using progressive ramp values when ramp_channel is Some,
        // and generic Raw Input mouse-delta -> analog normalization when mouse_axis != None)
        for ax in &cfg.axes {
            // Cursor-pivot wheel zoom on the live Big Map owns wheel zooming without double-zooming 422.
            if map_canvas_live && ax.action_id == 422 {
                continue;
            }
            if single_lockpick_ring_active
                && is_action_suppressed_in_single_lockpick(ax.action_id, true)
            {
                continue;
            }
            let (val, src) = if let Some(ch) = ax.ramp_channel {
                if !eval_ctx.allows(ax.gate) {
                    (0.0, "keyboard")
                } else if !veh_active {
                    // Non-CVehicle platform contexts (e.g. `ctx[361]` scissor lift enabling `154`
                    // while `in_vehicle == false`) fall back to direct axis evaluation.
                    eval_live_axis(ax, &snap, &eval_ctx)
                } else {
                    let v = match ch {
                        RAMP_CH_STEER => ramp_steer,
                        RAMP_CH_ROLL => ramp_roll,
                        RAMP_CH_PITCH => ramp_pitch,
                        _ => eval_live_axis(ax, &snap, &eval_ctx).0,
                    };
                    (v, "keyboard")
                }
            } else {
                eval_live_axis(ax, &snap, &eval_ctx)
            };
            if val.abs() > 0.001 {
                unsafe {
                    apply_native_kbm_action(
                        base,
                        ax.action_id,
                        ax.name,
                        val,
                        src,
                        tick_byte,
                        read_flag,
                        snap.last_edge_qpc,
                        diag_on,
                    );
                }
            }
        }

        // 6b. Scene-exclusive unnamed analog stick fallbacks (`UNNAMED_P_ANALOG_FALLBACKS`)
        for grp in UNNAMED_P_ANALOG_FALLBACKS {
            let probe = LiveAxisBinding {
                action_id: 0,
                name: grp.tag,
                neg_primary: grp.neg_primary,
                neg_secondary: grp.neg_secondary,
                pos_primary: grp.pos_primary,
                pos_secondary: grp.pos_secondary,
                gate: grp.gate,
                ramp_channel: None,
                mouse_axis: grp.mouse_axis,
            };
            let (val, src) = eval_live_axis(&probe, &snap, &eval_ctx);
            if val.abs() > 0.001 {
                for &aid in grp.ids {
                    unsafe {
                        apply_native_kbm_action(
                            base,
                            aid,
                            grp.tag,
                            val,
                            src,
                            tick_byte,
                            read_flag,
                            snap.last_edge_qpc,
                            diag_on,
                        );
                    }
                }
            }
        }

        // 6c. Native `ActionNode[6..=11]` (`INPUT_LOOK_LR/UD` & `LOOK_*_ONLY`) mouse velocity
        // population for all secondary camera/aim/script consumers (`0x04a20480` across 7 camera
        // vtables, `0x00b69ce0` auto-center override, `0x007c8450`, `0x02f8e380`, `.ysc` scripts).
        // `gta6_pc_kbm_camera_look_update` masks ONLY KBM-written slots across `0x00e4e3d0` so
        // `camThirdPersonCamera` / `camFirstPersonShooterCamera` keep exact 1:1 raw-count mouse
        // look with zero double-rotation while Xbox gamepad right-stick remains 100% untouched.
        if eval_ctx.mouse_analog_ok
            && !eval_ctx.wheel_open
            && !pm_out.capture_mouse_select
            && (snap.mouse_dx != 0 || snap.mouse_dy != 0)
        {
            let lx = mouse_delta_to_analog_axis(
                snap.mouse_dx,
                snap.dt_sec,
                snap.mouse_axis_sens,
                snap.mouse_axis_default_sens,
                false,
            );
            let ly = mouse_delta_to_analog_axis(
                snap.mouse_dy,
                snap.dt_sec,
                snap.mouse_axis_sens,
                snap.mouse_axis_default_sens,
                snap.invert_y,
            );
            KBM_LOOK_NORM_XY_BITS.store(
                (lx.to_bits() as u64) | ((ly.to_bits() as u64) << 32),
                Ordering::Release,
            );
            let mut look_mask: u8 = 0;
            let look_writes: &[(u8, u32, &'static str, f32)] = &[
                (0, 6, "INPUT_LOOK_LR", lx),
                (1, 7, "INPUT_LOOK_UD", ly),
                (2, 8, "INPUT_LOOK_UP_ONLY", (-ly).max(0.0)),
                (3, 9, "INPUT_LOOK_DOWN_ONLY", ly.max(0.0)),
                (4, 10, "INPUT_LOOK_LEFT_ONLY", (-lx).max(0.0)),
                (5, 11, "INPUT_LOOK_RIGHT_ONLY", lx.max(0.0)),
            ];
            for &(bit, aid, nm, val) in look_writes {
                if val.abs() > 0.001 {
                    let wrote = unsafe {
                        apply_native_kbm_action(
                            base,
                            aid,
                            nm,
                            val,
                            "mouse",
                            tick_byte,
                            read_flag,
                            snap.last_edge_qpc,
                            diag_on,
                        )
                    };
                    if wrote {
                        look_mask |= 1u8 << bit;
                    }
                }
            }
            KBM_WROTE_LOOK_MASK.store(look_mask, Ordering::Release);
        }

        // 7. Shared-key disambiguation: F (50/169), G (784/102/832/91/106/109), H (168/851 vs 191)
        if eval_ctx.allows(ContextGate::NotUiOverlay) {
            let veh_breakin_f_enter_blocked = !in_vehicle
                && (veh_breakin_prompts.tool_50
                    || veh_breakin_prompts.tool_694
                    || veh_breakin_prompts.smash_211
                    || veh_breakin_lp_active);
            let f_down = !wheel_open
                && !veh_breakin_f_enter_blocked
                && (pm_out.suppress_world_key_mask & PM_KEY_F) == 0
                && (eval_input_cond(cfg.special.enter_exit_veh, &snap)
                    || eval_input_cond(cfg.special.enter_exit_veh_alt, &snap));
            let g_down = eval_input_cond(cfg.special.g_action, &snap);
            let h_down = in_vehicle && !wheel_open && eval_input_cond(cfg.special.headlight_roof, &snap);
            let wheel_784_en = wheel_open && unsafe { is_action_enabled(base, 784) };

            let ((emit_50, emit_169), g_long_106, (emit_168, emit_191)) = {
                let mut skl = shared_key_logic().lock();
                let f_res = skl.eval_f_enter_exit(f_down, in_vehicle);
                let g_long = if wheel_784_en {
                    if !g_down {
                        skl.g_held_start_ms = None;
                        skl.g_long_fired = false;
                    }
                    false
                } else if g_down {
                    let start = *skl.g_held_start_ms.get_or_insert(timestamp_ms);
                    if timestamp_ms.wrapping_sub(start) >= G_HOLD_THRESHOLD_MS {
                        skl.g_long_fired = true;
                        true
                    } else {
                        false
                    }
                } else {
                    skl.g_held_start_ms = None;
                    skl.g_long_fired = false;
                    false
                };
                let h_res = if in_vehicle && !wheel_open {
                    skl.eval_h_headlight_roof(h_down, timestamp_ms)
                } else {
                    skl.h_held_start_ms = None;
                    skl.h_long_fired = false;
                    (false, false)
                };
                (f_res, g_long, h_res)
            };

            if emit_50 {
                unsafe {
                    apply_native_kbm_action(
                        base, 50, "INPUT_ENTER", 1.0, "keyboard", tick_byte, read_flag,
                        snap.last_edge_qpc, diag_on,
                    );
                }
            }
            if emit_169 {
                unsafe {
                    apply_native_kbm_action(
                        base, 169, "INPUT_VEH_EXIT", 1.0, "keyboard", tick_byte, read_flag,
                        snap.last_edge_qpc, diag_on,
                    );
                }
            }
            if emit_168 {
                for &(aid, nm) in &[
                    (168u32, "INPUT_VEH_HEADLIGHT"),
                    (851, "INPUT_VEH_HEADLIGHT_HOLD"),
                ] {
                    unsafe {
                        apply_native_kbm_action(
                            base, aid, nm, 1.0, "keyboard", tick_byte, read_flag,
                            snap.last_edge_qpc, diag_on,
                        );
                    }
                }
            }
            if emit_191 {
                unsafe {
                    apply_native_kbm_action(
                        base, 191, "INPUT_VEH_ROOF", 1.0, "keyboard", tick_byte, read_flag,
                        snap.last_edge_qpc, diag_on,
                    );
                }
            }
            if g_down {
                if wheel_784_en {
                    unsafe {
                        apply_native_kbm_action(
                            base, 784, "INPUT_HUD_QUICK_SELECT_DROP_TARGET", 1.0, "keyboard",
                            tick_byte, read_flag, snap.last_edge_qpc, diag_on,
                        );
                    }
                } else if !wheel_open {
                    if g_long_106 {
                        unsafe {
                            apply_native_kbm_action(
                                base, 106, "INPUT_DROP_WEAPON", 1.0, "keyboard", tick_byte,
                                read_flag, snap.last_edge_qpc, diag_on,
                            );
                        }
                    } else {
                        for &(aid, nm) in &[
                            (102u32, "INPUT_CONTEXT_SECONDARY"),
                            (832u32, "INPUT_CONTEXT_ACTION_ALT"),
                            (91u32, "INPUT_DETONATE"),
                            (109u32, "INPUT_QUICK_THROW"),
                        ] {
                            unsafe {
                                apply_native_kbm_action(
                                    base, aid, nm, 1.0, "keyboard", tick_byte, read_flag,
                                    snap.last_edge_qpc, diag_on,
                                );
                            }
                        }
                    }
                }
            }
        }
        // Feed normalized Win32 client mouse cursor coordinates into INPUT_CURSOR_X/Y (569/570)
        // during Pause / Native Settings / Cursor UI so native fwui hover, click, and slider drag work.
        if (pause_open || cursor_ui_active || settings_open)
            && last_input_device() == ActiveInputDevice::Kbm
        {
            let cx = CLIENT_CURSOR_X.load(Ordering::Relaxed);
            let cy = CLIENT_CURSOR_Y.load(Ordering::Relaxed);
            let cw = CLIENT_W.load(Ordering::Relaxed).max(1);
            let ch = CLIENT_H.load(Ordering::Relaxed).max(1);
            if cx >= 0 && cy >= 0 {
                let nx = (cx as f32 / cw as f32).clamp(0.0, 1.0);
                let ny = (cy as f32 / ch as f32).clamp(0.0, 1.0);
                unsafe {
                    apply_native_kbm_action(
                        base, 569, "INPUT_CURSOR_X", nx, "mouse", tick_byte, read_flag,
                        snap.last_edge_qpc, false,
                    );
                    apply_native_kbm_action(
                        base, 570, "INPUT_CURSOR_Y", ny, "mouse", tick_byte, read_flag,
                        snap.last_edge_qpc, false,
                    );
                }
            }
        }
        drop(cfg_guard);
    }

    let commit_dirty: unsafe extern "C" fn() =
        unsafe { std::mem::transmute(base + RVA_ACTION_COMMIT_DIRTY) };
    unsafe { commit_dirty() };

    crate::pc_input::tick_diag_if_pad_unpolled();
}

/// Temporarily zeroes `ch.cur` ONLY for KBM-written `ActionNode[6..=11]` across `0x00e4e3d0`
/// (`orig`) so `camThirdPersonCamera` / `camFirstPersonShooterCamera` do not double-apply mouse
/// input, while immediately restoring them afterward for `0x00b69ce0`, `0x04a20480`, `0x007c8450`,
/// and scripts. Xbox gamepad right-stick values (`KBM_WROTE_LOOK_MASK` bit == 0) are never touched.
#[derive(Clone, Copy)]
struct SavedLookNodeCh {
    cur_ptr: *mut f32,
    val: f32,
}

unsafe fn mask_kbm_look_nodes_for_orig(base: usize, mask: u8) -> ([SavedLookNodeCh; 24], usize) {
    let mut saved = [SavedLookNodeCh {
        cur_ptr: std::ptr::null_mut(),
        val: 0.0,
    }; 24];
    let mut count = 0usize;
    if mask == 0 {
        return (saved, 0);
    }
    for bit in 0u8..6u8 {
        if (mask & (1u8 << bit)) == 0 {
            continue;
        }
        let aid = 6u32 + (bit as u32);
        let Some((node, _)) = (unsafe { resolve_action_node(base, aid) }) else {
            continue;
        };
        let val_state = unsafe { node.add(0xd0) };
        let nch = unsafe { *(val_state.add(4) as *const u32) }.clamp(1, 4);
        let chs = unsafe { *(val_state.add(8) as *const *mut u8) };
        if chs.is_null() {
            continue;
        }
        for c in 0..nch {
            if count >= saved.len() {
                break;
            }
            let cur_ptr = unsafe { chs.add((c as usize) * 0x30 + 4) as *mut f32 };
            let cur_val = unsafe { *cur_ptr };
            if cur_val != 0.0 {
                saved[count] = SavedLookNodeCh {
                    cur_ptr,
                    val: cur_val,
                };
                count += 1;
                unsafe { *cur_ptr = 0.0 };
            }
        }
    }
    (saved, count)
}

unsafe fn restore_kbm_look_nodes_after_orig(saved: &[SavedLookNodeCh], count: usize) {
    for item in &saved[..count] {
        if !item.cur_ptr.is_null() {
            unsafe { *item.cur_ptr = item.val };
        }
    }
}

/// Replaces `0x0420a142` (third-person orbit cam — shared by on-foot & vehicle follow cam) and
/// `0x03220cd3` (first-person/aim cam) calls to `0x00e4e3d0`.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_camera_look_update(
    look_state: *mut u8,
    locked_or_zero: u8,
) {
    let base = exe_base();
    if base == 0 {
        return;
    }
    CAM_LOOK_EPOCH.fetch_add(1, Ordering::Release);

    let orig: unsafe extern "C" fn(*mut u8, u8) =
        unsafe { std::mem::transmute(base + RVA_CAM_LOOK_UPDATE_ORIG) };
    let kbm_look_mask = KBM_WROTE_LOOK_MASK.load(Ordering::Acquire);
    let (saved_look, saved_look_n) = unsafe { mask_kbm_look_nodes_for_orig(base, kbm_look_mask) };
    unsafe { orig(look_state, locked_or_zero) };
    unsafe { restore_kbm_look_nodes_after_orig(&saved_look, saved_look_n) };

    // Do NOT consume or discard Raw Input mouse deltas while TAB Weapon Wheel, Left-Alt
    // Character Switch mouse-select, or Single-Stick Lockpick / Key Cloner is active —
    // their controllers consume Raw Input directly while 3D camera stays frozen.
    if unsafe { is_wheel_menu_active(base) }
        || PARTNER_MOUSE_SELECT_ACTIVE.load(Ordering::Acquire)
        || is_single_lockpick_kbm_active()
    {
        return;
    }

    let diag_on = kbm_diag_enabled();
    if diag_on {
        let mut d = kbm_diag().lock();
        d.cam_look_ticks += 1;
        if !look_state.is_null() {
            let sx = unsafe { *(look_state.add(0x30) as *const f32) };
            let sy = unsafe { *(look_state.add(0x34) as *const f32) };
            if (sx - d.last_cam_scale_xy.0).abs() > 0.01
                || (sy - d.last_cam_scale_xy.1).abs() > 0.01
            {
                pc_log!(
                    "[KBM_DIAG] cam_scale_change ({:.3},{:.3}) -> ({sx:.3},{sy:.3})",
                    d.last_cam_scale_xy.0,
                    d.last_cam_scale_xy.1
                );
            }
            d.last_cam_scale_xy = (sx, sy);
        }
    }

    let scale_locked = if look_state.is_null() {
        true
    } else {
        let sx = unsafe { *(look_state.add(0x30) as *const f32) };
        let sy = unsafe { *(look_state.add(0x34) as *const f32) };
        sx == 0.0 && sy == 0.0
    };
    let look_blocked = locked_or_zero != 0
        || scale_locked
        || is_settings_open()
        || is_community_mod_overlay_mouse_active()
        || unsafe { is_system_ui_showing(base) }
        || unsafe { is_pause_menu_open(base) }
        || unsafe { is_map_menu_active(base) }
        || unsafe { is_cursor_ui_active(base) }
        || unsafe { is_cutscene_skip_active(base) }
        || !unsafe { is_action_enabled(base, ACTION_ID_LOOK_LR) }
        || !unsafe { is_action_enabled(base, ACTION_ID_LOOK_UD) };

    let cur_tick = unsafe { *((base + RVA_ACTION_TICK_BYTE) as *const u8) };
    let (fresh_delta, live_btns) = {
        let mut col = collector().lock();
        let d = col.take_mouse_delta();
        let btns = col.mouse_buttons_held;
        if crate::diag_input_rec::mode_fast() == 2 && (d.0 != 0 || d.1 != 0) {
            crate::diag_input_rec::publish_live_mouse(d.0, d.1, btns);
        }
        (d, btns)
    };

    let (sum_dx, sum_dy, prev_discarded, is_multi_cam) = {
        let mut share = cam_frame_mouse().lock();
        let res = share.resolve_for_camera(cur_tick, look_state as usize, look_blocked, fresh_delta);
        if res.3 && kbm_diag_verbose_enabled() && !share.multi_cam_logged {
            share.multi_cam_logged = true;
            let n_cams = share.applied_len;
            drop(share);
            pc_log!(
                "[KBM_DIAG_V] MULTI_CAM_SHARE tick={cur_tick} cams={n_cams} d=({},{}) ptr={:#x}",
                res.0,
                res.1,
                look_state as usize
            );
        }
        res
    };

    if diag_on && (prev_discarded.0 != 0 || prev_discarded.1 != 0) {
        let mut d = kbm_diag().lock();
        d.mouse_discard_count += 1;
        d.mouse_discard_dx = d.mouse_discard_dx.saturating_add(prev_discarded.0);
        d.mouse_discard_dy = d.mouse_discard_dy.saturating_add(prev_discarded.1);
    }

    if look_blocked {
        if kbm_diag_verbose_enabled() && (fresh_delta.0 != 0 || fresh_delta.1 != 0) {
            let mut v = kbm_diag_v().lock();
            let now_ms = v.t0.elapsed().as_millis() as u64;
            if now_ms >= v.last_cam_block_ms.saturating_add(250) {
                v.last_cam_block_ms = now_ms;
                drop(v);
                let (sx, sy) = if look_state.is_null() {
                    (0.0, 0.0)
                } else {
                    unsafe {
                        (
                            *(look_state.add(0x30) as *const f32),
                            *(look_state.add(0x34) as *const f32),
                        )
                    }
                };
                pc_log!(
                    "[KBM_DIAG_V] CAM_LOOK_BLOCKED d=({},{}) locked={locked_or_zero} scale_locked={} scale=({sx:.3},{sy:.3}) settings={} sys_ui={} pause={} map={} cur={} cut={} en6={} en7={}",
                    fresh_delta.0,
                    fresh_delta.1,
                    u8::from(scale_locked),
                    u8::from(is_settings_open()),
                    u8::from(unsafe { is_system_ui_showing(base) }),
                    u8::from(unsafe { is_pause_menu_open(base) }),
                    u8::from(unsafe { is_map_menu_active(base) }),
                    u8::from(unsafe { is_cursor_ui_active(base) }),
                    u8::from(unsafe { is_cutscene_skip_active(base) }),
                    u8::from(unsafe { is_action_enabled(base, ACTION_ID_LOOK_LR) }),
                    u8::from(unsafe { is_action_enabled(base, ACTION_ID_LOOK_UD) }),
                );
            }
        }
        return;
    }

    if sum_dx == 0 && sum_dy == 0 {
        // Leave `[look_state+0x10/+0x8c/+0x90/+0x94/+0x3c0]` untouched when mouse is idle so Gamepad
        // and on-foot cameras stay 100% native; KBM vehicle auto-center is controlled natively in
        // `gta6_pc_kbm_cam_auto_center_update` (`0x007c5ee1 -> 0x00b69900`).
        return;
    }

    let in_veh = LAST_IN_VEHICLE.load(Ordering::Relaxed);
    let aiming = LAST_AIMING_RMB.load(Ordering::Relaxed) || (live_btns & MOUSE_BTN_RIGHT) != 0;
    let (sens, invert_y, mode_tag) = {
        let cfg = live_config().read();
        if aiming {
            (cfg.sens_aim, cfg.invert_y, "aim")
        } else if in_veh {
            (cfg.sens_drive, cfg.invert_y, "drive")
        } else {
            (cfg.sens_walk, cfg.invert_y, "walk")
        }
    };
    let (dyaw_rad, dpitch_rad) = compute_mouse_look_rad(sum_dx, sum_dy, sens, invert_y);

    // Mirror normalized mouse velocity into `[look_state + 0x10/+0x14]` (`raw_stick`),
    // `[look_state + 0x8c]` (`squared_mag`, checked by `0x00b69ce0` when `[rdx+0x40] != 0`), and
    // `[look_state + 0x3c0]` (`stick_mag`) so RAGE's auto-center/constraint helpers recognize live
    // KBM look identically to Xbox right-stick deflection.
    let packed_xy = KBM_LOOK_NORM_XY_BITS.load(Ordering::Acquire);
    let (mut norm_x, mut norm_y) = (
        f32::from_bits(packed_xy as u32),
        f32::from_bits((packed_xy >> 32) as u32),
    );
    if norm_x == 0.0 && norm_y == 0.0 {
        norm_x = ((sum_dx as f32) / 15.0).clamp(-1.0, 1.0);
        norm_y = (((if invert_y { -sum_dy } else { sum_dy }) as f32) / 15.0).clamp(-1.0, 1.0);
    }
    if norm_x == 0.0 && sum_dx != 0 {
        norm_x = if sum_dx > 0 { 0.05 } else { -0.05 };
    }
    if norm_y == 0.0 && sum_dy != 0 {
        let y_sign = if invert_y { -sum_dy } else { sum_dy };
        norm_y = if y_sign > 0 { 0.05 } else { -0.05 };
    }
    let norm_sq = norm_x * norm_x + norm_y * norm_y;
    let norm_mag = norm_sq.sqrt();

    let (post_yaw, post_pitch) = unsafe {
        let yaw_ptr = look_state as *mut f32;
        let pitch_ptr = look_state.add(4) as *mut f32;
        *yaw_ptr += dyaw_rad;
        *pitch_ptr += dpitch_rad;
        *(look_state.add(0x10) as *mut f32) = norm_x;
        *(look_state.add(0x14) as *mut f32) = norm_y;
        *(look_state.add(0x8c) as *mut f32) = norm_sq;
        *(look_state.add(0x3c0) as *mut f32) = norm_mag;
        let now_ms = *((base + RVA_GAME_TIME_MS) as *const u32);
        *(look_state.add(0x90) as *mut u32) = now_ms;
        *look_state.add(0x94) = 1u8;
        (*yaw_ptr, *pitch_ptr)
    };

    if diag_on && !is_multi_cam {
        let mut d = kbm_diag().lock();
        d.mouse_applied_ticks += 1;
        match mode_tag {
            "aim" => d.aim_look_ticks += 1,
            "drive" => d.drive_look_ticks += 1,
            _ => d.walk_look_ticks += 1,
        }
        d.mouse_sum_dx = d.mouse_sum_dx.saturating_add(sum_dx);
        d.mouse_sum_dy = d.mouse_sum_dy.saturating_add(sum_dy);
        d.mouse_sum_dyaw_deg += dyaw_rad.to_degrees() as f64;
        d.mouse_sum_dpitch_deg += dpitch_rad.to_degrees() as f64;
        if sum_dx != 0 {
            d.note_first_action(ACTION_ID_LOOK_LR, "INPUT_LOOK_LR", dyaw_rad.to_degrees(), "mouse");
        }
        if sum_dy != 0 {
            d.note_first_action(ACTION_ID_LOOK_UD, "INPUT_LOOK_UD", dpitch_rad.to_degrees(), "mouse");
        }
        if (aiming || (live_btns & MOUSE_BTN_LEFT) != 0) && d.aim_fire_ray_samples < 16 {
            d.aim_fire_ray_samples += 1;
            let n = d.aim_fire_ray_samples;
            drop(d);
            pc_log!(
                "[KBM_DIAG] aim_cam_ray #{n} mode={mode_tag} sens={sens:.3} d=({sum_dx},{sum_dy}) cam_yaw={:.4} cam_pitch={:.4} firing={}",
                post_yaw,
                post_pitch,
                u8::from((live_btns & MOUSE_BTN_LEFT) != 0)
            );
        }
    }
}

/// Build-time replacement for `0x036f1a1a: call 0x036f1e10` inside `Lockpick::Update` (`0x036f1970`).
/// - For **Car Hotwire (`type 5/6`)**: calls original `0x036f1e10` ONLY (reads real Xbox gamepad
///   sticks untouched; ZERO fake stick synthesis and ZERO legacy `LMB`/`Space`/`Enter` trigger).
/// - For **non-hotwire single-stick Lockpick / Key Cloner (`!is_car_hotwire_type(ltype)` and
///   `*(this + 0x7c) != 2`)**: runs pure directional 2D stick control (`SingleStickLockpickController`)
///   via Mouse 2D (freezing 3D camera) and keyboard `WASD`/`IJKL`/Arrows while suppressing `LMB`
///   melee kick leaks and yielding 100% to Xbox controller sticks whenever pad deflects.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_lockpick_read_sticks(
    this_ptr: *mut u8,
    ped_ptr: *mut u8,
) {
    let base = exe_base();
    if base == 0 || this_ptr.is_null() {
        return;
    }
    let orig: unsafe extern "C" fn(*mut u8, *mut u8) =
        unsafe { std::mem::transmute(base + RVA_LOCKPICK_READ_STICKS_ORIG) };
    unsafe { orig(this_ptr, ped_ptr) };

    // Vehicle Hold-R Lockpicks (`type 1/2` Slim Jim, `type 3` Key Cloner, `type 5/6` Car Hotwire)
    // run pure native Hold-R in `gta6_pc_kbm_lockpick_update_progress` with zero synthesized stick
    // vectors and zero legacy LMB/Space/Enter path. Non-vehicle world doors/safes (`type 7/9`)
    // continue into `SingleStickLockpickController` untouched!
    let ltype = unsafe { *(this_ptr.add(0x78) as *const u32) };
    let stick_mode = unsafe { *(this_ptr.add(0x7c) as *const u32) };
    if is_hold_r_lockpick_type(ltype) || stick_mode == 2 {
        return;
    }

    let num_stages = unsafe { *(this_ptr.add(0x144) as *const u32) };
    let stage = unsafe { *(this_ptr.add(0x10) as *const u32) };
    let finish_start_ms = unsafe { *(this_ptr.add(0x8c) as *const i32) };
    let session_in_progress = num_stages > 0 && stage < num_stages && finish_start_ms < 0;
    if !session_in_progress {
        clear_single_lockpick_kbm_active();
        single_lockpick_ctrl().lock().reset();
        return;
    }

    // Always yield 100% to Xbox controller whenever pad deflects or active input device is Gamepad.
    let pad_mag1 = unsafe { *(this_ptr.add(0x100) as *const f32) };
    let pad_mag2 = unsafe { *(this_ptr.add(0x120) as *const f32) };
    if pad_mag1 > 0.05 || pad_mag2 > 0.05 || last_input_device() == ActiveInputDevice::Gamepad {
        clear_single_lockpick_kbm_active();
        single_lockpick_ctrl().lock().reset();
        return;
    }

    let ui_blocked = is_settings_open()
        || is_capture_guard_active()
        || unsafe { is_system_ui_showing(base) }
        || unsafe { is_pause_menu_open(base) }
        || unsafe { is_map_menu_active(base) }
        || unsafe { is_wheel_menu_active(base) }
        || unsafe { is_phone_ui_active(base) };

    let (has_focus, mouse_dx, mouse_dy, kb_x, kb_y) = {
        let mut col = collector().lock();
        let focus = col.has_focus;
        let (dx, dy) = if focus && !ui_blocked {
            col.take_mouse_delta()
        } else {
            (0, 0)
        };
        let left = col.kb_held[b'A' as usize]
            || col.kb_held[b'J' as usize]
            || col.kb_held[KEY_LEFT as usize];
        let right = col.kb_held[b'D' as usize]
            || col.kb_held[b'L' as usize]
            || col.kb_held[KEY_RIGHT as usize];
        let up = col.kb_held[b'W' as usize]
            || col.kb_held[b'I' as usize]
            || col.kb_held[KEY_UP as usize];
        let down = col.kb_held[b'S' as usize]
            || col.kb_held[b'K' as usize]
            || col.kb_held[KEY_DOWN as usize];
        let kx = i8::from(right) - i8::from(left);
        let ky = i8::from(up) - i8::from(down);
        (focus, dx, dy, kx, ky)
    };
    let effective_blocked = ui_blocked || !has_focus;
    if !effective_blocked {
        mark_single_lockpick_kbm_active();
        cam_frame_mouse().lock().reset();
    } else {
        clear_single_lockpick_kbm_active();
    }

    let now_qpc = query_qpc();
    let mut ctrl = single_lockpick_ctrl().lock();
    let dt_sec = if ctrl.last_qpc > 0 && now_qpc > ctrl.last_qpc {
        (((now_qpc - ctrl.last_qpc) as f64) / qpc_freq_hz()) as f32
    } else {
        1.0 / 60.0
    };
    ctrl.last_qpc = now_qpc;

    let diag_on = kbm_diag_enabled();
    if let Some((x1, y1, mag, a1)) = ctrl.step(SingleStickLockpickInputs {
        instance: this_ptr as usize,
        stage,
        dt_sec,
        mouse_dx,
        mouse_dy,
        kb_x,
        kb_y,
        ui_blocked: effective_blocked,
    }) {
        let m2 = mag * mag;
        unsafe {
            *(this_ptr.add(0x108) as *mut f32) = x1;
            *(this_ptr.add(0x10c) as *mut f32) = y1;
            *(this_ptr.add(0x110) as *mut f32) = x1;
            *(this_ptr.add(0x114) as *mut f32) = y1;
            *(this_ptr.add(0xf8) as *mut f32) = m2;
            *(this_ptr.add(0xfc) as *mut f32) = m2;
            *(this_ptr.add(0x100) as *mut f32) = mag;
            *(this_ptr.add(0x104) as *mut f32) = a1;
        }
        if diag_on {
            ctrl.diag_samples += 1;
            if ctrl.diag_samples <= 12 || ctrl.diag_samples % 30 == 0 {
                let prog = unsafe { *(this_ptr.add(0x40) as *const f32) };
                pc_log!(
                    "[KBM_DIAG] lockpick_single_2d type={ltype} mode={stick_mode} stg={stage}/{num_stages} d=({mouse_dx},{mouse_dy}) kb=({kb_x},{kb_y}) xy=({x1:.2},{y1:.2}) mag={mag:.2} a1={a1:.2} prog={prog:.3}"
                );
            }
        }
    }
}

/// Build-time replacement for `0x036f1a2d: call 0x036f2920` (`Lockpick::UpdateSweetSpotAndProgress`).
/// - For **Vehicle Break-In (`type 1/2` Slim Jim, `type 3` Key Cloner) and Interior Car Hotwire
///   (`type 5/6`) in KBM mode**: drives native RAGE `Lockpick` progress fields directly from
///   keyboard **Hold `R`** (`2.00 s` exterior vehicle lockpick/cloner, `1.80 s` interior hotwire,
///   decay `2.50 / s`), writing zero fake stick vectors and completely rejecting legacy
///   `LMB` / `Space` / `Enter`. Exterior lockpick completion arms a physical `R` release-latch so
///   entering the driver seat never auto-starts Interior Car Hotwire on the same hold.
/// - For **Xbox Gamepad mode** (`last_input_device() == Gamepad` or any pad stick deflection) and
///   all non-vehicle world door/safe lockpick types (`7/9`): calls original `0x036f2920` 100% untouched.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_lockpick_update_progress(
    this_ptr: *mut u8,
    ped_ptr: *mut u8,
) {
    let base = exe_base();
    if base == 0 || this_ptr.is_null() {
        return;
    }
    let orig: unsafe extern "C" fn(*mut u8, *mut u8) =
        unsafe { std::mem::transmute(base + RVA_LOCKPICK_UPDATE_PROGRESS_ORIG) };

    let ltype = unsafe { *(this_ptr.add(0x78) as *const u32) };
    if !is_hold_r_lockpick_type(ltype) {
        unsafe { orig(this_ptr, ped_ptr) };
        return;
    }

    let is_veh_breakin = is_veh_breakin_lockpick_type(ltype);
    let diag_tag = if ltype == LOCKPICK_TYPE_VEH_KEY_CLONER {
        "key_cloner_hold_r"
    } else if is_veh_breakin {
        "veh_lockpick_hold_r"
    } else {
        "hotwire_hold_r"
    };
    let mark_session = || {
        if is_veh_breakin {
            mark_veh_breakin_lockpick_kbm_active();
        } else {
            mark_car_hotwire_kbm_active();
        }
    };
    let clear_session = || {
        if is_veh_breakin {
            clear_veh_breakin_lockpick_kbm_active();
        } else {
            clear_car_hotwire_kbm_active();
        }
    };

    let num_stages = unsafe { *(this_ptr.add(0x144) as *const u32) };
    let stage = unsafe { *(this_ptr.add(0x10) as *const u32) };
    let finish_start_ms = unsafe { *(this_ptr.add(0x8c) as *const i32) };
    let session_in_progress = num_stages > 0 && stage < num_stages && finish_start_ms < 0;

    // Real Xbox gamepad stick magnitudes read by unmodified `0x036f1e10`.
    let pad_mag1 = unsafe { *(this_ptr.add(0x100) as *const f32) };
    let pad_mag2 = unsafe { *(this_ptr.add(0x120) as *const f32) };
    let dev = last_input_device();
    if hotwire_should_use_gamepad(dev, pad_mag1, pad_mag2) {
        // Keep session flag armed while vehicle lockpick/hotwire is running so hot-switching from
        // Gamepad to keyboard Hold-R never leaks `R` into conflicting actions on the first KBM frame.
        if session_in_progress {
            mark_session();
        } else {
            clear_session();
        }
        if kbm_diag_enabled() {
            let mut rt = hotwire_rt().lock();
            if !rt.gamepad_logged {
                rt.gamepad_logged = true;
                drop(rt);
                pc_log!(
                    "[KBM_DIAG] {diag_tag}_gamepad_passthrough type={ltype} dev={dev:?} pad_mag=({pad_mag1:.2},{pad_mag2:.2})"
                );
            }
        }
        unsafe { orig(this_ptr, ped_ptr) };
        return;
    }

    // Guard conditions matching RAGE `0x036f298d..0x036f29e6`.
    let cfg_0x160 = unsafe { *(this_ptr.add(0x160) as *const *const u8) };
    let cfg_0x168 = unsafe { *(this_ptr.add(0x168) as *const *const u8) };
    if cfg_0x160.is_null() || cfg_0x168.is_null() || !session_in_progress {
        clear_session();
        return;
    }

    mark_session();

    let (has_focus, hold_r_raw, legacy_held) = {
        let col = collector().lock();
        let ui_hold = hotwire_eval_kbm_hold_r(&col.kb_held, false);
        let legacy = (col.mouse_buttons_held & MOUSE_BTN_LEFT) != 0
            || col.kb_held[KEY_SPACE as usize]
            || col.kb_held[KEY_ENTER as usize]
            || col.kb_held[KEY_NUMPAD_ENTER as usize];
        (col.has_focus, ui_hold, legacy)
    };
    let ui_blocked = !has_focus
        || is_settings_open()
        || is_capture_guard_active()
        || unsafe { is_system_ui_showing(base) }
        || unsafe { is_pause_menu_open(base) }
        || unsafe { is_map_menu_active(base) };
    // Enforce strict two-action separation: after exterior vehicle lockpick completes, interior
    // hotwire (`type 5/6`) requires `R` to be physically released and pressed again.
    let hotwire_latched = if !is_veh_breakin {
        let mut g = veh_breakin_guard().lock();
        if !hold_r_raw {
            g.hotwire_require_r_release = false;
        }
        g.hotwire_require_r_release
    } else {
        false
    };
    let hold_r = hold_r_raw && !ui_blocked && !hotwire_latched;

    let dt_sec = unsafe { *((base + RVA_FRAME_DT) as *const f32) };
    let cur_p = unsafe { *(this_ptr.add(0x50) as *const f32) };
    let prev_prog = unsafe { *(this_ptr.add(0x40) as *const f32) };
    let (next_p, completed) = if is_veh_breakin {
        step_veh_breakin_hold_r(cur_p, hold_r, dt_sec)
    } else {
        step_car_hotwire_hold_r(cur_p, hold_r, dt_sec)
    };

    // Directly update RAGE's native `Lockpick` progress, audio/spark VFX, and completion fields.
    unsafe {
        *(this_ptr.add(0x50) as *mut f32) = next_p;
        *(this_ptr.add(0x6c) as *mut f32) = prev_prog;
        *(this_ptr.add(0x70) as *mut f32) = -1.0f32;
        *(this_ptr.add(0x84) as *mut u32) = 0xffff_ffff; // keep inactivity timeout disarmed
        if hold_r {
            *(this_ptr.add(0x35) as *mut u8) = 1;
            *(this_ptr.add(0x74) as *mut u8) = 1;
            *(this_ptr.add(0xac) as *mut f32) = 1.0f32;
            *(this_ptr.add(0xb0) as *mut f32) = 1.0f32;
            *(this_ptr.add(0x5c) as *mut f32) = 0.0f32;
            *(this_ptr.add(0x60) as *mut f32) = 1.0f32;
            *(this_ptr.add(0x64) as *mut f32) = 0.0f32;
            *(this_ptr.add(0x68) as *mut f32) = 1.0f32;
        } else {
            *(this_ptr.add(0x30) as *mut u8) = 0;
            *(this_ptr.add(0x35) as *mut u8) = 0;
            *(this_ptr.add(0x74) as *mut u8) = 0;
            *(this_ptr.add(0xac) as *mut f32) = 0.0f32;
            *(this_ptr.add(0xb0) as *mut f32) = 0.0f32;
            *(this_ptr.add(0x5c) as *mut f32) = std::f32::consts::PI;
            *(this_ptr.add(0x60) as *mut f32) = 1.0f32;
            *(this_ptr.add(0x64) as *mut f32) = std::f32::consts::PI;
            *(this_ptr.add(0x68) as *mut f32) = 1.0f32;
        }

        if completed {
            *(this_ptr.add(0x50) as *mut f32) = 1.0f32;
            *(this_ptr.add(0x10) as *mut u32) = num_stages;
            *(this_ptr.add(0x30) as *mut u8) = 1;
            let finish_sec = *(cfg_0x160.add(4) as *const f32);
            let finish_ms = (finish_sec * 1000.0).clamp(0.0, 5000.0) as u32;
            let game_ms = *((base + RVA_GAME_TIME_MS) as *const u32);
            *(this_ptr.add(0x88) as *mut u32) = finish_ms;
            *(this_ptr.add(0x8c) as *mut u32) = game_ms;
            clear_session();
            if is_veh_breakin {
                veh_breakin_guard().lock().arm_hotwire_release_latch();
            }
            if kbm_diag_enabled() {
                pc_log!(
                    "[KBM_DIAG] {diag_tag} COMPLETE type={ltype} stages={num_stages} finish_ms={finish_ms} prog=1.000"
                );
            }
        } else {
            *(this_ptr.add(0x10) as *mut u32) = 0;
        }
    }

    if kbm_diag_enabled() {
        let mut rt = hotwire_rt().lock();
        rt.gamepad_logged = false;
        let edge = hold_r != rt.last_hold_r;
        rt.last_hold_r = hold_r;
        rt.diag_ticks = rt.diag_ticks.wrapping_add(1);
        let should_log_prog = edge || (next_p > 0.0 && rt.diag_ticks % 15 == 0);
        let log_legacy = legacy_held && !hold_r && !rt.legacy_ignored_logged;
        if log_legacy {
            rt.legacy_ignored_logged = true;
        }
        if !legacy_held {
            rt.legacy_ignored_logged = false;
        }
        let ticks = rt.diag_ticks;
        drop(rt);
        if should_log_prog {
            pc_log!(
                "[KBM_DIAG] {diag_tag} type={ltype} hold_r={} prog={next_p:.3} dt={dt_sec:.4} tick={ticks}",
                u8::from(hold_r)
            );
        }
        if log_legacy {
            pc_log!(
                "[KBM_DIAG] {diag_tag}_legacy_ignored type={ltype} prog={next_p:.3} (LMB/Space/Enter disabled in KBM)"
            );
        }
    }
}

/// Build-time replacement for `Lockpick::ShowHud (0x036f3660)` at `0x036f3f8d` and `0x036f1a67`.
/// - For **Vehicle Break-In (`type 1/2/3`) & Interior Car Hotwire (`type 5/6`) in PC icon mode**:
///   invokes RAGE's native single Hold-Button circular ring (`0x02271f20(351)` centered via
///   `0x02271ff0(hud_mgr, 0)`), whose icon resolves via single-source-of-truth
///   `gta6_pc_kbm_resolve_action_id_icon(351)` -> `PC_ICON_KEY_R` (`[R]`).
/// - For **Xbox Gamepad mode** or non-vehicle world door/safe lockpick (`type 7/9`): calls
///   original `0x036f3660` 100% untouched.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_lockpick_show_hud(this_ptr: *mut u8) {
    let base = exe_base();
    if base == 0 || this_ptr.is_null() {
        return;
    }
    let ltype = unsafe { *(this_ptr.add(0x78) as *const u32) };
    let is_hold_r_veh = is_hold_r_lockpick_type(ltype);
    let is_veh_breakin = is_veh_breakin_lockpick_type(ltype);
    let use_kbm_hud = is_hold_r_veh && should_show_pc_icons();
    if use_kbm_hud {
        let show_hold_ring: unsafe extern "C" fn(u32) =
            unsafe { std::mem::transmute(base + RVA_HUD_SHOW_HOLD_RING) };
        unsafe { show_hold_ring(HOTWIRE_HUD_ACTION_ID) };
        // Center the single `[R]` ring above the vehicle (`preset = 0` -> `(0.0, 0.0)`) and set
        // slot 0 `[+0xba] = 1` (`0x02271350`, same native full-circle property used by `0x022722a0`)
        // so Hold-R sweeps a complete 360-degree circular progress ring around `[R]`.
        let hud_mgr = unsafe { *((base + RVA_HUD_LOCKPICK_MGR) as *const *mut u8) };
        if !hud_mgr.is_null() {
            let set_pos: unsafe extern "C" fn(*mut u8, u32) =
                unsafe { std::mem::transmute(base + RVA_HUD_SET_POS_PRESET) };
            let set_full_circle: unsafe extern "C" fn(*mut u8, u8, u8) =
                unsafe { std::mem::transmute(base + RVA_HUD_SET_FULL_CIRCLE) };
            unsafe {
                set_pos(hud_mgr, 0);
                set_full_circle(hud_mgr.add(8), 0, 1);
            }
        }
        unsafe {
            *(this_ptr.add(0x38) as *mut u8) = 0;
        }
        if is_veh_breakin {
            mark_veh_breakin_lockpick_kbm_active();
        } else {
            mark_car_hotwire_kbm_active();
        }
        {
            let mut rt = hotwire_rt().lock();
            rt.hud_instance = this_ptr as usize;
            rt.hud_ltype = ltype;
            rt.hud_is_kbm = true;
            rt.diag_ticks = 0;
        }
        if kbm_diag_enabled() {
            let hud_tag = if is_veh_breakin { "veh_lockpick_hud_show" } else { "hotwire_hud_show" };
            pc_log!(
                "[KBM_DIAG] {hud_tag} mode=kbm_hold_r type={ltype} action_id={HOTWIRE_HUD_ACTION_ID} icon=Key_R"
            );
        }
        return;
    }

    if is_hold_r_veh {
        let mut rt = hotwire_rt().lock();
        rt.hud_instance = this_ptr as usize;
        rt.hud_ltype = ltype;
        rt.hud_is_kbm = false;
        if kbm_diag_enabled() {
            let hud_tag = if is_veh_breakin { "veh_lockpick_hud_show" } else { "hotwire_hud_show" };
            drop(rt);
            pc_log!("[KBM_DIAG] {hud_tag} mode=xbox_native type={ltype}");
        }
    }
    let orig: unsafe extern "C" fn(*mut u8) =
        unsafe { std::mem::transmute(base + RVA_LOCKPICK_SHOW_HUD_ORIG) };
    unsafe { orig(this_ptr) };
}

/// Build-time replacement for `Lockpick::UpdateHud (0x036f36b0)` at `0x036f1a76`.
/// Hot-swaps Vehicle Lockpick / Key Cloner (`type 1/2/3`) & Car Hotwire (`type 5/6`) HUD live on
/// KBM <-> Xbox Gamepad switches; in KBM mode updates slot 0 circular ring fill (`0.0..1.0`) and
/// `[R]` active highlight natively without stick vectors. Non-vehicle lockpick (`type 7/9`) passes
/// 100% untouched to `0x036f36b0`.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_lockpick_update_hud(this_ptr: *mut u8) {
    let base = exe_base();
    if base == 0 || this_ptr.is_null() {
        return;
    }
    let ltype = unsafe { *(this_ptr.add(0x78) as *const u32) };
    if is_hold_r_lockpick_type(ltype) {
        let want_kbm = should_show_pc_icons();
        let need_resync = {
            let rt = hotwire_rt().lock();
            rt.hud_instance != (this_ptr as usize)
                || rt.hud_ltype != ltype
                || rt.hud_is_kbm != want_kbm
        };
        if need_resync {
            unsafe { gta6_pc_kbm_lockpick_show_hud(this_ptr) };
        }
        if want_kbm {
            let prog = unsafe { *(this_ptr.add(0x40) as *const f32) };
            let closeness = unsafe { *(this_ptr.add(0xac) as *const f32) };
            let zero_vec: [f32; 2] = [0.0, 0.0];
            let update_ring: unsafe extern "C" fn(u32, f32, f32, *const [f32; 2]) =
                unsafe { std::mem::transmute(base + RVA_HUD_UPDATE_RING) };
            let set_active: unsafe extern "C" fn(u8) =
                unsafe { std::mem::transmute(base + RVA_HUD_SET_ACTIVE_HIGHLIGHT) };
            unsafe {
                update_ring(0, prog, closeness, &zero_vec);
                set_active(u8::from(closeness > 0.5));
            }
            return;
        }
    }
    let orig: unsafe extern "C" fn(*mut u8) =
        unsafe { std::mem::transmute(base + RVA_LOCKPICK_UPDATE_HUD_ORIG) };
    unsafe { orig(this_ptr) };
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Default)]
struct AlignedVec4([f32; 4]);

/// Pure heading-rotated fallback world pan delta from client pixel drag when `MapScreenNormToWorld`
/// raycast cannot intersect the map Z-plane.
pub fn map_drag_world_delta_fallback(
    dx_px: i32,
    dy_px: i32,
    heading_deg: f32,
    zoom: f32,
) -> [f32; 2] {
    if dx_px == 0 && dy_px == 0 {
        return [0.0, 0.0];
    }
    let u = -(dx_px as f32);
    let v = dy_px as f32;
    let safe_zoom = if zoom.is_finite() && zoom > 0.05 { zoom } else { 1.0 };
    let scale = DEFAULT_MAP_DRAG_SENS / safe_zoom;
    let rad = if heading_deg.is_finite() {
        heading_deg.to_radians()
    } else {
        0.0
    };
    let (sin_h, cos_h) = rad.sin_cos();
    [(u * cos_h + v * sin_h) * scale, (v * cos_h - u * sin_h) * scale]
}

fn clamp_map_ray_pair(prev_norm: [f32; 2], cur_norm: [f32; 2]) -> ([f32; 2], [f32; 2]) {
    let in_safe = |p: [f32; 2]| (0.02..=0.98).contains(&p[0]) && (0.12..=0.98).contains(&p[1]);
    if in_safe(prev_norm) && in_safe(cur_norm) {
        return (prev_norm, cur_norm);
    }
    let dnx = (cur_norm[0] - prev_norm[0]).clamp(-0.8, 0.8);
    let dny = (cur_norm[1] - prev_norm[1]).clamp(-0.7, 0.7);
    (
        [0.5 - 0.5 * dnx, 0.5 - 0.5 * dny],
        [0.5 + 0.5 * dnx, 0.5 + 0.5 * dny],
    )
}

unsafe fn raycast_map_drag_delta(
    base: usize,
    cam: *mut u8,
    prev_norm: [f32; 2],
    cur_norm: [f32; 2],
) -> Option<[f32; 2]> {
    if prev_norm == cur_norm
        || !prev_norm
            .iter()
            .chain(cur_norm.iter())
            .all(|v| v.is_finite())
    {
        return None;
    }
    unsafe {
        let vp_ctx = ((cam.add(0x1c0)) as *const usize).read_unaligned();
        if !ptr_ok_user(vp_ctx) {
            return None;
        }
        let z_plane = ((cam.add(0x308)) as *const f32).read_unaligned();
        if !z_plane.is_finite() {
            return None;
        }
        type FnNormToWorld = unsafe extern "C" fn(usize, *const [f32; 4], f32, *mut [f32; 4]) -> u8;
        let to_world: FnNormToWorld = std::mem::transmute(base + RVA_MAP_SCREEN_NORM_TO_WORLD);
        let (safe_prev, safe_cur) = clamp_map_ray_pair(prev_norm, cur_norm);
        let a = AlignedVec4([safe_prev[0], safe_prev[1], 0.0, 0.0]);
        let b = AlignedVec4([safe_cur[0], safe_cur[1], 0.0, 0.0]);
        let mut wa = AlignedVec4([f32::NAN; 4]);
        let mut wb = AlignedVec4([f32::NAN; 4]);
        if to_world(vp_ctx, &a.0, z_plane, &mut wa.0) == 0
            || to_world(vp_ctx, &b.0, z_plane, &mut wb.0) == 0
        {
            return None;
        }
        let dx = wa.0[0] - wb.0[0];
        let dy = wa.0[1] - wb.0[1];
        if !dx.is_finite() || !dy.is_finite() || (dx == 0.0 && dy == 0.0) || dx.hypot(dy) > 8_000.0
        {
            return None;
        }
        Some([dx, dy])
    }
}

unsafe fn ensure_map_cursor_ready(base: usize, handler: usize) {
    unsafe {
        if ((handler + 0x159) as *const u8).read() == 0 {
            type FnInitCursor = unsafe extern "C" fn(usize);
            type FnSetCursorActive = unsafe extern "C" fn(usize, u8);
            let init_cursor: FnInitCursor = std::mem::transmute(base + RVA_MAP_INIT_CURSOR);
            let set_active: FnSetCursorActive =
                std::mem::transmute(base + RVA_MAP_SET_CURSOR_ACTIVE);
            init_cursor(handler);
            set_active(handler, 1);
        }
    }
}

unsafe fn cancel_map_pan_lerp(cam: *mut u8) {
    unsafe {
        if ((cam.add(0x350)) as *const u32).read_unaligned() != 0 {
            ((cam.add(0x350)) as *mut u32).write_unaligned(0);
            ((cam.add(0x478)) as *mut u32).write_unaligned(0);
        }
    }
}

unsafe fn notify_map_panned(base: usize, handler: usize) {
    unsafe {
        let map_mgr = ((base + RVA_MAP_MGR) as *const usize).read_unaligned();
        if ptr_ok_user(map_mgr) {
            type FnResetIdle = unsafe extern "C" fn(usize);
            let reset_idle: FnResetIdle = std::mem::transmute(base + RVA_MAP_MGR_RESET_IDLE);
            reset_idle(map_mgr);
        }
        type FnMarkPanned = unsafe extern "C" fn(usize, u8);
        let mark_panned: FnMarkPanned = std::mem::transmute(base + RVA_MAP_MARK_PANNED);
        mark_panned(handler, 1);
    }
}

unsafe fn after_map_pan_or_zoom(base: usize, cam: *mut u8, handler: usize) {
    unsafe {
        cam.add(0x48b).write(2);
        type FnOnDragPost = unsafe extern "C" fn(*mut u8);
        let on_drag_post: FnOnDragPost = std::mem::transmute(base + RVA_MAP_ON_DRAG_POST);
        on_drag_post(cam);
        notify_map_panned(base, handler);
    }
}

/// Replaces `0x02322ec3` (`call 0x02324020` in `MapInputHandler::Update`).
/// Runs on RAGE's map thread BEFORE blip hover/waypoint state queries:
/// - Places & activates the native map cursor at the Win32 mouse position (preventing blip snap),
/// - Applies 1:1 raycast LMB/MMB drag-panning (`MapScreenNormToWorld` + `MapAddTargetDelta`),
/// - Applies smooth cursor-pivot wheel zoom (`MapZoomStepPivot`) and interior zoom-out exit.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_map_get_cam(map_mgr_30: *mut u8) -> *mut u8 {
    let base = exe_base();
    if base == 0 {
        return std::ptr::null_mut();
    }
    type FnGetCam = unsafe extern "system" fn(*mut u8) -> *mut u8;
    let orig: FnGetCam = unsafe { std::mem::transmute(base + RVA_MAP_GET_CAM_ORIG) };
    let cam = unsafe { orig(map_mgr_30) };
    if !unsafe { is_map_widget_visible(cam as usize) } {
        let _ = map_mouse().lock().take_cam_inputs();
        let _ = collector().lock().take_map_drag_delta();
        return cam;
    }
    LIVE_MAP_CAM.store(cam as usize, Ordering::Release);
    LAST_MAP_UPDATE_QPC.store(query_qpc(), Ordering::Release);

    if is_settings_open() || last_input_device() != ActiveInputDevice::Kbm {
        let _ = map_mouse().lock().take_cam_inputs();
        let _ = collector().lock().take_map_drag_delta();
        return cam;
    }

    let handler = LIVE_MAP_HANDLER.load(Ordering::Acquire);
    let handler_ok = unsafe {
        is_map_handler_bound(base, handler)
            && ((handler + 0x30) as *const usize).read_unaligned() == map_mgr_30 as usize
    };
    if !handler_ok {
        return cam;
    }
    // Wait until the opening camera animation settles before consuming queued mouse drag/zoom.
    if unsafe { ((cam.add(0x450)) as *const u32).read_unaligned() } != 0 {
        return cam;
    }

    let (drag_step, wheel_delta) = map_mouse().lock().take_cam_inputs();
    let _ = collector().lock().take_map_drag_delta();
    let mouse_cursor = MAP_CURSOR_ACTIVE.load(Ordering::Relaxed);
    if !mouse_cursor && drag_step.is_none() && wheel_delta == 0 {
        return cam;
    }

    unsafe {
        if mouse_cursor {
            ensure_map_cursor_ready(base, handler);
            // Prevent magnetic blip/player pull so cursor & waypoint land exactly under the mouse.
            cam.add(0x48b).write(2);
            let norm = map_cursor_norm();
            type FnSetCur = unsafe extern "system" fn(usize, *const [f32; 2]);
            type FnSetActive = unsafe extern "C" fn(usize, u8);
            let set_norm: FnSetCur = std::mem::transmute(base + RVA_MAP_SET_CURSOR_ORIG);
            let set_active: FnSetActive = std::mem::transmute(base + RVA_MAP_SET_CURSOR_ACTIVE);
            set_norm(handler, &norm);
            set_active(handler, 1);
            if kbm_diag_enabled() {
                kbm_diag().lock().map_cursor_writes += 1;
            }
        }

        if let Some(drag) = drag_step {
            ensure_map_cursor_ready(base, handler);
            cancel_map_pan_lerp(cam);
            let world = raycast_map_drag_delta(base, cam, drag.prev_norm, drag.cur_norm)
                .unwrap_or_else(|| {
                    let heading = ((cam.add(0x238)) as *const f32).read_unaligned();
                    let zoom = ((cam.add(0x314)) as *const f32).read_unaligned();
                    map_drag_world_delta_fallback(drag.dx_px, drag.dy_px, heading, zoom)
                });
            if world[0].is_finite()
                && world[1].is_finite()
                && (world[0] != 0.0 || world[1] != 0.0)
            {
                let delta = AlignedVec4([world[0], world[1], 0.0, 0.0]);
                type FnPan = unsafe extern "C" fn(*mut u8, *const [f32; 4]) -> u8;
                let add_delta: FnPan = std::mem::transmute(base + RVA_MAP_ADD_TARGET_DELTA);
                let _ = add_delta(cam, &delta.0);
                after_map_pan_or_zoom(base, cam, handler);
                if kbm_diag_enabled() {
                    kbm_diag().lock().map_drag_pans += 1;
                }
            }
        }

        if wheel_delta != 0 {
            ensure_map_cursor_ready(base, handler);
            cancel_map_pan_lerp(cam);
            let in_interior = cam.add(0x3cc).read() != 0;
            if in_interior {
                if wheel_delta < 0 {
                    let map_mgr = ((base + RVA_MAP_MGR) as *const usize).read_unaligned();
                    let locked =
                        ptr_ok_user(map_mgr) && ((map_mgr + 0x486) as *const u8).read() != 0;
                    if !locked {
                        type FnSetInterior = unsafe extern "C" fn(*mut u8, u8, u8);
                        type FnSetActive = unsafe extern "C" fn(usize, u8);
                        let set_interior: FnSetInterior =
                            std::mem::transmute(base + RVA_MAP_SET_INTERIOR_MODE);
                        let set_active: FnSetActive =
                            std::mem::transmute(base + RVA_MAP_SET_CURSOR_ACTIVE);
                        set_interior(cam, 0, 1);
                        set_active(handler, 1);
                        notify_map_panned(base, handler);
                        if kbm_diag_enabled() {
                            kbm_diag().lock().map_wheel_zooms += 1;
                        }
                    }
                }
            } else {
                let steps = (wheel_delta as f32 / 120.0).clamp(-12.0, 12.0);
                let factor = 1.24_f32.powf(steps);
                if factor.is_finite() && factor > 0.0 {
                    let [nx, ny] = map_cursor_norm();
                    let pivot = AlignedVec4([nx, ny, 0.0, 0.0]);
                    type FnZoomPivot = unsafe extern "C" fn(*mut u8, f32, *const [f32; 4]) -> u8;
                    let zoom_step: FnZoomPivot =
                        std::mem::transmute(base + RVA_MAP_ZOOM_STEP_PIVOT);
                    let _ = zoom_step(cam, factor, &pivot.0);
                    after_map_pan_or_zoom(base, cam, handler);
                    if kbm_diag_enabled() {
                        kbm_diag().lock().map_wheel_zooms += 1;
                    }
                }
            }
        }
    }
    cam
}

/// Replaces `0x02323392` (`call 0x023246d0` `MapSetCursorNorm` in `MapInputHandler::Update`).
/// Captures the live `MapInputHandler*` and keeps the map cursor pinned to the Win32 mouse
/// instead of letting RAGE snap it back to screen center `(0.5, 0.5)`.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_map_set_cursor(map_handler: *mut u8, norm_xy: *mut f32) {
    let base = exe_base();
    if base == 0 {
        return;
    }
    let handler_addr = map_handler as usize;
    if unsafe { is_map_handler_bound(base, handler_addr) } {
        LIVE_MAP_HANDLER.store(handler_addr, Ordering::Release);
        LAST_MAP_UPDATE_QPC.store(query_qpc(), Ordering::Release);
    }
    if !norm_xy.is_null()
        && !is_settings_open()
        && last_input_device() == ActiveInputDevice::Kbm
        && MAP_CURSOR_ACTIVE.load(Ordering::Relaxed)
    {
        let [nx, ny] = map_cursor_norm();
        unsafe {
            *norm_xy = nx;
            *norm_xy.add(1) = ny;
            if is_map_handler_bound(base, handler_addr)
                && ((handler_addr + 0x159) as *const u8).read() == 0
            {
                type FnSetActive = unsafe extern "C" fn(usize, u8);
                let set_active: FnSetActive =
                    std::mem::transmute(base + RVA_MAP_SET_CURSOR_ACTIVE);
                set_active(handler_addr, 1);
            }
        }
        if kbm_diag_enabled() {
            kbm_diag().lock().map_cursor_writes += 1;
        }
    }
    type FnSetCur = unsafe extern "system" fn(*mut u8, *mut f32);
    let orig: FnSetCur = unsafe { std::mem::transmute(base + RVA_MAP_SET_CURSOR_ORIG) };
    unsafe { orig(map_handler, norm_xy) };
}

// ============================================================================
// Native PC KBM Vehicle Follow-Camera Auto-Center Control (`0x007c5ee1 -> 0x00b69900`)
// ============================================================================

/// RAGE `camOrbitOrientationComponent` auto-orient / follow-cam auto-center update (`0x00b69900`).
/// Sole callsite in `game_scarlett_master.exe` v1.0.2.1: `0x007c5ee1` inside `0x007c5dc0` <-
/// `0x007c5c40` <- `0x0420a176` (`camOrbitOrientationComponent::Update`).
const RVA_CAM_AUTO_CENTER_ORIG: usize = 0x00b6_9900;
/// `camInterface::GetDominantRenderedDirector()` (`mov rax, [base + 0x098c14e8]; ret`).
const RVA_CAM_GET_DOMINANT_DIRECTOR: usize = 0x050e_a1c0;
/// `camInterface::GetGameplayDirector()` (`mov rax, [base + 0x099fece8]; ret`).
const RVA_CAM_GET_GAMEPLAY_DIRECTOR: usize = 0x0507_3c10;

/// Policy for vehicle follow-camera auto-center while playing with PC keyboard + mouse.
///
/// Default is `Off` so mouse free-look while driving never snaps back behind the vehicle.
/// Xbox gamepad mode always bypasses suppression and keeps 100% native console auto-center.
/// Optional diagnostic override: `GTA6_KBM_VEH_AUTO_CENTER=on` restores console auto-center in KBM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VehicleAutoCenterMode {
    Off,
    On,
}

impl VehicleAutoCenterMode {
    #[inline]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
        }
    }

    pub fn parse_env(val: Option<&str>) -> Self {
        match val.map(str::trim) {
            Some(s)
                if s.eq_ignore_ascii_case("1")
                    || s.eq_ignore_ascii_case("on")
                    || s.eq_ignore_ascii_case("true")
                    || s.eq_ignore_ascii_case("xbox") =>
            {
                Self::On
            }
            _ => Self::Off,
        }
    }
}

static VEH_AUTO_CENTER_MODE: OnceLock<VehicleAutoCenterMode> = OnceLock::new();
static VEH_AC_SUPPRESSED: AtomicU64 = AtomicU64::new(0);
static VEH_AC_ORIG_PAD: AtomicU64 = AtomicU64::new(0);
static VEH_AC_ORIG_FOOT: AtomicU64 = AtomicU64::new(0);
static VEH_AC_ORIG_NON_GP: AtomicU64 = AtomicU64::new(0);
static VEH_AC_ORIG_OTHER: AtomicU64 = AtomicU64::new(0);
static VEH_AC_LAST_VERBOSE_STATE: AtomicU8 = AtomicU8::new(0xFF);

#[inline]
fn veh_auto_center_mode() -> VehicleAutoCenterMode {
    *VEH_AUTO_CENTER_MODE.get_or_init(|| {
        let raw = std::env::var("GTA6_KBM_VEH_AUTO_CENTER").ok();
        VehicleAutoCenterMode::parse_env(raw.as_deref())
    })
}

fn veh_auto_center_diag_summary() -> String {
    format!(
        "mode:{},sup:{},pad:{},foot:{},nongp:{},other:{}",
        veh_auto_center_mode().as_str(),
        VEH_AC_SUPPRESSED.load(Ordering::Relaxed),
        VEH_AC_ORIG_PAD.load(Ordering::Relaxed),
        VEH_AC_ORIG_FOOT.load(Ordering::Relaxed),
        VEH_AC_ORIG_NON_GP.load(Ordering::Relaxed),
        VEH_AC_ORIG_OTHER.load(Ordering::Relaxed),
    )
}

/// Pure decision predicate for suppressing RAGE's vehicle follow-camera auto-center springs.
///
/// Returns `true` ONLY when all of the following hold:
/// - RAGE itself did not request a reset/locked update (`reset_or_locked == 0`),
/// - PC KBM vehicle auto-center mode is `Off` (default),
/// - Active input device is `ActiveInputDevice::Kbm` (never `Gamepad`),
/// - Local ped is inside a vehicle (`in_vehicle == true`),
/// - `camGameplayDirector` is the dominant rendered director (`is_gameplay_director == true`,
///   guaranteeing `0x00b699a2..0x00b699be` takes the spring-reset branch and NEVER snaps to
///   `[auto_orient + 0x100/+0x108]` during cutscenes/cinematics),
/// - No blocking UI overlay (Settings/System/Pause/Map/CutsceneSkip) is active.
#[inline]
pub fn should_suppress_vehicle_auto_center(
    reset_or_locked: u8,
    active_dev: ActiveInputDevice,
    in_vehicle: bool,
    is_gameplay_director: bool,
    ui_blocked: bool,
    mode: VehicleAutoCenterMode,
) -> bool {
    reset_or_locked == 0
        && mode == VehicleAutoCenterMode::Off
        && active_dev == ActiveInputDevice::Kbm
        && in_vehicle
        && is_gameplay_director
        && !ui_blocked
}

#[inline]
unsafe fn is_gameplay_director_dominant(base: usize) -> bool {
    let get_dom: unsafe extern "C" fn() -> usize =
        unsafe { std::mem::transmute(base + RVA_CAM_GET_DOMINANT_DIRECTOR) };
    let get_gp: unsafe extern "C" fn() -> usize =
        unsafe { std::mem::transmute(base + RVA_CAM_GET_GAMEPLAY_DIRECTOR) };
    let dom = unsafe { get_dom() };
    let gp = unsafe { get_gp() };
    dom != 0 && dom == gp
}

/// Native PC callsite replacement for `0x007c5ee1: call 0x00b69900(auto_orient, reset_or_locked)`.
///
/// Inside `0x00b69900`:
/// - `0x00b69907..0x00b69945` copies the player's current desired `(yaw, pitch)` from
///   `(*[+0xd8], *[+0xe0])` to `*[+0xe8]` and `[+0xf0]`.
/// - When `dl == 0`: runs `0x00b69a10` + `0x00b69e10`, blending/springing `*[+0xe8]` back toward
///   vehicle heading once the vehicle moves and look input goes idle.
/// - When `dl == 1` and `dom_dir == gp_dir` (`0x00b699a2..0x00b699be`): leaves `*[+0xe8]` and
///   `[+0xf0]` untouched at the player's exact `(yaw, pitch)` and jumps to `0x00b6a610`, cleanly
///   zeroing all 4 auto-center springs (`+0x48/+0x64/+0x80/+0x9c`) and `[+0x178]`.
///
/// Because `0x00b6a4f0` re-seeds spring position from `*[+0xd8]` on the first active tick and
/// all velocities/blends stay zeroed, switching back to Xbox gamepad resumes native auto-center
/// smoothly with zero camera snap or discontinuity.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_cam_auto_center_update(
    auto_orient: *mut u8,
    reset_or_locked: u8,
) {
    let base = exe_base();
    if base == 0 {
        return;
    }
    type FnAutoCenter = unsafe extern "system" fn(*mut u8, u8);
    let orig: FnAutoCenter = unsafe { std::mem::transmute(base + RVA_CAM_AUTO_CENTER_ORIG) };
    if auto_orient.is_null() {
        unsafe { orig(auto_orient, reset_or_locked) };
        return;
    }

    let mode = veh_auto_center_mode();
    let active_dev = last_input_device();
    let in_vehicle = LAST_IN_VEHICLE.load(Ordering::Relaxed);
    let is_gp_dir = unsafe { is_gameplay_director_dominant(base) };
    let ui_blocked = if in_vehicle && reset_or_locked == 0 && active_dev == ActiveInputDevice::Kbm {
        is_settings_open()
            || unsafe {
                is_system_ui_showing(base)
                    || is_pause_menu_open(base)
                    || is_map_menu_active(base)
                    || is_cutscene_skip_active(base)
            }
    } else {
        false
    };

    let suppress = should_suppress_vehicle_auto_center(
        reset_or_locked,
        active_dev,
        in_vehicle,
        is_gp_dir,
        ui_blocked,
        mode,
    );

    if kbm_diag_enabled() {
        if suppress {
            VEH_AC_SUPPRESSED.fetch_add(1, Ordering::Relaxed);
        } else if !in_vehicle {
            VEH_AC_ORIG_FOOT.fetch_add(1, Ordering::Relaxed);
        } else if active_dev != ActiveInputDevice::Kbm {
            VEH_AC_ORIG_PAD.fetch_add(1, Ordering::Relaxed);
        } else if !is_gp_dir {
            VEH_AC_ORIG_NON_GP.fetch_add(1, Ordering::Relaxed);
        } else {
            VEH_AC_ORIG_OTHER.fetch_add(1, Ordering::Relaxed);
        }
        if kbm_diag_verbose_enabled() {
            let state_bits = (u8::from(suppress))
                | (u8::from(active_dev == ActiveInputDevice::Kbm) << 1)
                | (u8::from(in_vehicle) << 2)
                | (u8::from(is_gp_dir) << 3)
                | (u8::from(ui_blocked) << 4)
                | (u8::from(reset_or_locked != 0) << 5);
            if VEH_AC_LAST_VERBOSE_STATE.swap(state_bits, Ordering::Relaxed) != state_bits {
                pc_log!(
                    "[KBM_DIAG_V] VEH_AUTO_CENTER suppress={} dev={:?} in_veh={} gp_dir={} ui={} rst={} mode={}",
                    u8::from(suppress),
                    active_dev,
                    u8::from(in_vehicle),
                    u8::from(is_gp_dir),
                    u8::from(ui_blocked),
                    reset_or_locked,
                    mode.as_str(),
                );
            }
        }
    }

    let effective_dl = if suppress { 1u8 } else { reset_or_locked };
    unsafe { orig(auto_orient, effective_dl) };
}

/// Read-only main-thread query for whether the local player ped is currently seated in a vehicle
/// (backed directly by RAGE's ped vehicle component `flags & 0x20 && veh_ptr != 0`).
/// Safe to call from `diag_teleport` on `CGameSkeleton::Update(2)` regardless of whether KBM
/// input injection is active.
#[inline]
pub(crate) unsafe fn is_local_ped_in_vehicle(base: usize, ped_ptr: usize) -> bool {
    if ped_ptr < 0x10000 {
        return false;
    }
    let entity_id = unsafe { *((ped_ptr + 0x9c) as *const u32) };
    let get_comp: unsafe extern "C" fn(u32) -> *const u8 =
        unsafe { std::mem::transmute(base + RVA_GET_PED_VEH_COMP) };
    let comp = unsafe { get_comp(entity_id) };
    if comp.is_null() {
        return false;
    }
    let flags = unsafe { *comp.add(0x10) };
    let veh_ptr = unsafe { *(comp.add(0x898) as *const usize) };
    (flags & 0x20) != 0 && veh_ptr != 0
}

// ============================================================================
// Default-OFF Hidden-Desktop KBM Test Driver (`GTA6_KBM_TEST_SCRIPT`)
// ============================================================================

const TEST_DRIVER_DEVICE_ID: usize = 0xDEAD_7E57;

#[derive(Clone, Debug, PartialEq)]
enum TestStepKind {
    Keys(Vec<(u16, u16, u16)>),
    MouseBtns(u8),
    MouseMove(i64, i64),
    Wheel(i32),
    TapKey((u16, u16, u16)),
    TapMouse(u8),
    FocusLoss,
    FocusGain,
    MapCursor(f32, f32),
    Rebind(u32, bool, String),
    SaveCfg,
    ReloadCfg,
    IconMode(u8),
    PadActive,
}

#[derive(Clone, Debug)]
struct KbmTestStep {
    start_ms: u64,
    dur_ms: u64,
    time_base: u8, // 0 = process start, 1 = '@' WORLD_ANCHOR, 2 = '$' TELEPORT_SETTLED
    kind: TestStepKind,
    active: bool,
    fired_once: bool,
    sent_dx: i64,
    sent_dy: i64,
}

fn token_to_mouse_btn(tok: &str) -> Option<u8> {
    match tok.trim().to_ascii_uppercase().as_str() {
        "LMB" | "MOUSE1" => Some(MOUSE_BTN_LEFT),
        "RMB" | "MOUSE2" => Some(MOUSE_BTN_RIGHT),
        "MMB" | "MOUSE3" => Some(MOUSE_BTN_MIDDLE),
        "X1" | "MOUSE4" => Some(MOUSE_BTN_X1),
        "X2" | "MOUSE5" => Some(MOUSE_BTN_X2),
        _ => None,
    }
}

fn mouse_btn_flags(mask: u8, down: bool) -> u16 {
    let mut fl = 0u16;
    if (mask & MOUSE_BTN_LEFT) != 0 {
        fl |= if down { RI_MOUSE_LEFT_BUTTON_DOWN } else { RI_MOUSE_LEFT_BUTTON_UP } as u16;
    }
    if (mask & MOUSE_BTN_RIGHT) != 0 {
        fl |= if down { RI_MOUSE_RIGHT_BUTTON_DOWN } else { RI_MOUSE_RIGHT_BUTTON_UP } as u16;
    }
    if (mask & MOUSE_BTN_MIDDLE) != 0 {
        fl |= if down { RI_MOUSE_MIDDLE_BUTTON_DOWN } else { RI_MOUSE_MIDDLE_BUTTON_UP } as u16;
    }
    if (mask & MOUSE_BTN_X1) != 0 {
        fl |= if down { RI_MOUSE_BUTTON_4_DOWN } else { RI_MOUSE_BUTTON_4_UP } as u16;
    }
    if (mask & MOUSE_BTN_X2) != 0 {
        fl |= if down { RI_MOUSE_BUTTON_5_DOWN } else { RI_MOUSE_BUTTON_5_UP } as u16;
    }
    fl
}

fn token_to_scancode(tok: &str) -> Option<(u16, u16, u16)> {
    let e0 = RI_KEY_E0 as u16;
    match tok.trim().to_ascii_uppercase().as_str() {
        "ESC" | "ESCAPE" => Some((0x01, 0, KEY_ESCAPE)),
        "1" => Some((0x02, 0, b'1' as u16)),
        "2" => Some((0x03, 0, b'2' as u16)),
        "3" => Some((0x04, 0, b'3' as u16)),
        "4" => Some((0x05, 0, b'4' as u16)),
        "5" => Some((0x06, 0, b'5' as u16)),
        "6" => Some((0x07, 0, b'6' as u16)),
        "7" => Some((0x08, 0, b'7' as u16)),
        "8" => Some((0x09, 0, b'8' as u16)),
        "9" => Some((0x0A, 0, b'9' as u16)),
        "0" => Some((0x0B, 0, b'0' as u16)),
        "MINUS" => Some((0x0C, 0, KEY_MINUS)),
        "PLUS" => Some((0x0D, 0, KEY_PLUS)),
        "BACKSPACE" | "BS" => Some((0x0E, 0, KEY_BACKSPACE)),
        "TAB" => Some((0x0F, 0, KEY_TAB)),
        "Q" => Some((0x10, 0, b'Q' as u16)),
        "W" => Some((0x11, 0, b'W' as u16)),
        "E" => Some((0x12, 0, b'E' as u16)),
        "R" => Some((0x13, 0, b'R' as u16)),
        "T" => Some((0x14, 0, b'T' as u16)),
        "Y" => Some((0x15, 0, b'Y' as u16)),
        "U" => Some((0x16, 0, b'U' as u16)),
        "I" => Some((0x17, 0, b'I' as u16)),
        "O" => Some((0x18, 0, b'O' as u16)),
        "P" => Some((0x19, 0, b'P' as u16)),
        "LBRACKET" => Some((0x1A, 0, KEY_LBRACKET)),
        "RBRACKET" => Some((0x1B, 0, KEY_RBRACKET)),
        "ENTER" | "RETURN" => Some((0x1C, 0, KEY_ENTER)),
        "NUMPAD_ENTER" => Some((0x1C, e0, KEY_ENTER)),
        "LCTRL" | "CTRL" => Some((0x1D, 0, KEY_LCTRL)),
        "RCTRL" => Some((0x1D, e0, KEY_RCTRL)),
        "A" => Some((0x1E, 0, b'A' as u16)),
        "S" => Some((0x1F, 0, b'S' as u16)),
        "D" => Some((0x20, 0, b'D' as u16)),
        "F" => Some((0x21, 0, b'F' as u16)),
        "G" => Some((0x22, 0, b'G' as u16)),
        "H" => Some((0x23, 0, b'H' as u16)),
        "J" => Some((0x24, 0, b'J' as u16)),
        "K" => Some((0x25, 0, b'K' as u16)),
        "L" => Some((0x26, 0, b'L' as u16)),
        "LSHIFT" | "SHIFT" => Some((0x2A, 0, KEY_LSHIFT)),
        "Z" => Some((0x2C, 0, b'Z' as u16)),
        "X" => Some((0x2D, 0, b'X' as u16)),
        "C" => Some((0x2E, 0, b'C' as u16)),
        "V" => Some((0x2F, 0, b'V' as u16)),
        "B" => Some((0x30, 0, b'B' as u16)),
        "N" => Some((0x31, 0, b'N' as u16)),
        "M" => Some((0x32, 0, b'M' as u16)),
        "COMMA" => Some((0x33, 0, KEY_COMMA)),
        "PERIOD" => Some((0x34, 0, KEY_PERIOD)),
        "RSHIFT" => Some((0x36, 0, KEY_RSHIFT)),
        "LALT" | "ALT" => Some((0x38, 0, KEY_LALT)),
        "RALT" => Some((0x38, e0, KEY_RALT)),
        "SPACE" => Some((0x39, 0, KEY_SPACE)),
        "CAPSLOCK" | "CAPS" => Some((0x3A, 0, KEY_CAPSLOCK)),
        "NUM7" => Some((0x47, 0, KEY_NUMPAD7)),
        "NUM8" => Some((0x48, 0, KEY_NUMPAD8)),
        "NUM9" => Some((0x49, 0, KEY_NUMPAD9)),
        "NUM4" => Some((0x4B, 0, KEY_NUMPAD4)),
        "NUM5" => Some((0x4C, 0, KEY_NUMPAD5)),
        "NUM6" => Some((0x4D, 0, KEY_NUMPAD6)),
        "NUM1" => Some((0x4F, 0, KEY_NUMPAD1)),
        "NUM2" => Some((0x50, 0, KEY_NUMPAD2)),
        "NUM3" => Some((0x51, 0, KEY_NUMPAD3)),
        "NUM0" => Some((0x52, 0, KEY_NUMPAD0)),
        "HOME" => Some((0x47, e0, KEY_HOME)),
        "UP" => Some((0x48, e0, KEY_UP)),
        "PAGEUP" | "PGUP" => Some((0x49, e0, KEY_PAGE_UP)),
        "LEFT" => Some((0x4B, e0, KEY_LEFT)),
        "RIGHT" => Some((0x4D, e0, KEY_RIGHT)),
        "END" => Some((0x4F, e0, KEY_END)),
        "DOWN" => Some((0x50, e0, KEY_DOWN)),
        "PAGEDOWN" | "PGDN" => Some((0x51, e0, KEY_PAGE_DOWN)),
        "INSERT" | "INS" => Some((0x52, e0, KEY_INSERT)),
        "DELETE" | "DEL" => Some((0x53, e0, KEY_DELETE)),
        _ => None,
    }
}

fn parse_kbm_test_script(raw: &str) -> Vec<KbmTestStep> {
    let mut out = Vec::new();
    for entry in raw.split(';') {
        let e = entry.trim();
        if e.is_empty() {
            continue;
        }
        let parts: Vec<&str> = e.splitn(3, ':').collect();
        if parts.len() != 3 {
            continue;
        }
        let (time_base, start_str) = if let Some(rest) = parts[0].trim().strip_prefix('$') {
            (2u8, rest)
        } else if let Some(rest) = parts[0].trim().strip_prefix('@') {
            (1u8, rest)
        } else {
            (0u8, parts[0].trim())
        };
        let (Ok(start_ms), Ok(dur_ms)) = (
            start_str.parse::<u64>(),
            parts[1].trim().parse::<u64>(),
        ) else {
            continue;
        };
        let spec = parts[2].trim();
        let up = spec.to_ascii_uppercase();
        let kind = if let Some(inner) = up.strip_prefix("MOUSE(").and_then(|s| s.strip_suffix(')')) {
            let xy: Vec<&str> = inner.split(',').collect();
            if xy.len() == 2 {
                if let (Ok(dx), Ok(dy)) = (xy[0].trim().parse::<i64>(), xy[1].trim().parse::<i64>()) {
                    TestStepKind::MouseMove(dx, dy)
                } else {
                    continue;
                }
            } else {
                continue;
            }
        } else if let Some(inner) = up.strip_prefix("MAPCUR(").and_then(|s| s.strip_suffix(')')) {
            let xy: Vec<&str> = inner.split(',').collect();
            if xy.len() == 2 {
                if let (Ok(nx), Ok(ny)) = (xy[0].trim().parse::<f32>(), xy[1].trim().parse::<f32>()) {
                    TestStepKind::MapCursor(nx, ny)
                } else {
                    continue;
                }
            } else {
                continue;
            }
        } else if let Some(inner) = up.strip_prefix("REBIND(").and_then(|s| s.strip_suffix(')')) {
            let ps: Vec<&str> = inner.split(',').collect();
            if ps.len() >= 2 {
                if let Ok(aid) = ps[0].trim().parse::<u32>() {
                    let sec = ps.get(2).is_some_and(|s| s.trim() == "1" || s.trim() == "SEC");
                    TestStepKind::Rebind(aid, sec, ps[1].trim().to_string())
                } else {
                    continue;
                }
            } else {
                continue;
            }
        } else if up == "SAVE_CFG" {
            TestStepKind::SaveCfg
        } else if up == "RELOAD_CFG" {
            TestStepKind::ReloadCfg
        } else if up == "ICON_AUTO" {
            TestStepKind::IconMode(0)
        } else if up == "ICON_PC" {
            TestStepKind::IconMode(1)
        } else if up == "ICON_XBOX" {
            TestStepKind::IconMode(2)
        } else if up == "PAD_ACTIVE" {
            TestStepKind::PadActive
        } else if let Some(inner) = up.strip_prefix("WHEEL(").and_then(|s| s.strip_suffix(')')) {
            if let Ok(delta) = inner.trim().parse::<i32>() {
                TestStepKind::Wheel(delta)
            } else {
                continue;
            }
        } else if up == "WHEEL_UP" {
            TestStepKind::Wheel(120)
        } else if up == "WHEEL_DOWN" {
            TestStepKind::Wheel(-120)
        } else if up == "FOCUS_LOSS" {
            TestStepKind::FocusLoss
        } else if up == "FOCUS_GAIN" {
            TestStepKind::FocusGain
        } else if let Some(inner) = up.strip_prefix("TAP(").and_then(|s| s.strip_suffix(')')) {
            if let Some(mb) = token_to_mouse_btn(inner) {
                TestStepKind::TapMouse(mb)
            } else if let Some(sc) = token_to_scancode(inner) {
                TestStepKind::TapKey(sc)
            } else {
                continue;
            }
        } else {
            let toks: Vec<&str> = spec.split('+').collect();
            let mb_mask: u8 = toks
                .iter()
                .filter_map(|t| token_to_mouse_btn(t))
                .fold(0u8, |a, b| a | b);
            let keys: Vec<(u16, u16, u16)> = toks
                .iter()
                .filter_map(|t| token_to_scancode(t))
                .collect();
            if mb_mask != 0 && keys.is_empty() {
                TestStepKind::MouseBtns(mb_mask)
            } else if !keys.is_empty() {
                TestStepKind::Keys(keys)
            } else {
                continue;
            }
        };
        out.push(KbmTestStep {
            start_ms,
            dur_ms: dur_ms.max(1),
            time_base,
            kind,
            active: false,
            fired_once: false,
            sent_dx: 0,
            sent_dy: 0,
        });
    }
    out
}

struct TestDriverState {
    t0: Instant,
    steps: Vec<KbmTestStep>,
}

static TEST_DRIVER_MODE: AtomicU8 = AtomicU8::new(0);
static TEST_DRIVER: OnceLock<Mutex<TestDriverState>> = OnceLock::new();

#[inline]
fn maybe_tick_kbm_test_script() {
    let m = TEST_DRIVER_MODE.load(Ordering::Relaxed);
    if m == 1 {
        return;
    }
    if m == 0 {
        let raw = std::env::var("GTA6_KBM_TEST_SCRIPT").ok().unwrap_or_default();
        let steps = parse_kbm_test_script(&raw);
        if steps.is_empty() {
            TEST_DRIVER_MODE.store(1, Ordering::Release);
            return;
        }
        pc_log!(
            "[KBM_TEST_DRIVER] armed {} synthetic Raw Input steps (hidden-desktop safe, zero ioPad)",
            steps.len()
        );
        let _ = TEST_DRIVER.set(Mutex::new(TestDriverState {
            t0: Instant::now(),
            steps,
        }));
        TEST_DRIVER_MODE.store(2, Ordering::Release);
    }

    let Some(lock) = TEST_DRIVER.get() else {
        return;
    };
    let mut drv = lock.lock();
    let proc_ms = drv.t0.elapsed().as_millis() as u64;
    let anc_ms = native_anchor_elapsed_ms();
    let set_ms = crate::pc_input::native_teleport_settled_elapsed_ms();
    let qpc = query_qpc();
    let mut post_wnd_msgs: Vec<(u32, usize, isize)> = Vec::new();
    {
        let mut col = collector().lock();
        for step in drv.steps.iter_mut() {
            let t = match step.time_base {
                2 => {
                    if set_ms < 0 {
                        continue;
                    }
                    set_ms as u64
                }
                1 => {
                    if anc_ms < 0 {
                        continue;
                    }
                    anc_ms as u64
                }
                _ => proc_ms,
            };
            let in_win = t >= step.start_ms && t < step.start_ms.saturating_add(step.dur_ms);
            match &step.kind {
                TestStepKind::Keys(keys) => {
                    if in_win && !step.active {
                        step.active = true;
                        for &(mc, fl, vk) in keys {
                            col.push_keyboard_packet(TEST_DRIVER_DEVICE_ID, mc, fl, vk, qpc, None);
                        }
                    } else if !in_win && step.active {
                        step.active = false;
                        for &(mc, fl, vk) in keys {
                            col.push_keyboard_packet(
                                TEST_DRIVER_DEVICE_ID,
                                mc,
                                fl | (RI_KEY_BREAK as u16),
                                vk,
                                qpc,
                                None,
                            );
                        }
                    }
                }
                TestStepKind::MouseBtns(mask) => {
                    if in_win && !step.active {
                        step.active = true;
                        col.push_mouse_packet(
                            TEST_DRIVER_DEVICE_ID,
                            0,
                            mouse_btn_flags(*mask, true),
                            0,
                            0,
                            0,
                            0,
                            0,
                            qpc,
                        );
                    } else if !in_win && step.active {
                        step.active = false;
                        col.push_mouse_packet(
                            TEST_DRIVER_DEVICE_ID,
                            0,
                            mouse_btn_flags(*mask, false),
                            0,
                            0,
                            0,
                            0,
                            0,
                            qpc,
                        );
                    }
                }
                TestStepKind::MouseMove(total_dx, total_dy) => {
                    if t >= step.start_ms
                        && (step.sent_dx != *total_dx || step.sent_dy != *total_dy)
                    {
                        let frac = ((t - step.start_ms) as f64 / (step.dur_ms as f64)).clamp(0.0, 1.0);
                        let target_dx = if t >= step.start_ms + step.dur_ms {
                            *total_dx
                        } else {
                            ((*total_dx as f64) * frac).round() as i64
                        };
                        let target_dy = if t >= step.start_ms + step.dur_ms {
                            *total_dy
                        } else {
                            ((*total_dy as f64) * frac).round() as i64
                        };
                        let ddx = target_dx - step.sent_dx;
                        let ddy = target_dy - step.sent_dy;
                        if ddx != 0 || ddy != 0 {
                            step.sent_dx = target_dx;
                            step.sent_dy = target_dy;
                            col.push_mouse_packet(
                                TEST_DRIVER_DEVICE_ID,
                                0,
                                0,
                                0,
                                ddx as i32,
                                ddy as i32,
                                0,
                                0,
                                qpc,
                            );
                        }
                    }
                }
                TestStepKind::Wheel(delta) => {
                    if t >= step.start_ms && !step.fired_once {
                        step.fired_once = true;
                        col.push_mouse_packet(
                            TEST_DRIVER_DEVICE_ID,
                            0,
                            RI_MOUSE_WHEEL as u16,
                            (*delta as i16) as u16,
                            0,
                            0,
                            0,
                            0,
                            qpc,
                        );
                    }
                }
                TestStepKind::TapKey((mc, fl, vk)) => {
                    if t >= step.start_ms && !step.fired_once {
                        step.fired_once = true;
                        col.push_keyboard_packet(TEST_DRIVER_DEVICE_ID, *mc, *fl, *vk, qpc, None);
                        col.push_keyboard_packet(
                            TEST_DRIVER_DEVICE_ID,
                            *mc,
                            *fl | (RI_KEY_BREAK as u16),
                            *vk,
                            qpc,
                            None,
                        );
                    }
                }
                TestStepKind::TapMouse(mask) => {
                    if t >= step.start_ms && !step.fired_once {
                        step.fired_once = true;
                        col.push_mouse_packet(
                            TEST_DRIVER_DEVICE_ID,
                            0,
                            mouse_btn_flags(*mask, true),
                            0,
                            0,
                            0,
                            0,
                            0,
                            qpc,
                        );
                        col.push_mouse_packet(
                            TEST_DRIVER_DEVICE_ID,
                            0,
                            mouse_btn_flags(*mask, false),
                            0,
                            0,
                            0,
                            0,
                            0,
                            qpc,
                        );
                    }
                }
                TestStepKind::FocusLoss => {
                    if t >= step.start_ms && !step.fired_once {
                        step.fired_once = true;
                        post_wnd_msgs.push((WM_KILLFOCUS, 0, 0));
                    }
                }
                TestStepKind::FocusGain => {
                    if t >= step.start_ms && !step.fired_once {
                        step.fired_once = true;
                        post_wnd_msgs.push((WM_SETFOCUS, 0, 0));
                    }
                }
                TestStepKind::MapCursor(nx, ny) => {
                    if t >= step.start_ms && !step.fired_once {
                        step.fired_once = true;
                        let cw = CLIENT_W.load(Ordering::Relaxed).max(1);
                        let ch = CLIENT_H.load(Ordering::Relaxed).max(1);
                        let px = (*nx * cw as f32).round() as i32;
                        let py = (*ny * ch as f32).round() as i32;
                        let _ = store_client_cursor(px, py, cw, ch);
                        MAP_CURSOR_ACTIVE.store(true, Ordering::Relaxed);
                        note_kbm_activity("script_mapcur");
                    }
                }
                TestStepKind::Rebind(aid, sec, tok) => {
                    if t >= step.start_ms && !step.fired_once {
                        step.fired_once = true;
                        crate::pc_kbm_icons::programmatic_rebind_by_token(*aid, *sec, tok);
                    }
                }
                TestStepKind::SaveCfg => {
                    if t >= step.start_ms && !step.fired_once {
                        step.fired_once = true;
                        let cfg = live_config().read().clone();
                        let _ = save_config_to_disk(&cfg);
                    }
                }
                TestStepKind::ReloadCfg => {
                    if t >= step.start_ms && !step.fired_once {
                        step.fired_once = true;
                        reload_live_config_from_disk();
                    }
                }
                TestStepKind::IconMode(m) => {
                    if t >= step.start_ms && !step.fired_once {
                        step.fired_once = true;
                        live_config().write().prompt_mode = match *m {
                            1 => PromptIconMode::Pc,
                            2 => PromptIconMode::Xbox,
                            _ => PromptIconMode::Auto,
                        };
                        bump_config_generation();
                    }
                }
                TestStepKind::PadActive => {
                    if t >= step.start_ms && !step.fired_once {
                        step.fired_once = true;
                        crate::pc_kbm_icons::note_gamepad_activity("script_pad");
                    }
                }
            }
        }
    }
    if !post_wnd_msgs.is_empty() {
        let hwnd = REGISTERED_HWND.load(Ordering::Acquire) as HWND;
        if !hwnd.is_null() {
            for (msg, wp, lp) in post_wnd_msgs {
                unsafe {
                    let _ = PostMessageW(hwnd, msg, wp, lp);
                }
            }
        }
    }
}

#[inline]
pub(crate) fn registered_hwnd() -> *mut c_void {
    REGISTERED_HWND.load(Ordering::Acquire) as *mut c_void
}

/// Read-only phone UI open status for `pc_phone_probe` (Phase 3 diagnostic probe, OFF by default).
#[inline]
pub(crate) fn is_phone_ui_active_for_diag() -> bool {
    let base = exe_base();
    if base == 0 {
        return false;
    }
    unsafe { is_phone_ui_app_open(base) }
}

// ============================================================================
// Comprehensive Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pc_input_icons_def::{
        PC_ICON_BASE, PC_ICON_KEY_A, PC_ICON_MOUSE_LMB, PC_ICON_MOUSE_RMB, PC_ICON_SPACE,
        pc_icon_id_for_key, pc_icon_symbol_name,
    };
    use crate::pc_kbm_config::{
        PromptIconMode, parse_config_json, serialize_config_json,
    };
    use crate::pc_kbm_icons::{
        pc_icon_for_input_cond, resolve_pc_icon_for_action_id, resolve_pc_icon_for_token,
    };

    #[test]
    fn test_decode_modifiers_and_numpad() {
        let ls = decode_raw_keyboard(0x2A, 0, 0x10).unwrap();
        let rs = decode_raw_keyboard(0x36, 0, 0x10).unwrap();
        assert_eq!(ls.key, KEY_LSHIFT);
        assert_eq!(rs.key, KEY_RSHIFT);
        let up = decode_raw_keyboard(0x48, RI_KEY_E0 as u16, 0x26).unwrap();
        let n8 = decode_raw_keyboard(0x48, 0, 0x68).unwrap();
        assert_eq!(up.key, KEY_UP);
        assert_eq!(n8.key, KEY_NUMPAD8);
        let n_ent = decode_raw_keyboard(0x1C, RI_KEY_E0 as u16, 0x0D).unwrap();
        assert_eq!(n_ent.key, KEY_NUMPAD_ENTER);
    }

    #[test]
    fn test_vehicle_keyboard_ramp_smooth_and_independent() {
        let mut r = VehicleKeyboardRamp::default();
        // Smooth steering ramp 0 -> 1 over ~250ms (15 frames @ 60Hz)
        let mut vals = Vec::new();
        for _ in 0..16 {
            vals.push(r.step_bipolar(RAMP_CH_STEER, 1.0, 1.0 / 60.0));
        }
        assert!(vals[0] > 0.0 && vals[0] < 0.2, "must not step immediately to 1.0: {:?}", vals);
        assert!(vals.windows(2).all(|w| w[1] >= w[0]));
        assert!((*vals.last().unwrap() - 1.0).abs() < 1e-4);

        // Counter-steer crosses 0 faster than neutral release
        let after_counter = r.step_bipolar(RAMP_CH_STEER, -1.0, 1.0 / 60.0);
        let mut r2 = VehicleKeyboardRamp::default();
        r2.cur[RAMP_CH_STEER as usize] = 1.0;
        let after_release = r2.step_bipolar(RAMP_CH_STEER, 0.0, 1.0 / 60.0);
        assert!(after_counter < after_release);

        // Independent throttle and brake channels
        let t1 = r.step_unipolar(RAMP_CH_THROTTLE, 1.0, 0.05);
        let b1 = r.step_unipolar(RAMP_CH_BRAKE, 1.0, 0.05);
        assert!(t1 > 0.0 && t1 < 1.0);
        assert!(b1 > 0.0 && b1 < 1.0);
        assert!(b1 > t1, "brake onset slightly firmer than throttle");
    }

    #[test]
    fn test_capture_policy_releases_in_cutscene_and_settings() {
        let base_3d = MouseCaptureInputs {
            has_focus: true,
            minimized: false,
            in_size_move: false,
            in_3d_world: true,
            cam_active: true,
            look_ctx_active: true,
            pause_open: false,
            sys_ui_open: false,
            map_open: false,
            phone_open: false,
            wheel_open: false,
            cursor_ui_active: false,
            cutscene_active: false,
        };
        assert!(evaluate_mouse_capture(base_3d).should_capture);
        let mut cut = base_3d;
        cut.cutscene_active = true;
        let d_cut = evaluate_mouse_capture(cut);
        assert!(!d_cut.should_capture);
        assert_eq!(d_cut.reason_code, CAP_REASON_CUTSCENE);

        let mut settings = base_3d;
        settings.cursor_ui_active = true;
        let d_set = evaluate_mouse_capture(settings);
        assert!(!d_set.should_capture);
        assert_eq!(d_set.reason_code, CAP_REASON_CURSOR_UI);
    }

    #[test]
    fn test_shared_f_and_h_headlight_roof() {
        let mut skl = SharedKeyLogic::default();
        assert_eq!(skl.eval_f_enter_exit(true, false), (true, false));
        // Entering vehicle while still holding F must suppress exit until released
        assert_eq!(skl.eval_f_enter_exit(true, true), (false, false));
        assert_eq!(skl.eval_f_enter_exit(false, true), (false, false));
        assert_eq!(skl.eval_f_enter_exit(true, true), (false, true));

        // Short H tap -> headlight (168) on release
        assert_eq!(skl.eval_h_headlight_roof(true, 100), (false, false));
        assert_eq!(skl.eval_h_headlight_roof(false, 220), (true, false));
        // Long H hold >= 350ms -> roof (191), and release must not fire headlight
        assert_eq!(skl.eval_h_headlight_roof(true, 1000), (false, false));
        assert_eq!(skl.eval_h_headlight_roof(true, 1400), (false, true));
        assert_eq!(skl.eval_h_headlight_roof(false, 1450), (false, false));
    }

    #[test]
    fn test_config_json_roundtrip_conflict_swap_and_corrupt_fallback() {
        let mut cfg = KbmConfig::defaults();
        cfg.sens_walk = 0.095;
        cfg.sens_aim = 0.042;
        cfg.sens_drive = 0.088;
        cfg.invert_y = true;
        cfg.prompt_mode = PromptIconMode::Pc;
        // Rebind INPUT_JUMP (49, Space) -> B (conflicts with 112 Focus in OnFoot!)
        let swapped = cfg.rebind_action(49, false, InputCond::Key(b'B' as u16));
        assert_eq!(swapped, Some(112));
        assert_eq!(cfg.lookup_action_cond(49), Some(InputCond::Key(b'B' as u16)));
        assert_eq!(cfg.lookup_action_cond(112), Some(InputCond::Key(KEY_SPACE)));

        let json = serialize_config_json(&cfg);
        let mut loaded = KbmConfig::defaults();
        assert!(parse_config_json(&json, &mut loaded).is_ok());
        assert!((loaded.sens_walk - 0.095).abs() < 1e-3);
        assert!((loaded.sens_aim - 0.042).abs() < 1e-3);
        assert!((loaded.sens_drive - 0.088).abs() < 1e-3);
        assert!(loaded.invert_y);
        assert_eq!(loaded.prompt_mode, PromptIconMode::Pc);
        assert_eq!(loaded.lookup_action_cond(49), Some(InputCond::Key(b'B' as u16)));

        // Corrupt JSON must fail cleanly
        let mut bad = KbmConfig::defaults();
        assert!(parse_config_json("not valid json {{{", &mut bad).is_err());
    }

    #[test]
    fn test_pc_icon_resolution_and_live_rebind_reflection() {
        use crate::pc_input_icons_def::{PC_ICON_ENTER, PC_ICON_WASD};
        use crate::pc_kbm_icons::joaat_lower_bytes;
        assert_eq!(pc_icon_id_for_key(b'E' as u16), PC_ICON_KEY_A + 4);
        assert_eq!(pc_icon_symbol_name(PC_ICON_MOUSE_LMB), Some("Mouse_LMB"));
        assert_eq!(pc_icon_symbol_name(PC_ICON_MOUSE_RMB), Some("Mouse_RMB"));
        assert_eq!(pc_icon_symbol_name(PC_ICON_SPACE), Some("Key_Space"));
        assert_eq!(pc_icon_for_input_cond(InputCond::MouseBtn(MOUSE_BTN_LEFT)), PC_ICON_MOUSE_LMB);
        // Check action-id icon resolution for Skip Cutscene (39 -> Space), Attack (51 -> LMB), Aim (52 -> RMB)
        assert_eq!(resolve_pc_icon_for_action_id(39), Some(PC_ICON_SPACE));
        assert_eq!(resolve_pc_icon_for_action_id(51), Some(PC_ICON_MOUSE_LMB));
        assert_eq!(resolve_pc_icon_for_action_id(52), Some(PC_ICON_MOUSE_RMB));
        assert_eq!(resolve_pc_icon_for_token("~INPUT_SKIP_CUTSCENE~"), Some(PC_ICON_SPACE));
        // Pre-hashed RAGE tokens observed in live runtime (`INPUTHC_0x<hex>`):
        assert_eq!(joaat_lower_bytes(b"INPUT_FRONTEND_Y"), 0x7c01_62c0);
        assert_eq!(joaat_lower_bytes(b"INPUT_FRONTEND_ACCEPT"), 0xc7b5_340a);
        assert_eq!(resolve_pc_icon_for_token("INPUTHC_0x7c0162c0"), Some(PC_ICON_KEY_A + 24)); // Key_Y
        assert_eq!(resolve_pc_icon_for_token("INPUTHC_0xc7b5340a"), Some(PC_ICON_ENTER));
        let move_grp = joaat_lower_bytes(b"INPUTGROUP_MOVE");
        assert_eq!(
            resolve_pc_icon_for_token(&format!("INPUTGROUPHC_0x{move_grp:08x}")),
            Some(PC_ICON_WASD)
        );
        assert!(resolve_pc_icon_for_action_id(49).unwrap() >= PC_ICON_BASE);
    }

    #[test]
    fn test_esc_hold_tv_quit_does_not_open_pause_and_short_tap_opens_pause() {
        let mut skl = SharedKeyLogic::default();
        // 1. Short Esc tap (< 250ms) in 3D: no pause while held, 2-tick pause pulse on release
        assert!(!skl.eval_esc_pause_vs_quit(true, false, 1000));
        assert!(!skl.eval_esc_pause_vs_quit(true, false, 1080));
        assert!(skl.eval_esc_pause_vs_quit(false, false, 1120));
        assert!(skl.eval_esc_pause_vs_quit(false, false, 1136));
        assert!(!skl.eval_esc_pause_vs_quit(false, false, 1152));

        // 2. Long Esc hold (>= 250ms, e.g. TV Hold-to-Quit 460): never fires 394 on hold or release
        assert!(!skl.eval_esc_pause_vs_quit(true, false, 2000));
        assert!(!skl.eval_esc_pause_vs_quit(true, false, 2260));
        assert!(!skl.eval_esc_pause_vs_quit(true, false, 2600));
        assert!(!skl.eval_esc_pause_vs_quit(false, false, 2650));
        assert!(!skl.eval_esc_pause_vs_quit(false, false, 2666));

        // 3. Pressing Esc to close Pause/Map/Phone/Modal must NOT re-open Pause on release
        assert!(!skl.eval_esc_pause_vs_quit(true, true, 3000));
        assert!(!skl.eval_esc_pause_vs_quit(true, false, 3020));
        assert!(!skl.eval_esc_pause_vs_quit(false, false, 3040));
        assert!(!skl.eval_esc_pause_vs_quit(false, false, 3056));
    }

    #[test]
    fn test_fixed_camera_scene_not_classified_as_pause_menu() {
        // Fixed-camera TV / inspect: orbit cam stopped (cam_idle_ticks=10), simulation running (clock NOT paused)
        assert!(!eval_in_game_pause_open(true, 100, 10, false, true, false));
        // Real in-game Pause Menu: orbit cam stopped AND simulation clock frozen
        assert!(eval_in_game_pause_open(true, 100, 10, true, true, false));
        // Map/Phone/Wheel/Cutscene/ScriptedScene/FadeOut open -> not in_game_pause_open
        assert!(!eval_in_game_pause_open(true, 100, 10, true, true, true));
    }

    #[test]
    fn test_interactive_cutscene_and_fadeout_never_trigger_pause_menu() {
        let cfg = KbmConfig::defaults();
        let bind_of = |aid: u32| &cfg.digital[cfg.action_index[&aid]];

        // 1. BUG #12/#14: Interactive cutscene / scripted scene (`scene_active=true`, real Pause UI
        //    closed `raw_pause_ui_open=false`): even if orbit camera is idle (`cam_idle_ticks=30`)
        //    and clock stalls briefly (`game_clock_paused=true`), `pause_open` MUST remain `false`!
        let ig_cutscene = eval_in_game_pause_open(true, 100, 30, true, true, true);
        let pause_cutscene = eval_pause_open(false, false, ig_cutscene);
        assert!(!ig_cutscene);
        assert!(!pause_cutscene);

        let ctx_cutscene = EvalCtx {
            pause_open: pause_cutscene,
            map_open: false,
            phone_open: false,
            wheel_open: false,
            cursor_ui_active: false,
            in_3d_menu_ctx: false,
            in_3d_menu_exclusive: false,
            mouse_analog_ok: true,
            in_vehicle: false,
            aiming_rmb: false,
            has_ranged_weapon_obj: false,
            firearm_attack_51_disabled: false,
            wheel_776_enabled: false,
        };
        assert!(ctx_cutscene.allows(ContextGate::World3D));
        assert!(ctx_cutscene.allows(ContextGate::NotPause));

        // Hold LMB (`152/708/51`) and Hold E (`101/147/706/542`) MUST evaluate to 1.0 in interactive cutscenes!
        let mut snap_lmb = ActionInputSnapshot::default();
        snap_lmb.has_focus = true;
        snap_lmb.mouse_btns = MOUSE_BTN_LEFT;
        for aid in [152u32, 708, 51] {
            let (v, src) = eval_live_digital(bind_of(aid), &snap_lmb, &ctx_cutscene);
            assert_eq!(v, 1.0, "Hold LMB action {aid} must pass in interactive cutscene");
            assert_eq!(src, "mouse");
        }
        let mut snap_e = ActionInputSnapshot::default();
        snap_e.has_focus = true;
        snap_e.keys[b'E' as usize] = true;
        for aid in [101u32, 147, 706, 542] {
            let (v, src) = eval_live_digital(bind_of(aid), &snap_e, &ctx_cutscene);
            assert_eq!(v, 1.0, "Hold E action {aid} must pass in interactive cutscene");
            assert_eq!(src, "keyboard");
        }

        // 2. Pressing ESC to open real Pause Menu mid-cutscene (`raw_pause_ui_open=true` via
        //    `HASH_UI_PAUSE_MENU 0x01c46ad2`): `pause_open` MUST flip `true` immediately on tick 0,
        //    blocking World3D and releasing mouse capture with reason="pause"!
        let pause_real = eval_pause_open(true, false, false);
        assert!(pause_real);
        let ctx_paused = EvalCtx {
            pause_open: true,
            cursor_ui_active: true,
            mouse_analog_ok: false,
            ..ctx_cutscene
        };
        assert!(!ctx_paused.allows(ContextGate::World3D));
        assert!(ctx_paused.allows(ContextGate::MenuAny));
        assert!(ctx_paused.allows(ContextGate::PauseOrMap));
        let cap_paused = evaluate_mouse_capture(MouseCaptureInputs {
            has_focus: true,
            in_3d_world: true,
            cam_active: true,
            look_ctx_active: true,
            pause_open: true,
            cursor_ui_active: true,
            ..Default::default()
        });
        assert!(!cap_paused.should_capture);
        assert_eq!(cap_paused.reason_name, "pause");

        // 3. Screen fadeout (`faded_out=true`, `raw_pause_ui_open=false`) never triggers Pause Menu.
        assert!(!eval_pause_open(false, false, eval_in_game_pause_open(true, 100, 10, true, true, true)));
    }

    #[test]
    fn test_contextual_script_and_unnamed_bindings_have_no_duplicates() {
        let cfg = KbmConfig::defaults();
        // Verify key newly-added named actions & Backspace secondary on quit actions
        assert_eq!(cfg.lookup_action_cond(701), Some(InputCond::Key(b'F' as u16)));
        assert_eq!(cfg.lookup_action_cond(702), Some(InputCond::KeyNoAlt(KEY_ENTER)));
        assert_eq!(cfg.lookup_action_cond(797), Some(InputCond::KeyNoAlt(KEY_ENTER)));
        assert_eq!(cfg.lookup_action_cond(588), Some(InputCond::KeyNoAlt(KEY_ENTER)));
        let q460 = &cfg.digital[cfg.action_index[&460]];
        assert_eq!(q460.primary, InputCond::Key(KEY_ESCAPE));
        assert_eq!(q460.secondary, InputCond::Key(KEY_BACKSPACE));

        // Ensure unnamed fallback table never overlaps named `cfg.digital`/`cfg.axes` or melee slots
        let mut seen = std::collections::HashSet::new();
        for b in &cfg.digital {
            assert!(seen.insert(b.action_id), "duplicate digital action_id {}", b.action_id);
        }
        for ax in &cfg.axes {
            seen.insert(ax.action_id);
        }
        for grp in UNNAMED_P_DIGITAL_FALLBACKS {
            for &aid in grp.ids {
                assert!(
                    seen.insert(aid),
                    "unnamed fallback action_id {aid} duplicates an existing binding"
                );
            }
        }
        // Verify BUG #9-A + R7 melee / stealth-grab parity: `313/317/321..323` -> LMB/World3D,
        // `324` -> R/World3D, `308/309/310/312` -> LMB/World3DUnarmed, `307` -> RMB/World3D,
        // `314/318/319/320` -> LMB/World3D, and NEVER in `UNNAMED_B` (Esc).
        assert_eq!(cfg.lookup_action_cond(313), Some(InputCond::MouseBtn(MOUSE_BTN_LEFT)));
        assert_eq!(cfg.lookup_action_cond(317), Some(InputCond::MouseBtn(MOUSE_BTN_LEFT)));
        assert_eq!(cfg.digital[cfg.action_index[&313]].gate, ContextGate::World3D);
        assert_eq!(cfg.digital[cfg.action_index[&317]].gate, ContextGate::World3D);
        assert_eq!(cfg.digital[cfg.action_index[&321]].gate, ContextGate::World3D);
        assert_eq!(cfg.digital[cfg.action_index[&325]].gate, ContextGate::World3D);
        assert!(cfg.axes.iter().all(|a| a.action_id != 325));
        for aid in [307u32, 308, 312, 314, 318, 319, 320, 322, 323, 324] {
            assert!(!UNNAMED_B_IDS.contains(&aid), "melee {aid} must never be in UNNAMED_B");
        }
        assert_eq!(lookup_unnamed_fallback_cond(307), Some(InputCond::MouseBtn(MOUSE_BTN_RIGHT)));
        for aid in [314u32, 318, 319, 320] {
            assert_eq!(
                lookup_unnamed_fallback_cond(aid),
                Some(InputCond::MouseBtn(MOUSE_BTN_LEFT)),
                "melee RT action {aid} must bind to LMB"
            );
        }
        for aid in [308u32, 309, 310, 312, 321, 322, 323] {
            assert_eq!(
                cfg.lookup_action_cond(aid),
                Some(InputCond::MouseBtn(MOUSE_BTN_LEFT)),
                "promoted melee action {aid} must bind to LMB in KbmConfig"
            );
            assert_eq!(lookup_unnamed_fallback_cond(aid), None);
        }
        assert_eq!(cfg.lookup_action_cond(324), Some(InputCond::Key(b'R' as u16)));
        assert_eq!(lookup_unnamed_fallback_cond(324), None);
        // Check apartment inspect `677` is in UNNAMED_Y -> F
        assert!(UNNAMED_P_DIGITAL_FALLBACKS[0].ids.contains(&677));
        // Verify corrected Xbox P classifications (no L3/X/A/211/299/683/836 in UNNAMED_B;
        // 836 INPUT_SHOVE in KbmConfig = R, 299/683 in UNNAMED_X = R)
        assert!(!UNNAMED_B_IDS.contains(&123));
        assert!(!UNNAMED_B_IDS.contains(&172));
        assert!(!UNNAMED_B_IDS.contains(&833));
        assert!(!UNNAMED_B_IDS.contains(&211));
        assert!(!UNNAMED_B_IDS.contains(&683));
        assert!(!UNNAMED_B_IDS.contains(&836));
        assert!(!UNNAMED_B_IDS.contains(&299));
        assert_eq!(cfg.lookup_action_cond(836), Some(InputCond::Key(b'R' as u16)));
        assert_eq!(lookup_unnamed_fallback_cond(299), Some(InputCond::Key(b'R' as u16)));
        assert_eq!(lookup_unnamed_fallback_cond(683), Some(InputCond::Key(b'R' as u16)));
        assert_eq!(cfg.lookup_action_cond(211), Some(InputCond::Key(b'F' as u16)));
        assert_eq!(cfg.lookup_action_cond(831), Some(InputCond::Key(b'F' as u16)));
    }

    #[test]
    fn test_esc_safehouse_tv_to_rest_latch_and_460_native_1000ms_hold() {
        let mut skl = SharedKeyLogic::default();
        let tv_ctx = EscContextSig {
            en_650: true,
            en_460: true,
            en_704: false,
            en_ui_cancel: false,
            en_unnamed_b_mask: 0b11,
            cam_fixed: true,
        };
        let rest_ctx = EscContextSig {
            en_650: false,
            en_460: true,
            en_704: false,
            en_ui_cancel: false,
            en_unnamed_b_mask: 0b100,
            cam_fixed: false,
        };

        // 1. Holding Esc while watching TV drives ONLY 650 (not premature 460, not generic UNNAMED_B)
        let o0 = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: true,
            bksp_down: false,
            blocking_ui: false,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: tv_ctx,
            now_ms: 1000,
        });
        assert!(o0.emit_minigame_quit_650);
        assert!(!o0.emit_quit_460, "460 must honor native 1000ms hold modifier");
        assert_eq!(o0.emit_unnamed_b_mask, 0, "fixed-cam TV quit must not spray generic UNNAMED_B");
        assert!(!o0.emit_pause_394);

        // 2. At t=1550ms TV shuts off and Rest prompt appears while Esc is STILL held -> immediate latch!
        let o_trans = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: true,
            bksp_down: false,
            blocking_ui: false,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: rest_ctx,
            now_ms: 1550,
        });
        assert_eq!(o_trans, EscDispatchOutput::default(), "context transition must latch immediately");

        // 3. Continuing to hold Esc past 2500ms must NEVER trigger Rest or Pause until released!
        let o_still = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: true,
            bksp_down: false,
            blocking_ui: false,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: rest_ctx,
            now_ms: 2600,
        });
        assert_eq!(o_still, EscDispatchOutput::default());

        // 4. Releasing Esc clears latch without popping Pause Menu (394)
        let o_rel = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: false,
            bksp_down: false,
            blocking_ui: false,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: rest_ctx,
            now_ms: 2700,
        });
        assert!(!o_rel.emit_pause_394);

        // 5. Fresh short tap (<120ms) in free-roam 3D emits ZERO B pulse and opens Pause (394) on release
        let o_tap_dn = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: true,
            bksp_down: false,
            blocking_ui: false,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: rest_ctx,
            now_ms: 3000,
        });
        assert_eq!(o_tap_dn, EscDispatchOutput::default(), "short Esc tap must not pulse 3D B");
        let o_tap_up = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: false,
            bksp_down: false,
            blocking_ui: false,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: rest_ctx,
            now_ms: 3080,
        });
        assert!(o_tap_up.emit_pause_394);

        // 6. Fresh continuous 1000ms hold fires 460 cleanly (2 ticks), then latches until release
        skl.reset_on_focus_lost();
        let o_h1 = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: true,
            bksp_down: false,
            blocking_ui: false,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: rest_ctx,
            now_ms: 5000,
        });
        assert!(!o_h1.emit_quit_460);
        let o_h2 = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: true,
            bksp_down: false,
            blocking_ui: false,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: rest_ctx,
            now_ms: 6000,
        });
        assert!(o_h2.emit_quit_460);
        let o_h3 = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: true,
            bksp_down: false,
            blocking_ui: false,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: rest_ctx,
            now_ms: 6016,
        });
        assert!(o_h3.emit_quit_460);
        let o_h4 = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: true,
            bksp_down: false,
            blocking_ui: false,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: rest_ctx,
            now_ms: 6032,
        });
        assert!(!o_h4.emit_quit_460, "460 must latch after pulsing cleanly");
    }

    #[test]
    fn test_r15_bug23_single_stick_lockpick_directional_and_kick_suppression() {
        use crate::pc_input_icons_def::PC_ICON_MOUSE_MOVE;

        // 1. Mouse 2D directional control matches RAGE 0x036f25c7 atan2(-x, y) 1:1 in all 4 cardinals:
        //    Up (dy<0) -> (0, +1, ang=0), Right (dx>0) -> (+1, 0, ang=3pi/2),
        //    Down (dy>0) -> (0, -1, ang=pi), Left (dx<0) -> (-1, 0, ang=pi/2).
        let mut c = SingleStickLockpickController::default();
        assert_eq!(
            c.step(SingleStickLockpickInputs {
                instance: 0x1000,
                stage: 0,
                dt_sec: 0.016,
                ..Default::default()
            }),
            None
        );
        // Push mouse UP (dy = -120) -> 12 o'clock (0, +1), angle == 0
        let (x, y, mag, ang) = c
            .step(SingleStickLockpickInputs {
                instance: 0x1000,
                stage: 0,
                dt_sec: 0.016,
                mouse_dy: -120,
                ..Default::default()
            })
            .expect("mouse up must deflect stick");
        assert!(x.abs() < 1e-4 && (y - 1.0).abs() < 1e-4 && (mag - 1.0).abs() < 1e-4);
        assert!(ang.abs() < 1e-4 || (std::f32::consts::TAU - ang).abs() < 1e-4);

        // Stopping mouse holds the exact angle steady on the sweet spot while ring fills!
        let (hx, hy, hmag, hang) = c
            .step(SingleStickLockpickInputs {
                instance: 0x1000,
                stage: 0,
                dt_sec: 0.016,
                ..Default::default()
            })
            .expect("idle mouse must hold sweet spot");
        assert!((hx - x).abs() < 1e-5 && (hy - y).abs() < 1e-5 && (hmag - mag).abs() < 1e-5 && (hang - ang).abs() < 1e-5);

        // Push mouse RIGHT (dx = +180, dy = +90 -> returns to y=0, x=+1) -> 3 o'clock (3pi/2)
        c.reset();
        let (rx, ry, rmag, rang) = c
            .step(SingleStickLockpickInputs {
                instance: 0x1000,
                stage: 0,
                dt_sec: 0.016,
                mouse_dx: 120,
                ..Default::default()
            })
            .unwrap();
        assert!((rx - 1.0).abs() < 1e-4 && ry.abs() < 1e-4 && (rmag - 1.0).abs() < 1e-4);
        assert!((rang - 1.5 * std::f32::consts::PI).abs() < 1e-4);

        // 2. Keyboard WASD / IJKL / Arrows: snaps from center and smoothly sweeps through intermediate angles!
        let mut ck = SingleStickLockpickController::default();
        let (kx0, ky0, _, _) = ck
            .step(SingleStickLockpickInputs {
                instance: 0x2000,
                stage: 0,
                dt_sec: 0.016,
                kb_y: 1,
                ..Default::default()
            })
            .unwrap();
        assert!(kx0.abs() < 1e-4 && (ky0 - 1.0).abs() < 1e-4);
        // Holding Right (`kb_x = 1`) smoothly rotates from 12 o'clock toward 3 o'clock so any angle is reachable
        let mut saw_intermediate = false;
        for _ in 0..40 {
            let (kx, ky, kmag, _) = ck
                .step(SingleStickLockpickInputs {
                    instance: 0x2000,
                    stage: 0,
                    dt_sec: 0.016,
                    kb_x: 1,
                    ..Default::default()
                })
                .unwrap();
            assert!((kmag - 1.0).abs() < 1e-4);
            if kx > 0.3 && kx < 0.8 && ky > 0.3 && ky < 0.8 {
                saw_intermediate = true;
            }
        }
        assert!(saw_intermediate, "keyboard steering must smoothly sweep through intermediate angles");
        assert!((ck.vx - 1.0).abs() < 0.05 && ck.vy.abs() < 0.05);

        // 3. Stage transition & UI-blocked safety
        assert_eq!(
            ck.step(SingleStickLockpickInputs {
                instance: 0x2000,
                stage: 1,
                dt_sec: 0.016,
                ..Default::default()
            }),
            None
        );
        assert_eq!(ck.vx, 0.0);
        assert_eq!(ck.vy, 0.0);

        // 4. LMB melee kick / attack suppression (zero car-kick alarm leak!) while Esc/F exit stays open!
        for aid in [51u32, 53, 308, 309, 310, 312, 313, 317, 321, 322, 323] {
            assert!(is_action_suppressed_in_single_lockpick(aid, false));
            assert!(is_action_suppressed_in_single_lockpick(aid, true));
        }
        assert!(is_unnamed_group_suppressed_in_single_lockpick("UNNAMED_RT"));
        assert!(!is_action_suppressed_in_single_lockpick(65, false));
        assert!(is_action_suppressed_in_single_lockpick(65, true));
        assert!(is_action_suppressed_in_single_lockpick(66, true));
        assert!(!is_action_suppressed_in_single_lockpick(50, true));
        assert!(!is_action_suppressed_in_single_lockpick(650, true));
        assert!(!is_action_suppressed_in_single_lockpick(460, true));

        // 5. Single-source-of-truth prompt icons: Car Hotwire (351..=354) -> Key_R;
        //    non-hotwire single-stick lockpick / Key Cloner (840..=841, SINGLE_STICK) -> MouseMove.
        let key_r = crate::pc_kbm_icons::PC_ICON_KEY_R;
        for aid in [351u32, 352, 353, 354] {
            assert_eq!(resolve_pc_icon_for_action_id(aid), Some(key_r));
        }
        for aid in [840u32, 841] {
            assert_eq!(resolve_pc_icon_for_action_id(aid), Some(PC_ICON_MOUSE_MOVE));
        }
        assert_eq!(
            resolve_pc_icon_for_token("~INPUTGROUP_LOCKPICK_LSTICK_ALL~"),
            Some(key_r)
        );
        assert_eq!(
            resolve_pc_icon_for_token("~INPUTGROUP_LOCKPICK_RSTICK_ALL~"),
            Some(key_r)
        );
        assert_eq!(
            resolve_pc_icon_for_token("INPUTGROUPHC_0xc5d72e5d"),
            Some(key_r)
        );
        assert_eq!(
            resolve_pc_icon_for_token("INPUTGROUPHC_0x4f6b0e92"),
            Some(key_r)
        );
        assert_eq!(
            resolve_pc_icon_for_token("~INPUTGROUP_LOCKPICK_SINGLE_STICK_ALL~"),
            Some(PC_ICON_MOUSE_MOVE)
        );
        assert_eq!(
            resolve_pc_icon_for_token("INPUTGROUPHC_0x54be5b81"),
            Some(PC_ICON_MOUSE_MOVE)
        );
    }

    #[test]
    fn test_car_hotwire_native_hold_r_state_machine_and_gamepad_passthrough() {
        // 1. Disjoint task type classification: only 5/6 are Car Hotwire (`CTaskHotwireVehicle`).
        assert!(is_car_hotwire_type(LOCKPICK_TYPE_CAR_HOTWIRE_DUAL));
        assert!(is_car_hotwire_type(LOCKPICK_TYPE_CAR_HOTWIRE_SIMPLE));
        for non_hotwire in [0u32, 1, 2, 3, 4, 7, 8, 9, 10] {
            assert!(!is_car_hotwire_type(non_hotwire));
        }

        // 2. Strictly Hold-R input: R triggers, while Alt+R, UI-blocked, Space, Enter do NOT!
        let mut keys = [false; KEY_TABLE_LEN];
        assert!(!hotwire_eval_kbm_hold_r(&keys, false));
        keys[KEY_SPACE as usize] = true;
        keys[KEY_ENTER as usize] = true;
        keys[KEY_NUMPAD_ENTER as usize] = true;
        assert!(
            !hotwire_eval_kbm_hold_r(&keys, false),
            "legacy Space/Enter must NEVER trigger Car Hotwire"
        );
        keys[b'R' as usize] = true;
        assert!(hotwire_eval_kbm_hold_r(&keys, false));
        assert!(!hotwire_eval_kbm_hold_r(&keys, true));
        keys[KEY_LALT as usize] = true;
        assert!(!hotwire_eval_kbm_hold_r(&keys, false));

        // 3. Short tap R (200 ms, 500 ms, 1.50 s) NEVER completes and decays back to 0 on release!
        let dt = 1.0f32 / 60.0;
        let mut p = 0.0f32;
        for _ in 0..12 {
            // 200 ms tap
            let (np, done) = step_car_hotwire_hold_r(p, true, dt);
            assert!(!done, "200ms short tap R must NOT complete hotwire");
            p = np;
        }
        assert!(p > 0.08 && p < 0.15, "200ms tap expected ~0.111, got {p}");
        for _ in 0..20 {
            let (np, done) = step_car_hotwire_hold_r(p, false, dt);
            assert!(!done);
            p = np;
        }
        assert_eq!(p, 0.0, "released short tap must decay cleanly back to 0.0");

        // 1.50 s hold (< 1.80 s threshold) still incomplete
        for _ in 0..90 {
            let (np, done) = step_car_hotwire_hold_r(p, true, dt);
            assert!(!done, "1.50s hold must stay below 1.80s completion threshold");
            p = np;
        }
        assert!(p > 0.80 && p < 0.90, "1.50s progress expected ~0.833, got {p}");

        // 4. Continuous Hold-R >= 1.80 s (110 frames @ 60 fps = 1.833 s) completes cleanly!
        p = 0.0;
        let mut completed_at: Option<u32> = None;
        for frame in 1..=120u32 {
            let (np, done) = step_car_hotwire_hold_r(p, true, dt);
            assert!(np >= p, "Hold-R progress must be monotonic");
            p = np;
            if done {
                completed_at = Some(frame);
                break;
            }
        }
        assert_eq!(p, 1.0);
        let cf = completed_at.expect("1.80s Hold-R must complete");
        assert!(
            (106..=110).contains(&cf),
            "expected completion around frame 108 (1.80s @ 60fps), got frame {cf}"
        );

        // 5. Xbox Gamepad mode ALWAYS passes through to original RAGE dual-stick hotwire untouched!
        assert!(hotwire_should_use_gamepad(
            ActiveInputDevice::Gamepad,
            0.0,
            0.0
        ));
        assert!(hotwire_should_use_gamepad(
            ActiveInputDevice::Kbm,
            0.25,
            0.0
        ));
        assert!(hotwire_should_use_gamepad(
            ActiveInputDevice::Kbm,
            0.0,
            0.30
        ));
        assert!(!hotwire_should_use_gamepad(
            ActiveInputDevice::Kbm,
            0.0,
            0.0
        ));

        // 6. CText/LocalizedText help prompt override: KBM shows single Hold-R prompt (zh & en);
        // Gamepad untouched; single-stick lockpick untouched.
        let orig_zh = "将 ~INPUTGROUP_LOCKPICK_LSTICK_ALL~ 和 ~INPUTGROUP_LOCKPICK_RSTICK_ALL~ 一起放到正确的位置填满半圆，以此来搭线启动载具。".as_bytes();
        let orig_en = b"Hold ~INPUTGROUP_LOCKPICK_LSTICK_ALL~ and ~INPUTGROUP_LOCKPICK_RSTICK_ALL~ in the right spot to hotwire the vehicle.";
        let zh = crate::pc_settings_ui::resolve_hotwire_help_text_override(orig_zh, true)
            .expect("KBM zh override");
        let zh_s = std::str::from_utf8(&zh[..zh.len() - 1]).unwrap();
        assert!(zh_s.contains("长按") && zh_s.contains("~INPUTGROUP_LOCKPICK_LSTICK_ALL~"));
        assert!(!zh_s.contains("RSTICK"));
        let en = crate::pc_settings_ui::resolve_hotwire_help_text_override(orig_en, true)
            .expect("KBM en override");
        let en_s = std::str::from_utf8(&en[..en.len() - 1]).unwrap();
        assert!(en_s.contains("Hold") && en_s.contains("~INPUTGROUP_LOCKPICK_LSTICK_ALL~"));
        assert!(!en_s.contains("RSTICK"));
        assert!(
            crate::pc_settings_ui::resolve_hotwire_help_text_override(orig_zh, false).is_none(),
            "Xbox Gamepad mode must pass original CText string untouched"
        );

        // 7. Existing R key bindings on foot & combat/vehicle remain 100% intact (211 Smash Window moved to F).
        let cfg = KbmConfig::defaults();
        let key_r = crate::pc_kbm_icons::PC_ICON_KEY_R;
        for aid in [89u32, 149, 164, 311, 324, 765, 836] {
            assert_eq!(
                cfg.lookup_action_cond(aid),
                Some(InputCond::Key(b'R' as u16)),
                "existing R binding aid={aid} must stay intact"
            );
            assert_eq!(
                crate::pc_kbm_icons::resolve_pc_icon_for_action_id_with_cfg(&cfg, aid),
                Some(key_r)
            );
        }
        assert_eq!(cfg.lookup_action_cond(211), Some(InputCond::Key(b'F' as u16)));
        for aid in [299u32, 683] {
            assert_eq!(
                lookup_unnamed_fallback_cond(aid),
                Some(InputCond::Key(b'R' as u16)),
                "existing unnamed R binding aid={aid} must stay intact"
            );
        }
    }

    #[test]
    fn test_phone_does_not_block_driving_and_weapon_wheel_keeps_cursor_captured() {
        // Issue #4: phone open / incoming call must NEVER block World3D / Vehicle driving or capture
        let ctx = EvalCtx {
            pause_open: false,
            map_open: false,
            phone_open: true,
            wheel_open: false,
            cursor_ui_active: false,
            in_3d_menu_ctx: false,
            in_3d_menu_exclusive: false,
            mouse_analog_ok: true,
            in_vehicle: true,
            aiming_rmb: false,
            has_ranged_weapon_obj: false,
            firearm_attack_51_disabled: false,
            wheel_776_enabled: false,
        };
        assert!(ctx.allows(ContextGate::World3D));
        assert!(ctx.allows(ContextGate::World3DVehicle));
        assert!(ctx.allows(ContextGate::NotPause));
        assert!(ctx.allows(ContextGate::NotUiOverlay));

        let cap_phone = evaluate_mouse_capture(MouseCaptureInputs {
            has_focus: true,
            minimized: false,
            in_size_move: false,
            in_3d_world: true,
            cam_active: true,
            look_ctx_active: true,
            pause_open: false,
            sys_ui_open: false,
            map_open: false,
            phone_open: true,
            wheel_open: false,
            cursor_ui_active: false,
            cutscene_active: false,
        });
        assert!(cap_phone.should_capture);

        // Issue #5: TAB weapon wheel keeps OS cursor hidden & captured (`wheel_active`), never OS arrow
        let cap_wheel = evaluate_mouse_capture(MouseCaptureInputs {
            has_focus: true,
            minimized: false,
            in_size_move: false,
            in_3d_world: true,
            cam_active: false,
            look_ctx_active: false,
            pause_open: false,
            sys_ui_open: false,
            map_open: false,
            phone_open: false,
            wheel_open: true,
            cursor_ui_active: false,
            cutscene_active: false,
        });
        assert!(cap_wheel.should_capture);
        assert_eq!(cap_wheel.reason_code, CAP_REASON_WHEEL);
        assert_eq!(cap_wheel.reason_name, "wheel_active");

        // Pause menu over wheel still releases capture cleanly
        let cap_wheel_pause = evaluate_mouse_capture(MouseCaptureInputs {
            has_focus: true,
            minimized: false,
            in_size_move: false,
            in_3d_world: true,
            cam_active: false,
            look_ctx_active: false,
            pause_open: true,
            sys_ui_open: false,
            map_open: false,
            phone_open: false,
            wheel_open: true,
            cursor_ui_active: true,
            cutscene_active: false,
        });
        assert!(!cap_wheel_pause.should_capture);
        assert_eq!(cap_wheel_pause.reason_code, CAP_REASON_PAUSE);
    }

    #[test]
    fn test_phone_backspace_subpage_step_back_esc_no_pause_and_incoming_call_non_blocking() {
        // 1. Phone interactivity mirrors RAGE `0x023bf947..0x023bf98d`:
        // closed -> false; passive incoming-call banner (`0x4aa67983`) -> false; active phone -> true.
        assert!(!eval_phone_ui_active(false, 0));
        assert!(!eval_phone_ui_active(false, 0x1234_5678));
        assert!(!eval_phone_ui_active(true, HASH_CELLPHONE_IDLE_STATE));
        assert!(eval_phone_ui_active(true, 0x1122_3344));

        // 2. Step-by-step Backspace in active phone (`blocking_ui = true` via `phone_open = true`)
        let mut skl = SharedKeyLogic::default();
        let idle_ctx = EscContextSig::default();
        // Subpage -> Home: short Backspace tap emits ui_cancel immediately (`426`/`397`/`387`)
        let s1 = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: false,
            bksp_down: true,
            blocking_ui: true,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: idle_ctx,
            now_ms: 1000,
        });
        assert!(s1.emit_ui_cancel);
        assert!(!s1.emit_pause_394);
        // Release Backspace while still on phone home screen
        let s2 = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: false,
            bksp_down: false,
            blocking_ui: true,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: idle_ctx,
            now_ms: 1060,
        });
        assert!(!s2.emit_ui_cancel);
        assert!(!s2.emit_pause_394);
        // Home -> Close Phone: second Backspace tap emits ui_cancel again
        let s3 = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: false,
            bksp_down: true,
            blocking_ui: true,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: idle_ctx,
            now_ms: 1120,
        });
        assert!(s3.emit_ui_cancel);
        // Phone closes while Backspace is still held -> MUST latch and NOT leak into 3D world B actions!
        let world_b_ctx = EscContextSig {
            en_650: true,
            en_460: true,
            en_704: true,
            en_ui_cancel: false,
            en_unnamed_b_mask: 0b11,
            cam_fixed: false,
        };
        let s4 = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: false,
            bksp_down: true,
            blocking_ui: false,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: world_b_ctx,
            now_ms: 1140,
        });
        assert_eq!(s4, EscDispatchOutput::default(), "closing phone with Backspace must not bleed into 3D B");
        let _ = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: false,
            bksp_down: false,
            blocking_ui: false,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: world_b_ctx,
            now_ms: 1180,
        });

        // 3. Closing phone with Esc must NOT open Pause Menu (`394`) on release
        let e1 = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: true,
            bksp_down: false,
            blocking_ui: true,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: idle_ctx,
            now_ms: 2000,
        });
        assert!(e1.emit_ui_cancel);
        assert!(!e1.emit_pause_394);
        let e2 = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: false,
            bksp_down: false,
            blocking_ui: false,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: idle_ctx,
            now_ms: 2050,
        });
        assert!(!e2.emit_pause_394, "releasing Esc after closing phone must never pop Pause Menu");

        // 4. Non-phone 3D in-game menu (`blocking_ui = false`, `en_ui_cancel = true`, e.g. wardrobe/shop/ATM)
        let menu3d_ctx = EscContextSig {
            en_650: false,
            en_460: false,
            en_704: false,
            en_ui_cancel: true,
            en_unnamed_b_mask: 0,
            cam_fixed: false,
        };
        let m1 = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: false,
            bksp_down: true,
            blocking_ui: false,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: menu3d_ctx,
            now_ms: 3000,
        });
        assert!(m1.emit_ui_cancel, "Backspace must cancel non-pause 3D game menus enabling 426/397");
        // Context closes while Backspace still held -> latch prevents bleed!
        let m2 = skl.eval_esc_dispatch(EscDispatchInputs {
            esc_down: false,
            bksp_down: true,
            blocking_ui: false,
            cursor_ui: false,
            pause_uses_esc: true,
            ctx: world_b_ctx,
            now_ms: 3030,
        });
        assert_eq!(m2, EscDispatchOutput::default());
    }

    #[test]
    fn test_xbox_fallback_table_matches_input_icons_gfx_all_38_ids() {
        use crate::pc_input_icons_def::{
            PC_ICON_AD, PC_ICON_ARROWS, PC_ICON_CTRL, PC_ICON_DOWN, PC_ICON_ENTER, PC_ICON_ESC,
            PC_ICON_LEFT, PC_ICON_MOUSE_LMB, PC_ICON_MOUSE_MOVE, PC_ICON_MOUSE_RMB, PC_ICON_RIGHT,
            PC_ICON_TAB, PC_ICON_UP, PC_ICON_WASD, PC_ICON_WS, pc_icon_id_for_xbox_fallback,
        };
        // Verified directly from rendered `data.rpf/sub[513]/fi=2` `input_icons.gfx` sprites & `0x0619d170`
        let expected: &[(u32, u32)] = &[
            (4, PC_ICON_UP),               // D-Pad Up
            (5, PC_ICON_DOWN),             // D-Pad Down
            (6, PC_ICON_LEFT),             // D-Pad Left
            (7, PC_ICON_RIGHT),            // D-Pad Right
            (8, PC_ICON_ARROWS),           // D-Pad Base
            (9, PC_ICON_ARROWS),           // D-Pad All
            (10, PC_ICON_ARROWS),          // D-Pad Up/Down
            (11, PC_ICON_ARROWS),          // D-Pad Left/Right
            (12, PC_ICON_KEY_A + 22),      // LS Up -> W
            (13, PC_ICON_KEY_A + 18),      // LS Down -> S
            (14, PC_ICON_KEY_A),           // LS Left -> A
            (15, PC_ICON_KEY_A + 3),       // LS Right -> D
            (16, PC_ICON_CTRL),            // L3 -> Ctrl
            (17, PC_ICON_WASD),            // LS All
            (18, PC_ICON_WS),              // LS Up/Down
            (19, PC_ICON_AD),              // LS Left/Right
            (20, PC_ICON_WASD),            // LS Rotate CCW
            (21, PC_ICON_MOUSE_MOVE),      // RS Up
            (22, PC_ICON_MOUSE_MOVE),      // RS Down
            (23, PC_ICON_MOUSE_MOVE),      // RS Left
            (24, PC_ICON_MOUSE_MOVE),      // RS Right
            (25, PC_ICON_KEY_A + 2),       // R3 -> C
            (26, PC_ICON_MOUSE_MOVE),      // RS All
            (27, PC_ICON_MOUSE_MOVE),      // RS Up/Down
            (28, PC_ICON_MOUSE_MOVE),      // RS Left/Right
            (29, PC_ICON_MOUSE_MOVE),      // RS Rotate CCW
            (30, PC_ICON_ENTER),           // A -> Enter
            (31, PC_ICON_ESC),             // B -> Esc
            (32, PC_ICON_KEY_A + 17),      // X -> R
            (33, PC_ICON_KEY_A + 5),       // Y -> F
            (34, PC_ICON_KEY_A + 16),      // LB -> Q
            (35, PC_ICON_MOUSE_RMB),       // LT -> RMB
            (36, PC_ICON_KEY_A + 4),       // RB -> E (NOT Up Arrow!)
            (37, PC_ICON_MOUSE_LMB),       // RT -> LMB
            (38, PC_ICON_ESC),             // Menu -> Esc
            (39, PC_ICON_TAB),             // View -> Tab
            (58, PC_ICON_WASD),            // LS Rotate CW
            (59, PC_ICON_MOUSE_MOVE),      // RS Rotate CW
        ];
        assert_eq!(expected.len(), 38);
        for &(xbox_id, want_pc_icon) in expected {
            assert_eq!(
                pc_icon_id_for_xbox_fallback(xbox_id),
                want_pc_icon,
                "Xbox Main_Button_{xbox_id} fallback icon mismatch"
            );
        }
    }

    #[test]
    fn test_prompt_binding_single_source_of_truth_exhaustive_consistency() {
        use crate::pc_input_icons_def::{PC_ICON_BACKSPACE, PC_ICON_UP};
        use crate::pc_kbm_icons::resolve_pc_icon_for_action_id_with_cfg;

        let mut cfg = KbmConfig::defaults();

        // 1. Every rebindable digital action in `pc_kbm_config` resolves to its exact active keycap
        for b in &cfg.digital {
            let expected_cond = if b.primary != InputCond::None {
                b.primary
            } else {
                b.secondary
            };
            let expected_icon = match b.action_id {
                // Character switch (`41`) driven by Left-Alt + Mouse L/R select
                41 => crate::pc_input_icons_def::PC_ICON_MOUSE_MOVE,
                // Car Hotwire (Hold R) & single-stick lockpick / Key Cloner (Mouse 2D) overrides
                351..=354 => crate::pc_kbm_icons::PC_ICON_KEY_R,
                840 | 841 => crate::pc_input_icons_def::PC_ICON_MOUSE_MOVE,
                _ => pc_icon_for_input_cond(expected_cond),
            };
            assert_eq!(
                resolve_pc_icon_for_action_id_with_cfg(&cfg, b.action_id),
                Some(expected_icon),
                "digital action {} ({}) prompt icon diverged from binding",
                b.action_id,
                b.name
            );
        }

        // 2. Every unnamed fallback action (`UNNAMED_P_DIGITAL_FALLBACKS`, 237 actions; `802` moved
        // to scoped `ctx[480]` Partner Menu `R`, `201..=203` moved to `pc_kbm_config` synced with
        // `177` `E`) resolves directly from the exact same `InputCond` that `eval_and_commit`
        // executes (ZERO drift!)
        let entries = unnamed_fallback_entries();
        assert_eq!(entries.len(), 237);
        for (aid, pri, sec, _gate, tag) in entries {
            let expected_cond = if pri != InputCond::None { pri } else { sec };
            let want = pc_icon_for_input_cond(expected_cond);
            assert_eq!(
                resolve_pc_icon_for_action_id_with_cfg(&cfg, aid),
                Some(want),
                "unnamed action {aid} ({tag}) prompt icon diverged from runtime binding"
            );
        }

        // 3. Eat-apple / consumable / interact RB actions MUST show `Key_E`, NEVER `Key_Up` (`↑`)!
        let icon_e = PC_ICON_KEY_A + 4;
        let icon_q = PC_ICON_KEY_A + 16;
        for aid in [77u32, 101, 147, 153, 533, 542, 546, 549, 613, 640, 692, 693, 721, 737, 826, 854] {
            let got = resolve_pc_icon_for_action_id_with_cfg(&cfg, aid);
            assert_eq!(got, Some(icon_e), "interact/RB action {aid} must show E");
            assert_ne!(got, Some(PC_ICON_UP), "interact/RB action {aid} must never show Up Arrow");
        }
        // Corrected LB actions (`738`, `747`) must show `Key_Q` and not collide with `737` (`Key_E`)
        for aid in [738u32, 746, 747, 855] {
            assert_eq!(
                resolve_pc_icon_for_action_id_with_cfg(&cfg, aid),
                Some(icon_q),
                "LB action {aid} must show Q"
            );
        }
        // Phone / Game Menu Back (`397`, `426`, `387`, `375`) must show `Key_Backspace`
        for aid in [397u32, 426, 387, 375] {
            assert_eq!(
                resolve_pc_icon_for_action_id_with_cfg(&cfg, aid),
                Some(PC_ICON_BACKSPACE),
                "menu/phone back action {aid} must show BKSP"
            );
        }

        // Chuck's Weapon Shop tab switching (`453`/`454` -> `Q`/`E`, mirrored from `400`/`401`)
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 453), Some(icon_q));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 454), Some(icon_e));

        // 4. Live rebinding keeps ALL mirrored/shared actions & their prompt icons 100% in sync!
        let _ = cfg.rebind_action(400, false, InputCond::Key(b'J' as u16));
        let _ = cfg.rebind_action(401, false, InputCond::Key(b'K' as u16));
        let icon_j = PC_ICON_KEY_A + (b'J' - b'A') as u32;
        let icon_k = PC_ICON_KEY_A + (b'K' - b'A') as u32;
        for aid in [400u32, 433, 453] {
            assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, aid), Some(icon_j));
        }
        for aid in [401u32, 434, 454] {
            assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, aid), Some(icon_k));
        }
        let _ = cfg.rebind_action(77, false, InputCond::Key(b'U' as u16));
        let icon_u = PC_ICON_KEY_A + (b'U' - b'A') as u32;
        for aid in [77u32, 101, 147, 153, 533, 535, 542] {
            assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, aid), Some(icon_u));
        }
        let _ = cfg.rebind_action(168, false, InputCond::Key(b'L' as u16));
        let icon_l = PC_ICON_KEY_A + (b'L' - b'A') as u32;
        for aid in [168u32, 191, 851] {
            assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, aid), Some(icon_l));
        }
        let _ = cfg.rebind_action(397, false, InputCond::Key(KEY_RCTRL));
        for aid in [397u32, 426, 387, 375] {
            assert_eq!(
                resolve_pc_icon_for_action_id_with_cfg(&cfg, aid),
                Some(crate::pc_input_icons_def::PC_ICON_CTRL)
            );
        }
    }

    #[test]
    fn test_settings_action_zh_labels_cover_all_visible_bindings_accurately() {
        use crate::pc_kbm_config::action_zh_label;
        let cfg = KbmConfig::defaults();
        for b in cfg.digital.iter().filter(|b| b.user_visible) {
            let zh = action_zh_label(b.action_id, b.label);
            assert_ne!(
                zh, b.label,
                "user_visible action {} ({}) missing Chinese Settings label",
                b.action_id, b.name
            );
        }
        assert_eq!(action_zh_label(162, ""), "车载瞄准");
        assert_eq!(action_zh_label(163, ""), "车载开火");
        assert_eq!(action_zh_label(170, ""), "手刹");
        assert_eq!(action_zh_label(177, ""), "喇叭 / 警笛 / 氮气加速");
        assert_eq!(action_zh_label(362, ""), "打开大地图");
        assert_eq!(action_zh_label(517, ""), "地图标记路径点");
    }

    #[test]
    fn test_non_pause_3d_menu_context_gate_matrix() {
        let cfg = KbmConfig::defaults();
        let gate_of_dig = |aid: u32| cfg.digital[cfg.action_index[&aid]].gate;
        let gate_of_ax = |aid: u32| cfg.axes.iter().find(|a| a.action_id == aid).unwrap().gate;

        // 1. Free-roam World3D (locomotion+combat enabled, no UI overlays):
        //    ALL menu/map/cursor gates MUST stay blocked so World3D keys never leak into menus!
        let m3d_free = eval_3d_menu_ctx_detail(false, false, false, true, true, false, false, true, false);
        assert!(!m3d_free.menu_any);
        assert!(!m3d_free.menu_exclusive);
        let ctx_free = EvalCtx {
            pause_open: false,
            map_open: false,
            phone_open: false,
            wheel_open: false,
            cursor_ui_active: false,
            in_3d_menu_ctx: m3d_free.menu_any,
            in_3d_menu_exclusive: m3d_free.menu_exclusive,
            mouse_analog_ok: true,
            in_vehicle: false,
            aiming_rmb: false,
            has_ranged_weapon_obj: false,
            firearm_attack_51_disabled: false,
            wheel_776_enabled: false,
        };
        for aid in [427u32, 428, 398, 399, 385, 386, 400, 401, 402, 403, 404, 405, 406, 407, 408, 409, 412, 413, 433, 434, 435, 436, 437, 438, 439, 440, 441, 442, 447, 448, 453, 454, 455, 517, 526, 565, 566] {
            assert!(!ctx_free.allows(gate_of_dig(aid)), "free-roam World3D must block menu action {aid}");
        }
        assert!(!ctx_free.allows(gate_of_ax(449)));
        assert!(!ctx_free.allows(gate_of_ax(451)));
        assert!(!ctx_free.allows(gate_of_ax(422)));

        // 2. Bed Rest (`pause=0, map=0, phone=1`, locomotion/combat disabled, `425/426/427` enabled):
        let m3d_bed = eval_3d_menu_ctx_detail(false, false, false, false, false, true, false, true, false);
        assert!(m3d_bed.menu_any);
        assert!(m3d_bed.menu_exclusive);
        let ctx_bed = EvalCtx {
            phone_open: true,
            in_3d_menu_ctx: m3d_bed.menu_any,
            in_3d_menu_exclusive: m3d_bed.menu_exclusive,
            ..ctx_free
        };
        assert!(ctx_bed.allows(gate_of_dig(427)), "Bed sleep X (427) MUST pass!");
        assert!(ctx_bed.allows(gate_of_dig(428)));
        assert!(ctx_bed.allows(gate_of_dig(433)));
        assert!(ctx_bed.allows(gate_of_dig(434)));
        assert!(ctx_bed.allows(gate_of_dig(398)));
        assert!(ctx_bed.allows(gate_of_dig(447)));
        assert!(ctx_bed.allows(gate_of_dig(455)));
        // Map-only & Pause-Photo & Cursor-UI MUST remain blocked on bed!
        assert!(!ctx_bed.allows(gate_of_dig(517)));
        assert!(!ctx_bed.allows(gate_of_dig(526)));
        assert!(!ctx_bed.allows(gate_of_dig(413)));
        assert!(!ctx_bed.allows(gate_of_dig(566)));

        // 3. Phone home screen while walking (`phone=1, gameplay_active=true`):
        //    Reminders `427 (X)`, tabs `433/434`, scroll `437/438` pass; WASD menu stick `439..442`
        //    stays blocked so player can still walk cleanly with WASD!
        let ctx_phone_walk = EvalCtx {
            phone_open: true,
            in_3d_menu_ctx: false,
            in_3d_menu_exclusive: false,
            ..ctx_free
        };
        assert!(ctx_phone_walk.allows(gate_of_dig(427)));
        assert!(ctx_phone_walk.allows(gate_of_dig(428)));
        assert!(ctx_phone_walk.allows(gate_of_dig(433)));
        assert!(ctx_phone_walk.allows(gate_of_dig(437)));
        assert!(!ctx_phone_walk.allows(gate_of_dig(439)));
        assert!(!ctx_phone_walk.allows(gate_of_ax(451)));
        assert!(!ctx_phone_walk.allows(gate_of_dig(517)));

        // 4. Weapon Wheel (`wheel=1`): heal/option `427/428`, tabs `433/434` pass; TAB-bound
        //    `407/412/455`, Wheel-bound `437/438/391`, and WASD `439..442` stay blocked!
        let ctx_wheel = EvalCtx {
            wheel_open: true,
            mouse_analog_ok: false,
            ..ctx_free
        };
        assert!(ctx_wheel.allows(gate_of_dig(427)));
        assert!(ctx_wheel.allows(gate_of_dig(428)));
        assert!(ctx_wheel.allows(gate_of_dig(433)));
        assert!(ctx_wheel.allows(gate_of_dig(434)));
        assert!(!ctx_wheel.allows(gate_of_dig(407)));
        assert!(!ctx_wheel.allows(gate_of_dig(408)));
        assert!(!ctx_wheel.allows(gate_of_dig(412)));
        assert!(!ctx_wheel.allows(gate_of_dig(455)));
        assert!(!ctx_wheel.allows(gate_of_dig(437)));
        assert!(!ctx_wheel.allows(gate_of_dig(439)));
        assert!(!ctx_wheel.allows(gate_of_ax(391)));

        // 5. Wardrobe / Shop (`menu_exclusive_enabled=true` e.g. 447/448/449/451 enabled):
        let m3d_wardrobe = eval_3d_menu_ctx_detail(false, false, false, true, true, false, false, true, true);
        assert!(m3d_wardrobe.menu_any);
        assert!(m3d_wardrobe.menu_exclusive);
        let ctx_wardrobe = EvalCtx {
            in_3d_menu_ctx: m3d_wardrobe.menu_any,
            in_3d_menu_exclusive: m3d_wardrobe.menu_exclusive,
            ..ctx_free
        };
        assert!(ctx_wardrobe.allows(gate_of_dig(427)));
        assert!(ctx_wardrobe.allows(gate_of_dig(433)));
        assert!(ctx_wardrobe.allows(gate_of_dig(453)));
        assert!(ctx_wardrobe.allows(gate_of_dig(454)));
        assert!(ctx_wardrobe.allows(gate_of_dig(447)));
        assert!(ctx_wardrobe.allows(gate_of_dig(448)));
        assert!(ctx_wardrobe.allows(gate_of_dig(439)));
        assert!(ctx_wardrobe.allows(gate_of_ax(449)));
        assert!(ctx_wardrobe.allows(gate_of_ax(451)));

        // 5b. BUG #16: Handheld photo/notebook inspection (`inspect_active=true` via
        //     `CTaskItemInteraction` 0x162 + `IsInspectingItem` 0x009cca30 or `HASH_UI_INSPECT_TEXT`
        //     0xc2da7498) while 3D look/locomotion/gameplay remain active (`reason=3d_active`):
        //     `MenuAny`/`MenuNoWheel` (`X` 398/427/386, `Y` 399/428/385, `Q/E` 400/401/433/434,
        //     scroll 437/438, arrows) AND `World3D` MUST pass, while `MenuExclusive` (`WASD` stick
        //     439..442/451..452), `PauseOrMap` (`517..526`/`413`), and `CursorOrOverlay` stay blocked!
        let m3d_inspect = eval_3d_menu_ctx_detail(false, false, false, true, true, false, true, true, false);
        assert!(m3d_inspect.menu_any);
        assert!(!m3d_inspect.menu_exclusive);
        let ctx_inspect = EvalCtx {
            in_3d_menu_ctx: m3d_inspect.menu_any,
            in_3d_menu_exclusive: m3d_inspect.menu_exclusive,
            ..ctx_free
        };
        for aid in [398u32, 399, 427, 428, 385, 386, 400, 401, 433, 434, 435, 436, 437, 438, 397, 426] {
            assert!(ctx_inspect.allows(gate_of_dig(aid)), "Handheld inspect must allow action {aid}");
        }
        assert!(ctx_inspect.allows(ContextGate::World3D));
        assert!(!ctx_inspect.allows(gate_of_dig(439)), "Handheld inspect must not hijack WASD menu stick");
        assert!(!ctx_inspect.allows(gate_of_ax(451)));
        assert!(!ctx_inspect.allows(gate_of_dig(517)));
        assert!(!ctx_inspect.allows(gate_of_dig(413)));
        assert!(!ctx_inspect.allows(gate_of_dig(566)));

        // 5c. Non-handheld fixed-camera 3D inspection where stick movement (`65/66`) stays active to
        //     pan/rotate while jump/aim/attack (`49/51/52`) are disabled (`combat_or_jump=false`):
        let m3d_fixed_pan = eval_3d_menu_ctx_detail(false, false, false, true, false, true, false, true, false);
        assert!(m3d_fixed_pan.menu_any);
        assert!(!m3d_fixed_pan.menu_exclusive);
        // Active orbit-cam free-roam (`cam_fixed=false`, `inspect_active=false`) still stays blocked!
        let m3d_walk_no_combat = eval_3d_menu_ctx_detail(false, false, false, true, false, false, false, true, false);
        assert!(!m3d_walk_no_combat.menu_any);

        // 6. Billiards RMB Aim (`aiming_rmb=true`, gameplay `49/51/52` enabled): NOT a 3D menu!
        assert!(!eval_in_3d_menu_ctx(false, false, true, true, true, false));
        assert!(!eval_in_3d_menu_ctx(false, false, true, false, true, false));
        // Cutscene & Vehicle driving are NOT 3D menus!
        assert!(!eval_in_3d_menu_ctx(true, false, false, false, true, true));
        assert!(!eval_in_3d_menu_ctx(false, true, false, false, true, false));
        assert!(!eval_3d_menu_ctx_detail(true, false, false, true, true, false, true, true, false).menu_any);

        // 7. Pause Menu & Big Map preserve 100% of original menu/map/cursor actions!
        let ctx_pause = EvalCtx {
            pause_open: true,
            cursor_ui_active: true,
            mouse_analog_ok: false,
            ..ctx_free
        };
        for aid in [427u32, 428, 398, 399, 400, 401, 407, 412, 413, 433, 434, 437, 439, 447, 455, 517, 526, 565, 566] {
            assert!(ctx_pause.allows(gate_of_dig(aid)), "Pause must allow action {aid}");
        }
        assert!(ctx_pause.allows(gate_of_ax(422)));
        assert!(ctx_pause.allows(gate_of_ax(451)));
        assert!(ctx_pause.allows(gate_of_ax(391)));

        // 8. UNNAMED_MENU_* (`418..421`, `456..462`) now pass in non-pause 3D menus too!
        for (aid, _, _, gate, tag) in unnamed_fallback_entries() {
            if tag.starts_with("UNNAMED_MENU_") {
                assert_eq!(gate, ContextGate::MenuAny, "unnamed menu {aid} must use MenuAny");
                assert!(ctx_bed.allows(gate));
                assert!(ctx_pause.allows(gate));
                assert!(!ctx_free.allows(gate));
            }
        }
    }

    #[test]
    fn test_billiards_axes_and_generic_mouse_delta_analog_pathway() {
        use crate::pc_input_icons_def::{PC_ICON_AD, PC_ICON_MOUSE_MOVE, PC_ICON_WS};
        use crate::pc_kbm_icons::resolve_pc_icon_for_action_id_with_cfg;

        let cfg = KbmConfig::defaults();

        // 1. Billiards axes `766/767/768/770` + `160/161/449/450` + `UNNAMED_P_ANALOG_FALLBACKS`
        //    have zero overlap and 1:1 single-source icon parity.
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 766), Some(PC_ICON_WS));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 767), Some(PC_ICON_AD));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 768), Some(PC_ICON_WS));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 770), Some(PC_ICON_MOUSE_MOVE));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 449), Some(PC_ICON_MOUSE_MOVE));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 450), Some(PC_ICON_MOUSE_MOVE));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 160), Some(PC_ICON_MOUSE_MOVE));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 161), Some(PC_ICON_MOUSE_MOVE));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 699), Some(PC_ICON_MOUSE_MOVE));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 700), Some(PC_ICON_MOUSE_MOVE));

        let mut all_ids = std::collections::HashSet::new();
        for b in &cfg.digital {
            all_ids.insert(b.action_id);
        }
        for ax in &cfg.axes {
            assert!(all_ids.insert(ax.action_id), "duplicate axis action_id {}", ax.action_id);
        }
        for (aid, _, _, _, _) in unnamed_fallback_entries() {
            all_ids.insert(aid);
        }
        for (aid, neg, pos, ma, _gate, tag) in unnamed_analog_fallback_entries() {
            assert!(all_ids.insert(aid), "unnamed analog {aid} ({tag}) overlaps existing binding");
            let want = crate::pc_kbm_icons::pc_icon_for_axis_spec(neg, pos, ma);
            assert_eq!(
                resolve_pc_icon_for_action_id_with_cfg(&cfg, aid),
                Some(want),
                "unnamed analog {aid} ({tag}) icon diverged"
            );
        }

        // 2. Framerate invariance & zero-drift of `mouse_delta_to_analog_axis`:
        assert_eq!(mouse_delta_to_analog_axis(0, 1.0 / 60.0, 0.05, 0.05, false), 0.0);
        let v60 = mouse_delta_to_analog_axis(6, 1.0 / 60.0, 0.05, 0.05, false);
        let v120 = mouse_delta_to_analog_axis(3, 1.0 / 120.0, 0.05, 0.05, false);
        assert!((v60 - v120).abs() < 1e-5, "same velocity at 60Hz vs 120Hz must match: {v60} vs {v120}");
        assert!(v60 > 0.3 && v60 < 0.5);
        // Negation & clamping
        assert_eq!(mouse_delta_to_analog_axis(500, 1.0 / 60.0, 0.05, 0.05, false), 1.0);
        assert_eq!(mouse_delta_to_analog_axis(-500, 1.0 / 60.0, 0.05, 0.05, false), -1.0);
        assert_eq!(mouse_delta_to_analog_axis(6, 1.0 / 60.0, 0.05, 0.05, true), -v60);

        // 3. Independent collector deltas: `take_mouse_delta()` (camera_look_update) and
        //    `snapshot_for_actions()` (eval_and_commit) NEVER steal each other's Raw Input deltas!
        let mut col = KbmCollector::new();
        col.push_mouse_packet(1, 0, 0, 0, 12, -4, 0, 0, 100);
        assert_eq!(col.take_mouse_delta(), (12, -4));
        assert_eq!(col.take_mouse_delta(), (0, 0));
        let mut snap = col.snapshot_for_actions();
        assert_eq!((snap.mouse_dx, snap.mouse_dy), (12, -4));
        // Next snapshot with no new packets is strictly (0, 0) (zero lingering drift)
        let snap2 = col.snapshot_for_actions();
        assert_eq!((snap2.mouse_dx, snap2.mouse_dy), (0, 0));

        // 4. `eval_live_axis` on `770`: mouse drives smoothly, keyboard fallback works,
        //    and cursor UI (`mouse_analog_ok=false`) suppresses mouse delta cleanly!
        let ax770 = cfg.axes.iter().find(|a| a.action_id == 770).unwrap();
        snap.dt_sec = 1.0 / 60.0;
        snap.mouse_axis_sens = DEFAULT_SENS_AIM;
        snap.mouse_axis_default_sens = DEFAULT_SENS_AIM;
        let ctx_aim = EvalCtx {
            mouse_analog_ok: true,
            aiming_rmb: true,
            ..EvalCtx::default()
        };
        let (v_mouse, src_m) = eval_live_axis(ax770, &snap, &ctx_aim);
        assert_eq!(src_m, "mouse");
        assert!((v_mouse - 0.8).abs() < 1e-4, "12 counts @ 60Hz / 900 cps = 0.8, got {v_mouse}");

        // With `mouse_analog_ok = false` (Pause / Cursor UI), mouse delta does NOT drive axis
        let ctx_cursor = EvalCtx {
            mouse_analog_ok: false,
            ..ctx_aim
        };
        assert_eq!(eval_live_axis(ax770, &snap, &ctx_cursor).0, 0.0);

        // Keyboard fallback (`A`/`D` and `LEFT`/`RIGHT`) drives `-1.0` / `+1.0` when mouse idle
        let mut snap_kb = col.snapshot_for_actions();
        snap_kb.keys[b'A' as usize] = true;
        assert_eq!(eval_live_axis(ax770, &snap_kb, &ctx_aim), (-1.0, "keyboard"));
        snap_kb.keys[b'A' as usize] = false;
        snap_kb.keys[KEY_RIGHT as usize] = true;
        assert_eq!(eval_live_axis(ax770, &snap_kb, &ctx_aim), (1.0, "keyboard"));
    }

    #[test]
    fn test_cam_frame_mouse_share_blocks_steal_and_shares_blended_cams() {
        let mut s = CamFrameMouseShare::default();

        // 1. Blocked background camera arriving first MUST NOT steal/discard Raw Input delta
        //    from an active aim camera updating later in the same tick (`t=10`).
        assert_eq!(s.resolve_for_camera(10, 0x1000, true, (20, -10)), (0, 0, (0, 0), false));
        assert_eq!(s.resolve_for_camera(10, 0x2000, false, (0, 0)), (20, -10, (0, 0), false));

        // 2. Two distinct unlocked blending cameras in the same tick (`t=11`) each receive the
        //    frame delta once; same camera updating twice never double-applies!
        assert_eq!(s.resolve_for_camera(11, 0x1000, false, (14, 6)), (14, 6, (0, 0), false));
        assert_eq!(s.resolve_for_camera(11, 0x2000, false, (0, 0)), (14, 6, (0, 0), true));
        assert_eq!(s.resolve_for_camera(11, 0x1000, false, (0, 0)), (0, 0, (0, 0), false));
        // Mid-tick fresh delta on repeated cam A delivers only the incremental delta to A,
        // while a third unlocked cam C receives the full tick sum.
        assert_eq!(s.resolve_for_camera(11, 0x1000, false, (3, -1)), (3, -1, (0, 0), false));
        assert_eq!(s.resolve_for_camera(11, 0x3000, false, (0, 0)), (17, 5, (0, 0), true));

        // 3. Entire tick blocked (`t=12`) reports discarded delta accurately on next tick (`t=13`).
        assert_eq!(s.resolve_for_camera(12, 0x1000, true, (9, 4)), (0, 0, (0, 0), false));
        assert_eq!(s.resolve_for_camera(13, 0x1000, false, (2, 1)), (2, 1, (9, 4), false));

        // 4. `reset()` cleanly drops stale tick state (focus loss / weapon wheel).
        s.reset();
        assert_eq!(s.resolve_for_camera(13, 0x1000, false, (5, -2)), (5, -2, (0, 0), false));
    }

    #[test]
    fn test_bug4_camera_and_minigame_analog_fallbacks_142_145_642_to_645() {
        use crate::pc_input_icons_def::{PC_ICON_AD, PC_ICON_MOUSE_MOVE, PC_ICON_WS};
        use crate::pc_kbm_icons::resolve_pc_icon_for_action_id_with_cfg;

        let cfg = KbmConfig::defaults();
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 142), Some(PC_ICON_MOUSE_MOVE));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 145), Some(PC_ICON_AD));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 642), Some(PC_ICON_MOUSE_MOVE));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 643), Some(PC_ICON_MOUSE_MOVE));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 644), Some(PC_ICON_AD));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 645), Some(PC_ICON_WS));

        assert_eq!(lookup_unnamed_analog_fallback(642).map(|x| x.2), Some(MouseAxisMode::X));
        assert_eq!(lookup_unnamed_analog_fallback(142).map(|x| x.2), Some(MouseAxisMode::YCamera));
        assert_eq!(lookup_unnamed_analog_fallback(643).map(|x| x.2), Some(MouseAxisMode::YCamera));
        assert_eq!(lookup_unnamed_analog_fallback(145).map(|x| x.2), Some(MouseAxisMode::None));
        assert_eq!(lookup_unnamed_analog_fallback(644).map(|x| x.2), Some(MouseAxisMode::None));
        assert_eq!(lookup_unnamed_analog_fallback(645).map(|x| x.2), Some(MouseAxisMode::None));
    }

    #[test]
    fn test_bug5_bicycle_and_motorcycle_bindings_decoupled_from_ws_and_lctrl() {
        use crate::pc_input_icons_def::{PC_ICON_CTRL, PC_ICON_SHIFT, PC_ICON_SPACE};
        use crate::pc_kbm_config::action_zh_label;
        use crate::pc_kbm_icons::resolve_pc_icon_for_action_id_with_cfg;

        let mut cfg = KbmConfig::defaults();

        // 1. Lean forward/back (`156`/`157`) decoupled from W/S -> LShift/LCtrl + Numpad8/Numpad5,
        //    exposed in native Settings with Chinese labels, synced to `155`/`188` axes.
        let b156 = &cfg.digital[cfg.action_index[&156]];
        let b157 = &cfg.digital[cfg.action_index[&157]];
        assert!(b156.user_visible && b157.user_visible);
        assert_eq!((b156.primary, b156.secondary), (InputCond::Key(KEY_LSHIFT), InputCond::Key(KEY_NUMPAD8)));
        assert_eq!((b157.primary, b157.secondary), (InputCond::Key(KEY_LCTRL), InputCond::Key(KEY_NUMPAD5)));
        assert_eq!(action_zh_label(156, ""), "载具前倾 / 压车头");
        assert_eq!(action_zh_label(157, ""), "载具后仰 / 翘头");
        for aid in [155u32, 188] {
            let ax = cfg.axes.iter().find(|a| a.action_id == aid).unwrap();
            assert_eq!((ax.neg_primary, ax.neg_secondary), (InputCond::Key(KEY_LSHIFT), InputCond::Key(KEY_NUMPAD8)));
            assert_eq!((ax.pos_primary, ax.pos_secondary), (InputCond::Key(KEY_LCTRL), InputCond::Key(KEY_NUMPAD5)));
            assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, aid), Some(PC_ICON_SHIFT));
        }
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 156), Some(PC_ICON_SHIFT));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 157), Some(PC_ICON_CTRL));

        // 2. Pushbike brakes, handbrake_alt, bell, and jump have ZERO LCtrl/Space/W/S collisions:
        assert_eq!(cfg.lookup_action_cond(171), Some(InputCond::Key(KEY_SPACE)));
        assert_eq!(cfg.lookup_action_cond(259), Some(InputCond::Key(b'S' as u16)));
        assert_eq!(cfg.lookup_action_cond(260), Some(InputCond::Key(KEY_SPACE)));
        assert_eq!(cfg.lookup_action_cond(261), Some(InputCond::Key(b'E' as u16)));
        assert_eq!(cfg.lookup_action_cond(262), Some(InputCond::Key(b'J' as u16)));
        assert_eq!(lookup_unnamed_fallback_cond(261), None, "261 Bike Bell must be removed from UNNAMED_LS");
        assert!(is_custom_dispatched_digital(259, true), "259 front brake must route via progressive ramp");
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 171), Some(PC_ICON_SPACE));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 260), Some(PC_ICON_SPACE));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 261), Some(PC_ICON_KEY_A + 4));

        // 3. Rebinding primary vehicle actions mirrors atomically to pushbike & axis targets:
        let _ = cfg.rebind_action(156, false, InputCond::Key(b'U' as u16));
        let _ = cfg.rebind_action(157, false, InputCond::Key(b'O' as u16));
        for aid in [155u32, 188] {
            let ax = cfg.axes.iter().find(|a| a.action_id == aid).unwrap();
            assert_eq!(ax.neg_primary, InputCond::Key(b'U' as u16));
            assert_eq!(ax.pos_primary, InputCond::Key(b'O' as u16));
        }
        let _ = cfg.rebind_action(166, false, InputCond::Key(b'K' as u16));
        assert_eq!(cfg.lookup_action_cond(259), Some(InputCond::Key(b'K' as u16)));
        let _ = cfg.rebind_action(170, false, InputCond::Key(b'B' as u16));
        assert_eq!(cfg.lookup_action_cond(171), Some(InputCond::Key(b'B' as u16)));
        assert_eq!(cfg.lookup_action_cond(260), Some(InputCond::Key(b'B' as u16)));
        let _ = cfg.rebind_action(177, false, InputCond::Key(b'T' as u16));
        assert_eq!(cfg.lookup_action_cond(261), Some(InputCond::Key(b'T' as u16)));

        // 4. Car & on-foot core defaults untouched:
        let def = KbmConfig::defaults();
        assert_eq!(def.lookup_action_cond(67), Some(InputCond::Key(b'W' as u16)));
        assert_eq!(def.lookup_action_cond(68), Some(InputCond::Key(b'S' as u16)));
        assert_eq!(def.lookup_action_cond(165), Some(InputCond::Key(b'W' as u16)));
        assert_eq!(def.lookup_action_cond(166), Some(InputCond::Key(b'S' as u16)));
        assert_eq!(def.lookup_action_cond(170), Some(InputCond::Key(KEY_SPACE)));
        assert_eq!(def.lookup_action_cond(177), Some(InputCond::Key(b'E' as u16)));
        assert_eq!(def.lookup_action_cond(48), Some(InputCond::Key(KEY_LSHIFT)));
        assert_eq!(def.lookup_action_cond(71), Some(InputCond::Key(KEY_LCTRL)));
    }

    #[test]
    fn test_r7_ranged_weapon_gate_allows_unarmed_and_melee_weapons_blocks_firearms() {
        // Unarmed (empty hash, WEAPON_UNARMED, or GROUP_UNARMED) -> NOT ranged (melee allowed)
        assert!(!is_ranged_weapon_info(0, 0));
        assert!(!is_ranged_weapon_info(WEAPON_HASH_UNARMED, WEAPON_GROUP_UNARMED));
        assert!(!is_ranged_weapon_info(WEAPON_HASH_UNARMED, 0));
        assert!(!is_ranged_weapon_info(0x1234_5678, WEAPON_GROUP_UNARMED));
        // Melee weapons (knife, bat, bottle, crowbar, pool cue -> GROUP_MELEE) -> NOT ranged!
        assert!(!is_ranged_weapon_info(0x99b5_07ea, WEAPON_GROUP_MELEE));
        assert!(!is_ranged_weapon_info(0x958a_4a8f, WEAPON_GROUP_MELEE));
        // Firearms & thrown weapons -> ranged (`World3DUnarmed` must block melee so LMB shoots cleanly)
        assert!(is_ranged_weapon_info(0x1b06_d571, 0x18d5_fa97)); // GROUP_PISTOL
        assert!(is_ranged_weapon_info(0x2be6_766b, 0xc6e9_a5c5)); // GROUP_SMG
        assert!(is_ranged_weapon_info(0xbfe2_56d4, 0x39d5_c192)); // GROUP_RIFLE
        assert!(is_ranged_weapon_info(0x1d07_3a89, 0x3343_1399)); // GROUP_SHOTGUN
        assert!(is_ranged_weapon_info(0x93e2_20bd, 0x5c4c_5883)); // GROUP_THROWN
        assert!(is_ranged_weapon_info(0x1b06_d571, 0)); // null winfo_data fallback stays safe

        let ctx_melee = EvalCtx {
            has_ranged_weapon_obj: false,
            ..EvalCtx::default()
        };
        let ctx_gun = EvalCtx {
            has_ranged_weapon_obj: true,
            ..EvalCtx::default()
        };
        assert!(ctx_melee.allows(ContextGate::World3DUnarmed));
        assert!(!ctx_gun.allows(ContextGate::World3DUnarmed));
        assert!(ctx_gun.allows(ContextGate::World3D));
    }

    #[test]
    fn test_r7_melee_block_and_counter_unified_on_space_decoupled_from_rmb_lockon() {
        use crate::pc_input_icons_def::{PC_ICON_MOUSE_RMB, PC_ICON_SPACE};
        use crate::pc_kbm_config::action_zh_label;
        use crate::pc_kbm_icons::resolve_pc_icon_for_action_id_with_cfg;

        let mut cfg = KbmConfig::defaults();
        // 315 (Melee Block) and 316 (Melee Counter) BOTH default to Space, cleanly decoupled from 307 (RMB lock-on)
        assert_eq!(cfg.lookup_action_cond(315), Some(InputCond::Key(KEY_SPACE)));
        assert_eq!(cfg.lookup_action_cond(316), Some(InputCond::Key(KEY_SPACE)));
        assert_eq!(lookup_unnamed_fallback_cond(307), Some(InputCond::MouseBtn(MOUSE_BTN_RIGHT)));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 315), Some(PC_ICON_SPACE));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 316), Some(PC_ICON_SPACE));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 307), Some(PC_ICON_MOUSE_RMB));
        assert!(cfg.digital[cfg.action_index[&315]].user_visible);
        assert_eq!(action_zh_label(315, ""), "近战格挡 / 反击躲闪");

        // Rebinding 315 mirrors atomically to 316 AND swaps only with melee actions (never clobbers 89 Reload!)
        let swapped = cfg.rebind_action(315, false, InputCond::Key(b'R' as u16));
        assert_eq!(swapped, Some(311), "315->R must swap with 311 Melee Heavy, not 89 Reload");
        assert_eq!(cfg.lookup_action_cond(89), Some(InputCond::Key(b'R' as u16)));
        assert_eq!(cfg.lookup_action_cond(315), Some(InputCond::Key(b'R' as u16)));
        assert_eq!(cfg.lookup_action_cond(316), Some(InputCond::Key(b'R' as u16)));
        assert_eq!(cfg.lookup_action_cond(311), Some(InputCond::Key(KEY_SPACE)));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 315), Some(PC_ICON_KEY_A + 17));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 316), Some(PC_ICON_KEY_A + 17));
    }

    #[test]
    fn test_r7_ch1_finale_qte_308_and_melee_attack_atomic_rebind_parity() {
        use crate::pc_kbm_config::action_zh_label;
        use crate::pc_kbm_icons::resolve_pc_icon_for_action_id_with_cfg;

        let mut cfg = KbmConfig::defaults();
        // Default: Ch1 Finale resist QTE 308 + melee light/combo/grapple 309/310/312/321..323 = LMB
        assert!(cfg.digital[cfg.action_index[&309]].user_visible);
        assert_eq!(action_zh_label(309, ""), "近战攻击 / 反抗挣脱");
        for aid in [308u32, 309, 310, 312, 321, 322, 323] {
            assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, aid), Some(PC_ICON_MOUSE_LMB));
        }
        assert_eq!(cfg.digital[cfg.action_index[&308]].gate, ContextGate::World3DUnarmed);
        assert_eq!(cfg.digital[cfg.action_index[&312]].gate, ContextGate::World3DUnarmed);
        assert_eq!(cfg.digital[cfg.action_index[&322]].gate, ContextGate::World3D);
        assert_eq!(cfg.digital[cfg.action_index[&323]].gate, ContextGate::World3D);
        assert_eq!(cfg.digital[cfg.action_index[&324]].gate, ContextGate::World3D);
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 324), Some(PC_ICON_KEY_A + 17));

        // Rebinding 309 -> E atomically updates QTE 308 + 310/312/321/322/323 & icons without touching 51 Fire!
        let sw1 = cfg.rebind_action(309, false, InputCond::Key(b'E' as u16));
        assert_eq!(sw1, None);
        assert_eq!(cfg.lookup_action_cond(51), Some(InputCond::MouseBtn(MOUSE_BTN_LEFT)));
        for aid in [308u32, 309, 310, 312, 321, 322, 323] {
            assert_eq!(cfg.lookup_action_cond(aid), Some(InputCond::Key(b'E' as u16)));
            assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, aid), Some(PC_ICON_KEY_A + 4));
        }

        // Rebinding 311 -> T atomically updates grapple heavy 324 & icon without touching 89 Reload!
        let sw2 = cfg.rebind_action(311, false, InputCond::Key(b'T' as u16));
        assert_eq!(sw2, None);
        assert_eq!(cfg.lookup_action_cond(89), Some(InputCond::Key(b'R' as u16)));
        assert_eq!(cfg.lookup_action_cond(324), Some(InputCond::Key(b'T' as u16)));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 324), Some(PC_ICON_KEY_A + 19));
    }

    #[test]
    fn test_r7_melee_grapple_turn_325_is_digital_ctrl_not_ad_axis() {
        use crate::pc_input_icons_def::PC_ICON_CTRL;
        use crate::pc_kbm_icons::resolve_pc_icon_for_action_id_with_cfg;

        let cfg = KbmConfig::defaults();
        assert!(cfg.axes.iter().all(|a| a.action_id != 325), "325 must not be an A/D axis");
        let b325 = &cfg.digital[cfg.action_index[&325]];
        assert_eq!(b325.primary, InputCond::Key(KEY_LCTRL));
        assert_eq!(b325.secondary, InputCond::Key(KEY_RCTRL));
        assert_eq!(b325.gate, ContextGate::World3D);
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 325), Some(PC_ICON_CTRL));
    }

    #[test]
    fn test_r7_shove_836_and_299_683_reclassified_from_esc_to_r() {
        use crate::pc_kbm_icons::resolve_pc_icon_for_action_id_with_cfg;

        let cfg = KbmConfig::defaults();
        let icon_r = PC_ICON_KEY_A + 17;
        for aid in [299u32, 683, 836] {
            assert!(!UNNAMED_B_IDS.contains(&aid), "Xbox X action {aid} must not be in UNNAMED_B");
            assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, aid), Some(icon_r));
        }
        assert_eq!(cfg.lookup_action_cond(836), Some(InputCond::Key(b'R' as u16)));
        assert_eq!(cfg.digital[cfg.action_index[&836]].name, "INPUT_SHOVE");
    }

    #[test]
    fn test_r9_digital_edge_state_preserves_rapid_mash_and_sustained_holds() {
        // 1. Sustained hold must stay uninterrupted `true` (critical for IsHeldForDuration / Aim / Fire).
        let mut st = DigitalEdgeState::default();
        assert!(st.on_down());
        assert!(!st.on_down(), "duplicate down while held must not enqueue a second click");
        for _ in 0..8 {
            assert!(st.sample_tick(), "sustained hold must stay uninterrupted true");
        }
        st.on_up();
        assert!(!st.sample_tick(), "release must drop to false with zero delay");
        assert!(!st.sample_tick());

        // 2. Intra-frame release + re-press (`down -> snap -> up+down -> snap`) must inject a 1-tick
        //    0.0 release gap and then deliver the rising edge on the very next tick (never merge into 1,1).
        let mut st2 = DigitalEdgeState::default();
        assert!(st2.on_down());
        assert!(st2.sample_tick(), "click 1 rising edge");
        st2.on_up();
        assert!(st2.on_down(), "click 2 arrived before next snapshot");
        assert!(!st2.sample_tick(), "mandatory 1-tick 0.0 gap after release");
        assert!(st2.sample_tick(), "click 2 crisp rising edge");
        assert!(st2.sample_tick(), "click 2 remains held cleanly");
        st2.on_up();
        assert!(!st2.sample_tick());

        // 3. Back-to-back ultra-short clicks (`down+up` every single frame) must emit alternating `1,0,1,0`.
        let mut st3 = DigitalEdgeState::default();
        let mut rising_edges = 0u32;
        let mut prev = false;
        for _ in 0..10 {
            st3.on_down();
            st3.on_up();
            let v = st3.sample_tick();
            if v && !prev {
                rising_edges += 1;
            }
            prev = v;
        }
        // Drain queued presses
        for _ in 0..12 {
            let v = st3.sample_tick();
            if v && !prev {
                rising_edges += 1;
            }
            prev = v;
        }
        // At 10 clicks queued over 10 frames with cap MAX_PENDING_PRESSES=4, every delivered press
        // has a guaranteed 0->1 transition (zero swallowed clicks into continuous 1,1,1).
        assert!(rising_edges >= 6, "expected distinct rising edges, got {rising_edges}");
        assert!(!prev, "must settle cleanly to false once released");

        // 4. Two complete clicks arriving during one frame spike (`down+up+down+up` before 1 snapshot)
        //    must deliver `1, 0, 1, 0` (both clicks observed as distinct rising edges!).
        let mut st4 = DigitalEdgeState::default();
        st4.on_down();
        st4.on_up();
        st4.on_down();
        st4.on_up();
        assert_eq!(
            [st4.sample_tick(), st4.sample_tick(), st4.sample_tick(), st4.sample_tick()],
            [true, false, true, false]
        );

        // 5. Two clicks in one frame spike where click 2 stays held (`down+up+down`) -> `1, 0, 1, 1`.
        let mut st5 = DigitalEdgeState::default();
        st5.on_down();
        st5.on_up();
        st5.on_down();
        assert_eq!(
            [st5.sample_tick(), st5.sample_tick(), st5.sample_tick(), st5.sample_tick()],
            [true, false, true, true]
        );
    }

    #[test]
    fn test_r9_collector_rapid_lmb_mash_5hz_10hz_and_focus_loss_reset() {
        let mut col = KbmCollector::new();
        // Simulate 10 rapid LMB clicks via Raw Input packets at 10 Hz / 16.7 ms frame ticks
        // including intra-frame up+down transitions (worst-case rapid mashing).
        let mut seq_out = Vec::new();
        // Click 1 down -> tick 0 -> up + Click 2 down -> tick 1 -> tick 2 -> up -> tick 3
        col.push_mouse_packet(1, 0, RI_MOUSE_LEFT_BUTTON_DOWN as u16, 0, 0, 0, 0, 0, 100);
        seq_out.push((col.snapshot_for_actions().mouse_btns & MOUSE_BTN_LEFT) != 0);
        col.push_mouse_packet(1, 0, RI_MOUSE_LEFT_BUTTON_UP as u16, 0, 0, 0, 0, 0, 110);
        col.push_mouse_packet(1, 0, RI_MOUSE_LEFT_BUTTON_DOWN as u16, 0, 0, 0, 0, 0, 115);
        seq_out.push((col.snapshot_for_actions().mouse_btns & MOUSE_BTN_LEFT) != 0);
        seq_out.push((col.snapshot_for_actions().mouse_btns & MOUSE_BTN_LEFT) != 0);
        col.push_mouse_packet(1, 0, RI_MOUSE_LEFT_BUTTON_UP as u16, 0, 0, 0, 0, 0, 140);
        seq_out.push((col.snapshot_for_actions().mouse_btns & MOUSE_BTN_LEFT) != 0);
        assert_eq!(seq_out, vec![true, false, true, false]);

        // Same-packet DOWN|UP followed immediately by another DOWN|UP must produce `1, 0, 1, 0`
        col.push_mouse_packet(
            1,
            0,
            (RI_MOUSE_LEFT_BUTTON_DOWN | RI_MOUSE_LEFT_BUTTON_UP) as u16,
            0,
            0,
            0,
            0,
            0,
            200,
        );
        let a = (col.snapshot_for_actions().mouse_btns & MOUSE_BTN_LEFT) != 0;
        col.push_mouse_packet(
            1,
            0,
            (RI_MOUSE_LEFT_BUTTON_DOWN | RI_MOUSE_LEFT_BUTTON_UP) as u16,
            0,
            0,
            0,
            0,
            0,
            210,
        );
        let b = (col.snapshot_for_actions().mouse_btns & MOUSE_BTN_LEFT) != 0;
        let c = (col.snapshot_for_actions().mouse_btns & MOUSE_BTN_LEFT) != 0;
        let d = (col.snapshot_for_actions().mouse_btns & MOUSE_BTN_LEFT) != 0;
        assert_eq!([a, b, c, d], [true, false, true, false]);

        // Focus loss clears queued presses & held state cleanly
        col.push_mouse_packet(1, 0, RI_MOUSE_LEFT_BUTTON_DOWN as u16, 0, 0, 0, 0, 0, 300);
        col.on_focus_lost();
        assert_eq!(col.snapshot_for_actions().mouse_btns, 0);
    }

    #[test]
    fn test_r9_action_input_event_dispatch_policy_rising_vs_continuous() {
        // 0 listeners -> never dispatch
        assert!(!should_dispatch_action_input_event(0, false, true, 1.0, true, true));
        assert!(!should_dispatch_action_input_event(0, true, true, 1.0, false, false));

        // Edge-triggered action (e.g., 321 INPUT_MELEE_GRAPPLE_ATTACK, 309 INPUT_MELEE_ATTACK):
        // fires strictly on rising edge (`prev_was_zero && existing_before_write_zero`), NEVER on hold!
        assert!(should_dispatch_action_input_event(1, false, true, 1.0, true, true));
        assert!(!should_dispatch_action_input_event(1, false, true, 1.0, false, true));
        assert!(!should_dispatch_action_input_event(1, false, true, 1.0, true, false));
        assert!(!should_dispatch_action_input_event(1, false, false, 1.0, true, true));
        assert!(!should_dispatch_action_input_event(1, false, true, 0.0, true, true));

        // Continuous WHILE_DOWN action (mode == 6, e.g., 322 hold-accessibility struggle):
        // fires on every active held tick as long as KBM wrote a non-zero value.
        assert!(should_dispatch_action_input_event(1, true, true, 1.0, true, true));
        assert!(should_dispatch_action_input_event(1, true, true, 1.0, false, true));
        assert!(!should_dispatch_action_input_event(1, true, false, 1.0, false, true));
    }

    #[test]
    fn test_r10_veh_auto_center_mode_env_parsing() {
        assert_eq!(VehicleAutoCenterMode::parse_env(None), VehicleAutoCenterMode::Off);
        assert_eq!(VehicleAutoCenterMode::parse_env(Some("")), VehicleAutoCenterMode::Off);
        assert_eq!(VehicleAutoCenterMode::parse_env(Some("off")), VehicleAutoCenterMode::Off);
        assert_eq!(VehicleAutoCenterMode::parse_env(Some("0")), VehicleAutoCenterMode::Off);
        assert_eq!(VehicleAutoCenterMode::parse_env(Some("false")), VehicleAutoCenterMode::Off);
        assert_eq!(VehicleAutoCenterMode::parse_env(Some("unknown")), VehicleAutoCenterMode::Off);
        assert_eq!(VehicleAutoCenterMode::parse_env(Some("on")), VehicleAutoCenterMode::On);
        assert_eq!(VehicleAutoCenterMode::parse_env(Some(" ON ")), VehicleAutoCenterMode::On);
        assert_eq!(VehicleAutoCenterMode::parse_env(Some("1")), VehicleAutoCenterMode::On);
        assert_eq!(VehicleAutoCenterMode::parse_env(Some("true")), VehicleAutoCenterMode::On);
        assert_eq!(VehicleAutoCenterMode::parse_env(Some("xbox")), VehicleAutoCenterMode::On);
        assert_eq!(VehicleAutoCenterMode::Off.as_str(), "off");
        assert_eq!(VehicleAutoCenterMode::On.as_str(), "on");
    }

    #[test]
    fn test_r10_should_suppress_vehicle_auto_center_policy() {
        // KBM + in vehicle + gameplay director dominant + no UI + normal tick + default Off -> suppress
        assert!(should_suppress_vehicle_auto_center(
            0,
            ActiveInputDevice::Kbm,
            true,
            true,
            false,
            VehicleAutoCenterMode::Off,
        ));

        // Xbox gamepad MUST remain 100% untouched (never suppressed)
        assert!(!should_suppress_vehicle_auto_center(
            0,
            ActiveInputDevice::Gamepad,
            true,
            true,
            false,
            VehicleAutoCenterMode::Off,
        ));

        // On-foot camera MUST remain 100% untouched (walk / run / aim / cover)
        assert!(!should_suppress_vehicle_auto_center(
            0,
            ActiveInputDevice::Kbm,
            false,
            true,
            false,
            VehicleAutoCenterMode::Off,
        ));

        // Cutscene / cinematic / scripted camera (dominant director != gameplay director) MUST pass through
        assert!(!should_suppress_vehicle_auto_center(
            0,
            ActiveInputDevice::Kbm,
            true,
            false,
            false,
            VehicleAutoCenterMode::Off,
        ));

        // Blocking UI (pause / settings / map / system UI / cutscene skip) MUST pass through
        assert!(!should_suppress_vehicle_auto_center(
            0,
            ActiveInputDevice::Kbm,
            true,
            true,
            true,
            VehicleAutoCenterMode::Off,
        ));

        // Native RAGE reset/locked flag (`reset_or_locked != 0`) MUST pass through verbatim
        assert!(!should_suppress_vehicle_auto_center(
            1,
            ActiveInputDevice::Kbm,
            true,
            true,
            false,
            VehicleAutoCenterMode::Off,
        ));
        assert!(!should_suppress_vehicle_auto_center(
            2,
            ActiveInputDevice::Kbm,
            true,
            true,
            false,
            VehicleAutoCenterMode::Off,
        ));

        // Diagnostic A/B switch (`VehicleAutoCenterMode::On`) restores native Xbox auto-center in KBM
        assert!(!should_suppress_vehicle_auto_center(
            0,
            ActiveInputDevice::Kbm,
            true,
            true,
            false,
            VehicleAutoCenterMode::On,
        ));
    }

    #[test]
    fn test_r12_bug18_classify_sequence_steps_all_rage_patterns() {
        // 0x9c275d02 (`INPUT_PHONE_CAMERA` 0xbd38566b): 250ms sustained Hold
        assert_eq!(
            classify_sequence_steps(&[
                RawSeqStep { mode: RAGE_TRIGGER_MODE_JUST_PRESSED, dur_ms: 0, flags_2b: 0 },
                RawSeqStep { mode: RAGE_TRIGGER_MODE_DOWN, dur_ms: 250, flags_2b: 0x06 },
            ]),
            NativeTriggerKind::Hold { hold_ms: 250, sustained: true }
        );
        // 0x3514be4e (`74 INPUT_OPEN_WHEEL_MENU`): 150ms sustained Hold
        assert_eq!(
            classify_sequence_steps(&[
                RawSeqStep { mode: RAGE_TRIGGER_MODE_JUST_PRESSED, dur_ms: 0, flags_2b: 0 },
                RawSeqStep { mode: RAGE_TRIGGER_MODE_DOWN, dur_ms: 150, flags_2b: 0x04 },
            ]),
            NativeTriggerKind::Hold { hold_ms: 150, sustained: true }
        );
        // One-shot Hold (`sustained: false`, e.g. 200ms / 300ms non-sustained)
        assert_eq!(
            classify_sequence_steps(&[
                RawSeqStep { mode: RAGE_TRIGGER_MODE_JUST_PRESSED, dur_ms: 0, flags_2b: 0 },
                RawSeqStep { mode: RAGE_TRIGGER_MODE_DOWN, dur_ms: 200, flags_2b: 0x00 },
            ]),
            NativeTriggerKind::Hold { hold_ms: 200, sustained: false }
        );
        // 1-step Hold (`460 INPUT_QUIT` 1000ms)
        assert_eq!(
            classify_sequence_steps(&[
                RawSeqStep { mode: RAGE_TRIGGER_MODE_DOWN, dur_ms: 1000, flags_2b: 0x00 },
            ]),
            NativeTriggerKind::Hold { hold_ms: 1000, sustained: false }
        );
        // 0xac2fcc52 (`72/73 INPUT_TOGGLE_HOLSTER` 200ms TapRelease)
        assert_eq!(
            classify_sequence_steps(&[
                RawSeqStep { mode: RAGE_TRIGGER_MODE_JUST_PRESSED, dur_ms: 0, flags_2b: 0 },
                RawSeqStep { mode: RAGE_TRIGGER_MODE_JUST_RELEASED, dur_ms: 200, flags_2b: 0x00 },
            ]),
            NativeTriggerKind::TapRelease { max_tap_ms: 200 }
        );
        // Menu auto-repeat (`0x63e25320`, `s0.flags_2b == 0x04`) -> Immediate (0ms latency)
        assert_eq!(
            classify_sequence_steps(&[
                RawSeqStep { mode: RAGE_TRIGGER_MODE_JUST_PRESSED, dur_ms: 0, flags_2b: 0x04 },
                RawSeqStep { mode: RAGE_TRIGGER_MODE_DOWN, dur_ms: 300, flags_2b: 0x04 },
            ]),
            NativeTriggerKind::Immediate
        );
        // 0ms aim sequence (`0x254b1c19`, `s1.dur_ms == 0`) -> Immediate (0ms latency)
        assert_eq!(
            classify_sequence_steps(&[
                RawSeqStep { mode: RAGE_TRIGGER_MODE_JUST_PRESSED, dur_ms: 0, flags_2b: 0 },
                RawSeqStep { mode: RAGE_TRIGGER_MODE_DOWN, dur_ms: 0, flags_2b: 0x04 },
            ]),
            NativeTriggerKind::Immediate
        );
    }

    #[test]
    fn test_r12_bug18_key_gesture_arbiter_phone_up_wheel_tab_and_passthrough() {
        let mut arb = KbmKeyGestureArbiter::default();
        let mut emit = Vec::new();
        let up = InputCond::Key(KEY_UP);
        let phone_cands = [
            GestureCandidate {
                node_key: 56,
                spec: NativeBindingSpec { kind: NativeTriggerKind::Immediate, arbitrate: true },
            },
            GestureCandidate {
                node_key: 58,
                spec: NativeBindingSpec { kind: NativeTriggerKind::Immediate, arbitrate: false },
            },
            GestureCandidate {
                node_key: HASH_ACTION_PHONE_CAMERA,
                spec: NativeBindingSpec {
                    kind: NativeTriggerKind::Hold { hold_ms: 250, sustained: true },
                    arbitrate: true,
                },
            },
        ];

        // 1. Short tap `KEY_UP` (80ms < 250ms): 56 latched while down, fires cleanly on release;
        //    0xbd38566b NEVER fires; non-arbitrated 58 passes through while down.
        let (ev0, _) = arb.eval_key(up, true, 1000, &phone_cands, &mut emit);
        assert_eq!(ev0, GestureEvent::LatchStart);
        assert_eq!(emit, vec![58]);
        let (ev1, _) = arb.eval_key(up, true, 1064, &phone_cands, &mut emit);
        assert_eq!(ev1, GestureEvent::None);
        assert_eq!(emit, vec![58]);
        let (ev2, el2) = arb.eval_key(up, false, 1080, &phone_cands, &mut emit);
        assert_eq!((ev2, el2), (GestureEvent::TapRelease, 80));
        assert_eq!(emit, vec![56]);
        // Subsequent idle tick emits nothing
        let (ev3, _) = arb.eval_key(up, false, 1096, &phone_cands, &mut emit);
        assert_eq!(ev3, GestureEvent::None);
        assert!(emit.is_empty());

        // 2. Long hold `KEY_UP` (800ms >= 250ms): 56 NEVER fires (neither during hold nor release);
        //    0xbd38566b fires at >= 250ms and stays sustained until release.
        arb.eval_key(up, true, 2000, &phone_cands, &mut emit);
        assert!(!emit.contains(&56) && !emit.contains(&HASH_ACTION_PHONE_CAMERA));
        arb.eval_key(up, true, 2240, &phone_cands, &mut emit);
        assert!(!emit.contains(&56) && !emit.contains(&HASH_ACTION_PHONE_CAMERA));
        let (ev_win, el_win) = arb.eval_key(up, true, 2250, &phone_cands, &mut emit);
        assert_eq!((ev_win, el_win), (GestureEvent::HoldWin, 250));
        assert!(emit.contains(&HASH_ACTION_PHONE_CAMERA));
        assert!(!emit.contains(&56));
        // Still sustained at 2600ms even if 56 disabled mid-hold
        let hold_only = [phone_cands[1], phone_cands[2]];
        arb.eval_key(up, true, 2600, &hold_only, &mut emit);
        assert!(emit.contains(&HASH_ACTION_PHONE_CAMERA));
        assert!(!emit.contains(&56));
        // Release at 2800ms must NOT fire 56!
        let (ev_rel, _) = arb.eval_key(up, false, 2800, &phone_cands, &mut emit);
        assert_eq!(ev_rel, GestureEvent::None);
        assert!(emit.is_empty());

        // 3. Mission context where 0xbd38566b is disabled: 56 fires at 0ms latency!
        let phone_only = [phone_cands[0]];
        let (ev_m, _) = arb.eval_key(up, true, 3000, &phone_only, &mut emit);
        assert_eq!(ev_m, GestureEvent::None);
        assert_eq!(emit, vec![56]);

        // 4. `Tab` Wheel (74 Hold 150ms sustained) vs Quick Holster (72 TapRelease 200ms):
        let tab = InputCond::Key(KEY_TAB);
        let tab_cands = [
            GestureCandidate {
                node_key: 74,
                spec: NativeBindingSpec {
                    kind: NativeTriggerKind::Hold { hold_ms: 150, sustained: true },
                    arbitrate: true,
                },
            },
            GestureCandidate {
                node_key: 72,
                spec: NativeBindingSpec {
                    kind: NativeTriggerKind::TapRelease { max_tap_ms: 200 },
                    arbitrate: true,
                },
            },
            GestureCandidate {
                node_key: 75,
                spec: NativeBindingSpec { kind: NativeTriggerKind::Immediate, arbitrate: false },
            },
        ];
        // Short tap Tab (80ms) -> 72 Quick Holster on release, never 74
        arb.eval_key(tab, true, 4000, &tab_cands, &mut emit);
        assert_eq!(emit, vec![75]);
        let (ev_t, _) = arb.eval_key(tab, false, 4080, &tab_cands, &mut emit);
        assert_eq!(ev_t, GestureEvent::TapRelease);
        assert_eq!(emit, vec![72]);
        // Hold Tab (>= 150ms) -> 74 wins, stays sustained even when wheel_open disables 72!
        arb.eval_key(tab, true, 5000, &tab_cands, &mut emit);
        assert_eq!(emit, vec![75]);
        let (ev_w, _) = arb.eval_key(tab, true, 5150, &tab_cands, &mut emit);
        assert_eq!(ev_w, GestureEvent::HoldWin);
        assert!(emit.contains(&74) && !emit.contains(&72));
        // Now wheel_open=true removes 72 (World3D) from candidates while Tab stays held
        let wheel_open_cands = [tab_cands[0], tab_cands[2]];
        arb.eval_key(tab, true, 5300, &wheel_open_cands, &mut emit);
        assert!(emit.contains(&74) && emit.contains(&75));
        arb.eval_key(tab, false, 5600, &tab_cands, &mut emit);
        assert!(emit.is_empty(), "releasing Tab after Weapon Wheel must never trigger 72");

        // 5. Separated PC keys (`LMB` light melee `309/310` with no hold; `R` heavy melee `311`
        //    with no arb=1 competitor): 0ms immediate passthrough!
        let lmb = InputCond::MouseBtn(MOUSE_BTN_LEFT);
        let lmb_cands = [
            GestureCandidate {
                node_key: 309,
                spec: NativeBindingSpec { kind: NativeTriggerKind::Immediate, arbitrate: true },
            },
            GestureCandidate {
                node_key: 310,
                spec: NativeBindingSpec {
                    kind: NativeTriggerKind::TapRelease { max_tap_ms: 300 },
                    arbitrate: true,
                },
            },
        ];
        arb.eval_key(lmb, true, 6000, &lmb_cands, &mut emit);
        assert_eq!(emit, vec![309, 310]);
        let key_r = InputCond::Key(b'R' as u16);
        let r_cands = [GestureCandidate {
            node_key: 311,
            spec: NativeBindingSpec {
                kind: NativeTriggerKind::Hold { hold_ms: 300, sustained: false },
                arbitrate: true,
            },
        }];
        arb.eval_key(key_r, true, 6100, &r_cands, &mut emit);
        assert_eq!(emit, vec![311]);

        // 6. Pure `JustReleased` (mode == 5): suppressed while down, fires strictly on release
        let key_j = InputCond::Key(b'J' as u16);
        let jr_cands = [GestureCandidate {
            node_key: 555,
            spec: NativeBindingSpec { kind: NativeTriggerKind::JustReleased, arbitrate: false },
        }];
        arb.eval_key(key_j, true, 7000, &jr_cands, &mut emit);
        assert!(emit.is_empty());
        let (ev_jr, _) = arb.eval_key(key_j, false, 7050, &jr_cands, &mut emit);
        assert_eq!(ev_jr, GestureEvent::JustReleased);
        assert_eq!(emit, vec![555]);

        // 7. Focus loss clears tracked arbitration cleanly
        arb.eval_key(up, true, 8000, &phone_cands, &mut emit);
        arb.reset();
        let (ev_fl, _) = arb.eval_key(up, false, 8050, &phone_cands, &mut emit);
        assert_eq!(ev_fl, GestureEvent::None);
        assert!(emit.is_empty());
    }

    #[test]
    fn test_r12_bug19_wheel_holster_cover_aim_bindings_icons_and_cover_suppressor() {
        use crate::pc_input_icons_def::{PC_ICON_MOUSE_RMB, PC_ICON_TAB, PC_ICON_UP};
        use crate::pc_kbm_icons::{
            resolve_pc_icon_for_action_hash_val_with_cfg, resolve_pc_icon_for_action_id_with_cfg,
        };

        let mut cfg = KbmConfig::defaults();

        // 1. 72/73/75 moved out of UNNAMED_LB (Q) onto Tab synced with 74; 87 is synced with 86
        //    (`Q` Cover) rather than 52 (`RMB` Aim) per `P.bin` RB/LB cover binding + EXE `0x00494a56`.
        for aid in [72u32, 73, 75] {
            assert_eq!(lookup_unnamed_fallback_cond(aid), None, "action {aid} must be removed from UNNAMED_LB");
            assert_eq!(cfg.lookup_action_cond(aid), Some(InputCond::Key(KEY_TAB)));
            assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, aid), Some(PC_ICON_TAB));
        }
        assert_eq!(cfg.lookup_action_cond(87), Some(InputCond::Key(b'Q' as u16)));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 87), Some(PC_ICON_KEY_A + 16));
        assert_eq!(cfg.lookup_action_cond(52), Some(InputCond::MouseBtn(MOUSE_BTN_RIGHT)));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 52), Some(PC_ICON_MOUSE_RMB));

        // Hash-only icon single-source-of-truth parity:
        assert_eq!(
            resolve_pc_icon_for_action_hash_val_with_cfg(&cfg, HASH_ACTION_PHONE_CAMERA),
            Some(PC_ICON_UP)
        );
        assert_eq!(
            resolve_pc_icon_for_action_hash_val_with_cfg(&cfg, HASH_ACTION_CELLPHONE_ZOOM),
            Some(PC_ICON_UP)
        );
        assert_eq!(
            resolve_pc_icon_for_action_hash_val_with_cfg(&cfg, HASH_ACTION_WHEEL_SIBLING_LB),
            Some(PC_ICON_TAB)
        );

        // 2. Atomic mirroring when rebinding 74 (Wheel), 86 (Cover -> 87), 52 (Aim != 87), 56 (Phone), 129 (Radar):
        let _ = cfg.rebind_action(74, false, InputCond::Key(b'K' as u16));
        for aid in [72u32, 73, 74, 75] {
            assert_eq!(cfg.lookup_action_cond(aid), Some(InputCond::Key(b'K' as u16)));
            assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, aid), Some(PC_ICON_KEY_A + 10));
        }
        assert_eq!(
            resolve_pc_icon_for_action_hash_val_with_cfg(&cfg, HASH_ACTION_WHEEL_SIBLING_LB),
            Some(PC_ICON_KEY_A + 10)
        );
        let _ = cfg.rebind_action(52, false, InputCond::Key(b'O' as u16));
        assert_eq!(cfg.lookup_action_cond(87), Some(InputCond::Key(b'Q' as u16)));
        let _ = cfg.rebind_action(86, false, InputCond::Key(b'V' as u16));
        assert_eq!(cfg.lookup_action_cond(87), Some(InputCond::Key(b'V' as u16)));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 87), Some(PC_ICON_KEY_A + 21));
        let _ = cfg.rebind_action(56, false, InputCond::Key(b'U' as u16));
        assert_eq!(cfg.lookup_action_cond(58), Some(InputCond::Key(b'U' as u16)));
        assert_eq!(
            resolve_pc_icon_for_action_hash_val_with_cfg(&cfg, HASH_ACTION_PHONE_CAMERA),
            Some(PC_ICON_KEY_A + 20)
        );
        let _ = cfg.rebind_action(129, false, InputCond::Key(b'L' as u16));
        assert_eq!(cfg.lookup_action_cond(130), Some(InputCond::Key(b'L' as u16)));

        // 3. `CoverPromptSuppressor` release-required latch:
        let mut sup = CoverPromptSuppressor::default();
        // Free roam with no [Q] prompt -> 86 Cover fires at 0ms
        assert!(!sup.should_suppress(true, false));
        assert!(!sup.should_suppress(false, false));
        // Gun Shop Weapon Locker with [Q] Equip prompt visible -> suppress 86 AND latch!
        assert!(sup.should_suppress(true, true));
        // Prompt ring completes & disappears while Q is still held -> MUST stay suppressed!
        assert!(sup.should_suppress(true, false));
        assert!(sup.should_suppress(true, false));
        // Physical release clears latch; next press in free roam takes cover cleanly!
        assert!(!sup.should_suppress(false, false));
        assert!(!sup.should_suppress(true, false));
        // Focus loss clears latch
        assert!(sup.should_suppress(true, true));
        sup.reset();
        assert!(!sup.should_suppress(true, false));
    }

    #[test]
    fn test_wnd_key_message_decodes_scancodes_e0_syskey_ime_and_repeat() {
        let mut col = KbmCollector::new();
        // 1. Standard WM_KEYDOWN for 'W' (scan 0x11) + auto-repeat does not double-count.
        let lp_w = (0x11usize << 16) as isize;
        let dec = col
            .push_wnd_key_message(WM_KEYDOWN, b'W' as usize, lp_w, 100, None)
            .expect("W down");
        assert_eq!(dec.key, b'W' as u16);
        assert!(dec.pressed);
        assert!(col.kb_held[b'W' as usize]);
        let ev_after_first = col.raw_kb_events;
        let _ = col.push_wnd_key_message(
            WM_KEYDOWN,
            b'W' as usize,
            ((0x11usize << 16) | (1 << 30)) as isize,
            120,
            None,
        );
        assert_eq!(col.raw_kb_events, ev_after_first, "auto-repeat must not spam collector");
        let _ = col.push_wnd_key_message(WM_KEYUP, b'W' as usize, lp_w, 140, None);
        assert!(!col.kb_held[b'W' as usize]);

        // 2. Extended E0 arrow Up (scan 0x48, bit 24 = 1) vs Numpad 8 (bit 24 = 0).
        let lp_up = ((0x48usize << 16) | (1 << 24)) as isize;
        let dec_up = col
            .push_wnd_key_message(WM_KEYDOWN, KEY_UP as usize, lp_up, 200, None)
            .expect("Up down");
        assert_eq!(dec_up.key, KEY_UP);
        assert!(dec_up.is_e0);
        assert!(col.kb_held[KEY_UP as usize]);
        let _ = col.push_wnd_key_message(WM_KEYUP, KEY_UP as usize, lp_up, 220, None);
        assert!(!col.kb_held[KEY_UP as usize]);

        // 3. WM_SYSKEYDOWN / WM_SYSKEYUP for Left Alt (scan 0x38, E0=0) vs Right Alt (E0=1).
        let lp_lalt = (0x38usize << 16) as isize;
        let dec_lalt = col
            .push_wnd_key_message(WM_SYSKEYDOWN, 0x12, lp_lalt, 300, None)
            .expect("LAlt syskeydown");
        assert_eq!(dec_lalt.key, KEY_LALT);
        assert!(col.kb_held[KEY_LALT as usize]);
        let _ = col.push_wnd_key_message(WM_SYSKEYUP, 0x12, lp_lalt, 320, None);
        assert!(!col.kb_held[KEY_LALT as usize]);

        // 4. Chinese IME VK_PROCESSKEY (0xE5) with real hardware scan code 0x11 still maps to 'W';
        //    synthetic VK_PROCESSKEY with scan code 0 is ignored.
        let dec_ime = col
            .push_wnd_key_message(WM_KEYDOWN, 0xE5, lp_w, 400, None)
            .expect("IME W with scan code");
        assert_eq!(dec_ime.key, b'W' as u16);
        assert!(col.kb_held[b'W' as usize]);
        assert!(col.push_wnd_key_message(WM_KEYDOWN, 0xE5, 0, 410, None).is_none());
    }

    #[test]
    fn test_map_mouse_short_click_vs_drag_pan_poi_cancel_and_zoom() {
        let mut mm = MapMouseState::default();
        // Enter map while LMB is NOT held
        mm.sync_active(true, 0);

        // 1. Short LMB click with <= 4 px jitter must NOT drag and MUST emit Waypoint Accept pulse
        mm.on_btn_down(MapMouseBtn::Left, [0.60, 0.40]);
        mm.on_move(2, 2, [0.601, 0.401]);
        assert!(mm.take_cam_inputs().0.is_none());
        mm.on_btn_up(MapMouseBtn::Left, 100_000);
        let p1 = mm.poll_pulses(110_000);
        assert!(p1.accept && !p1.cancel && !p1.poi);
        let p2 = mm.poll_pulses(150_000);
        assert!(p2.accept, "pulse stays high for at least 2 polls / 65ms");
        let p3 = mm.poll_pulses(300_000);
        assert!(!p3.accept, "pulse expires cleanly after max duration");

        // 2. LMB drag >= 5 px emits drag pan step and MUST NOT emit Waypoint on release
        mm.on_btn_down(MapMouseBtn::Left, [0.50, 0.50]);
        mm.on_move(3, 0, [0.502, 0.50]);
        assert!(mm.take_cam_inputs().0.is_none());
        mm.on_move(4, 0, [0.51, 0.50]);
        let (drag, _) = mm.take_cam_inputs();
        let d = drag.expect("drag step emitted once threshold crossed");
        assert_eq!((d.dx_px, d.dy_px), (7, 0));
        assert_eq!(d.prev_norm, [0.50, 0.50]);
        assert_eq!(d.cur_norm, [0.51, 0.50]);
        mm.on_btn_up(MapMouseBtn::Left, 400_000);
        assert!(!mm.poll_pulses(405_000).accept, "drag release must NOT place waypoint");

        // 3. Short MMB click emits POI; RMB press emits Cancel; wheel accumulates cleanly
        mm.on_btn_down(MapMouseBtn::Middle, [0.40, 0.40]);
        mm.on_btn_up(MapMouseBtn::Middle, 500_000);
        assert!(mm.poll_pulses(505_000).poi);
        mm.on_rmb_press(600_000);
        assert!(mm.poll_pulses(605_000).cancel);
        mm.queue_wheel(120);
        mm.queue_wheel(120);
        assert_eq!(mm.take_cam_inputs().1, 240);

        // 4. Button held while opening map is swallowed until released
        mm.sync_active(false, 0);
        mm.sync_active(true, MOUSE_BTN_LEFT | MOUSE_BTN_RIGHT);
        mm.on_rmb_press(700_000);
        assert!(!mm.poll_pulses(705_000).cancel);
        mm.on_btn_up(MapMouseBtn::Right, 710_000);
        mm.on_rmb_press(720_000);
        assert!(mm.poll_pulses(725_000).cancel);
    }

    #[test]
    fn test_map_drag_world_delta_fallback_heading_rotation() {
        let d0 = map_drag_world_delta_fallback(10, 0, 0.0, 1.0);
        assert!((d0[0] + 25.0).abs() < 1e-4 && d0[1].abs() < 1e-4);
        let d90 = map_drag_world_delta_fallback(10, 0, 90.0, 1.0);
        assert!(d90[0].abs() < 1e-3 && (d90[1] - 25.0).abs() < 1e-3);
    }

    #[test]
    fn test_menu_mouse_wheel_stepper_and_rmb_back() {
        let mut st = MenuMouseState::default();
        // Entering menu while RMB was already held (aiming in 3D) must swallow until release
        let o0 = st.step(true, false, false, true, true);
        assert!(!o0.rmb_back);
        let _ = st.step(true, false, false, false, true);
        // Fresh RMB click inside client fires 2-tick back pulse once (no repeat while held)
        assert!(st.step(true, false, false, true, true).rmb_back);
        assert!(st.step(true, false, false, true, true).rmb_back);
        assert!(!st.step(true, false, false, true, true).rmb_back);
        // RMB outside client area (e.g. titlebar) must NOT fire back
        let _ = st.step(true, false, false, false, false);
        assert!(!st.step(true, false, false, true, false).rmb_back);

        // Consecutive wheel-down notches emit Down with a 1-tick release gap between them
        let w1 = st.step(true, false, true, false, true);
        let w2 = st.step(true, false, true, false, true);
        let w3 = st.step(true, false, false, false, true);
        let w4 = st.step(true, false, false, false, true);
        assert_eq!(w1.wheel_dir, Some(MenuWheelDir::Down));
        assert_eq!(w2.wheel_dir, None, "1-tick gap resets RAGE edge detector");
        assert_eq!(w3.wheel_dir, Some(MenuWheelDir::Down));
        assert_eq!(w4.wheel_dir, None);

        // Leaving menu clears state cleanly
        let off = st.step(false, true, false, true, true);
        assert_eq!(off, MenuMouseOutputs::default());
    }

    #[test]
    fn test_lalt_vs_ralt_strict_decode_and_zero_ralt_defaults() {
        // 1. Raw Input Set-1 scan code 0x38: non-E0 -> KEY_LALT, E0 -> KEY_RALT
        let l_raw = decode_raw_keyboard(0x38, 0, 0x12).expect("LAlt raw");
        let r_raw = decode_raw_keyboard(0x38, RI_KEY_E0 as u16, 0x12).expect("RAlt raw");
        assert_eq!(l_raw.key, KEY_LALT);
        assert_eq!(r_raw.key, KEY_RALT);
        assert_ne!(l_raw.key, r_raw.key);

        // 2. Win32 WM_SYSKEYDOWN / WM_SYSKEYUP: lParam bit 24 (KF_EXTENDED) separates LAlt vs RAlt
        let mut col = KbmCollector::new();
        col.on_focus_gained();
        let lp_lalt = (0x38isize) << 16;
        let lp_ralt = ((0x38isize) << 16) | (1isize << 24);
        let d_r = col
            .push_wnd_key_message(WM_SYSKEYDOWN, 0x12, lp_ralt, 100, None)
            .expect("RAlt WM_SYSKEYDOWN");
        assert_eq!(d_r.key, KEY_RALT);
        assert!(col.kb_held[KEY_RALT as usize]);
        assert!(!col.kb_held[KEY_LALT as usize], "RAlt must NEVER activate LAlt");

        // AltGr (synthetic LControl + E0 RAlt) must NEVER activate LAlt
        let lp_lctrl = (0x1Disize) << 16;
        let _ = col.push_wnd_key_message(WM_KEYDOWN, 0x11, lp_lctrl, 101, None);
        let _ = col.push_wnd_key_message(WM_SYSKEYDOWN, 0x12, lp_ralt, 102, None);
        assert!(!col.kb_held[KEY_LALT as usize]);
        let _ = col.push_wnd_key_message(WM_SYSKEYUP, 0x12, lp_ralt, 103, None);
        let _ = col.push_wnd_key_message(WM_KEYUP, 0x11, lp_lctrl, 104, None);

        let d_l = col
            .push_wnd_key_message(WM_SYSKEYDOWN, 0x12, lp_lalt, 105, None)
            .expect("LAlt WM_SYSKEYDOWN");
        assert_eq!(d_l.key, KEY_LALT);
        assert!(col.kb_held[KEY_LALT as usize]);
        assert!(!col.kb_held[KEY_RALT as usize]);

        // 3. Default KbmConfig: 40/42 strictly LAlt-only, 41 unbound, ZERO default KEY_RALT anywhere!
        let mut cfg = KbmConfig::defaults();
        assert_eq!(cfg.lookup_action_cond(40), Some(InputCond::Key(KEY_LALT)));
        assert_eq!(cfg.lookup_action_cond(41), Some(InputCond::None));
        assert_eq!(cfg.lookup_action_cond(42), Some(InputCond::Key(KEY_LALT)));
        for b in &cfg.digital {
            assert_ne!(
                b.primary,
                InputCond::Key(KEY_RALT),
                "action {} ({}) must not bind KEY_RALT by default",
                b.action_id,
                b.name
            );
            assert_ne!(
                b.secondary,
                InputCond::Key(KEY_RALT),
                "action {} ({}) secondary must not bind KEY_RALT by default",
                b.action_id,
                b.name
            );
        }
        // Rebinding 40 syncs 42 atomically
        let _ = cfg.rebind_action(40, false, InputCond::Key(b'U' as u16));
        assert_eq!(cfg.lookup_action_cond(42), Some(InputCond::Key(b'U' as u16)));

        // 4. v1 kbm_config.json migration clears old default RALT on 40 & LALT on 41, preserves custom rebinds
        let v1_default = "{\n  \"version\": 1,\n  \"bindings\": {\n    \"40\": [\"LALT\", \"RALT\"],\n    \"41\": [\"LALT\", \"NONE\"]\n  }\n}";
        let mut mig = KbmConfig::defaults();
        crate::pc_kbm_config::parse_config_json(v1_default, &mut mig).expect("parse v1");
        let idx40 = mig.action_index[&40];
        assert_eq!(mig.digital[idx40].primary, InputCond::Key(KEY_LALT));
        assert_eq!(mig.digital[idx40].secondary, InputCond::None);
        assert_eq!(mig.lookup_action_cond(41), Some(InputCond::None));
        assert_eq!(mig.lookup_action_cond(42), Some(InputCond::Key(KEY_LALT)));

        let v1_custom = "{\n  \"version\": 1,\n  \"bindings\": {\n    \"40\": [\"G\", \"NONE\"]\n  }\n}";
        let mut cust = KbmConfig::defaults();
        crate::pc_kbm_config::parse_config_json(v1_custom, &mut cust).expect("parse v1 custom");
        assert_eq!(cust.lookup_action_cond(40), Some(InputCond::Key(b'G' as u16)));
        assert_eq!(cust.lookup_action_cond(42), Some(InputCond::Key(b'G' as u16)));
    }

    #[test]
    fn test_partner_menu_lalt_mouse_select_confirm_and_cancel() {
        let mut ctrl = PartnerMenuController::default();
        let base_inp = PartnerMenuInputs {
            partner_menu_active: true,
            en_41: true,
            en_42: true,
            en_706: true,
            current_protagonist: Some(ProtagonistSlot::Jason),
            ..Default::default()
        };

        // 1. Hold LAlt with small jitter below deadzone -> release MUST NOT switch
        let o0 = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: 12, ..base_inp });
        assert!(o0.emit_show_42 && o0.capture_mouse_select);
        assert_eq!(o0.selected_protagonist, None);
        assert!(!o0.armed_to_switch);
        let rel0 = ctrl.step(PartnerMenuInputs { trigger_held: false, ..base_inp });
        assert_eq!(rel0.emit_switch_pulse, None);
        assert!(!rel0.emit_show_42);

        // 2. Hold LAlt (Jason) -> swipe right >= deadzone (Lucia) -> release pulses 41 while holding 42
        let _ = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: 20, ..base_inp });
        let o_sel = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: 30, ..base_inp });
        assert_eq!(o_sel.selected_protagonist, Some(ProtagonistSlot::Lucia));
        assert!(o_sel.armed_to_switch);
        let p1 = ctrl.step(PartnerMenuInputs { trigger_held: false, ..base_inp });
        assert!(p1.emit_show_42);
        assert_eq!(p1.emit_switch_pulse, Some(SwitchConfirmTarget::Switch41));
        let p2 = ctrl.step(PartnerMenuInputs { trigger_held: false, ..base_inp });
        assert!(p2.emit_show_42);
        assert_eq!(p2.emit_switch_pulse, Some(SwitchConfirmTarget::Switch41));
        let p3 = ctrl.step(PartnerMenuInputs { trigger_held: false, ..base_inp });
        assert!(p3.emit_show_42, "42 stays held 1 tick after 41 release for JustReleased scripts");
        assert_eq!(p3.emit_switch_pulse, None);
        let p4 = ctrl.step(PartnerMenuInputs { trigger_held: false, ..base_inp });
        assert!(!p4.emit_show_42 && p4.emit_switch_pulse.is_none());

        // 3. Hold LAlt (Lucia) -> swipe left (Jason) -> release confirms switch
        let lucia_inp = PartnerMenuInputs {
            current_protagonist: Some(ProtagonistSlot::Lucia),
            ..base_inp
        };
        let _ = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: -50, ..lucia_inp });
        let rel_l = ctrl.step(PartnerMenuInputs { trigger_held: false, ..lucia_inp });
        assert_eq!(rel_l.emit_switch_pulse, Some(SwitchConfirmTarget::Switch41));
        // Drain confirm ticks
        let _ = ctrl.step(PartnerMenuInputs { trigger_held: false, ..lucia_inp });
        let _ = ctrl.step(PartnerMenuInputs { trigger_held: false, ..lucia_inp });

        // 4. Swipe toward self (Jason -> left) does NOT arm switch
        let o_self = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: -60, ..base_inp });
        assert_eq!(o_self.selected_protagonist, Some(ProtagonistSlot::Jason));
        assert!(!o_self.armed_to_switch);
        let rel_self = ctrl.step(PartnerMenuInputs { trigger_held: false, ..base_inp });
        assert_eq!(rel_self.emit_switch_pulse, None);

        // 5. Swipe right to Lucia (+96 clamped) then slide back left (-96) -> cancels cleanly!
        let _ = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: 400, ..base_inp });
        let o_back = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: -100, ..base_inp });
        assert_eq!(o_back.selected_protagonist, None);
        assert!(!o_back.armed_to_switch);
        let rel_back = ctrl.step(PartnerMenuInputs { trigger_held: false, ..base_inp });
        assert_eq!(rel_back.emit_switch_pulse, None);

        // 6. Pressing any Partner Menu action key (E/Q/R/F/LMB) cancels pending switch on release!
        let _ = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: 60, ..base_inp });
        let o_cmd = ctrl.step(PartnerMenuInputs {
            trigger_held: true,
            key_e: true,
            ..base_inp
        });
        assert!(o_cmd.emit_701_e);
        assert_eq!(o_cmd.selected_protagonist, None);
        assert!(!o_cmd.armed_to_switch);
        let rel_cmd = ctrl.step(PartnerMenuInputs { trigger_held: false, ..base_inp });
        assert_eq!(rel_cmd.emit_switch_pulse, None, "action_used must cancel switch on release");

        // 7. Alt+Tab / Alt+Enter cancel key cancels pending switch
        let _ = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: 60, ..base_inp });
        let _ = ctrl.step(PartnerMenuInputs {
            trigger_held: true,
            cancel_key_down: true,
            ..base_inp
        });
        let rel_tab = ctrl.step(PartnerMenuInputs { trigger_held: false, ..base_inp });
        assert_eq!(rel_tab.emit_switch_pulse, None);
    }

    #[test]
    fn test_partner_menu_kbm1_m1_overlay_abort_release_protagonist_cache_and_reset() {
        let mut ctrl = PartnerMenuController::default();
        let base_inp = PartnerMenuInputs {
            partner_menu_active: true,
            en_41: true,
            en_42: true,
            current_protagonist: Some(ProtagonistSlot::Jason),
            ..Default::default()
        };

        // 1a. Holding Left Alt + swiping toward partner (Lucia), then Map/Phone opens (`context_aborted=true`):
        //     must abort cleanly with ZERO switch pulse (must NOT treat overlay abort as release confirm!),
        //     while preserving `release_latch` for still-held partner action keys (`F`).
        let o_arm = ctrl.step(PartnerMenuInputs {
            trigger_held: true,
            mouse_dx: 70,
            key_f: true,
            ..base_inp
        });
        assert_ne!(o_arm.suppress_world_key_mask & PM_KEY_F, 0);
        // Also test clean arming (without key_f) interrupted by overlay:
        ctrl.reset();
        let o_arm2 = ctrl.step(PartnerMenuInputs {
            trigger_held: true,
            mouse_dx: 70,
            ..base_inp
        });
        assert!(o_arm2.armed_to_switch);
        let o_abort_partner = ctrl.step(PartnerMenuInputs {
            trigger_held: false,
            context_aborted: true,
            partner_menu_active: false,
            en_41: false,
            en_42: false,
            current_protagonist: None,
            ..Default::default()
        });
        assert_eq!(o_abort_partner.emit_switch_pulse, None);
        assert!(!o_abort_partner.emit_show_42);
        // Subsequent frame after overlay closes must also emit ZERO residual pulse
        let o_after = ctrl.step(PartnerMenuInputs { trigger_held: false, ..base_inp });
        assert_eq!(o_after.emit_switch_pulse, None);
        assert!(!o_after.emit_show_42);

        // 1b. Holding Left Alt + swiping toward SELF (Jason), then overlay opens + F still held:
        //     ZERO switch pulse AND `PM_KEY_F` release_latch preserved until F lifts.
        let _ = ctrl.step(PartnerMenuInputs {
            trigger_held: true,
            mouse_dx: -70,
            ..base_inp
        });
        let _ = ctrl.step(PartnerMenuInputs {
            trigger_held: true,
            key_f: true,
            ..base_inp
        });
        let o_abort_self = ctrl.step(PartnerMenuInputs {
            trigger_held: false,
            context_aborted: true,
            partner_menu_active: false,
            key_f: true,
            ..Default::default()
        });
        assert_eq!(o_abort_self.emit_switch_pulse, None);
        assert!(!o_abort_self.emit_show_42);
        assert_ne!(
            o_abort_self.suppress_world_key_mask & PM_KEY_F,
            0,
            "release_latch must survive context_aborted while F stays held"
        );
        let o_lift_f = ctrl.step(PartnerMenuInputs::default());
        assert_eq!(o_lift_f.suppress_world_key_mask, 0);

        // 2a. Release boundary frame with `current_protagonist = None`: cached `last_protagonist`
        //     (`Jason`) prevents self-selection from flipping to `is_other = true`!
        let o_self = ctrl.step(PartnerMenuInputs {
            trigger_held: true,
            mouse_dx: -70,
            ..base_inp
        });
        assert_eq!(o_self.selected_protagonist, Some(ProtagonistSlot::Jason));
        assert!(!o_self.armed_to_switch);
        let o_rel_none_cur = ctrl.step(PartnerMenuInputs {
            trigger_held: false,
            current_protagonist: None,
            ..base_inp
        });
        assert_eq!(
            o_rel_none_cur.emit_switch_pulse, None,
            "cached last_protagonist must prevent self-switch when release frame has cur=None"
        );
        assert!(!o_rel_none_cur.emit_show_42);

        // 2b. Release boundary frame where `en_42` closed simultaneously: must NOT emit pulse even if armed!
        let o_arm3 = ctrl.step(PartnerMenuInputs {
            trigger_held: true,
            mouse_dx: 70,
            ..base_inp
        });
        assert!(o_arm3.armed_to_switch);
        let o_rel_en42_off = ctrl.step(PartnerMenuInputs {
            trigger_held: false,
            en_42: false,
            ..base_inp
        });
        assert_eq!(o_rel_en42_off.emit_switch_pulse, None);
        assert!(!o_rel_en42_off.emit_show_42);

        // 3. `reset()` (as called on `sys_ui || capture_guard`) leaves ZERO residual switch pulse!
        let o_arm4 = ctrl.step(PartnerMenuInputs {
            trigger_held: true,
            mouse_dx: 70,
            ..base_inp
        });
        assert!(o_arm4.armed_to_switch);
        ctrl.reset();
        let o_post_reset = ctrl.step(PartnerMenuInputs {
            trigger_held: false,
            ..base_inp
        });
        assert_eq!(o_post_reset.emit_switch_pulse, None);
        assert!(!o_post_reset.emit_show_42);
    }

    #[test]
    fn test_r16_partner_menu_portrait_highlight_four_states_and_reset() {
        let mut ctrl = PartnerMenuController::default();
        let base_inp = PartnerMenuInputs {
            partner_menu_active: true,
            en_41: true,
            en_42: true,
            en_706: true,
            current_protagonist: Some(ProtagonistSlot::Jason),
            ..Default::default()
        };

        // Idle & small deadzone jitter -> Inactive (never disturbs vanilla DataBinding)
        let o_idle = ctrl.step(PartnerMenuInputs { trigger_held: false, ..base_inp });
        assert_eq!(o_idle.portrait_highlight, PortraitHighlightCmd::Inactive);
        let o_dz = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: 10, ..base_inp });
        assert_eq!(o_dz.portrait_highlight, PortraitHighlightCmd::Inactive);

        // 1. 选中杰森 (swipe Left) -> HighlightJason
        let o_jason = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: -60, ..base_inp });
        assert_eq!(o_jason.selected_protagonist, Some(ProtagonistSlot::Jason));
        assert_eq!(o_jason.portrait_highlight, PortraitHighlightCmd::HighlightJason);

        // 2. 选中露西娅 (swipe Right) -> HighlightLucia
        let o_lucia = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: 120, ..base_inp });
        assert_eq!(o_lucia.selected_protagonist, Some(ProtagonistSlot::Lucia));
        assert_eq!(o_lucia.portrait_highlight, PortraitHighlightCmd::HighlightLucia);

        // 3. 回滑取消 (slide back across center) -> one-shot Clear, then Inactive
        let o_cancel = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: -100, ..base_inp });
        assert_eq!(o_cancel.selected_protagonist, None);
        assert_eq!(o_cancel.portrait_highlight, PortraitHighlightCmd::Clear);
        let o_cancel_hold = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: 0, ..base_inp });
        assert_eq!(o_cancel_hold.portrait_highlight, PortraitHighlightCmd::Inactive);
        let o_rel_after_cancel = ctrl.step(PartnerMenuInputs { trigger_held: false, ..base_inp });
        assert_eq!(o_rel_after_cancel.portrait_highlight, PortraitHighlightCmd::Inactive);

        // 4. 叠层打断 (Map/Phone/Pause overlay while Lucia highlighted) -> one-shot Clear, then Inactive
        let o_lucia2 = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: 80, ..base_inp });
        assert_eq!(o_lucia2.portrait_highlight, PortraitHighlightCmd::HighlightLucia);
        let o_abort = ctrl.step(PartnerMenuInputs {
            trigger_held: false,
            context_aborted: true,
            partner_menu_active: false,
            en_41: false,
            en_42: false,
            current_protagonist: None,
            ..Default::default()
        });
        assert_eq!(o_abort.portrait_highlight, PortraitHighlightCmd::Clear);
        assert_eq!(o_abort.emit_switch_pulse, None);
        let o_post_abort = ctrl.step(PartnerMenuInputs { trigger_held: false, ..base_inp });
        assert_eq!(o_post_abort.portrait_highlight, PortraitHighlightCmd::Inactive);

        // 5a. Native r366 bound path (`char_switch_highlight_bound = true`):
        //     Swipe Right Lucia -> release Left Alt -> commits HighlightLucia & releases 42
        //     immediately with ZERO `41` pulse (so r366 `0x08eee6` never inverts highlight back!)
        //     and hands cleanup to r366 `0x30fb27` -> `0x258150`; subsequent ticks are Inactive.
        let bound_inp = PartnerMenuInputs {
            char_switch_highlight_bound: true,
            ..base_inp
        };
        let o_arm_b = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: 80, ..bound_inp });
        assert_eq!(o_arm_b.portrait_highlight, PortraitHighlightCmd::HighlightLucia);
        assert!(o_arm_b.armed_to_switch);
        let rel_b = ctrl.step(PartnerMenuInputs { trigger_held: false, ..bound_inp });
        assert!(rel_b.confirm_via_highlight_release);
        assert!(!rel_b.emit_show_42, "42 must release immediately for r366 0x30fb27");
        assert_eq!(rel_b.emit_switch_pulse, None, "must NOT pulse 41 when highlight is bound");
        assert_eq!(
            rel_b.portrait_highlight,
            PortraitHighlightCmd::HighlightLucia,
            "target highlight must remain set across 42 release edge"
        );
        let post_b = ctrl.step(PartnerMenuInputs { trigger_held: false, ..bound_inp });
        assert_eq!(post_b.portrait_highlight, PortraitHighlightCmd::Inactive);
        assert!(!post_b.confirm_via_highlight_release);
        assert!(!post_b.emit_show_42);

        // 5b. Unbound fallback path (`char_switch_highlight_bound = false`, e.g. pre-bind or non-r366):
        //     swipe Right Lucia -> release Left Alt -> 3-tick confirm pulse -> Clear -> Inactive.
        let o_arm = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: 80, ..base_inp });
        assert_eq!(o_arm.portrait_highlight, PortraitHighlightCmd::HighlightLucia);
        assert!(o_arm.armed_to_switch);
        let p1 = ctrl.step(PartnerMenuInputs { trigger_held: false, ..base_inp });
        assert!(!p1.confirm_via_highlight_release);
        assert_eq!(p1.emit_switch_pulse, Some(SwitchConfirmTarget::Switch41));
        assert_eq!(p1.portrait_highlight, PortraitHighlightCmd::HighlightLucia);
        let p2 = ctrl.step(PartnerMenuInputs { trigger_held: false, ..base_inp });
        assert_eq!(p2.emit_switch_pulse, Some(SwitchConfirmTarget::Switch41));
        assert_eq!(p2.portrait_highlight, PortraitHighlightCmd::HighlightLucia);
        let p3 = ctrl.step(PartnerMenuInputs { trigger_held: false, ..base_inp });
        assert_eq!(p3.emit_switch_pulse, None);
        assert_eq!(
            p3.portrait_highlight,
            PortraitHighlightCmd::Clear,
            "final switch confirm tick must reset _jasonHighlighted/_luciaHighlighted cleanly"
        );
        let p4 = ctrl.step(PartnerMenuInputs { trigger_held: false, ..base_inp });
        assert_eq!(p4.portrait_highlight, PortraitHighlightCmd::Inactive);

        // 5c. Scene 6 Emergency703 STILL pulses 703 even when char_switch_highlight_bound = true!
        let emerg_bound = PartnerMenuInputs {
            char_switch_highlight_bound: true,
            en_41: false,
            emergency_switch_703: true,
            ..base_inp
        };
        let _ = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: 80, ..emerg_bound });
        let e1 = ctrl.step(PartnerMenuInputs { trigger_held: false, ..emerg_bound });
        assert!(!e1.confirm_via_highlight_release);
        assert!(e1.emit_show_42);
        assert_eq!(e1.emit_switch_pulse, Some(SwitchConfirmTarget::Emergency703));
        let _ = ctrl.step(PartnerMenuInputs { trigger_held: false, ..emerg_bound });
        let e3 = ctrl.step(PartnerMenuInputs { trigger_held: false, ..emerg_bound });
        assert_eq!(e3.portrait_highlight, PortraitHighlightCmd::Clear);

        // 6. Focus-loss/sys_ui hard reset reports active override so caller queues Clear
        let _ = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: -80, ..base_inp });
        assert!(ctrl.reset(), "reset() must report active highlight override");
        assert!(!ctrl.reset(), "second reset() must report no active override");
    }

    #[test]
    fn test_partner_menu_contexts_306_8_vs_314_and_scene6_emergency_switch() {
        let mut ctrl = PartnerMenuController::default();

        // 1. ctx[306] / ctx[8] (en_41 && en_42 && !en_802): mouse switch works!
        let ctx306 = PartnerMenuInputs {
            partner_menu_active: false,
            en_41: true,
            en_42: true,
            current_protagonist: Some(ProtagonistSlot::Jason),
            ..Default::default()
        };
        let o1 = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: 60, ..ctx306 });
        assert!(o1.capture_mouse_select && o1.armed_to_switch);
        let rel1 = ctrl.step(PartnerMenuInputs { trigger_held: false, ..ctx306 });
        assert_eq!(rel1.emit_switch_pulse, Some(SwitchConfirmTarget::Switch41));
        ctrl.reset();

        // 2. Minigame ctx[314] (en_41 && !en_42): strictly EXCLUDED!
        let ctx314 = PartnerMenuInputs {
            partner_menu_active: false,
            en_41: true,
            en_42: false,
            current_protagonist: Some(ProtagonistSlot::Jason),
            ..Default::default()
        };
        let o314 = ctrl.step(PartnerMenuInputs { trigger_held: true, mouse_dx: 80, ..ctx314 });
        assert!(!o314.capture_mouse_select && !o314.emit_show_42 && !o314.armed_to_switch);
        let rel314 = ctrl.step(PartnerMenuInputs { trigger_held: false, ..ctx314 });
        assert_eq!(rel314.emit_switch_pulse, None);

        // 3. Scene 6 Emergency Switch (703): Q is suppressed, mouse select + release pulses Emergency703!
        assert!(!detect_emergency_switch_703(true, true, true, true, false));
        assert!(detect_emergency_switch_703(false, true, true, false, false));
        assert!(detect_emergency_switch_703(
            true,
            true,
            true,
            false,
            is_switch_prompt_label("切换到露西娅")
        ));
        assert!(!is_switch_prompt_label("在车里等候"));
        assert!(is_switch_prompt_label("Switch to Lucia"));

        let scene6 = PartnerMenuInputs {
            partner_menu_active: true,
            en_41: false,
            en_42: true,
            emergency_switch_703: true,
            current_protagonist: Some(ProtagonistSlot::Jason),
            ..Default::default()
        };
        let o_q = ctrl.step(PartnerMenuInputs {
            trigger_held: true,
            key_q: true,
            mouse_dx: 60,
            ..scene6
        });
        assert!(!o_q.emit_703_q, "Q must NOT trigger emergency switch in Scene 6");
        assert!(o_q.armed_to_switch, "suppressed Q in Scene 6 must NOT cancel mouse switch");
        let rel_s6 = ctrl.step(PartnerMenuInputs { trigger_held: false, ..scene6 });
        assert_eq!(rel_s6.emit_switch_pulse, Some(SwitchConfirmTarget::Emergency703));
    }

    #[test]
    fn test_partner_menu_scoped_remap_suppression_latch_and_icons() {
        // 1. Scoped ctx[480] remap: E->701, Q->703, R->702+802, F->704, LMB->705
        let mut ctrl = PartnerMenuController::default();
        let active = PartnerMenuInputs {
            trigger_held: true,
            partner_menu_active: true,
            en_41: true,
            en_42: true,
            key_e: true,
            key_q: true,
            key_r: true,
            key_f: true,
            mouse_lmb: true,
            ..Default::default()
        };
        let o = ctrl.step(active);
        assert!(o.emit_701_e && o.emit_703_q && o.emit_702_802_r && o.emit_704_f && o.emit_705_lmb);
        assert_eq!(o.suppress_world_key_mask, PM_KEY_ALL);

        // 2. Full conflict suppression table verified for every overlapping action ID
        assert_eq!(protagonist_from_player_model_hash(HASH_PLAYER_JASON), Some(ProtagonistSlot::Jason));
        assert_eq!(protagonist_from_player_model_hash(HASH_PLAYER_LUCIA), Some(ProtagonistSlot::Lucia));
        assert_eq!(protagonist_from_partner_model_hash(HASH_PLAYER_LUCIA), Some(ProtagonistSlot::Jason));
        assert_eq!(protagonist_from_partner_model_hash(HASH_PLAYER_JASON), Some(ProtagonistSlot::Lucia));
        for &aid in &[
            50u32, 150, 169, 211, 537, 701, 830, 831, // F (incl. 211 Smash Window & Always-gated 830/831!)
            706, 77, 101, 147, 153, 533, 535, 542, 108, 177, 261, 236, 344, 754, 757, 809, 401,
            408, 434, 454, // E (incl. 706!)
            86, 87, 148, 532, 541, 547, 208, 235, 343, 705, 733, 753, 755, 400, 433, 453, // Q
            89, 164, 149, 311, 324, 836, 765, 667, 703, 729, 732, 749, 755, 413, // R
            51, 53, 152, 708, 308, 309, 310, 312, 313, 317, 321, 322, 323, 163, 187, 296, 282,
            230, 232, 348, 750, 517, 565, // LMB
        ] {
            assert!(
                is_suppressed_in_partner_menu(aid, PM_KEY_ALL),
                "action {aid} must be suppressed inside ctx[480]"
            );
        }
        // Locomotion / driving WASD & aim RMB stay active!
        for &aid in &[67u32, 68, 69, 70, 48, 49, 52, 165, 166, 158, 159, 394] {
            assert!(
                !is_suppressed_in_partner_menu(aid, PM_KEY_ALL),
                "action {aid} must remain unblocked inside ctx[480]"
            );
        }
        for tag in &["UNNAMED_RB", "UNNAMED_LB", "UNNAMED_X", "UNNAMED_Y", "UNNAMED_RT"] {
            assert!(is_unnamed_group_suppressed_in_partner_menu(tag, PM_KEY_ALL));
        }

        // 3. Post-exit release latch: closing ctx[480] while F stays held keeps 50/169 suppressed until F lifts
        let post = ctrl.step(PartnerMenuInputs {
            partner_menu_active: false,
            key_f: true,
            ..Default::default()
        });
        assert_ne!(post.suppress_world_key_mask & PM_KEY_F, 0);
        assert!(is_suppressed_in_partner_menu(50, post.suppress_world_key_mask));
        assert!(is_suppressed_in_partner_menu(169, post.suppress_world_key_mask));
        assert_eq!(post.suppress_world_key_mask & PM_KEY_E, 0);
        let lifted = ctrl.step(PartnerMenuInputs::default());
        assert_eq!(lifted.suppress_world_key_mask, 0);

        // 4. Distinct LAlt / RAlt icons + context-aware Partner Menu icons (incl. Hand Over sub-menu E/R/Q)
        use crate::pc_input_icons_def::{
            PC_ICON_KEY_A, PC_ICON_LALT, PC_ICON_MOUSE_LMB, PC_ICON_MOUSE_MOVE, PC_ICON_RALT,
            pc_icon_by_id, pc_icon_id_for_key,
        };
        use crate::pc_kbm_icons::{
            PC_ICON_KEY_R, resolve_pc_icon_for_action_id_with_cfg_and_ctx,
        };

        assert_ne!(PC_ICON_LALT, PC_ICON_RALT);
        assert_eq!(pc_icon_id_for_key(KEY_LALT), PC_ICON_LALT);
        assert_eq!(pc_icon_id_for_key(KEY_RALT), PC_ICON_RALT);
        assert_eq!(pc_icon_by_id(PC_ICON_LALT).unwrap().sym, "Key_LAlt");
        assert_eq!(pc_icon_by_id(PC_ICON_LALT).unwrap().label, "LALT");
        assert_eq!(pc_icon_by_id(PC_ICON_RALT).unwrap().sym, "Key_RAlt");
        assert_eq!(pc_icon_by_id(PC_ICON_RALT).unwrap().label, "RALT");

        let mut cfg = KbmConfig::defaults();
        // Outside ctx[480]: global 701..706 unchanged; 40/42 -> LALT; 41 -> MouseMove; 802 -> R
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg_and_ctx(&cfg, 40, false, false), Some(PC_ICON_LALT));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg_and_ctx(&cfg, 42, false, false), Some(PC_ICON_LALT));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg_and_ctx(&cfg, 41, false, false), Some(PC_ICON_MOUSE_MOVE));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg_and_ctx(&cfg, 802, false, false), Some(PC_ICON_KEY_R));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg_and_ctx(&cfg, 701, false, false), Some(PC_ICON_KEY_A + 5)); // F
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg_and_ctx(&cfg, 703, false, false), Some(PC_ICON_KEY_R));     // R
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg_and_ctx(&cfg, 705, false, false), Some(PC_ICON_KEY_A + 16)); // Q
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg_and_ctx(&cfg, 706, false, false), Some(PC_ICON_KEY_A + 4)); // E

        // Inside ctx[480] (main Partner Menu & Hand Over sub-menu E/R/Q)
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg_and_ctx(&cfg, 701, true, false), Some(PC_ICON_KEY_A + 4));  // E
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg_and_ctx(&cfg, 703, true, false), Some(PC_ICON_KEY_A + 16)); // Q
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg_and_ctx(&cfg, 702, true, false), Some(PC_ICON_KEY_R));      // R
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg_and_ctx(&cfg, 802, true, false), Some(PC_ICON_KEY_R));      // R
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg_and_ctx(&cfg, 704, true, false), Some(PC_ICON_KEY_A + 5));  // F
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg_and_ctx(&cfg, 705, true, false), Some(PC_ICON_MOUSE_LMB));  // LMB
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg_and_ctx(&cfg, 706, true, false), Some(PC_ICON_MOUSE_MOVE)); // Mouse
        // Scene 6 emergency switch: 703 resolves to MouseMove icon
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg_and_ctx(&cfg, 703, true, true), Some(PC_ICON_MOUSE_MOVE));

        // Manually rebinding 40 to RAlt resolves 40/42 to distinct PC_ICON_RALT!
        let _ = cfg.rebind_action(40, false, InputCond::Key(KEY_RALT));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg_and_ctx(&cfg, 40, false, false), Some(PC_ICON_RALT));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg_and_ctx(&cfg, 42, false, false), Some(PC_ICON_RALT));
    }

    #[test]
    fn test_r15_bug29_veh_nitrous_quick_ability_unified_on_e_with_horn() {
        use crate::pc_input_icons_def::PC_ICON_SHIFT;
        use crate::pc_kbm_config::action_zh_label;
        use crate::pc_kbm_icons::resolve_pc_icon_for_action_id_with_cfg;

        let mut cfg = KbmConfig::defaults();
        let icon_e = PC_ICON_KEY_A + 4;
        let icon_g = PC_ICON_KEY_A + 6;
        // 1. All Xbox L3 vehicle horn / quick-ability / nitrous actions (`177, 200..=203, 261`)
        //    unify on `E` and display `[E]` (never `[G]` or `[Ctrl]`).
        assert_eq!(action_zh_label(177, ""), "喇叭 / 警笛 / 氮气加速");
        for aid in [177u32, 200, 201, 202, 203, 261] {
            assert_eq!(
                cfg.lookup_action_cond(aid),
                Some(InputCond::Key(b'E' as u16)),
                "L3 vehicle action {aid} must default to E"
            );
            assert_eq!(
                resolve_pc_icon_for_action_id_with_cfg(&cfg, aid),
                Some(icon_e),
                "L3 vehicle action {aid} icon must be [E]"
            );
            assert_ne!(resolve_pc_icon_for_action_id_with_cfg(&cfg, aid), Some(icon_g));
        }
        // 297 (`INPUT_VEH_CAR_BOOST`, Xbox B) stays on LShift/RShift untouched.
        assert_eq!(cfg.lookup_action_cond(297), Some(InputCond::Key(KEY_LSHIFT)));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 297), Some(PC_ICON_SHIFT));

        // 2. Rebinding 177 -> T mirrors atomically across 200..=203 & 261 and updates icons to [T].
        let _ = cfg.rebind_action(177, false, InputCond::Key(b'T' as u16));
        let icon_t = PC_ICON_KEY_A + (b'T' - b'A') as u32;
        for aid in [177u32, 200, 201, 202, 203, 261] {
            assert_eq!(cfg.lookup_action_cond(aid), Some(InputCond::Key(b'T' as u16)));
            assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, aid), Some(icon_t));
        }

        // 3. Gesture arbiter: 177 (Immediate, arb=true) + 200..203 (arb=false) pass through at 0 ms!
        let mut arb = KbmKeyGestureArbiter::default();
        let cands = [
            GestureCandidate {
                node_key: 177,
                spec: NativeBindingSpec {
                    kind: NativeTriggerKind::Immediate,
                    arbitrate: true,
                },
            },
            GestureCandidate {
                node_key: 200,
                spec: NativeBindingSpec {
                    kind: NativeTriggerKind::TapRelease { max_tap_ms: 200 },
                    arbitrate: false,
                },
            },
            GestureCandidate {
                node_key: 201,
                spec: NativeBindingSpec {
                    kind: NativeTriggerKind::Immediate,
                    arbitrate: false,
                },
            },
            GestureCandidate {
                node_key: 202,
                spec: NativeBindingSpec {
                    kind: NativeTriggerKind::Hold {
                        hold_ms: 300,
                        sustained: false,
                    },
                    arbitrate: false,
                },
            },
        ];
        let mut out = Vec::new();
        let (ev, _) = arb.eval_key(InputCond::Key(b'E' as u16), true, 1000, &cands, &mut out);
        assert_eq!(ev, GestureEvent::None);
        assert_eq!(out, vec![177, 200, 201, 202]);
    }

    #[test]
    fn test_r15_bug27_scissor_lift_154_to_157_and_188_work_outside_cvehicle() {
        use crate::pc_input_icons_def::{PC_ICON_CTRL, PC_ICON_SHIFT};
        use crate::pc_kbm_icons::resolve_pc_icon_for_action_id_with_cfg;

        let cfg = KbmConfig::defaults();
        // 1. Scissor lift (`ctx[361]`) runs with `in_vehicle == false`: 154/155/156/157/188 MUST
        //    use `ContextGate::World3D` so Shift (raise) / Ctrl (lower) / A-D pass cleanly!
        for aid in [156u32, 157] {
            assert_eq!(cfg.digital[cfg.action_index[&aid]].gate, ContextGate::World3D);
        }
        for aid in [154u32, 155, 188] {
            let ax = cfg.axes.iter().find(|a| a.action_id == aid).unwrap();
            assert_eq!(ax.gate, ContextGate::World3D);
        }

        let ctx_lift = EvalCtx {
            in_vehicle: false,
            ..EvalCtx::default()
        };
        let mut snap = ActionInputSnapshot::default();
        let ax155 = cfg.axes.iter().find(|a| a.action_id == 155).unwrap();
        let ax154 = cfg.axes.iter().find(|a| a.action_id == 154).unwrap();
        let b156 = &cfg.digital[cfg.action_index[&156]];
        let b157 = &cfg.digital[cfg.action_index[&157]];

        // Hold LShift -> raise (`155 == -1.0`, `156 == 1.0`, `157 == 0.0`)
        snap.keys[KEY_LSHIFT as usize] = true;
        assert_eq!(eval_live_axis(ax155, &snap, &ctx_lift).0, -1.0);
        assert_eq!(eval_live_digital(b156, &snap, &ctx_lift).0, 1.0);
        assert_eq!(eval_live_digital(b157, &snap, &ctx_lift).0, 0.0);

        // Hold LCtrl -> lower (`155 == +1.0`, `156 == 0.0`, `157 == 1.0`)
        snap.keys[KEY_LSHIFT as usize] = false;
        snap.keys[KEY_LCTRL as usize] = true;
        assert_eq!(eval_live_axis(ax155, &snap, &ctx_lift).0, 1.0);
        assert_eq!(eval_live_digital(b156, &snap, &ctx_lift).0, 0.0);
        assert_eq!(eval_live_digital(b157, &snap, &ctx_lift).0, 1.0);

        // A/D horizontal axis `154` works outside CVehicle too
        snap.keys[KEY_LCTRL as usize] = false;
        snap.keys[b'D' as usize] = true;
        assert_eq!(eval_live_axis(ax154, &snap, &ctx_lift).0, 1.0);

        // Pause / Map / Wheel still block `155/156/157`
        let ctx_pause = EvalCtx {
            pause_open: true,
            ..ctx_lift
        };
        snap.keys[KEY_LSHIFT as usize] = true;
        assert_eq!(eval_live_axis(ax155, &snap, &ctx_pause).0, 0.0);
        assert_eq!(eval_live_digital(b156, &snap, &ctx_pause).0, 0.0);

        // Prompt icons remain 100% consistent with live keys
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 155), Some(PC_ICON_SHIFT));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 156), Some(PC_ICON_SHIFT));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 157), Some(PC_ICON_CTRL));
        assert_eq!(resolve_pc_icon_for_token("~INPUTGROUP_VEH_MOVE_UD~"), Some(PC_ICON_SHIFT));
    }

    #[test]
    fn test_r15_bug24_armed_pindown_world3d_unarmed_allows_when_51_disabled() {
        let cfg = KbmConfig::defaults();
        let mut snap = ActionInputSnapshot::default();
        snap.mouse_btns = MOUSE_BTN_LEFT;

        // 1. Normal armed gunfight (`has_ranged_weapon_obj=true`, `51 INPUT_ATTACK` enabled):
        //    `World3DUnarmed` MUST still block `308/309/310/312` so LMB shoots without pistol-whip!
        let ctx_gunfight = EvalCtx {
            has_ranged_weapon_obj: true,
            firearm_attack_51_disabled: false,
            ..EvalCtx::default()
        };
        assert!(!ctx_gunfight.allows(ContextGate::World3DUnarmed));
        for aid in [308u32, 309, 310, 312] {
            let b = &cfg.digital[cfg.action_index[&aid]];
            assert_eq!(eval_live_digital(b, &snap, &ctx_gunfight).0, 0.0);
        }

        // 2. Armed pin-down / grapple / interrogation (`has_ranged_weapon_obj=true` e.g. pistol
        //    to chin, RAGE disables `51 INPUT_ATTACK` -> `firearm_attack_51_disabled=true`):
        //    `World3DUnarmed` MUST allow `308/309/310/312` so `[LMB] 施压` works for hold & mash!
        let ctx_pindown = EvalCtx {
            has_ranged_weapon_obj: true,
            firearm_attack_51_disabled: true,
            ..EvalCtx::default()
        };
        assert!(ctx_pindown.allows(ContextGate::World3DUnarmed));
        for aid in [308u32, 309, 310, 312, 321, 322, 323] {
            let b = &cfg.digital[cfg.action_index[&aid]];
            assert_eq!(
                eval_live_digital(b, &snap, &ctx_pindown).0,
                1.0,
                "armed pin-down LMB action {aid} must fire when 51 is disabled"
            );
        }

        // 3. Pause / Map / Weapon Wheel STILL block `World3DUnarmed` even when 51 is disabled.
        let ctx_pause = EvalCtx {
            pause_open: true,
            ..ctx_pindown
        };
        let ctx_wheel = EvalCtx {
            wheel_open: true,
            ..ctx_pindown
        };
        assert!(!ctx_pause.allows(ContextGate::World3DUnarmed));
        assert!(!ctx_wheel.allows(ContextGate::World3DUnarmed));

        // 4. LMB gesture arbiter with 308/309/310/312/318/321/322/323 active passes through at 0 ms!
        let mut arb = KbmKeyGestureArbiter::default();
        let cands = [
            GestureCandidate {
                node_key: 308,
                spec: NativeBindingSpec { kind: NativeTriggerKind::Immediate, arbitrate: false },
            },
            GestureCandidate {
                node_key: 309,
                spec: NativeBindingSpec { kind: NativeTriggerKind::Immediate, arbitrate: false },
            },
            GestureCandidate {
                node_key: 310,
                spec: NativeBindingSpec { kind: NativeTriggerKind::TapRelease { max_tap_ms: 300 }, arbitrate: true },
            },
            GestureCandidate {
                node_key: 312,
                spec: NativeBindingSpec { kind: NativeTriggerKind::Hold { hold_ms: 300, sustained: false }, arbitrate: false },
            },
            GestureCandidate {
                node_key: 318,
                spec: NativeBindingSpec { kind: NativeTriggerKind::JustReleased, arbitrate: false },
            },
            GestureCandidate {
                node_key: 321,
                spec: NativeBindingSpec { kind: NativeTriggerKind::Immediate, arbitrate: false },
            },
            GestureCandidate {
                node_key: 322,
                spec: NativeBindingSpec { kind: NativeTriggerKind::Immediate, arbitrate: false },
            },
        ];
        let mut out = Vec::new();
        let _ = arb.eval_key(InputCond::MouseBtn(MOUSE_BTN_LEFT), true, 1000, &cands, &mut out);
        assert_eq!(out, vec![308, 309, 310, 312, 321, 322]);
    }

    #[test]
    fn test_r16_ambient_phone_prop_vs_interactive_phone_overlay_partner_menu() {
        // 1. Ambient 3D handheld phone prop (`CELLPHONE` UIApp open with `st=0xc44a10d7`,
        //    NO Phone `ActionMapper` input context `46/47/0x8f87bfd6`): MUST return `false`!
        let ambient_prop_phone = eval_phone_input_interactive(true, HASH_UI_CELLPHONE, false);
        assert!(
            !ambient_prop_phone,
            "ambient 3D handheld phone prop must NOT be treated as interactive phone UI"
        );
        // Passive incoming-call banner (`0x4aa67983`): MUST return `false` even if context bits set.
        assert!(!eval_phone_input_interactive(true, HASH_CELLPHONE_IDLE_STATE, true));
        // Closed UIApp: MUST return `false`.
        assert!(!eval_phone_input_interactive(false, 0, true));
        // Real interactive Phone UI (`CELLPHONE` open + `M.bin` Phone input context active): `true`!
        let interactive_phone = eval_phone_input_interactive(true, HASH_UI_CELLPHONE, true);
        assert!(interactive_phone);

        // 2. While ambient 3D phone prop is in hand (`phone_open=false`), Left-Alt Partner Menu
        //    opens, highlights Lucia, and commits cleanly on release!
        let mut ctrl = PartnerMenuController::default();
        let base_inp = PartnerMenuInputs {
            partner_menu_active: true,
            en_41: true,
            en_42: true,
            char_switch_highlight_bound: true,
            current_protagonist: Some(ProtagonistSlot::Jason),
            ..Default::default()
        };
        let o1 = ctrl.step(PartnerMenuInputs {
            trigger_held: true,
            context_aborted: ambient_prop_phone,
            mouse_dx: 80,
            ..base_inp
        });
        assert!(o1.emit_show_42 && o1.armed_to_switch);
        assert_eq!(o1.portrait_highlight, PortraitHighlightCmd::HighlightLucia);

        // 3. When REAL interactive Phone UI opens (`interactive_phone=true`) mid-hold,
        //    `context_aborted` aborts the session, clears portrait highlight, and blocks switch!
        let o_abort = ctrl.step(PartnerMenuInputs {
            trigger_held: false,
            context_aborted: interactive_phone,
            partner_menu_active: false,
            en_41: false,
            en_42: false,
            ..base_inp
        });
        assert_eq!(o_abort.portrait_highlight, PortraitHighlightCmd::Clear);
        assert!(!o_abort.confirm_via_highlight_release);
        assert_eq!(o_abort.emit_switch_pulse, None);
    }

    #[test]
    fn test_r17_item_a_cover_aim_87_off_rmb_mirrors_86_and_migrates_old_config() {
        use crate::pc_input_icons_def::{PC_ICON_KEY_A, PC_ICON_MOUSE_RMB};
        use crate::pc_kbm_config::{CONFIG_VERSION, parse_config_json};
        use crate::pc_kbm_icons::resolve_pc_icon_for_action_id_with_cfg;

        // 1. Fresh defaults: 87 (`0x16f0c00f`) is on Q alongside 86, NEVER on RMB!
        let mut cfg = KbmConfig::defaults();
        assert_eq!(cfg.version, CONFIG_VERSION);
        assert_eq!(cfg.lookup_action_cond(86), Some(InputCond::Key(b'Q' as u16)));
        assert_eq!(cfg.lookup_action_cond(87), Some(InputCond::Key(b'Q' as u16)));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 86), Some(PC_ICON_KEY_A + 16));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 87), Some(PC_ICON_KEY_A + 16));
        assert_eq!(cfg.lookup_action_cond(52), Some(InputCond::MouseBtn(MOUSE_BTN_RIGHT)));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 52), Some(PC_ICON_MOUSE_RMB));

        // Exhaustive RMB audit: neither cover action (86, 87) may bind RMB.
        for b in &cfg.digital {
            if b.primary == InputCond::MouseBtn(MOUSE_BTN_RIGHT)
                || b.secondary == InputCond::MouseBtn(MOUSE_BTN_RIGHT)
            {
                assert!(
                    !matches!(b.action_id, 86 | 87),
                    "cover action {} ({}) must never bind RMB",
                    b.action_id,
                    b.name
                );
            }
        }

        // 2. Rebinding 52 (Aim) NEVER drags 87; rebinding 86 (Cover) atomically syncs 87 + icon.
        let _ = cfg.rebind_action(52, false, InputCond::MouseBtn(MOUSE_BTN_X1));
        assert_eq!(cfg.lookup_action_cond(52), Some(InputCond::MouseBtn(MOUSE_BTN_X1)));
        assert_eq!(cfg.lookup_action_cond(87), Some(InputCond::Key(b'Q' as u16)));
        let _ = cfg.rebind_action(86, false, InputCond::Key(b'V' as u16));
        assert_eq!(cfg.lookup_action_cond(86), Some(InputCond::Key(b'V' as u16)));
        assert_eq!(cfg.lookup_action_cond(87), Some(InputCond::Key(b'V' as u16)));
        assert_eq!(resolve_pc_icon_for_action_id_with_cfg(&cfg, 87), Some(PC_ICON_KEY_A + 21));

        // 3a. In-place upgrade of untouched 0.1.3 v2 kbm_config.json (`"87": ["RMB", "NONE"]`):
        let v2_default = r#"{
  "version": 2,
  "bindings": {
    "52": ["RMB", "NONE"],
    "86": ["Q", "NONE"],
    "87": ["RMB", "NONE"]
  }
}"#;
        let mut mig_v2 = KbmConfig::defaults();
        parse_config_json(v2_default, &mut mig_v2).expect("parse v2 default");
        assert_eq!(mig_v2.version, CONFIG_VERSION);
        assert_eq!(mig_v2.lookup_action_cond(52), Some(InputCond::MouseBtn(MOUSE_BTN_RIGHT)));
        assert_eq!(mig_v2.lookup_action_cond(86), Some(InputCond::Key(b'Q' as u16)));
        assert_eq!(mig_v2.lookup_action_cond(87), Some(InputCond::Key(b'Q' as u16)));

        // 3b. In-place upgrade of customized 0.1.3 v2 kbm_config.json preserves EVERY custom binding
        //     (52=X1, 86=E, 89=T, sens_aim=0.088) while syncing stale 87=X1 -> 86 (E)!
        let v2_custom = r#"{
  "version": 2,
  "sens_aim": 0.088,
  "bindings": {
    "52": ["X1", "NONE"],
    "86": ["E", "NONE"],
    "87": ["X1", "NONE"],
    "89": ["T", "NONE"]
  }
}"#;
        let mut mig_custom = KbmConfig::defaults();
        parse_config_json(v2_custom, &mut mig_custom).expect("parse v2 custom");
        assert_eq!(mig_custom.version, CONFIG_VERSION);
        assert!((mig_custom.sens_aim - 0.088).abs() < 1e-4);
        assert_eq!(mig_custom.lookup_action_cond(52), Some(InputCond::MouseBtn(MOUSE_BTN_X1)));
        assert_eq!(mig_custom.lookup_action_cond(86), Some(InputCond::Key(b'E' as u16)));
        assert_eq!(mig_custom.lookup_action_cond(87), Some(InputCond::Key(b'E' as u16)));
        assert_eq!(mig_custom.lookup_action_cond(89), Some(InputCond::Key(b'T' as u16)));

        // 3c. v1 kbm_config.json runs BOTH v1->v2 (LALT/RALT) and v2->v3 (87->86) cleanly!
        let v1_old = r#"{
  "version": 1,
  "bindings": {
    "40": ["LALT", "RALT"],
    "41": ["LALT", "NONE"],
    "87": ["RMB", "NONE"]
  }
}"#;
        let mut mig_v1 = KbmConfig::defaults();
        parse_config_json(v1_old, &mut mig_v1).expect("parse v1");
        assert_eq!(mig_v1.version, CONFIG_VERSION);
        let idx40 = mig_v1.action_index[&40];
        assert_eq!(mig_v1.digital[idx40].primary, InputCond::Key(KEY_LALT));
        assert_eq!(mig_v1.digital[idx40].secondary, InputCond::None);
        assert_eq!(mig_v1.lookup_action_cond(41), Some(InputCond::None));
        assert_eq!(mig_v1.lookup_action_cond(87), Some(InputCond::Key(b'Q' as u16)));

        // 4. `match_prompt_text_tokens_with` excludes BOTH 86 & 87 while catching non-cover [Q]
        //    prompts (BUG #19 gun-cabinet `[Q]` regression guard).
        let def_cfg = KbmConfig::defaults();
        let h_cover = crate::pc_kbm_icons::joaat_lower_bytes(b"INPUT_COVER");
        let h_script_lb = crate::pc_kbm_icons::joaat_lower_bytes(b"INPUT_SCRIPT_LB");
        let mock_resolve = |h: u32| -> Option<u32> {
            if h == h_cover {
                Some(86)
            } else if h == 0x16f0_c00f {
                Some(87)
            } else if h == h_script_lb {
                Some(705)
            } else {
                None
            }
        };
        assert_eq!(
            match_prompt_text_tokens_with(
                &def_cfg,
                b"~INPUT_COVER~",
                InputCond::Key(b'Q' as u16),
                &[86, 87],
                mock_resolve,
            ),
            None
        );
        assert_eq!(
            match_prompt_text_tokens_with(
                &def_cfg,
                b"~INPUTHC_0x16f0c00f~",
                InputCond::Key(b'Q' as u16),
                &[86, 87],
                mock_resolve,
            ),
            None
        );
        // If 87 were NOT excluded (old bug: exclude only 86), 0x16f0c00f would self-suppress Cover!
        assert_eq!(
            match_prompt_text_tokens_with(
                &def_cfg,
                b"~INPUTHC_0x16f0c00f~",
                InputCond::Key(b'Q' as u16),
                &[86],
                mock_resolve,
            ),
            Some(87)
        );
        assert_eq!(
            match_prompt_text_tokens_with(
                &def_cfg,
                b"~INPUT_SCRIPT_LB~",
                InputCond::Key(b'Q' as u16),
                &[86, 87],
                mock_resolve,
            ),
            Some(705)
        );

        // 5. Q gesture arbiter: 86 (Immediate, arb=false) + 87 (TapRelease 1000ms, arb=false)
        //    alongside 747 (Hold 200ms, arb=true) emit at 0 ms with zero arbiter stall!
        let mut arb = KbmKeyGestureArbiter::default();
        let q_cands = [
            GestureCandidate {
                node_key: 86,
                spec: NativeBindingSpec { kind: NativeTriggerKind::Immediate, arbitrate: false },
            },
            GestureCandidate {
                node_key: 87,
                spec: NativeBindingSpec { kind: NativeTriggerKind::TapRelease { max_tap_ms: 1000 }, arbitrate: false },
            },
            GestureCandidate {
                node_key: 747,
                spec: NativeBindingSpec { kind: NativeTriggerKind::Hold { hold_ms: 200, sustained: false }, arbitrate: true },
            },
        ];
        let mut out = Vec::new();
        let (ev, _) = arb.eval_key(InputCond::Key(b'Q' as u16), true, 1000, &q_cands, &mut out);
        assert_eq!(ev, GestureEvent::None);
        assert_eq!(out, vec![86, 87, 747]);
    }

    #[test]
    fn test_r17_item_b_kick_door_308_routing_icon_parity_and_r_suppressor() {
        use crate::pc_input_icons_def::{PC_ICON_KEY_A, PC_ICON_MOUSE_LMB};
        use crate::pc_kbm_icons::{
            PC_ICON_KEY_R, resolve_pc_icon_for_action_id_with_cfg_full,
        };

        let mut cfg = KbmConfig::defaults();

        // 1. 1:1 Icon <-> Input single source of truth for `ActionNode 308`:
        //    - When `KICK_DOOR` (`0xbec87661`) is active (not in Partner Menu): displays `[R]`.
        //    - Outside `KICK_DOOR` (Ch1 Finale QTE, armed pin-down, stealth grab): displays `[LMB]`
        //      and follows user's `309` Melee Light rebinds atomically!
        assert_eq!(
            resolve_pc_icon_for_action_id_with_cfg_full(&cfg, 308, false, false, true),
            Some(PC_ICON_KEY_R)
        );
        assert_eq!(
            resolve_pc_icon_for_action_id_with_cfg_full(&cfg, 308, false, false, false),
            Some(PC_ICON_MOUSE_LMB)
        );
        // Partner menu overrides never collide with KICK_DOOR
        assert_eq!(
            resolve_pc_icon_for_action_id_with_cfg_full(&cfg, 308, true, false, true),
            Some(PC_ICON_MOUSE_LMB)
        );
        let _ = cfg.rebind_action(309, false, InputCond::Key(b'K' as u16));
        assert_eq!(
            resolve_pc_icon_for_action_id_with_cfg_full(&cfg, 308, false, false, false),
            Some(PC_ICON_KEY_A + 10)
        );
        assert_eq!(
            resolve_pc_icon_for_action_id_with_cfg_full(&cfg, 308, false, false, true),
            Some(PC_ICON_KEY_R)
        );

        // 2. Armed vs Unarmed gate proof (exposes exact 0.1.3 defect & verifies fix):
        //    In 0.1.3, `308` was bound ONLY to `LMB / World3DUnarmed`. When armed with a firearm
        //    (`has_ranged_weapon_obj=true && !firearm_attack_51_disabled`), `World3DUnarmed`
        //    blocked `308` completely while `LMB` fired `51` (gun). Scoped `KICK_DOOR` uses
        //    `ContextGate::World3D` on `R`, allowing BOTH armed & unarmed/holstered door breaches
        //    while keeping normal gunfight `308/309/310/312` blocked by `World3DUnarmed`!
        let cfg_def = KbmConfig::defaults();
        let ctx_armed = EvalCtx {
            has_ranged_weapon_obj: true,
            firearm_attack_51_disabled: false,
            ..EvalCtx::default()
        };
        let ctx_unarmed = EvalCtx {
            has_ranged_weapon_obj: false,
            firearm_attack_51_disabled: false,
            ..EvalCtx::default()
        };
        let mut snap_lmb = ActionInputSnapshot::default();
        snap_lmb.mouse_btns = MOUSE_BTN_LEFT;
        // Normal armed gunfight: default LMB 308 stays blocked by World3DUnarmed!
        assert!(!ctx_armed.allows(ContextGate::World3DUnarmed));
        assert_eq!(eval_live_digital(&cfg_def.digital[cfg_def.action_index[&308]], &snap_lmb, &ctx_armed).0, 0.0);
        // Scoped KICK_DOOR gate (`World3D`) passes BOTH armed and unarmed, blocked in Pause/Map/Wheel:
        assert!(ctx_armed.allows(ContextGate::World3D));
        assert!(ctx_unarmed.allows(ContextGate::World3D));
        assert!(!EvalCtx { pause_open: true, ..ctx_armed }.allows(ContextGate::World3D));
        assert!(!EvalCtx { wheel_open: true, ..ctx_armed }.allows(ContextGate::World3D));

        // 3. `KickDoorRKeySuppressor` release-required latch & selective R-key suppression:
        let mut sup = KickDoorRKeySuppressor::default();
        // Normal gameplay (`kick_door_active=false`): pressing R is NEVER suppressed!
        assert!(!sup.should_suppress(true, false));
        assert!(!sup.should_suppress(false, false));
        // At kickable door (`kick_door_active=true`), press R -> suppress 89/311/324/836 & latch!
        assert!(sup.should_suppress(true, true));
        // Frame 1 of task 0x6c: prompt disappears (`kick_door_active=false`) while R is still held ->
        // MUST stay suppressed until physical release so gun doesn't reload mid-kick!
        assert!(sup.should_suppress(true, false));
        assert!(sup.should_suppress(true, false));
        // Release R -> latch clears immediately; next R press reloads normally!
        assert!(!sup.should_suppress(false, false));
        assert!(!sup.should_suppress(true, false));
        // Focus loss / sys_ui clears latch
        assert!(sup.should_suppress(true, true));
        sup.reset();
        assert!(!sup.should_suppress(true, false));

        // Selective suppression preserves custom non-R rebinds and all LMB actions!
        let r_key = InputCond::Key(b'R' as u16);
        let t_key = InputCond::Key(b'T' as u16);
        let lmb = InputCond::MouseBtn(MOUSE_BTN_LEFT);
        for aid in [89u32, 311, 324, 836] {
            assert!(is_kick_door_r_suppressed_action(aid, r_key, true));
            assert!(!is_kick_door_r_suppressed_action(aid, r_key, false));
            assert!(!is_kick_door_r_suppressed_action(aid, t_key, true));
        }
        // 308 itself, LMB fire (51/53), melee light (309), and non-conflicting keys are NEVER suppressed
        for aid in [308u32, 51, 53, 309, 310, 77, 86] {
            assert!(!is_kick_door_r_suppressed_action(aid, r_key, true));
            assert!(!is_kick_door_r_suppressed_action(aid, lmb, true));
        }

        // 4. R gesture arbiter: `308` (`Immediate, arb=false`) emits at 0 ms even if `682`
        //    (`Hold 300ms, arb=true`) is present on `R`!
        let mut arb = KbmKeyGestureArbiter::default();
        let r_cands = [
            GestureCandidate {
                node_key: 308,
                spec: NativeBindingSpec { kind: NativeTriggerKind::Immediate, arbitrate: false },
            },
            GestureCandidate {
                node_key: 682,
                spec: NativeBindingSpec {
                    kind: NativeTriggerKind::Hold { hold_ms: 300, sustained: false },
                    arbitrate: true,
                },
            },
        ];
        let mut out = Vec::new();
        let (ev, _) = arb.eval_key(r_key, true, 1000, &r_cands, &mut out);
        assert_eq!(ev, GestureEvent::None);
        assert!(out.contains(&308));
    }

    #[test]
    fn test_r18_veh_lockpick_and_key_cloner_hold_r_and_smash_window_f() {
        use crate::pc_input_icons_def::{PC_ICON_KEY_A, PC_ICON_MOUSE_MOVE};
        use crate::pc_kbm_config::{CONFIG_VERSION, parse_config_json};
        use crate::pc_kbm_icons::{PC_ICON_KEY_R, resolve_pc_icon_for_action_id_with_cfg_ext};

        // 1. Disjoint Lockpick `ltype` classification: vehicles ONLY (`1/2/3` exterior break-in,
        //    `5/6` interior hotwire); non-vehicle world doors/safes (`7/9`) stay 100% untouched!
        for t in [
            LOCKPICK_TYPE_VEH_SLIM_JIM,
            LOCKPICK_TYPE_VEH_SLIM_JIM_SIMPLE,
            LOCKPICK_TYPE_VEH_KEY_CLONER,
        ] {
            assert!(is_veh_breakin_lockpick_type(t));
            assert!(!is_car_hotwire_type(t));
            assert!(is_hold_r_lockpick_type(t));
        }
        for t in [LOCKPICK_TYPE_CAR_HOTWIRE_DUAL, LOCKPICK_TYPE_CAR_HOTWIRE_SIMPLE] {
            assert!(!is_veh_breakin_lockpick_type(t));
            assert!(is_car_hotwire_type(t));
            assert!(is_hold_r_lockpick_type(t));
        }
        for non_veh in [0u32, 4, 7, 8, 9, 10] {
            assert!(!is_veh_breakin_lockpick_type(non_veh));
            assert!(!is_car_hotwire_type(non_veh));
            assert!(
                !is_hold_r_lockpick_type(non_veh),
                "non-vehicle lockpick type {non_veh} must stay on SingleStickLockpickController"
            );
        }

        // 2. Distinct Hold-R progress timing: Exterior Vehicle Lockpick/Key Cloner (`2.00 s`) vs
        //    Interior Car Hotwire (`1.80 s`), plus short-tap decay back to 0.0.
        let dt = 1.0f32 / 60.0;
        let mut p_veh = 0.0f32;
        let mut p_hot = 0.0f32;
        for _ in 0..12 {
            // 200 ms short tap R
            let (nv, dv) = step_veh_breakin_hold_r(p_veh, true, dt);
            assert!(!dv, "200ms short tap R must NOT complete vehicle lockpick");
            p_veh = nv;
        }
        for _ in 0..20 {
            let (nv, dv) = step_veh_breakin_hold_r(p_veh, false, dt);
            assert!(!dv);
            p_veh = nv;
        }
        assert_eq!(p_veh, 0.0, "released short tap must decay cleanly to 0.0");

        let mut hot_done = false;
        let mut veh_done_at_108 = false;
        for _ in 0..108 {
            // 1.80 s @ 60 fps
            let (nh, dh) = step_car_hotwire_hold_r(p_hot, true, dt);
            let (nv, dv) = step_veh_breakin_hold_r(p_veh, true, dt);
            p_hot = nh;
            p_veh = nv;
            if dh {
                hot_done = true;
            }
            if dv {
                veh_done_at_108 = true;
            }
        }
        assert!(hot_done, "1.80s hold must complete interior hotwire");
        assert!(
            !veh_done_at_108 && p_veh > 0.88 && p_veh < 0.93,
            "2.00s exterior lockpick must still be ~0.90 at 1.80s, got {p_veh}"
        );
        let mut veh_done = false;
        for _ in 0..15 {
            let (nv, dv) = step_veh_breakin_hold_r(p_veh, true, dt);
            p_veh = nv;
            if dv {
                veh_done = true;
                break;
            }
        }
        assert!(veh_done && p_veh == 1.0, "2.00s hold must complete exterior vehicle lockpick");

        // 3. `VehBreakinGuardState`:
        //    (a) Holding `F` from Step 1 (handle check) into break-in choices suppresses `211`
        //        Smash Window until `F` is physically released; fresh `F` tap passes immediately.
        let mut g = VehBreakinGuardState::default();
        let o0 = g.step(false, false, true, false);
        assert!(!o0.suppress_smash_f);
        // Break-in options appear while Step-1 `F` is still held -> MUST suppress Smash Window!
        let o1 = g.step(true, true, true, false);
        assert!(o1.suppress_smash_f);
        let o2 = g.step(true, true, true, false);
        assert!(o2.suppress_smash_f);
        // Lift `F` -> latch clears immediately!
        let o3 = g.step(true, true, false, false);
        assert!(!o3.suppress_smash_f);
        // Tap `F` fresh -> Smash Window fires unblocked!
        let o4 = g.step(true, true, true, false);
        assert!(!o4.suppress_smash_f);

        //    (b) Seamless Hold-`R` conflict suppression + two-action separation latch
        //        (`Exterior Lockpick` -> `Interior Hotwire`):
        let o5 = g.step(true, true, false, true);
        assert!(o5.suppress_r_conflicts);
        assert!(!o5.block_hotwire_until_r_release);
        // Prompts vanish when T1/T4 finishes while `R` is still held -> arm hotwire release latch!
        g.arm_hotwire_release_latch();
        let o6 = g.step(false, false, false, true);
        assert!(
            o6.suppress_r_conflicts,
            "conflicting R actions must stay suppressed until physical R release"
        );
        assert!(
            o6.block_hotwire_until_r_release,
            "interior car hotwire MUST NOT auto-start on the same unbroken R press"
        );
        // Physical release of `R` clears BOTH latches cleanly!
        let o7 = g.step(false, false, false, false);
        assert!(!o7.suppress_r_conflicts);
        assert!(!o7.block_hotwire_until_r_release);
        // Next fresh press of `R` inside car can start hotwire normally!
        let o8 = g.step(false, false, false, true);
        assert!(!o8.block_hotwire_until_r_release);

        // Selective `R` conflict suppression preserves custom non-`R` rebinds & `50/211/694`!
        let r_key = InputCond::Key(b'R' as u16);
        let t_key = InputCond::Key(b'T' as u16);
        for aid in [89u32, 149, 164, 311, 324, 703, 765, 836] {
            assert!(is_veh_breakin_r_suppressed_action(aid, r_key, true));
            assert!(!is_veh_breakin_r_suppressed_action(aid, r_key, false));
            assert!(!is_veh_breakin_r_suppressed_action(aid, t_key, true));
        }
        for aid in [50u32, 211, 694] {
            assert!(!is_veh_breakin_r_suppressed_action(aid, r_key, true));
        }

        // 4. `CONFIG_VERSION == 4` default & in-place v3 -> v4 migration for `211` Smash Window:
        assert_eq!(CONFIG_VERSION, 4);
        let def_cfg = KbmConfig::defaults();
        assert_eq!(def_cfg.lookup_action_cond(211), Some(InputCond::Key(b'F' as u16)));

        let v3_default_211 = r#"{
  "version": 3,
  "bindings": {
    "89": ["T", "NONE"],
    "211": ["R", "NONE"]
  }
}"#;
        let mut c_mig = KbmConfig::defaults();
        parse_config_json(v3_default_211, &mut c_mig).unwrap();
        assert_eq!(c_mig.version, 4);
        assert_eq!(c_mig.lookup_action_cond(211), Some(InputCond::Key(b'F' as u16)));
        assert_eq!(c_mig.lookup_action_cond(89), Some(InputCond::Key(b'T' as u16)));

        let v3_custom_211 = r#"{
  "version": 3,
  "bindings": {
    "211": ["V", "NONE"]
  }
}"#;
        let mut c_custom = KbmConfig::defaults();
        parse_config_json(v3_custom_211, &mut c_custom).unwrap();
        assert_eq!(c_custom.version, 4);
        assert_eq!(c_custom.lookup_action_cond(211), Some(InputCond::Key(b'V' as u16)));

        let v4_explicit_r = r#"{
  "version": 4,
  "bindings": {
    "211": ["R", "NONE"]
  }
}"#;
        let mut c_v4 = KbmConfig::defaults();
        parse_config_json(v4_explicit_r, &mut c_v4).unwrap();
        assert_eq!(c_v4.lookup_action_cond(211), Some(InputCond::Key(b'R' as u16)));

        // 5. Single-source-of-truth 1:1 icon parity for vehicle break-in vs normal vs world doors:
        let key_f = PC_ICON_KEY_A + 5;
        // Normal state: Enter Vehicle (`50`) = `[F]`, Smash Window (`211`) = `[F]`, `694` = `[F]`,
        // non-vehicle single-stick (`840/841`) = `[Mouse]`.
        assert_eq!(
            resolve_pc_icon_for_action_id_with_cfg_ext(&def_cfg, 50, false, false, false, 0, false),
            Some(key_f)
        );
        assert_eq!(
            resolve_pc_icon_for_action_id_with_cfg_ext(&def_cfg, 211, false, false, false, 0, false),
            Some(key_f)
        );
        assert_eq!(
            resolve_pc_icon_for_action_id_with_cfg_ext(&def_cfg, 694, false, false, false, 0, false),
            Some(key_f)
        );
        assert_eq!(
            resolve_pc_icon_for_action_id_with_cfg_ext(&def_cfg, 840, false, false, false, 0, false),
            Some(PC_ICON_MOUSE_MOVE)
        );
        // Slim Jim / Key Cloner (`50`) prompt active: `50` -> `[R]`, `211` -> `[F]`, `694` -> `[F]`!
        assert_eq!(
            resolve_pc_icon_for_action_id_with_cfg_ext(
                &def_cfg,
                50,
                false,
                false,
                false,
                VEH_BREAKIN_TOOL_50_BIT,
                false
            ),
            Some(PC_ICON_KEY_R)
        );
        assert_eq!(
            resolve_pc_icon_for_action_id_with_cfg_ext(
                &def_cfg,
                211,
                false,
                false,
                false,
                VEH_BREAKIN_TOOL_50_BIT,
                false
            ),
            Some(key_f)
        );
        assert_eq!(
            resolve_pc_icon_for_action_id_with_cfg_ext(
                &def_cfg,
                694,
                false,
                false,
                false,
                VEH_BREAKIN_TOOL_50_BIT,
                false
            ),
            Some(key_f)
        );
        // Scripted Key Cloner (`694`) prompt active: `694` -> `[R]`, `50` stays `[F]`!
        assert_eq!(
            resolve_pc_icon_for_action_id_with_cfg_ext(
                &def_cfg,
                694,
                false,
                false,
                false,
                VEH_BREAKIN_TOOL_694_BIT,
                false
            ),
            Some(PC_ICON_KEY_R)
        );
        assert_eq!(
            resolve_pc_icon_for_action_id_with_cfg_ext(
                &def_cfg,
                50,
                false,
                false,
                false,
                VEH_BREAKIN_TOOL_694_BIT,
                false
            ),
            Some(key_f)
        );
        // Active Vehicle Break-In Lockpick (`ltype 1/2/3`): `840/841` -> `[R]`, Partner Menu never collides!
        assert_eq!(
            resolve_pc_icon_for_action_id_with_cfg_ext(&def_cfg, 840, false, false, false, 0, true),
            Some(PC_ICON_KEY_R)
        );
        assert_eq!(
            resolve_pc_icon_for_action_id_with_cfg_ext(
                &def_cfg,
                50,
                true,
                false,
                false,
                VEH_BREAKIN_TOOL_50_BIT,
                false
            ),
            Some(key_f)
        );
    }

    #[test]
    fn test_community_mod_overlay_key_bleed_guard() {
        // Detour prologue detection
        assert!(is_hook_jmp_prologue(&[0xE9, 0x12, 0x34, 0x56, 0x78]));
        assert!(is_hook_jmp_prologue(&[0xFF, 0x25, 0x00, 0x00, 0x00, 0x00]));
        assert!(is_hook_jmp_prologue(&[
            0x48, 0xB8, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0xFF, 0xE0
        ]));
        assert!(!is_hook_jmp_prologue(&[0x48, 0x83, 0xEC, 0x28, 0x33, 0xC0]));

        // Overlay actively suppressing key: physical down (GetKeyState < 0) + hooked GetAsyncKeyState == 0 -> swallow KEYDOWN
        assert!(should_swallow_overlay_key_down(true, false, true, -32768, 0));
        // Never swallow KEYUP (prevents stuck keys!)
        assert!(!should_swallow_overlay_key_down(true, true, true, -32768, 0));
        // Overlay closed (GetAsyncKeyState forwards physical down) -> pass through
        assert!(!should_swallow_overlay_key_down(true, false, true, -32768, -32767));
        // Guard inactive (0 mods loaded) or API not hooked -> pass through
        assert!(!should_swallow_overlay_key_down(false, false, true, -32768, 0));
        assert!(!should_swallow_overlay_key_down(true, false, false, -32768, 0));

        // Layered Direct2D / UpdateLayeredWindow community mod overlay mouse guard
        assert!(is_layered_overlay_candidate(
            true,
            false,
            true,
            false,
            WS_EX_LAYERED_FLAG,
            800,
            600
        ));
        // Ignore game window itself, other PIDs, hidden/minimized/non-layered/tiny helper windows
        assert!(!is_layered_overlay_candidate(
            true,
            true,
            true,
            false,
            WS_EX_LAYERED_FLAG,
            1920,
            1080
        ));
        assert!(!is_layered_overlay_candidate(
            false,
            false,
            true,
            false,
            WS_EX_LAYERED_FLAG,
            800,
            600
        ));
        assert!(!is_layered_overlay_candidate(
            true,
            false,
            false,
            false,
            WS_EX_LAYERED_FLAG,
            800,
            600
        ));
        assert!(!is_layered_overlay_candidate(
            true,
            false,
            true,
            true,
            WS_EX_LAYERED_FLAG,
            800,
            600
        ));
        assert!(!is_layered_overlay_candidate(
            true, false, true, false, 0, 800, 600
        ));
        assert!(!is_layered_overlay_candidate(
            true,
            false,
            true,
            false,
            WS_EX_LAYERED_FLAG,
            16,
            16
        ));
        assert!(should_pause_mouse_for_mod_overlay(true, true, false));
        assert!(!should_pause_mouse_for_mod_overlay(false, true, false));
        assert!(!should_pause_mouse_for_mod_overlay(true, false, false));
        assert!(!should_pause_mouse_for_mod_overlay(true, true, true));
    }
}
