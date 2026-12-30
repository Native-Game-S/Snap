//! Dynamic PC Keycap Prompt Icon Resolver and Last-Input-Device Tracker.
//!
//! Architecture (zero runtime translation / zero SWF rewriting):
//! - Offline `tools/rpf9_cooker` embeds 100 original vector PC keycap & mouse sprites (`100..=199`)
//!   into `data.rpf` (`input_icons.gfx`) registered under BOTH `pc.input_icons.<Sym>` and
//!   `platform_xbsx.input_icons.Main_Button_<100..199>`, leaving Xbox `Main_Button_4..59` intact.
//! - Build-time `tools/pe_relinker` patches direct calls to RAGE's prompt resolvers (`0x01d87150`,
//!   `0x022d97d0`, `0x022d98a0`, `0x022d9d20`) and static symbol formatter (`0x02a52f7d`).
//! - In `Auto` mode, real KBM input switches prompts live to PC icons (`100..=199`, reflecting live
//!   rebound keys from `pc_kbm_config`), while real XInput gamepad input (beyond deadzone) switches
//!   back to untouched Xbox `Main_Button_4..59`. User can also force `PC` or `Xbox` in GTA VI's
//!   native Settings -> Controls -> Keyboard & Mouse page.

use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;

use crate::pc_input_icons_def::{
    PC_ICON_AD, PC_ICON_ARROWS, PC_ICON_BASE, PC_ICON_DOWN, PC_ICON_KEY_A, PC_ICON_LEFT,
    PC_ICON_MOUSE_LMB, PC_ICON_MOUSE_MMB, PC_ICON_MOUSE_MOVE, PC_ICON_MOUSE_RMB,
    PC_ICON_MOUSE_WHEEL, PC_ICON_MOUSE_WHEEL_DN, PC_ICON_MOUSE_WHEEL_UP, PC_ICON_MOUSE_X1,
    PC_ICON_MOUSE_X2, PC_ICON_NUM46, PC_ICON_NUM58, PC_ICON_RIGHT, PC_ICON_SHIFT, PC_ICON_SHIFT_V,
    PC_ICON_UNBOUND, PC_ICON_UP, PC_ICON_WASD, PC_ICON_WS, pc_icon_by_id, pc_icon_id_for_key,
    pc_icon_id_for_xbox_fallback, pc_icon_symbol_name,
};

/// Single-source-of-truth PC keycap icon ID for Car Hotwire (`Hold R`) (`Key_R` = 131).
pub const PC_ICON_KEY_R: u32 = PC_ICON_KEY_A + 17;
use crate::pc_kbm::{
    HASH_ACTION_CELLPHONE_ZOOM, HASH_ACTION_PHONE_CAMERA, HASH_ACTION_WHEEL_SIBLING_LB, InputCond,
    KEY_DOWN, KEY_LEFT, KEY_NUMPAD4, KEY_NUMPAD5, KEY_NUMPAD6, KEY_NUMPAD8, KEY_RIGHT, KEY_UP,
    MOUSE_BTN_LEFT, MOUSE_BTN_MIDDLE, MOUSE_BTN_RIGHT, MOUSE_BTN_X1, MOUSE_BTN_X2, MouseAxisMode,
    VEH_BREAKIN_TOOL_50_BIT, VEH_BREAKIN_TOOL_694_BIT, is_kick_door_prompt_active,
    is_partner_emergency_switch_703, is_partner_menu_active, is_veh_breakin_lockpick_kbm_active,
    kbm_diag_enabled, kbm_diag_verbose_enabled, lookup_unnamed_analog_fallback,
    lookup_unnamed_fallback_cond, resolve_action_hash_from_handle, resolve_action_id_from_handle,
    veh_breakin_tool_prompt_mask,
};
use crate::pc_kbm_config::{
    KbmConfig, PromptIconMode, bump_config_generation, live_config, token_to_input_cond,
};
use crate::pc_log;

// Verified RVAs in game_scarlett_master.exe v1.0.2.1:
const RVA_RESOLVE_TOKEN_ORIG: usize = 0x01d8_7150;
const RVA_RESOLVE_ACTION_ID_ORIG: usize = 0x022d_97d0;
const RVA_RESOLVE_ACTION_HASH_ORIG: usize = 0x022d_98a0;
const RVA_RESOLVE_GROUP_HASH_ORIG: usize = 0x022d_9d20;
const RVA_RESOLVE_HANDLE_ORIG: usize = 0x01b4_e3d0;
const RVA_RESOLVE_HANDLE_LIST_ORIG: usize = 0x022d_9920;
const RVA_FORMAT_STR_ORIG: usize = 0x00bb_7840;
const RVA_ACTION_HASH_UPPER_TBL: usize = 0x0618_e9f0; // 858 entries x 12B: (u32 hash, u32 id, u32 0)
const RVA_ACTION_HASH_LOWER_TBL: usize = 0x0619_1240; // 858 entries x 4B: u32 lower joaat hash
const ACTION_HASH_COUNT: usize = 858;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ActiveInputDevice {
    Kbm = 0,
    Gamepad = 1,
}

/// Default to KBM on Windows PC so initial menus/HUD show PC keycap icons before first input.
static LAST_INPUT_DEVICE: AtomicU8 = AtomicU8::new(ActiveInputDevice::Kbm as u8);
static DEVICE_SWITCH_COUNT: AtomicU64 = AtomicU64::new(0);
static PC_ICON_RESOLVES: AtomicU64 = AtomicU64::new(0);
static XBOX_ICON_RESOLVES: AtomicU64 = AtomicU64::new(0);
static PC_SYM_FORMATS: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn last_input_device() -> ActiveInputDevice {
    if LAST_INPUT_DEVICE.load(Ordering::Acquire) == ActiveInputDevice::Gamepad as u8 {
        ActiveInputDevice::Gamepad
    } else {
        ActiveInputDevice::Kbm
    }
}

#[inline]
pub fn note_kbm_activity(reason: &str) {
    let prev = LAST_INPUT_DEVICE.swap(ActiveInputDevice::Kbm as u8, Ordering::AcqRel);
    if prev != ActiveInputDevice::Kbm as u8 {
        let n = DEVICE_SWITCH_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        if kbm_diag_enabled() {
            pc_log!("[KBM_ICONS] device_switch #{n}: Gamepad -> KBM ({reason})");
        }
    }
}

#[inline]
pub fn note_gamepad_activity(reason: &str) {
    let prev = LAST_INPUT_DEVICE.swap(ActiveInputDevice::Gamepad as u8, Ordering::AcqRel);
    if prev != ActiveInputDevice::Gamepad as u8 {
        let n = DEVICE_SWITCH_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        if kbm_diag_enabled() {
            pc_log!("[KBM_ICONS] device_switch #{n}: KBM -> Gamepad ({reason})");
        }
    }
}

#[inline]
pub fn should_show_pc_icons() -> bool {
    let mode = live_config().read().prompt_mode;
    match mode {
        PromptIconMode::Pc => true,
        PromptIconMode::Xbox => false,
        PromptIconMode::Auto => last_input_device() == ActiveInputDevice::Kbm,
    }
}

pub fn icon_diag_counts() -> (u64, u64, u64, u64, ActiveInputDevice, PromptIconMode) {
    let mode = live_config().read().prompt_mode;
    (
        PC_ICON_RESOLVES.load(Ordering::Relaxed),
        XBOX_ICON_RESOLVES.load(Ordering::Relaxed),
        PC_SYM_FORMATS.load(Ordering::Relaxed),
        DEVICE_SWITCH_COUNT.load(Ordering::Relaxed),
        last_input_device(),
        mode,
    )
}

#[inline]
pub fn joaat_lower_bytes(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0;
    for &b in bytes {
        let c = if (b'A'..=b'Z').contains(&b) { b + 32 } else { b };
        h = h.wrapping_add(c as u32);
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h = h.wrapping_add(h << 15);
    h
}

#[inline]
pub fn joaat_exact_bytes(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0;
    for &b in bytes {
        h = h.wrapping_add(b as u32);
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h = h.wrapping_add(h << 15);
    h
}

/// Maps both lowercase and uppercase RAGE JOAAT hashes (read once from EXE `.rdata`) -> `action_id`.
static HASH_TO_ACTION_ID: OnceLock<HashMap<u32, u32>> = OnceLock::new();

/// Verifies `base` is the full game EXE image (`SizeOfImage > end_rva`) so unit tests running
/// inside the smaller Rust test harness executable never dereference out-of-image RVAs.
pub(crate) unsafe fn module_covers_rva(base: usize, end_rva: usize) -> bool {
    if base == 0 {
        return false;
    }
    unsafe {
        let dos_sig = *(base as *const u16);
        if dos_sig != 0x5A4D {
            return false;
        }
        let e_lfanew = *((base + 0x3C) as *const u32) as usize;
        if e_lfanew == 0 || e_lfanew > 0x4000 {
            return false;
        }
        let pe_sig = *((base + e_lfanew) as *const u32);
        if pe_sig != 0x0000_4550 {
            return false;
        }
        // OptionalHeader starts at e_lfanew + 0x18; SizeOfImage is at OptionalHeader + 0x38 (PE32+).
        let size_of_image = *((base + e_lfanew + 0x18 + 0x38) as *const u32) as usize;
        size_of_image >= end_rva
    }
}

fn action_hash_map() -> &'static HashMap<u32, u32> {
    HASH_TO_ACTION_ID.get_or_init(|| {
        let mut map = HashMap::with_capacity(ACTION_HASH_COUNT * 2);
        let base = unsafe { GetModuleHandleW(std::ptr::null()) as usize };
        let need_end = RVA_ACTION_HASH_LOWER_TBL + ACTION_HASH_COUNT * 4;
        if unsafe { module_covers_rva(base, need_end) } {
            unsafe {
                let lower_ptr = (base + RVA_ACTION_HASH_LOWER_TBL) as *const u32;
                let upper_ptr = (base + RVA_ACTION_HASH_UPPER_TBL) as *const u32;
                for id in 0..ACTION_HASH_COUNT {
                    let lh = *lower_ptr.add(id);
                    if lh != 0 {
                        map.insert(lh, id as u32);
                    }
                    let uh = *upper_ptr.add(id * 3);
                    let uid = *upper_ptr.add(id * 3 + 1);
                    if uh != 0 && (uid as usize) < ACTION_HASH_COUNT {
                        map.insert(uh, uid);
                    }
                }
            }
        }
        map
    })
}

/// Resolves a RAGE action JOAAT hash (lower or upper table in EXE `.rdata`) to its `action_id` (`0..857`).
#[inline]
pub(crate) fn lookup_action_id_by_hash(hash: u32) -> Option<u32> {
    action_hash_map().get(&hash).copied()
}

/// Converts a live `InputCond` into its PC icon ID (`100..=199`).
pub fn pc_icon_for_input_cond(c: InputCond) -> u32 {
    match c {
        InputCond::None => PC_ICON_UNBOUND,
        InputCond::Key(k) | InputCond::KeyNoAlt(k) | InputCond::KeyNoShift(k) => {
            pc_icon_id_for_key(k)
        }
        InputCond::ShiftPlus(k) => {
            if k == b'V' as u16 {
                PC_ICON_SHIFT_V
            } else {
                pc_icon_id_for_key(k)
            }
        }
        InputCond::MouseBtn(MOUSE_BTN_LEFT) => PC_ICON_MOUSE_LMB,
        InputCond::MouseBtn(MOUSE_BTN_RIGHT) => PC_ICON_MOUSE_RMB,
        InputCond::MouseBtn(MOUSE_BTN_MIDDLE) => PC_ICON_MOUSE_MMB,
        InputCond::MouseBtn(MOUSE_BTN_X1) => PC_ICON_MOUSE_X1,
        InputCond::MouseBtn(MOUSE_BTN_X2) => PC_ICON_MOUSE_X2,
        InputCond::MouseBtn(_) => PC_ICON_MOUSE_LMB,
        InputCond::WheelUp => PC_ICON_MOUSE_WHEEL_UP,
        InputCond::WheelDown => PC_ICON_MOUSE_WHEEL_DN,
    }
}

/// Single-source-of-truth icon resolver for bipolar axes (`cfg.axes` & `UNNAMED_P_ANALOG_FALLBACKS`).
pub fn pc_icon_for_axis_spec(
    neg_primary: InputCond,
    pos_primary: InputCond,
    mouse_axis: MouseAxisMode,
) -> u32 {
    if mouse_axis != MouseAxisMode::None {
        return PC_ICON_MOUSE_MOVE;
    }
    match (neg_primary, pos_primary) {
        (InputCond::WheelUp, InputCond::WheelDown) | (InputCond::WheelDown, InputCond::WheelUp) => {
            PC_ICON_MOUSE_WHEEL
        }
        (InputCond::Key(a), InputCond::Key(d))
            if (a == b'A' as u16 && d == b'D' as u16)
                || (a == b'D' as u16 && d == b'A' as u16) =>
        {
            PC_ICON_AD
        }
        (InputCond::Key(w), InputCond::Key(s))
            if (w == b'W' as u16 && s == b'S' as u16)
                || (w == b'S' as u16 && s == b'W' as u16) =>
        {
            PC_ICON_WS
        }
        (InputCond::Key(l), InputCond::Key(r))
            if (l == KEY_NUMPAD4 && r == KEY_NUMPAD6)
                || (l == KEY_NUMPAD6 && r == KEY_NUMPAD4) =>
        {
            PC_ICON_NUM46
        }
        (InputCond::Key(u), InputCond::Key(d))
            if (u == KEY_NUMPAD8 && d == KEY_NUMPAD5)
                || (u == KEY_NUMPAD5 && d == KEY_NUMPAD8) =>
        {
            PC_ICON_NUM58
        }
        (InputCond::Key(a), InputCond::Key(b))
            if matches!(a, KEY_LEFT | KEY_RIGHT | KEY_UP | KEY_DOWN)
                && matches!(b, KEY_LEFT | KEY_RIGHT | KEY_UP | KEY_DOWN) =>
        {
            PC_ICON_ARROWS
        }
        _ => pc_icon_for_input_cond(neg_primary),
    }
}

/// Single-source-of-truth resolver mapping a RAGE `action_id` to its PC icon ID (`100..=200`)
/// against `cfg` + live Partner Menu, `KICK_DOOR` (`0xbec87661`), Vehicle Break-In tool prompt
/// (`0x3d2c2c78` / `0xe2a02fc1` / `0x0e90df14`), and active Vehicle Break-In Lockpick (`ltype 1..=3`)
/// state + unnamed fallbacks.
pub fn resolve_pc_icon_for_action_id_with_cfg_ext(
    cfg: &KbmConfig,
    action_id: u32,
    partner_menu_active: bool,
    emergency_switch_703: bool,
    kick_door_active: bool,
    veh_breakin_tool_mask: u8,
    veh_breakin_lp_active: bool,
) -> Option<u32> {
    // 0. Context-aware Left-Alt Character Switch & Partner Menu (`ctx[480]`) icons:
    //    - `41` (`INPUT_SWITCH_CHARACTER`) is driven by Mouse L/R select while holding Left Alt.
    //    - `802` exists exclusively in `ctx[480]` (`r388` personal vehicle tutorial A slot = `R`).
    //    - Inside `ctx[480]` (`partner_menu_active`), `701/702/703/704/705/706` resolve to the
    //      scoped Partner Menu slots (`E / R / Q [or Mouse in Scene 6] / F / LMB / Mouse`),
    //      automatically covering both main Partner Menu and `Hand over...` secondary sub-menu.
    if action_id == 41 {
        return Some(PC_ICON_MOUSE_MOVE);
    }
    if action_id == 802 {
        return Some(PC_ICON_KEY_R);
    }
    if partner_menu_active {
        match action_id {
            701 => return Some(PC_ICON_KEY_A + 4),  // Y slot -> E
            702 => return Some(PC_ICON_KEY_R),      // A slot -> R
            703 => {
                return Some(if emergency_switch_703 {
                    PC_ICON_MOUSE_MOVE              // Scene 6 emergency switch -> Mouse L/R
                } else {
                    PC_ICON_KEY_A + 16              // X slot -> Q
                });
            }
            704 => return Some(PC_ICON_KEY_A + 5),  // B slot -> F
            705 => return Some(PC_ICON_MOUSE_LMB),  // LB slot -> LMB
            706 => return Some(PC_ICON_MOUSE_MOVE), // RB switch tutorial -> Mouse L/R
            _ => {}
        }
    }
    // 0b. Scoped `KICK_DOOR` (`0xbec87661`, label `0xfc97a913` "硬闯"/"Break Open") door-breach
    //     prompt: RAGE uses `ActionNode 308` (Xbox Default preset `0x0706c5c6` = `X`) while allowing
    //     armed peds (`51 INPUT_ATTACK` stays enabled on `LMB`). PC routes `308` to `R` strictly
    //     while `0xbec87661` is active so both armed & unarmed breaching display and accept `[R]`,
    //     while leaving `308` on `LMB` (`[LMB]`) everywhere else (resist QTE, pin-down, stealth grab).
    if action_id == 308 && kick_door_active && !partner_menu_active {
        return Some(PC_ICON_KEY_R);
    }
    // 0c. Scoped Vehicle Break-In tool prompts (`0x3d2c2c78` Slim Jim / `0xe2a02fc1` Key Cloner on
    //     `aid 50`; `0x0e90df14` Scripted Key Cloner on `aid 694`): display `[R]` strictly while
    //     those vehicle break-in tool prompts are active, leaving normal Enter Vehicle (`50`) and
    //     non-vehicle `694` prompts on `[F]` and Smash Window (`211`) on `[F]`.
    if !partner_menu_active
        && ((action_id == 50 && (veh_breakin_tool_mask & VEH_BREAKIN_TOOL_50_BIT) != 0)
            || (action_id == 694 && (veh_breakin_tool_mask & VEH_BREAKIN_TOOL_694_BIT) != 0))
    {
        return Some(PC_ICON_KEY_R);
    }
    // 1. Direct camera / wheel / lockpick / shared-key actions:
    match action_id {
        6 | 7 | 512 | 513 => return Some(PC_ICON_MOUSE_MOVE),
        13 | 14 | 773 | 774 => return Some(PC_ICON_MOUSE_MOVE),
        390 => return Some(PC_ICON_MOUSE_WHEEL),
        // Car Hotwire & Vehicle Break-In native Hold-R (`351..=354` -> `[R]`);
        // single-stick `840..=841` -> `[R]` strictly during vehicle `ltype 1..=3`, else Mouse 2D
        // (keeping non-vehicle world doors & safes `ltype 7/9` untouched).
        351 | 352 | 353 | 354 => return Some(PC_ICON_KEY_R),
        840 | 841 => {
            return Some(if veh_breakin_lp_active {
                PC_ICON_KEY_R
            } else {
                PC_ICON_MOUSE_MOVE
            });
        }
        // 2. Shared keys dispatched by `SharedKeyLogic` (`special` fields synced from visible actions):
        91 | 102 | 106 | 109 | 784 | 832 => {
            return Some(pc_icon_for_input_cond(cfg.special.g_action));
        }
        50 | 169 => {
            let f = if cfg.special.enter_exit_veh != InputCond::None {
                cfg.special.enter_exit_veh
            } else {
                cfg.special.enter_exit_veh_alt
            };
            return Some(pc_icon_for_input_cond(f));
        }
        168 | 191 | 851 => {
            return Some(pc_icon_for_input_cond(cfg.special.headlight_roof));
        }
        _ => {}
    }
    // 3. Live bipolar & mouse-driven analog axes (`cfg.axes`, single source of truth):
    if let Some(ax) = cfg.axes.iter().find(|a| a.action_id == action_id) {
        return Some(pc_icon_for_axis_spec(
            ax.neg_primary,
            ax.pos_primary,
            ax.mouse_axis,
        ));
    }
    // 4. Rebindable digital bindings (`pc_kbm_config::default_digital_bindings`):
    if let Some(cond) = cfg.lookup_action_cond(action_id) {
        return Some(pc_icon_for_input_cond(cond));
    }
    // 5. Unnamed contextual/script/minigame digital fallbacks (`UNNAMED_P_DIGITAL_FALLBACKS`):
    if let Some(cond) = lookup_unnamed_fallback_cond(action_id) {
        return Some(pc_icon_for_input_cond(cond));
    }
    // 6. Unnamed contextual/minigame analog stick fallbacks (`UNNAMED_P_ANALOG_FALLBACKS`):
    lookup_unnamed_analog_fallback(action_id)
        .map(|(neg, pos, ma)| pc_icon_for_axis_spec(neg, pos, ma))
}

/// Backward-compatible context wrapper (with vehicle break-in flags `0 / false`).
#[allow(dead_code)]
pub fn resolve_pc_icon_for_action_id_with_cfg_full(
    cfg: &KbmConfig,
    action_id: u32,
    partner_menu_active: bool,
    emergency_switch_703: bool,
    kick_door_active: bool,
) -> Option<u32> {
    resolve_pc_icon_for_action_id_with_cfg_ext(
        cfg,
        action_id,
        partner_menu_active,
        emergency_switch_703,
        kick_door_active,
        0,
        false,
    )
}

/// Backward-compatible context wrapper (with `kick_door_active = false`).
#[allow(dead_code)]
pub fn resolve_pc_icon_for_action_id_with_cfg_and_ctx(
    cfg: &KbmConfig,
    action_id: u32,
    partner_menu_active: bool,
    emergency_switch_703: bool,
) -> Option<u32> {
    resolve_pc_icon_for_action_id_with_cfg_ext(
        cfg,
        action_id,
        partner_menu_active,
        emergency_switch_703,
        false,
        0,
        false,
    )
}

/// Single-source-of-truth resolver mapping a RAGE `action_id` to its PC icon ID (`100..=200`)
/// using live Partner Menu, `KICK_DOOR`, and Vehicle Break-In atomic context state.
pub fn resolve_pc_icon_for_action_id_with_cfg(cfg: &KbmConfig, action_id: u32) -> Option<u32> {
    resolve_pc_icon_for_action_id_with_cfg_ext(
        cfg,
        action_id,
        is_partner_menu_active(),
        is_partner_emergency_switch_703(),
        is_kick_door_prompt_active(),
        veh_breakin_tool_prompt_mask(),
        is_veh_breakin_lockpick_kbm_active(),
    )
}

/// Resolves the live PC icon ID (`100..=199`) for a RAGE `action_id` using the current
/// live rebindable configuration + `UNNAMED_P_DIGITAL_FALLBACKS`.
pub fn resolve_pc_icon_for_action_id(action_id: u32) -> Option<u32> {
    let cfg = live_config().read();
    resolve_pc_icon_for_action_id_with_cfg(&cfg, action_id)
}

/// Resolves known ActionGroup names (e.g. `INPUTGROUP_MOVE`, `INPUTGROUP_LOOK`,
/// `INPUTGROUP_FRONTEND_DPAD_ALL`) directly to compound PC icons.
pub fn resolve_pc_icon_for_group_name(name: &str) -> Option<u32> {
    let up = name.trim().to_ascii_uppercase();
    if !up.starts_with("INPUTGROUP_") {
        return None;
    }
    if up.contains("LOCKPICK_SINGLE") {
        return Some(if is_veh_breakin_lockpick_kbm_active() {
            PC_ICON_KEY_R
        } else {
            PC_ICON_MOUSE_MOVE
        });
    }
    if up.contains("LOCKPICK") {
        return Some(PC_ICON_KEY_R);
    }
    if up.contains("LOOK") || up.contains("CAMERA") || up.contains("WHEEL") || up.contains("AIM") {
        return Some(PC_ICON_MOUSE_MOVE);
    }
    if up.contains("DPAD") || up.contains("CURSOR") || up.contains("NAV") {
        return Some(PC_ICON_ARROWS);
    }
    if up.contains("MOVE_LR") || up.contains("TURN_LR") || up.contains("STEER") {
        return Some(PC_ICON_AD);
    }
    if up.contains("VEH_MOVE_UD") {
        return Some(PC_ICON_SHIFT);
    }
    if up.contains("MOVE_UD") {
        return Some(PC_ICON_WS);
    }
    if up.contains("ROLL") {
        return Some(PC_ICON_NUM46);
    }
    if up.contains("PITCH") {
        return Some(PC_ICON_NUM58);
    }
    if up.contains("MOVE") || up.contains("WALK") || up.contains("DRIVE") {
        return Some(PC_ICON_WASD);
    }
    if up.contains("TAB") || up.contains("BUMPER") || up.contains("LB_RB") {
        return Some(PC_ICON_KEY_A + 16); // Q/E tab group
    }
    None
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

static GROUP_HASH_TO_ICON: OnceLock<HashMap<u32, u32>> = OnceLock::new();

fn group_hash_map() -> &'static HashMap<u32, u32> {
    GROUP_HASH_TO_ICON.get_or_init(|| {
        const KNOWN_GROUPS: &[(&str, u32)] = &[
            ("INPUTGROUP_MOVE", PC_ICON_WASD),
            ("INPUTGROUP_LOOK", PC_ICON_MOUSE_MOVE),
            ("INPUTGROUP_WHEEL", PC_ICON_MOUSE_MOVE),
            ("INPUTGROUP_CELLPHONE_NAVIGATE", PC_ICON_ARROWS),
            ("INPUTGROUP_CELLPHONE_NAVIGATE_UD", PC_ICON_ARROWS),
            ("INPUTGROUP_CELLPHONE_NAVIGATE_LR", PC_ICON_ARROWS),
            ("INPUTGROUP_FRONTEND_DPAD_ALL", PC_ICON_ARROWS),
            ("INPUTGROUP_FRONTEND_DPAD_UD", PC_ICON_ARROWS),
            ("INPUTGROUP_FRONTEND_DPAD_LR", PC_ICON_ARROWS),
            ("INPUTGROUP_FRONTEND_LSTICK_ALL", PC_ICON_WASD),
            ("INPUTGROUP_FRONTEND_RSTICK_ALL", PC_ICON_MOUSE_MOVE),
            ("INPUTGROUP_FRONTEND_BUMPERS", PC_ICON_KEY_A + 16),
            ("INPUTGROUP_FRONTEND_TRIGGERS", PC_ICON_MOUSE_WHEEL),
            ("INPUTGROUP_FRONTEND_GENERIC_UD", PC_ICON_ARROWS),
            ("INPUTGROUP_FRONTEND_GENERIC_LR", PC_ICON_ARROWS),
            ("INPUTGROUP_FRONTEND_GENERIC_ALL", PC_ICON_ARROWS),
            ("INPUTGROUP_VEH_MOVE_ALL", PC_ICON_WASD),
            ("INPUTGROUP_VEH_MOVE_LR", PC_ICON_AD),
            ("INPUTGROUP_VEH_MOVE_UD", PC_ICON_SHIFT),
            ("INPUTGROUP_VEH_FLY_ALL", PC_ICON_NUM46),
            ("INPUTGROUP_SCRIPT_LSTICK_ALL", PC_ICON_WASD),
            ("INPUTGROUP_SCRIPT_RSTICK_ALL", PC_ICON_MOUSE_MOVE),
            ("INPUTGROUP_SCRIPT_DPAD_ALL", PC_ICON_ARROWS),
            ("INPUTGROUP_CURSOR", PC_ICON_MOUSE_MOVE),
            ("INPUTGROUP_CURSOR_SCROLL", PC_ICON_MOUSE_WHEEL),
            ("INPUTGROUP_LOCKPICK_LSTICK_ALL", PC_ICON_KEY_R),
            ("INPUTGROUP_LOCKPICK_RSTICK_ALL", PC_ICON_KEY_R),
            ("INPUTGROUP_LOCKPICK_SINGLE_STICK_ALL", PC_ICON_MOUSE_MOVE),
        ];
        let mut m = HashMap::with_capacity(KNOWN_GROUPS.len() * 2 + 4);
        for &(name, icon) in KNOWN_GROUPS {
            m.insert(joaat_lower_bytes(name.as_bytes()), icon);
            m.insert(joaat_exact_bytes(name.as_bytes()), icon);
        }
        // Direct data.rpf M.0x87de1ef8 hashes for car hotwire (Hold R) & single-stick lockpick (Mouse 2D)
        m.insert(0xc5d7_2e5d, PC_ICON_KEY_R);
        m.insert(0x4f6b_0e92, PC_ICON_KEY_R);
        m.insert(0x54be_5b81, PC_ICON_MOUSE_MOVE);
        m
    })
}

/// Resolves a RAGE ActionGroup JOAAT hash to its PC icon ID, dynamically switching
/// `INPUTGROUP_LOCKPICK_SINGLE_STICK_ALL` (`0x54be5b81`) to `[R]` strictly during Vehicle Break-In
/// Lockpick (`ltype 1..=3`) while leaving non-vehicle world doors/safes (`ltype 7/9`) on `[Mouse]`.
pub fn resolve_pc_icon_for_group_hash_val(hash: u32) -> Option<u32> {
    if is_veh_breakin_lockpick_kbm_active()
        && (hash == 0x54be_5b81
            || hash == joaat_lower_bytes(b"INPUTGROUP_LOCKPICK_SINGLE_STICK_ALL")
            || hash == joaat_exact_bytes(b"INPUTGROUP_LOCKPICK_SINGLE_STICK_ALL"))
    {
        return Some(PC_ICON_KEY_R);
    }
    group_hash_map().get(&hash).copied()
}

pub fn resolve_pc_icon_for_action_hash_val_with_cfg(cfg: &KbmConfig, hash: u32) -> Option<u32> {
    // Non-enum `data.rpf` hash-only actions (live `ActionNode`s outside the static 0..857 table):
    // single-source-of-truth parity with their parent rebindable actions (`56` Phone / `74` Wheel).
    match hash {
        HASH_ACTION_PHONE_CAMERA | HASH_ACTION_CELLPHONE_ZOOM => {
            return resolve_pc_icon_for_action_id_with_cfg(cfg, 56);
        }
        HASH_ACTION_WHEEL_SIBLING_LB => {
            return resolve_pc_icon_for_action_id_with_cfg(cfg, 74);
        }
        _ => {}
    }
    let map = action_hash_map();
    if let Some(&aid) = map.get(&hash) {
        return resolve_pc_icon_for_action_id_with_cfg(cfg, aid);
    }
    if map.is_empty() {
        for b in &cfg.digital {
            if joaat_lower_bytes(b.name.as_bytes()) == hash
                || joaat_exact_bytes(b.name.as_bytes()) == hash
            {
                return resolve_pc_icon_for_action_id_with_cfg(cfg, b.action_id);
            }
        }
        for ax in &cfg.axes {
            if joaat_lower_bytes(ax.name.as_bytes()) == hash
                || joaat_exact_bytes(ax.name.as_bytes()) == hash
            {
                return resolve_pc_icon_for_action_id_with_cfg(cfg, ax.action_id);
            }
        }
    }
    None
}

pub fn resolve_pc_icon_for_action_hash_val(hash: u32) -> Option<u32> {
    let cfg = live_config().read();
    resolve_pc_icon_for_action_hash_val_with_cfg(&cfg, hash)
}

/// Resolves an arbitrary `~INPUT_*~` / `INPUTHC_0x*` / `INPUTGROUP_*` token string to PC icon ID.
pub fn resolve_pc_icon_for_token(raw_token: &str) -> Option<u32> {
    let mut t = raw_token.trim();
    if let Some(stripped) = t.strip_prefix('~') {
        t = stripped;
    }
    if let Some(pos) = t.find('~') {
        t = &t[..pos];
    }
    if let Some(pos) = t.find('|') {
        t = &t[..pos];
    }
    t = t.trim();
    if t.is_empty() {
        return None;
    }
    // Direct PC keycap icon token (`~INPUT_PCKEY_<100..199>~`) used by PC Settings keybind rows.
    if let Some(id_str) = strip_prefix_ci(t, "INPUT_PCKEY_") {
        if let Ok(id) = id_str.parse::<u32>() {
            if pc_icon_by_id(id).is_some() {
                return Some(id);
            }
        }
    }
    if let Some(hex) = strip_prefix_ci(t, "INPUTHC_0x") {
        if let Ok(hash) = u32::from_str_radix(hex, 16) {
            if let Some(icon) = resolve_pc_icon_for_action_hash_val(hash) {
                return Some(icon);
            }
        }
    }
    if let Some(hex) = strip_prefix_ci(t, "INPUTGROUPHC_0x") {
        if let Ok(hash) = u32::from_str_radix(hex, 16) {
            if let Some(icon) = resolve_pc_icon_for_group_hash_val(hash) {
                return Some(icon);
            }
        }
    }
    if let Some(gid) = resolve_pc_icon_for_group_name(t) {
        return Some(gid);
    }
    // Check comma-separated compound token (e.g. `INPUT_MOVE_UP_ONLY,INPUT_MOVE_DOWN_ONLY`
    // or `INPUTHC_0x911cb09e,INPUTHC_0x4403f97f` for up/down menu prompt pairs).
    if t.contains(',') {
        let up = t.to_ascii_uppercase();
        if up.contains("MOVE_UP") && up.contains("MOVE_LEFT") {
            return Some(PC_ICON_WASD);
        }
        if up.contains("MOVE_LEFT") && up.contains("MOVE_RIGHT") {
            return Some(PC_ICON_AD);
        }
        if up.contains("MOVE_UP") && up.contains("MOVE_DOWN") {
            return Some(PC_ICON_WS);
        }
        if up.contains("ROLL_LEFT") || up.contains("ROLL_RIGHT") {
            return Some(PC_ICON_NUM46);
        }
        if up.contains("PITCH_UP") || up.contains("PITCH_DOWN") {
            return Some(PC_ICON_NUM58);
        }
        let mut resolved = [0u32; 6];
        let mut rcount = 0usize;
        for part in t.split(',') {
            if rcount >= resolved.len() {
                break;
            }
            if let Some(id) = resolve_pc_icon_for_token(part) {
                resolved[rcount] = id;
                rcount += 1;
            }
        }
        if rcount >= 2 {
            let slice = &resolved[..rcount];
            let has_up = slice.contains(&PC_ICON_UP);
            let has_dn = slice.contains(&PC_ICON_DOWN);
            let has_lt = slice.contains(&PC_ICON_LEFT);
            let has_rt = slice.contains(&PC_ICON_RIGHT);
            if (has_up && has_dn) || (has_lt && has_rt) {
                return Some(PC_ICON_ARROWS);
            }
            let has_w = slice.contains(&(PC_ICON_KEY_A + 22));
            let has_s = slice.contains(&(PC_ICON_KEY_A + 18));
            let has_a = slice.contains(&PC_ICON_KEY_A);
            let has_d = slice.contains(&(PC_ICON_KEY_A + 3));
            if has_w && has_s && has_a && has_d {
                return Some(PC_ICON_WASD);
            }
            if has_w && has_s {
                return Some(PC_ICON_WS);
            }
            if has_a && has_d {
                return Some(PC_ICON_AD);
            }
        }
        if rcount >= 1 {
            return Some(resolved[0]);
        }
    }
    // Direct lookup in RAGE's 858-entry action hash table (supports both lowercase and uppercase).
    let map = action_hash_map();
    let lh = joaat_lower_bytes(t.as_bytes());
    if let Some(&aid) = map.get(&lh) {
        if let Some(icon) = resolve_pc_icon_for_action_id(aid) {
            return Some(icon);
        }
    }
    let eh = joaat_exact_bytes(t.as_bytes());
    if let Some(&aid) = map.get(&eh) {
        if let Some(icon) = resolve_pc_icon_for_action_id(aid) {
            return Some(icon);
        }
    }
    // Strip `_ALT` control-scheme suffix (e.g. `INPUT_VEH_PUSHBIKE_PEDAL_ALT` ->
    // `INPUT_VEH_PUSHBIKE_PEDAL`) so alternate-scheme HUD tutorials display the live PC keycap.
    if let Some(stem) = t.strip_suffix("_ALT").or_else(|| t.strip_suffix("_alt")) {
        if let Some(icon) = resolve_pc_icon_for_token(stem) {
            return Some(icon);
        }
    }
    // Unit-test fallback when EXE isn't loaded (base == 0): match by config binding name.
    if map.is_empty() {
        let up = t.to_ascii_uppercase();
        let cfg = live_config().read();
        for b in &cfg.digital {
            if b.name == up {
                return resolve_pc_icon_for_action_id_with_cfg(&cfg, b.action_id);
            }
        }
        for ax in &cfg.axes {
            if ax.name == up {
                return resolve_pc_icon_for_action_id_with_cfg(&cfg, ax.action_id);
            }
        }
    }
    None
}

/// RAGE's `PromptIconList` output struct (verified from `0x01d87150` / `0x01b4e590` / `0x02a52f3a`):
/// - `+0x00`: `ids: [u32; 6]`
/// - `+0x18`: `count: i32`
/// - `+0x2d..+0x2e`: `valid_mask` (unaligned u16 stored as 2 bytes)
/// - `+0x2f`: `combo_flag: u8`
#[repr(C)]
pub struct PromptIconList {
    pub ids: [u32; 6],
    pub count: i32,
    pub pad1c: [u8; 0x11],
    pub valid_mask_lo: u8,
    pub valid_mask_hi: u8,
    pub combo_flag: u8,
}

unsafe fn rewrite_icon_list_single(out_list: *mut PromptIconList, pc_icon_id: u32) -> i32 {
    if out_list.is_null() {
        return 0;
    }
    unsafe {
        (*out_list).ids[0] = pc_icon_id;
        (*out_list).count = 1;
        (*out_list).valid_mask_lo = 1;
        (*out_list).valid_mask_hi = 0;
        (*out_list).combo_flag = 0;
    }
    1
}

unsafe fn rewrite_icon_list_xbox_fallback(out_list: *mut PromptIconList, count: i32) -> i32 {
    if out_list.is_null() || count <= 0 {
        return count;
    }
    let n = (count as usize).min(6);
    unsafe {
        for i in 0..n {
            let cur = (*out_list).ids[i];
            if cur < PC_ICON_BASE {
                (*out_list).ids[i] = pc_icon_id_for_xbox_fallback(cur);
            }
        }
    }
    count
}

static LOGGED_ICON_SAMPLES: AtomicU32 = AtomicU32::new(0);
static LOGGED_SYM_SAMPLES: AtomicU32 = AtomicU32::new(0);

static DIAG_V_ICON_SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

#[cold]
fn diag_v_icon_log_once(key: String, msg: String) {
    if !kbm_diag_verbose_enabled() {
        return;
    }
    let set = DIAG_V_ICON_SEEN.get_or_init(|| Mutex::new(HashSet::new()));
    let mut guard = set.lock();
    if guard.len() < 800 && guard.insert(key) {
        drop(guard);
        pc_log!("[KBM_ICONS_V] {msg}");
    }
}

#[inline]
unsafe fn snapshot_icon_ids(out_list: *const PromptIconList, cnt: i32) -> Vec<u32> {
    if out_list.is_null() || cnt <= 0 {
        return Vec::new();
    }
    let n = (cnt as usize).min(6);
    let mut v = Vec::with_capacity(n);
    for i in 0..n {
        v.push(unsafe { (*out_list).ids[i] });
    }
    v
}

#[inline]
fn exe_base() -> usize {
    unsafe { GetModuleHandleW(std::ptr::null()) as usize }
}

/// Build-time hook at `0x05b6ca64` (`CallExportJmpBack`, wrapping vtable[0] call to `0x01d87150`).
/// Resolves `~INPUT_*~` / `~ACTION_*~` tokens into live PC keycap icon IDs (`100..=199`) when
/// PC prompt mode is active, or passes untouched Xbox `Main_Button_4..59` when Gamepad is active.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_resolve_prompt_token(
    this_ptr: *mut c_void,
    token_str: *const u8,
    token_len: usize,
    out_list: *mut PromptIconList,
    hint_mode: u32,
    flag1: u8,
    a7: u8,
    a8: u16,
    a9: u8,
) -> i32 {
    let base = exe_base();
    if base == 0 {
        return 0;
    }
    type FnOrig = unsafe extern "system" fn(
        *mut c_void,
        *const u8,
        usize,
        *mut PromptIconList,
        u32,
        u8,
        u8,
        u16,
        u8,
    ) -> i32;
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_RESOLVE_TOKEN_ORIG) };
    let orig_ret = unsafe {
        orig(
            this_ptr, token_str, token_len, out_list, hint_mode, flag1, a7, a8, a9,
        )
    };
    let tok_opt = if !token_str.is_null() && token_len > 0 && token_len <= 160 {
        let slice = unsafe { std::slice::from_raw_parts(token_str, token_len) };
        std::str::from_utf8(slice).ok()
    } else {
        None
    };
    // Direct PC keycap tokens (`~INPUT_PCKEY_<100..199>~`) ALWAYS resolve to PC vector icons
    // even when HUD prompt mode is temporarily set to Xbox, so the PC keybinding list stays clear.
    if let Some(tok) = tok_opt {
        let trimmed = tok.trim().trim_matches('~').trim();
        if let Some(id_str) = strip_prefix_ci(trimmed, "INPUT_PCKEY_") {
            if let Ok(id) = id_str.parse::<u32>() {
                if pc_icon_by_id(id).is_some() {
                    PC_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
                    return unsafe { rewrite_icon_list_single(out_list, id) };
                }
            }
        }
    }
    if !should_show_pc_icons() {
        if orig_ret > 0 {
            XBOX_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
        }
        return orig_ret;
    }
    let orig_ids_v = if kbm_diag_verbose_enabled() {
        unsafe { snapshot_icon_ids(out_list, orig_ret) }
    } else {
        Vec::new()
    };
    let final_ret = if let Some(tok) = tok_opt {
        // When inspecting the Xbox controller diagram inside Settings -> Controls -> Gamepad,
        // keep numeric `INPUT_<n>` controller diagram callouts as authentic Xbox buttons while
        // still displaying PC navigation icons (`Q/E/X/Y/ENTER/BKSP`) on the menu bar.
        let is_xbox_diagram_callout = crate::pc_settings_ui::is_settings_open()
            && !crate::pc_settings_ui::is_kbm_tab_selected()
            && tok
                .strip_prefix("INPUT_")
                .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()));
        if is_xbox_diagram_callout {
            if orig_ret > 0 {
                XBOX_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
            }
            orig_ret
        } else if let Some(pc_id) = resolve_pc_icon_for_token(tok) {
            PC_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
            if kbm_diag_enabled() && LOGGED_ICON_SAMPLES.fetch_add(1, Ordering::Relaxed) < 160 {
                let sym = pc_icon_symbol_name(pc_id).unwrap_or("?");
                pc_log!("[KBM_ICONS] token={tok:?} -> pc_id={pc_id} (pc.input_icons.{sym})");
            }
            if kbm_diag_verbose_enabled() {
                let sym = pc_icon_symbol_name(pc_id).unwrap_or("?");
                diag_v_icon_log_once(
                    format!("tok:{tok}:{pc_id}"),
                    format!("token={tok:?} orig_xbox={orig_ids_v:?} -> pc_id={pc_id} ({sym})"),
                );
            }
            unsafe { rewrite_icon_list_single(out_list, pc_id) }
        } else if orig_ret > 0 {
            PC_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
            let orig0 = unsafe { (*out_list).ids[0] };
            let r = unsafe { rewrite_icon_list_xbox_fallback(out_list, orig_ret) };
            if kbm_diag_enabled() && LOGGED_ICON_SAMPLES.fetch_add(1, Ordering::Relaxed) < 160 {
                let new0 = unsafe { (*out_list).ids[0] };
                let sym = pc_icon_symbol_name(new0).unwrap_or("?");
                pc_log!(
                    "[KBM_ICONS] token={tok:?} fallback xbox={orig0} -> pc_id={new0} (pc.input_icons.{sym})"
                );
            }
            if kbm_diag_verbose_enabled() {
                let out_ids = unsafe { snapshot_icon_ids(out_list, r) };
                diag_v_icon_log_once(
                    format!("tok_fb:{tok}:{out_ids:?}"),
                    format!("token={tok:?} FALLBACK orig_xbox={orig_ids_v:?} -> pc={out_ids:?}"),
                );
            }
            r
        } else {
            orig_ret
        }
    } else if orig_ret > 0 {
        PC_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
        unsafe { rewrite_icon_list_xbox_fallback(out_list, orig_ret) }
    } else {
        orig_ret
    };
    final_ret
}

/// Build-time hook at `0x02271dad`, `0x02272103`, `0x0227220e` (all 3 callers of `0x022d97d0`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_resolve_action_id_icon(
    action_id: i32,
    out_list: *mut PromptIconList,
) -> i32 {
    let base = exe_base();
    if base == 0 {
        return 0;
    }
    type FnOrig = unsafe extern "system" fn(i32, *mut PromptIconList) -> i32;
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_RESOLVE_ACTION_ID_ORIG) };
    let orig_ret = unsafe { orig(action_id, out_list) };
    if !should_show_pc_icons() {
        if orig_ret > 0 {
            XBOX_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
        }
        return orig_ret;
    }
    let orig_ids_v = if kbm_diag_verbose_enabled() {
        unsafe { snapshot_icon_ids(out_list, orig_ret) }
    } else {
        Vec::new()
    };
    if action_id >= 0 {
        if let Some(pc_id) = resolve_pc_icon_for_action_id(action_id as u32) {
            PC_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
            if kbm_diag_enabled() && LOGGED_ICON_SAMPLES.fetch_add(1, Ordering::Relaxed) < 160 {
                let sym = pc_icon_symbol_name(pc_id).unwrap_or("?");
                pc_log!("[KBM_ICONS] action_id={action_id} -> pc_id={pc_id} ({sym})");
            }
            if kbm_diag_verbose_enabled() {
                let sym = pc_icon_symbol_name(pc_id).unwrap_or("?");
                diag_v_icon_log_once(
                    format!("aid:{action_id}:{pc_id}"),
                    format!("action_id={action_id} orig_xbox={orig_ids_v:?} -> pc_id={pc_id} ({sym})"),
                );
            }
            return unsafe { rewrite_icon_list_single(out_list, pc_id) };
        }
    }
    if orig_ret > 0 {
        PC_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
        let r = unsafe { rewrite_icon_list_xbox_fallback(out_list, orig_ret) };
        if kbm_diag_verbose_enabled() {
            let out_ids = unsafe { snapshot_icon_ids(out_list, r) };
            diag_v_icon_log_once(
                format!("aid_fb:{action_id}:{out_ids:?}"),
                format!("action_id={action_id} FALLBACK orig_xbox={orig_ids_v:?} -> pc={out_ids:?}"),
            );
        }
        r
    } else {
        orig_ret
    }
}

/// Build-time hook at `0x02271d2d` (sole caller of `0x022d98a0`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_resolve_action_hash_icon(
    action_hash: u32,
    out_list: *mut PromptIconList,
) -> i32 {
    let base = exe_base();
    if base == 0 {
        return 0;
    }
    type FnOrig = unsafe extern "system" fn(u32, *mut PromptIconList) -> i32;
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_RESOLVE_ACTION_HASH_ORIG) };
    let orig_ret = unsafe { orig(action_hash, out_list) };
    if !should_show_pc_icons() {
        if orig_ret > 0 {
            XBOX_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
        }
        return orig_ret;
    }
    let orig_ids_v = if kbm_diag_verbose_enabled() {
        unsafe { snapshot_icon_ids(out_list, orig_ret) }
    } else {
        Vec::new()
    };
    if let Some(pc_id) = resolve_pc_icon_for_action_hash_val(action_hash) {
        PC_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
        if kbm_diag_verbose_enabled() {
            let aid_opt = action_hash_map().get(&action_hash).copied();
            let sym = pc_icon_symbol_name(pc_id).unwrap_or("?");
            diag_v_icon_log_once(
                format!("ah:{action_hash:08x}:{pc_id}"),
                format!("action_hash=0x{action_hash:08x} aid={aid_opt:?} orig_xbox={orig_ids_v:?} -> pc_id={pc_id} ({sym})"),
            );
        }
        return unsafe { rewrite_icon_list_single(out_list, pc_id) };
    }
    if orig_ret > 0 {
        PC_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
        let r = unsafe { rewrite_icon_list_xbox_fallback(out_list, orig_ret) };
        if kbm_diag_verbose_enabled() {
            let aid_opt = action_hash_map().get(&action_hash).copied();
            let out_ids = unsafe { snapshot_icon_ids(out_list, r) };
            diag_v_icon_log_once(
                format!("ah_fb:{action_hash:08x}:{out_ids:?}"),
                format!("action_hash=0x{action_hash:08x} aid={aid_opt:?} FALLBACK orig_xbox={orig_ids_v:?} -> pc={out_ids:?}"),
            );
        }
        r
    } else {
        orig_ret
    }
}

/// Build-time hook at `0x02260922` and `0x02271d6d` (external callers of `0x022d9d20`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_resolve_group_hash_icon(
    group_hash: u32,
    out_list: *mut PromptIconList,
) -> i32 {
    let base = exe_base();
    if base == 0 {
        return 0;
    }
    type FnOrig = unsafe extern "system" fn(u32, *mut PromptIconList) -> i32;
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_RESOLVE_GROUP_HASH_ORIG) };
    let orig_ret = unsafe { orig(group_hash, out_list) };
    if !should_show_pc_icons() {
        if orig_ret > 0 {
            XBOX_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
        }
        return orig_ret;
    }
    let orig_ids_v = if kbm_diag_verbose_enabled() {
        unsafe { snapshot_icon_ids(out_list, orig_ret) }
    } else {
        Vec::new()
    };
    if let Some(pc_id) = resolve_pc_icon_for_group_hash_val(group_hash) {
        PC_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
        if kbm_diag_verbose_enabled() {
            let sym = pc_icon_symbol_name(pc_id).unwrap_or("?");
            diag_v_icon_log_once(
                format!("gh:{group_hash:08x}:{pc_id}"),
                format!("group_hash=0x{group_hash:08x} orig_xbox={orig_ids_v:?} -> pc_id={pc_id} ({sym})"),
            );
        }
        return unsafe { rewrite_icon_list_single(out_list, pc_id) };
    }
    if orig_ret > 0 {
        PC_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
        let r = unsafe { rewrite_icon_list_xbox_fallback(out_list, orig_ret) };
        if kbm_diag_verbose_enabled() {
            let out_ids = unsafe { snapshot_icon_ids(out_list, r) };
            diag_v_icon_log_once(
                format!("gh_fb:{group_hash:08x}:{out_ids:?}"),
                format!("group_hash=0x{group_hash:08x} FALLBACK orig_xbox={orig_ids_v:?} -> pc={out_ids:?}"),
            );
        }
        r
    } else {
        orig_ret
    }
}

/// RAGE's `ActionHandleList` passed into `0x022d9920` (`handles: [u32; 6]` at `+0x00`, `count: i32` at `+0x18`).
#[repr(C)]
pub struct ActionHandleList {
    pub handles: [u32; 6],
    pub count: i32,
}

/// Build-time hook at `0x02260941` and `0x02271cf5` (external callers of `0x01b4e3d0`, single action handle).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_resolve_handle_icon(
    handle_idx: u16,
    handle_gen: u8,
    out_list: *mut PromptIconList,
    combine: u8,
) -> i32 {
    let base = exe_base();
    if base == 0 {
        return 0;
    }
    type FnOrig = unsafe extern "system" fn(u16, u8, *mut PromptIconList, u8) -> i32;
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_RESOLVE_HANDLE_ORIG) };
    let orig_ret = unsafe { orig(handle_idx, handle_gen, out_list, combine) };
    if !should_show_pc_icons() {
        if orig_ret > 0 {
            XBOX_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
        }
        return orig_ret;
    }
    let orig_ids_v = if kbm_diag_verbose_enabled() {
        unsafe { snapshot_icon_ids(out_list, orig_ret) }
    } else {
        Vec::new()
    };
    let aid_resolved = unsafe { resolve_action_id_from_handle(base, handle_idx, handle_gen) };
    let pc_id_opt = if let Some(aid) = aid_resolved {
        resolve_pc_icon_for_action_id(aid)
    } else if let Some(ahash) = unsafe { resolve_action_hash_from_handle(base, handle_idx, handle_gen) } {
        resolve_pc_icon_for_action_hash_val(ahash)
    } else {
        None
    };
    if let Some(pc_id) = pc_id_opt {
        PC_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
        if kbm_diag_enabled() && LOGGED_ICON_SAMPLES.fetch_add(1, Ordering::Relaxed) < 160 {
            let sym = pc_icon_symbol_name(pc_id).unwrap_or("?");
            pc_log!(
                "[KBM_ICONS] handle({handle_idx},{handle_gen}) -> aid={aid_resolved:?} pc_id={pc_id} ({sym})"
            );
        }
        if kbm_diag_verbose_enabled() {
            let sym = pc_icon_symbol_name(pc_id).unwrap_or("?");
            diag_v_icon_log_once(
                format!("h:{aid_resolved:?}:{pc_id}:{orig_ids_v:?}"),
                format!("handle({handle_idx},{handle_gen}) aid={aid_resolved:?} orig_xbox={orig_ids_v:?} -> pc_id={pc_id} ({sym})"),
            );
        }
        return unsafe { rewrite_icon_list_single(out_list, pc_id) };
    }
    if orig_ret > 0 {
        PC_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
        let r = unsafe { rewrite_icon_list_xbox_fallback(out_list, orig_ret) };
        if kbm_diag_verbose_enabled() {
            let out_ids = unsafe { snapshot_icon_ids(out_list, r) };
            diag_v_icon_log_once(
                format!("h_fb:{aid_resolved:?}:{orig_ids_v:?}:{out_ids:?}"),
                format!("handle({handle_idx},{handle_gen}) aid={aid_resolved:?} FALLBACK orig_xbox={orig_ids_v:?} -> pc={out_ids:?}"),
            );
        }
        r
    } else {
        orig_ret
    }
}

/// Build-time hook at `0x02271cd9` (external caller of `0x022d9920`, multi-handle list).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_resolve_handle_list_icon(
    handle_list: *const ActionHandleList,
    out_list: *mut PromptIconList,
    combine: u8,
) -> i32 {
    let base = exe_base();
    if base == 0 {
        return 0;
    }
    type FnOrig = unsafe extern "system" fn(*const ActionHandleList, *mut PromptIconList, u8) -> i32;
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_RESOLVE_HANDLE_LIST_ORIG) };
    let orig_ret = unsafe { orig(handle_list, out_list, combine) };
    if !should_show_pc_icons() {
        if orig_ret > 0 {
            XBOX_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
        }
        return orig_ret;
    }
    let orig_ids_v = if kbm_diag_verbose_enabled() {
        unsafe { snapshot_icon_ids(out_list, orig_ret) }
    } else {
        Vec::new()
    };
    if !handle_list.is_null() && !out_list.is_null() {
        let hcnt = unsafe { (*handle_list).count }.clamp(0, 6) as usize;
        let mut aids = [u32::MAX; 6];
        let mut found = 0usize;
        for i in 0..hcnt {
            let raw = unsafe { (*handle_list).handles[i] };
            let idx = (raw & 0xFFFF) as u16;
            let hgen = ((raw >> 16) & 0xFF) as u8;
            if let Some(aid) = unsafe { resolve_action_id_from_handle(base, idx, hgen) } {
                aids[found] = aid;
                found += 1;
            }
        }
        if found > 0 {
            let slice = &aids[..found];
            let has = |id: u32| slice.contains(&id);
            let compound = if (has(67) && has(69)) || (has(156) && has(158)) {
                Some(PC_ICON_WASD)
            } else if (has(69) && has(70)) || (has(158) && has(159)) || (has(291) && has(292)) {
                Some(PC_ICON_AD)
            } else if has(67) && has(68) {
                Some(PC_ICON_WS)
            } else if (has(380) && has(381))
                || (has(429) && has(430))
                || (has(382) && has(383))
                || (has(431) && has(432))
            {
                Some(PC_ICON_ARROWS)
            } else if has(219) && has(220) {
                Some(PC_ICON_NUM46)
            } else if has(225) && has(226) {
                Some(PC_ICON_NUM58)
            } else if slice.iter().any(|&a| matches!(a, 351..=354)) {
                Some(PC_ICON_KEY_R)
            } else if slice.iter().any(|&a| matches!(a, 840 | 841)) {
                Some(if is_veh_breakin_lockpick_kbm_active() {
                    PC_ICON_KEY_R
                } else {
                    PC_ICON_MOUSE_MOVE
                })
            } else {
                None
            };
            if let Some(cid) = compound {
                PC_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
                if kbm_diag_verbose_enabled() {
                    let sym = pc_icon_symbol_name(cid).unwrap_or("?");
                    diag_v_icon_log_once(
                        format!("hl_c:{slice:?}:{cid}"),
                        format!("handle_list aids={slice:?} orig_xbox={orig_ids_v:?} -> compound pc_id={cid} ({sym})"),
                    );
                }
                return unsafe { rewrite_icon_list_single(out_list, cid) };
            }
            if orig_ret == 1 || found == 1 {
                if let Some(pc_id) = resolve_pc_icon_for_action_id(slice[0]) {
                    PC_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
                    if kbm_diag_verbose_enabled() {
                        let sym = pc_icon_symbol_name(pc_id).unwrap_or("?");
                        diag_v_icon_log_once(
                            format!("hl_1:{slice:?}:{pc_id}"),
                            format!("handle_list aids={slice:?} orig_xbox={orig_ids_v:?} -> pc_id={pc_id} ({sym})"),
                        );
                    }
                    return unsafe { rewrite_icon_list_single(out_list, pc_id) };
                }
            } else if orig_ret > 1 {
                let n = (orig_ret as usize).min(6);
                let mut rewrote_any = false;
                for i in 0..n {
                    if i < found {
                        if let Some(pc_id) = resolve_pc_icon_for_action_id(slice[i]) {
                            unsafe {
                                (*out_list).ids[i] = pc_id;
                            }
                            rewrote_any = true;
                            continue;
                        }
                    }
                    let cur = unsafe { (*out_list).ids[i] };
                    if cur < PC_ICON_BASE {
                        unsafe {
                            (*out_list).ids[i] = pc_icon_id_for_xbox_fallback(cur);
                        }
                    }
                }
                if rewrote_any {
                    PC_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
                    if kbm_diag_verbose_enabled() {
                        let out_ids = unsafe { snapshot_icon_ids(out_list, orig_ret) };
                        diag_v_icon_log_once(
                            format!("hl_m:{slice:?}:{out_ids:?}"),
                            format!("handle_list aids={slice:?} orig_xbox={orig_ids_v:?} -> multi pc={out_ids:?}"),
                        );
                    }
                    return orig_ret;
                }
            }
            if kbm_diag_verbose_enabled() && orig_ret > 0 {
                let r = unsafe { rewrite_icon_list_xbox_fallback(out_list, orig_ret) };
                let out_ids = unsafe { snapshot_icon_ids(out_list, r) };
                PC_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
                diag_v_icon_log_once(
                    format!("hl_fb:{slice:?}:{out_ids:?}"),
                    format!("handle_list aids={slice:?} FALLBACK orig_xbox={orig_ids_v:?} -> pc={out_ids:?}"),
                );
                return r;
            }
        }
    }
    if orig_ret > 0 {
        PC_ICON_RESOLVES.fetch_add(1, Ordering::Relaxed);
        unsafe { rewrite_icon_list_xbox_fallback(out_list, orig_ret) }
    } else {
        orig_ret
    }
}

/// Build-time hook at `0x02a52f7d` (replacing `call 0x00bb7840(dst_buf, fmt, icon_id)`).
/// When `icon_id >= 100`, formats `"pc.input_icons.<Sym>\0"` directly into `dst_buf`;
/// otherwise calls original `0x00bb7840` (`"platform_xbsx.input_icons.Main_Button_%d"`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_format_icon_symbol(
    dst_buf: *mut u8,
    orig_fmt: *const u8,
    icon_id: i32,
) -> i32 {
    if !dst_buf.is_null() && icon_id >= PC_ICON_BASE as i32 {
        if let Some(sym) = pc_icon_symbol_name(icon_id as u32) {
            let prefix = b"pc.input_icons.";
            let total = prefix.len() + sym.len();
            if total < 60 {
                unsafe {
                    std::ptr::copy_nonoverlapping(prefix.as_ptr(), dst_buf, prefix.len());
                    std::ptr::copy_nonoverlapping(
                        sym.as_ptr(),
                        dst_buf.add(prefix.len()),
                        sym.len(),
                    );
                    *dst_buf.add(total) = 0;
                }
                PC_SYM_FORMATS.fetch_add(1, Ordering::Relaxed);
                if kbm_diag_enabled() && LOGGED_SYM_SAMPLES.fetch_add(1, Ordering::Relaxed) < 32 {
                    pc_log!("[KBM_ICONS] format_sym id={icon_id} -> pc.input_icons.{sym}");
                }
                return total as i32;
            }
        }
    }
    let base = exe_base();
    if base == 0 {
        return 0;
    }
    type FnFmt = unsafe extern "C" fn(*mut u8, *const u8, i32) -> i32;
    let orig: FnFmt = unsafe { std::mem::transmute(base + RVA_FORMAT_STR_ORIG) };
    unsafe { orig(dst_buf, orig_fmt, icon_id) }
}

// ============================================================================
// Programmatic Rebind Helper (used by default-OFF automated test harness only)
// ============================================================================

/// Programmatic rebind helper used by automated hidden-desktop test scripts (`REBIND:49:B`).
pub fn programmatic_rebind_by_token(action_id: u32, secondary: bool, tok: &str) -> bool {
    let Some(cond) = token_to_input_cond(tok, false, false) else {
        return false;
    };
    let swapped = {
        let mut cfg = live_config().write();
        let sw = cfg.rebind_action(action_id, secondary, cond);
        bump_config_generation();
        sw
    };
    let icon_id = pc_icon_for_input_cond(cond);
    let sym = pc_icon_by_id(icon_id).map_or("?", |s| s.sym);
    pc_log!(
        "[KBM_CFG] script_rebind action_id={action_id} slot={} -> {tok} (icon={icon_id} {sym}, swapped={swapped:?})",
        if secondary { "sec" } else { "pri" }
    );
    true
}
