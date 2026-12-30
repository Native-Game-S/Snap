//! Persistent, live-rebindable PC Keyboard & Mouse configuration (`kbm_config.json`),
//! backward-compatible with `kbm_prefs.txt` and `GTA6_MOUSE_SENS` / `GTA6_MOUSE_INVERT_Y` /
//! `GTA6_PROMPT_ICONS` environment overrides.
//!
//! Zero external crate dependencies (hand-written strict JSON serializer & parser) so
//! `--offline --locked` builds stay untouched.

use parking_lot::RwLock;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::pc_kbm::{
    ContextGate, InputCond, KEY_BACKSPACE, KEY_CAPSLOCK, KEY_COMMA, KEY_DELETE, KEY_DOWN, KEY_END,
    KEY_ENTER, KEY_ESCAPE, KEY_HOME, KEY_INSERT, KEY_LALT, KEY_LBRACKET, KEY_LCTRL, KEY_LEFT,
    KEY_LSHIFT, KEY_MINUS, KEY_NUMPAD_ENTER, KEY_NUMPAD0, KEY_NUMPAD1, KEY_NUMPAD2, KEY_NUMPAD3,
    KEY_NUMPAD4, KEY_NUMPAD5, KEY_NUMPAD6, KEY_NUMPAD7, KEY_NUMPAD8, KEY_NUMPAD9, KEY_PAGE_DOWN,
    KEY_PAGE_UP, KEY_PERIOD, KEY_PLUS, KEY_RALT, KEY_RBRACKET, KEY_RCTRL, KEY_RIGHT, KEY_RSHIFT,
    KEY_SPACE, KEY_TAB, KEY_UP, MOUSE_BTN_LEFT, MOUSE_BTN_MIDDLE, MOUSE_BTN_RIGHT, MOUSE_BTN_X1,
    MOUSE_BTN_X2, MouseAxisMode,
};
use crate::pc_log;

pub const CONFIG_VERSION: u32 = 4;
pub const DEFAULT_SENS_WALK: f32 = 0.07;
pub const DEFAULT_SENS_AIM: f32 = 0.05;
pub const DEFAULT_SENS_DRIVE: f32 = 0.07;
pub const MIN_SENS: f32 = 0.005;
pub const MAX_SENS: f32 = 1.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PromptIconMode {
    Auto = 0,
    Pc = 1,
    Xbox = 2,
}

impl PromptIconMode {
    pub fn as_str(self) -> &'static str {
        match self {
            PromptIconMode::Auto => "auto",
            PromptIconMode::Pc => "pc",
            PromptIconMode::Xbox => "xbox",
        }
    }

    #[allow(dead_code)]
    pub fn display_label(self) -> &'static str {
        match self {
            PromptIconMode::Auto => "AUTO",
            PromptIconMode::Pc => "PC",
            PromptIconMode::Xbox => "XBOX",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "0" => Some(PromptIconMode::Auto),
            "pc" | "kbm" | "1" => Some(PromptIconMode::Pc),
            "xbox" | "pad" | "gamepad" | "2" => Some(PromptIconMode::Xbox),
            _ => None,
        }
    }

    #[allow(dead_code)]
    pub fn cycle(self) -> Self {
        match self {
            PromptIconMode::Auto => PromptIconMode::Pc,
            PromptIconMode::Pc => PromptIconMode::Xbox,
            PromptIconMode::Xbox => PromptIconMode::Auto,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BindCategory {
    OnFoot = 0,
    Combat = 1,
    Vehicle = 2,
    AircraftBoat = 3,
    UiMapSkip = 4,
}

impl BindCategory {
    pub const ALL: [BindCategory; 5] = [
        BindCategory::OnFoot,
        BindCategory::Combat,
        BindCategory::Vehicle,
        BindCategory::AircraftBoat,
        BindCategory::UiMapSkip,
    ];

    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            BindCategory::OnFoot => "ON-FOOT",
            BindCategory::Combat => "COMBAT",
            BindCategory::Vehicle => "VEHICLE",
            BindCategory::AircraftBoat => "AIR/BOAT",
            BindCategory::UiMapSkip => "UI/SKIP",
        }
    }
}

/// Live digital action binding (mutable primary/secondary, rebindable in-game or via JSON).
#[derive(Clone, Copy, Debug)]
pub struct LiveDigitalBinding {
    pub action_id: u32,
    pub name: &'static str,
    pub label: &'static str,
    pub category: BindCategory,
    pub user_visible: bool,
    pub primary: InputCond,
    pub secondary: InputCond,
    pub gate: ContextGate,
    pub default_primary: InputCond,
    pub default_secondary: InputCond,
}

/// Live bipolar axis binding (`-1.0..+1.0`), optionally using progressive keyboard ramping
/// (for vehicles: steering, throttle, brake, boat, aircraft) and/or Raw Input relative mouse-delta
/// conversion (`mouse_axis != MouseAxisMode::None`).
#[derive(Clone, Copy, Debug)]
pub struct LiveAxisBinding {
    pub action_id: u32,
    pub name: &'static str,
    pub neg_primary: InputCond,
    pub neg_secondary: InputCond,
    pub pos_primary: InputCond,
    pub pos_secondary: InputCond,
    pub gate: ContextGate,
    /// If `Some(channel_idx)`, smooth keyboard transitions via `VehicleKeyboardRamp` channel.
    pub ramp_channel: Option<u8>,
    /// Optional Raw Input mouse-delta analog axis driver (rate-invariant normalized `-1.0..+1.0`).
    pub mouse_axis: MouseAxisMode,
}

/// Special-handled shared keys that can ALSO be rebound by the user (and mirrored into prompts).
#[derive(Clone, Copy, Debug)]
pub struct SpecialKeys {
    pub enter_exit_veh: InputCond,
    pub enter_exit_veh_alt: InputCond,
    pub g_action: InputCond,
    pub headlight_roof: InputCond,
}

impl Default for SpecialKeys {
    fn default() -> Self {
        Self {
            enter_exit_veh: InputCond::Key(b'F' as u16),
            enter_exit_veh_alt: InputCond::None,
            g_action: InputCond::Key(b'G' as u16),
            headlight_roof: InputCond::Key(b'H' as u16),
        }
    }
}

#[derive(Clone, Debug)]
pub struct KbmConfig {
    pub version: u32,
    pub sens_walk: f32,
    pub sens_aim: f32,
    pub sens_drive: f32,
    pub invert_y: bool,
    pub prompt_mode: PromptIconMode,
    pub keybind_hud_enabled: bool,
    pub digital: Vec<LiveDigitalBinding>,
    pub axes: Vec<LiveAxisBinding>,
    pub special: SpecialKeys,
    /// Map of `action_id -> index in self.digital` for O(1) prompt/rebind lookup.
    pub action_index: BTreeMap<u32, usize>,
}

#[allow(clippy::too_many_arguments)]
const fn d(
    action_id: u32,
    name: &'static str,
    label: &'static str,
    category: BindCategory,
    user_visible: bool,
    primary: InputCond,
    secondary: InputCond,
    gate: ContextGate,
) -> LiveDigitalBinding {
    LiveDigitalBinding {
        action_id,
        name,
        label,
        category,
        user_visible,
        primary,
        secondary,
        gate,
        default_primary: primary,
        default_secondary: secondary,
    }
}

/// Ramp channel indices for `VehicleKeyboardRamp`.
pub const RAMP_CH_STEER: u8 = 0;
pub const RAMP_CH_THROTTLE: u8 = 1;
pub const RAMP_CH_BRAKE: u8 = 2;
pub const RAMP_CH_PITCH: u8 = 3;
pub const RAMP_CH_ROLL: u8 = 4;
#[allow(dead_code)]
pub const RAMP_CH_YAW: u8 = 5;
pub const RAMP_CH_COUNT: usize = 6;

pub fn default_digital_bindings() -> Vec<LiveDigitalBinding> {
    use BindCategory::*;
    use ContextGate::*;
    use InputCond::*;

    vec![
        // ===================== 1. ON-FOOT LOCOMOTION & CAMERA =====================
        d(67, "INPUT_MOVE_UP_ONLY", "Move Forward", OnFoot, true, Key(b'W' as u16), None, Always),
        d(68, "INPUT_MOVE_DOWN_ONLY", "Move Backward", OnFoot, true, Key(b'S' as u16), None, Always),
        d(69, "INPUT_MOVE_LEFT_ONLY", "Move Left", OnFoot, true, Key(b'A' as u16), None, Always),
        d(70, "INPUT_MOVE_RIGHT_ONLY", "Move Right", OnFoot, true, Key(b'D' as u16), None, Always),
        d(48, "INPUT_SPRINT", "Sprint", OnFoot, true, Key(KEY_LSHIFT), Key(KEY_RSHIFT), World3D),
        d(49, "INPUT_JUMP", "Jump / Climb", OnFoot, true, Key(KEY_SPACE), None, World3D),
        d(71, "INPUT_DUCK", "Crouch / Stealth", OnFoot, true, Key(KEY_LCTRL), Key(KEY_RCTRL), World3D),
        d(86, "INPUT_COVER", "Take Cover", OnFoot, true, Key(b'Q' as u16), None, World3D),
        d(77, "INPUT_PICKUP", "Interact / Pickup", OnFoot, true, Key(b'E' as u16), None, World3D),
        d(101, "INPUT_CONTEXT", "Context Action", OnFoot, false, Key(b'E' as u16), None, World3D),
        d(50, "INPUT_ENTER", "Enter / Exit Vehicle", OnFoot, true, Key(b'F' as u16), None, NotUiOverlay),
        d(1, "INPUT_NEXT_CAMERA", "Cycle Camera", OnFoot, true, KeyNoShift(b'V' as u16), None, NotUiOverlay),
        d(2, "INPUT_PREV_CAMERA", "Prev Camera", OnFoot, false, ShiftPlus(b'V' as u16), None, NotUiOverlay),
        d(3, "INPUT_SWITCH_CAMERA", "Switch Camera", OnFoot, false, KeyNoShift(b'V' as u16), None, NotUiOverlay),
        d(55, "INPUT_LOOK_BEHIND", "Look Behind", OnFoot, true, Key(b'C' as u16), None, World3D),
        d(56, "INPUT_PHONE", "Open Phone", OnFoot, true, Key(KEY_UP), None, World3D),
        d(58, "INPUT_PHONE_CAMERA_TAP", "Phone Camera", OnFoot, false, Key(KEY_UP), None, World3D),
        d(59, "INPUT_SPECIAL_ABILITY", "Special Ability", OnFoot, true, Key(KEY_CAPSLOCK), None, World3D),
        d(40, "INPUT_CHARACTER_WHEEL", "Switch Character / Partner Menu", OnFoot, true, Key(KEY_LALT), None, NotUiOverlay),
        d(41, "INPUT_SELECT_CHARACTER_MICHAEL", "Switch Character (Mouse)", OnFoot, false, None, None, NotUiOverlay),
        d(42, "INPUT_SELECT_CHARACTER_FRANKLIN", "Show Switch / Partner Menu", OnFoot, false, Key(KEY_LALT), None, NotUiOverlay),
        d(105, "INPUT_DIVE", "Dive / Swim Down", OnFoot, true, Key(KEY_SPACE), Key(KEY_LCTRL), World3D),
        d(724, "INPUT_SWIM_SPRINT", "Swim Sprint", OnFoot, false, Key(KEY_LSHIFT), Key(KEY_RSHIFT), World3D),
        d(112, "INPUT_VEH_CIN_CAM", "Focus / Interest", OnFoot, true, Key(b'B' as u16), None, World3D),
        d(129, "INPUT_HUD_SPECIAL", "Expand Radar", OnFoot, true, Key(b'Z' as u16), None, NotUiOverlay),
        d(130, "INPUT_HUD_SPECIAL_HOLD", "HUD Info", OnFoot, false, Key(b'Z' as u16), None, NotUiOverlay),
        d(138, "INPUT_CINEMATIC_SLOWMO", "Cinematic Cam", OnFoot, false, Key(b'B' as u16), None, World3D),
        d(604, "INPUT_FEED_INTERACT", "Feed Interact", OnFoot, false, Key(b'Y' as u16), None, World3D),
        // Contextual prompts (`147..153`, `528..542`)
        d(147, "INPUT_CONTEXT_A", "Prompt A", OnFoot, false, Key(b'E' as u16), None, World3D),
        d(148, "INPUT_CONTEXT_B", "Prompt B", OnFoot, false, Key(b'Q' as u16), None, World3D),
        d(149, "INPUT_CONTEXT_X", "Prompt X", OnFoot, false, Key(b'R' as u16), None, World3D),
        d(150, "INPUT_CONTEXT_Y", "Prompt Y", OnFoot, false, Key(b'F' as u16), None, World3D),
        d(151, "INPUT_CONTEXT_LT", "Prompt LT", OnFoot, false, MouseBtn(MOUSE_BTN_RIGHT), None, World3D),
        d(152, "INPUT_CONTEXT_RT", "Prompt RT", OnFoot, false, MouseBtn(MOUSE_BTN_LEFT), None, World3D),
        d(153, "INPUT_CONTEXT_ACTION", "Prompt Action", OnFoot, false, Key(b'E' as u16), None, World3D),
        d(528, "INPUT_INTERACT_LOCKON", "Interact Focus", OnFoot, false, MouseBtn(MOUSE_BTN_RIGHT), None, World3D),
        d(529, "INPUT_INTERACT_LOCKON_TOGGLE", "Interact Toggle", OnFoot, false, Key(b'T' as u16), None, World3D),
        d(530, "INPUT_INTERACT_LOCKON_CONTEXT_TOGGLE", "Interact Ctx Toggle", OnFoot, false, Key(b'T' as u16), None, World3D),
        d(531, "INPUT_INTERACT_LOCKON_VEH", "Veh Interact Focus", OnFoot, false, MouseBtn(MOUSE_BTN_RIGHT), None, World3D),
        d(532, "INPUT_INTERACT_LOCKON_NEG", "Interact Negative", OnFoot, false, Key(b'Q' as u16), None, World3D),
        d(533, "INPUT_INTERACT_LOCKON_POS", "Interact Positive", OnFoot, false, Key(b'E' as u16), None, World3D),
        d(534, "INPUT_INTERACT_LOCKON_NEG_ALT", "Interact Alt Neg", OnFoot, false, Key(b'Z' as u16), None, World3D),
        d(535, "INPUT_INTERACT_LOCKON_POS_ALTERNATE", "Interact Alt Pos", OnFoot, false, Key(b'E' as u16), None, World3D),
        d(537, "INPUT_INTERACT_LOCKON_Y", "Interact Y", OnFoot, false, Key(b'F' as u16), None, World3D),
        d(538, "INPUT_INTERACT_LOCKON_A", "Interact A", OnFoot, false, Key(KEY_SPACE), KeyNoAlt(KEY_ENTER), World3D),
        d(539, "INPUT_INTERACT_LOCKON_NEXT", "Interact Next", OnFoot, false, WheelDown, None, World3DWeaponCycle),
        d(540, "INPUT_INTERACT_LOCKON_PREV", "Interact Prev", OnFoot, false, WheelUp, None, World3DWeaponCycle),
        d(541, "INPUT_INTERACT_NEG", "Dialogue Neg", OnFoot, false, Key(b'Q' as u16), None, World3D),
        d(542, "INPUT_INTERACT_POS", "Dialogue Pos", OnFoot, false, Key(b'E' as u16), None, World3D),
        d(547, "INPUT_INTERACT_LOCKON_STUDY_BINOCULARS", "Study / Binoculars", OnFoot, false, Key(b'Q' as u16), None, World3D),
        d(85, "INPUT_TAG_TARGET", "Tag Target", OnFoot, false, Key(KEY_RIGHT), None, World3D),
        d(124, "INPUT_PLAYER_MENU", "Player Menu", OnFoot, false, Key(KEY_LEFT), None, World3D),
        d(588, "INPUT_DROP", "Drop Carried Item", OnFoot, false, KeyNoAlt(KEY_ENTER), None, World3D),
        d(836, "INPUT_SHOVE", "Shove / Push Vehicle", OnFoot, false, Key(b'R' as u16), None, World3D),
        d(834, "INPUT_WEAPON_SPECIAL_THREE", "Weapon Special 3", Combat, false, Key(KEY_LEFT), None, World3D),
        // Scripted scene / inspection / minigame / dance / arcade actions (match `pc_icon_id_for_xbox_fallback` 1:1)
        d(667, "INPUT_MINIGAME_FISHING_MANUAL_REEL_IN", "Fishing Reel In", OnFoot, false, Key(b'R' as u16), None, World3D),
        d(701, "INPUT_SCRIPT_RUP", "Script Y (F)", OnFoot, false, Key(b'F' as u16), None, World3D),
        d(702, "INPUT_SCRIPT_RDOWN", "Script A (Enter)", OnFoot, false, KeyNoAlt(KEY_ENTER), Key(KEY_SPACE), World3D),
        d(703, "INPUT_SCRIPT_RLEFT", "Script X (R)", OnFoot, false, Key(b'R' as u16), None, World3D),
        d(704, "INPUT_SCRIPT_RRIGHT", "Script B (Esc)", OnFoot, false, Key(KEY_ESCAPE), Key(KEY_BACKSPACE), World3D),
        d(705, "INPUT_SCRIPT_LB", "Script LB (Q)", OnFoot, false, Key(b'Q' as u16), None, World3D),
        d(706, "INPUT_SCRIPT_RB", "Script RB (E)", OnFoot, false, Key(b'E' as u16), None, World3D),
        d(707, "INPUT_SCRIPT_LT", "Script LT (RMB)", OnFoot, false, MouseBtn(MOUSE_BTN_RIGHT), None, World3D),
        d(708, "INPUT_SCRIPT_RT", "Script RT (LMB)", OnFoot, false, MouseBtn(MOUSE_BTN_LEFT), None, World3D),
        d(709, "INPUT_SCRIPT_LS", "Script LS (Ctrl)", OnFoot, false, Key(KEY_LCTRL), Key(KEY_RCTRL), World3D),
        d(710, "INPUT_SCRIPT_RS", "Script RS (C)", OnFoot, false, Key(b'C' as u16), None, World3D),
        d(711, "INPUT_SCRIPT_PAD_UP", "Script Up", OnFoot, false, Key(KEY_UP), None, World3D),
        d(712, "INPUT_SCRIPT_PAD_DOWN", "Script Down", OnFoot, false, Key(KEY_DOWN), None, World3D),
        d(713, "INPUT_SCRIPT_PAD_LEFT", "Script Left", OnFoot, false, Key(KEY_LEFT), None, World3D),
        d(714, "INPUT_SCRIPT_PAD_RIGHT", "Script Right", OnFoot, false, Key(KEY_RIGHT), None, World3D),
        d(715, "INPUT_SCRIPT_SELECT", "Script Select", OnFoot, false, Key(KEY_TAB), None, World3D),
        d(725, "INPUT_DANCE", "Dance", OnFoot, false, MouseBtn(MOUSE_BTN_RIGHT), None, World3D),
        d(729, "INPUT_DANCE_FLOURISH", "Dance Flourish", OnFoot, false, Key(b'R' as u16), None, World3D),
        d(730, "INPUT_DANCE_MOVE_A", "Dance Move A", OnFoot, false, Key(KEY_LCTRL), Key(KEY_RCTRL), World3D),
        d(731, "INPUT_DANCE_MOVE_B", "Dance Move B", OnFoot, false, MouseBtn(MOUSE_BTN_RIGHT), None, World3D),
        d(732, "INPUT_DANCE_MOVE_C", "Dance Move C", OnFoot, false, Key(b'R' as u16), None, World3D),
        d(733, "INPUT_DANCE_MOVE_D", "Dance Move D", OnFoot, false, Key(b'Q' as u16), None, World3D),
        d(749, "INPUT_MINIGAME_ARCADE_HUNTER_RELOAD", "Arcade Reload", OnFoot, false, MouseBtn(MOUSE_BTN_RIGHT), Key(b'R' as u16), World3D),
        d(750, "INPUT_MINIGAME_ARCADE_HUNTER_SHOOT", "Arcade Shoot", OnFoot, false, MouseBtn(MOUSE_BTN_LEFT), None, World3D),
        d(753, "INPUT_MINIGAME_ARCADE_HUNTER_WEAPON_NEXT", "Arcade Wep Next", OnFoot, false, Key(b'Q' as u16), None, World3D),
        d(754, "INPUT_MINIGAME_ARCADE_HUNTER_WEAPON_PREV", "Arcade Wep Prev", OnFoot, false, Key(b'E' as u16), None, World3D),
        d(755, "INPUT_MINIGAME_ARCADE_TWINSHOOTER_RELOAD", "TwinShoot Reload", OnFoot, false, Key(b'Q' as u16), Key(b'R' as u16), World3D),
        d(756, "INPUT_MINIGAME_ARCADE_TWINSHOOTER_POWER", "TwinShoot Power", OnFoot, false, MouseBtn(MOUSE_BTN_RIGHT), None, World3D),
        d(757, "INPUT_MINIGAME_ARCADE_TWINSHOOTER_WEAPON_NEXT", "TwinShoot Wep", OnFoot, false, Key(b'E' as u16), None, World3D),
        d(797, "INPUT_MINIGAME_ACTION", "Minigame Action", OnFoot, false, KeyNoAlt(KEY_ENTER), Key(KEY_SPACE), World3D),
        d(807, "INPUT_MINIGAME_ARCADE_SURVIVOR_SPRINT", "Arcade Sprint", OnFoot, false, Key(b'C' as u16), Key(KEY_LSHIFT), World3D),
        d(808, "INPUT_MINIGAME_ARCADE_SURVIVOR_PICKUP", "Arcade Pickup", OnFoot, false, KeyNoAlt(KEY_ENTER), Key(KEY_SPACE), World3D),
        d(809, "INPUT_MINIGAME_ARCADE_SURVIVOR_MEDKIT", "Arcade Medkit", OnFoot, false, Key(b'E' as u16), None, World3D),
        d(810, "INPUT_MINIGAME_ARCADE_PAUSE", "Arcade Pause", OnFoot, false, Key(KEY_TAB), None, World3D),

        // ===================== 2. COMBAT & WEAPONS =====================
        d(51, "INPUT_ATTACK", "Fire / Attack", Combat, true, MouseBtn(MOUSE_BTN_LEFT), None, World3D),
        d(52, "INPUT_AIM", "Aim Weapon", Combat, true, MouseBtn(MOUSE_BTN_RIGHT), None, World3D),
        d(53, "INPUT_DRAW_WEAPON", "Draw Weapon", Combat, false, MouseBtn(MOUSE_BTN_LEFT), None, World3D),
        d(89, "INPUT_RELOAD", "Reload", Combat, true, Key(b'R' as u16), None, World3D),
        d(74, "INPUT_OPEN_WHEEL_MENU", "Weapon Wheel", Combat, true, Key(KEY_TAB), None, NotUiOverlay),
        // Weapon-wheel & quick-holster LB siblings (`72` INPUT_TOGGLE_HOLSTER 200ms tap, `73` veh
        // holster 200ms tap, `75` wheel hold sibling) unified with `74` on Tab and atomically
        // mirrored in `sync_derived_bindings` so they never collide with `Q` (`86` Cover / `[Q]`
        // contextual prompts).
        d(72, "INPUT_TOGGLE_HOLSTER", "Quick Holster", Combat, false, Key(KEY_TAB), None, World3D),
        d(73, "INPUT_TOGGLE_HOLSTER_ALT", "Veh Quick Holster", Combat, false, Key(KEY_TAB), None, World3D),
        d(75, "INPUT_OPEN_WHEEL_MENU_HOLD", "Weapon Wheel Hold", Combat, false, Key(KEY_TAB), None, NotUiOverlay),
        d(25, "INPUT_SELECT_ITEM_WHEEL", "Item Wheel", Combat, true, Key(b'I' as u16), None, NotUiOverlay),
        d(36, "INPUT_SELECT_NEXT_WEAPON", "Next Weapon", Combat, true, WheelDown, None, World3DWeaponCycle),
        d(37, "INPUT_SELECT_PREV_WEAPON", "Prev Weapon", Combat, true, WheelUp, None, World3DWeaponCycle),
        d(467, "INPUT_NEXT_WEAPON", "Cycle Weapon Next", Combat, false, WheelDown, None, World3DWeaponCycle),
        d(466, "INPUT_PREV_WEAPON", "Cycle Weapon Prev", Combat, false, WheelUp, None, World3DWeaponCycle),
        // `87` (`0x16f0c00f`, `INPUT_COVER_AIM`) is bound in `P.bin` to `RB` (Default/Classic) or
        // `LB` (Southpaw) — ALWAYS identical to `86 INPUT_COVER` (`0xde794e3e`), never `LT` (`52`).
        // `prompts.meta` `0xdd6f8318` (87) & `0x58a4ad48` (86) are checked together at EXE
        // `0x00494a56..0x00494a7c` to enter/switch cover; binding 87 to RMB caused aiming to snap
        // into cover. Mirror 87 from 86 (`Q`) instead of 52 (`RMB`).
        d(87, "INPUT_COVER_AIM", "Cover Tap", Combat, false, Key(b'Q' as u16), None, World3D),
        d(95, "INPUT_ACCURATE_AIM", "Steady / Zoom Aim", Combat, true, Key(KEY_LSHIFT), Key(KEY_RSHIFT), World3D),
        d(103, "INPUT_WEAPON_SPECIAL", "Weapon Special", Combat, true, Key(b'X' as u16), None, World3D),
        d(104, "INPUT_WEAPON_SPECIAL_TWO", "Weapon Attachment", Combat, false, Key(b'H' as u16), None, World3D),
        d(108, "INPUT_WEAPON_SUB_ACTION", "Weapon Sub-Action", Combat, false, Key(b'E' as u16), None, World3D),
        d(109, "INPUT_QUICK_THROW", "Quick Throw / Drop", Combat, true, Key(b'G' as u16), None, World3D),
        d(111, "INPUT_THROW_CANCEL", "Cancel Throw", Combat, false, Key(b'X' as u16), None, World3D),
        d(121, "INPUT_THROWABLE_ACTION", "Throwable Action", Combat, true, MouseBtn(MOUSE_BTN_MIDDLE), None, World3D),
        d(24, "INPUT_SELECT_NEXT_WHEEL", "Next Wheel Tab", Combat, false, WheelDown, None, WheelNoQuickItem),
        // Direct weapon slots 1..9
        d(364, "INPUT_SELECT_WEAPON_UNARMED", "Slot 1 (Unarmed)", Combat, false, Key(b'1' as u16), None, World3D),
        d(365, "INPUT_SELECT_WEAPON_MELEE", "Slot 2 (Melee)", Combat, false, Key(b'2' as u16), None, World3D),
        d(366, "INPUT_SELECT_WEAPON_HANDGUN", "Slot 3 (Handgun)", Combat, false, Key(b'3' as u16), None, World3D),
        d(367, "INPUT_SELECT_WEAPON_SHOTGUN", "Slot 4 (Shotgun)", Combat, false, Key(b'4' as u16), None, World3D),
        d(368, "INPUT_SELECT_WEAPON_SMG", "Slot 5 (SMG)", Combat, false, Key(b'5' as u16), None, World3D),
        d(369, "INPUT_SELECT_WEAPON_AUTO_RIFLE", "Slot 6 (Rifle)", Combat, false, Key(b'6' as u16), None, World3D),
        d(370, "INPUT_SELECT_WEAPON_SNIPER", "Slot 7 (Sniper)", Combat, false, Key(b'7' as u16), None, World3D),
        d(371, "INPUT_SELECT_WEAPON_HEAVY", "Slot 8 (Heavy)", Combat, false, Key(b'8' as u16), None, World3D),
        d(372, "INPUT_SELECT_WEAPON_SPECIAL", "Slot 9 (Special)", Combat, false, Key(b'9' as u16), None, World3D),
        // Quick-Select Wheel internal controls
        d(775, "INPUT_HUD_QUICK_SELECT_NEXT_WHEEL", "Wheel Switch Tab", Combat, false, Key(b'E' as u16), Key(b'I' as u16), WheelOnly),
        d(776, "INPUT_HUD_QUICK_SELECT_NEXT_ITEM", "Wheel Next Item", Combat, false, WheelDown, None, WheelOnly),
        d(777, "INPUT_HUD_QUICK_SELECT_PREV_ITEM", "Wheel Prev Item", Combat, false, WheelUp, None, WheelOnly),
        d(778, "INPUT_HUD_QUICK_SELECT_QUICK_USE_PRIMARY", "Wheel Use LMB", Combat, false, MouseBtn(MOUSE_BTN_LEFT), None, WheelOnly),
        d(779, "INPUT_HUD_QUICK_SELECT_QUICK_USE_SECONDARY", "Wheel Use RMB", Combat, false, MouseBtn(MOUSE_BTN_RIGHT), None, WheelOnly),
        d(780, "INPUT_HUD_QUICK_SELECT_QUICK_USE_RDOWN", "Wheel Use A", Combat, false, Key(KEY_SPACE), None, WheelOnly),
        d(781, "INPUT_HUD_QUICK_SELECT_QUICK_USE_RRIGHT", "Wheel Use B", Combat, false, Key(b'F' as u16), None, WheelOnly),
        d(789, "INPUT_HUD_QUICK_SELECT_TOGGLE_STATS", "Wheel Stats", Combat, false, Key(b'Z' as u16), None, WheelOnly),
        d(793, "INPUT_HUD_QUICK_SELECT_STICK_LEFT", "Wheel Left", Combat, false, Key(b'A' as u16), None, WheelOnly),
        d(794, "INPUT_HUD_QUICK_SELECT_STICK_RIGHT", "Wheel Right", Combat, false, Key(b'D' as u16), None, WheelOnly),
        d(795, "INPUT_HUD_QUICK_SELECT_STICK_UP", "Wheel Up", Combat, false, Key(b'W' as u16), None, WheelOnly),
        d(796, "INPUT_HUD_QUICK_SELECT_STICK_DOWN", "Wheel Down", Combat, false, Key(b'S' as u16), None, WheelOnly),
        d(799, "INPUT_HUD_QUICK_SELECT_AUDIO_UP", "Wheel Audio Up", Combat, false, Key(KEY_UP), None, WheelOnly),
        d(800, "INPUT_HUD_QUICK_SELECT_AUDIO_DOWN", "Wheel Audio Dn", Combat, false, Key(KEY_DOWN), None, WheelOnly),
        d(824, "INPUT_HUD_QUICK_SELECT_TOGGLE_STATS_ALT", "Wheel Stats Alt", Combat, false, Key(KEY_LCTRL), Key(b'C' as u16), WheelOnly),
        d(827, "INPUT_HUD_QUICK_SELECT_AUDIO_VOLUME_CYCLE", "Wheel Vol Cycle", Combat, false, Key(b'F' as u16), None, WheelOnly),
        d(828, "INPUT_HUD_QUICK_SELECT_AUDIO_SELECTION_PREV", "Wheel Audio Prev", Combat, false, Key(b'Q' as u16), None, WheelOnly),
        d(829, "INPUT_HUD_QUICK_SELECT_AUDIO_SELECTION_NEXT", "Wheel Audio Next", Combat, false, Key(b'E' as u16), None, WheelOnly),
        d(847, "INPUT_HUD_QUICK_SELECT_AUDIO_TRACK_SKIP", "Wheel Track Skip", Combat, false, MouseBtn(MOUSE_BTN_RIGHT), None, WheelOnly),
        d(848, "INPUT_HUD_QUICK_SELECT_AUDIO_TRACK_REVERSE", "Wheel Track Rev", Combat, false, MouseBtn(MOUSE_BTN_LEFT), None, WheelOnly),
        // Melee & Grapple (`308..312/315/316` stay World3DUnarmed so firearms never punch on LMB
        // while unarmed fists AND `GROUP_MELEE` weapons stay enabled; RT-based `313/317` &
        // grapple-only `321..324` use World3D so stealth grab `[LMB] 抓住` and grapple attacks
        // work even if the ped holds/carries a weapon, matching Xbox RT semantics).
        d(308, "INPUT_MELEE_ATTACK_RESIST", "Melee Resist / Hold", Combat, false, MouseBtn(MOUSE_BTN_LEFT), None, World3DUnarmed),
        d(309, "INPUT_MELEE_ATTACK", "Melee Attack / Resist", Combat, true, MouseBtn(MOUSE_BTN_LEFT), None, World3DUnarmed),
        d(310, "INPUT_MELEE_ATTACK_LIGHT", "Melee Light", Combat, false, MouseBtn(MOUSE_BTN_LEFT), None, World3DUnarmed),
        d(311, "INPUT_MELEE_ATTACK_HEAVY", "Melee Heavy", Combat, true, Key(b'R' as u16), None, World3DUnarmed),
        d(312, "INPUT_MELEE_ATTACK_COMBO", "Melee Combo", Combat, false, MouseBtn(MOUSE_BTN_LEFT), None, World3DUnarmed),
        d(313, "INPUT_MELEE_FIRE", "Melee Fire", Combat, false, MouseBtn(MOUSE_BTN_LEFT), None, World3D),
        d(315, "INPUT_MELEE_BLOCK", "Melee Block / Counter", Combat, true, Key(KEY_SPACE), None, World3DUnarmed),
        d(316, "INPUT_MELEE_COUNTER", "Melee Counter", Combat, false, Key(KEY_SPACE), None, World3DUnarmed),
        d(317, "INPUT_MELEE_GRAPPLE", "Melee Grapple", Combat, false, MouseBtn(MOUSE_BTN_LEFT), None, World3D),
        d(321, "INPUT_MELEE_GRAPPLE_ATTACK", "Grapple Attack", Combat, false, MouseBtn(MOUSE_BTN_LEFT), None, World3D),
        d(322, "INPUT_MELEE_GRAPPLE_ATTACK_ALT", "Grapple Attack Alt", Combat, false, MouseBtn(MOUSE_BTN_LEFT), None, World3D),
        d(323, "INPUT_MELEE_GRAPPLE_ATTACK_LIGHT", "Grapple Light", Combat, false, MouseBtn(MOUSE_BTN_LEFT), None, World3D),
        d(324, "INPUT_MELEE_GRAPPLE_ATTACK_HEAVY", "Grapple Heavy", Combat, false, Key(b'R' as u16), None, World3D),
        d(325, "INPUT_MELEE_GRAPPLE_TURN", "Grapple Turn", Combat, false, Key(KEY_LCTRL), Key(KEY_RCTRL), World3D),

        // ===================== 3. VEHICLES (CAR / BIKE) =====================
        // Note: 165/293 Accelerate and 166/294 Brake use VehicleKeyboardRamp in eval_and_commit
        // for progressive throttle/braking, while still registered here for rebinding & icons!
        d(165, "INPUT_VEH_ACCELERATE", "Accelerate", Vehicle, true, Key(b'W' as u16), None, World3DVehicle),
        d(166, "INPUT_VEH_BRAKE", "Brake / Reverse", Vehicle, true, Key(b'S' as u16), None, World3DVehicle),
        d(158, "INPUT_VEH_MOVE_LEFT_ONLY", "Steer Left", Vehicle, true, Key(b'A' as u16), None, World3DVehicle),
        d(159, "INPUT_VEH_MOVE_RIGHT_ONLY", "Steer Right", Vehicle, true, Key(b'D' as u16), None, World3DVehicle),
        // Non-CVehicle lifts/platforms (`ctx[361]` scissor lift) enable 155/156/157 while
        // `in_vehicle == false`; RAGE disables 154..=159/188 on normal foot, so `World3D` is safe.
        d(156, "INPUT_VEH_MOVE_UP_ONLY", "Veh Lean Fwd", Vehicle, true, Key(KEY_LSHIFT), Key(KEY_NUMPAD8), World3D),
        d(157, "INPUT_VEH_MOVE_DOWN_ONLY", "Veh Lean Back", Vehicle, true, Key(KEY_LCTRL), Key(KEY_NUMPAD5), World3D),
        d(291, "INPUT_VEH_CAR_TURN_LEFT_ONLY", "Car Steer Left", Vehicle, false, Key(b'A' as u16), None, World3DVehicle),
        d(292, "INPUT_VEH_CAR_TURN_RIGHT_ONLY", "Car Steer Right", Vehicle, false, Key(b'D' as u16), None, World3DVehicle),
        d(293, "INPUT_VEH_CAR_ACCELERATE", "Car Accelerate", Vehicle, false, Key(b'W' as u16), None, World3DVehicle),
        d(294, "INPUT_VEH_CAR_BRAKE", "Car Brake", Vehicle, false, Key(b'S' as u16), None, World3DVehicle),
        d(170, "INPUT_VEH_HANDBRAKE", "Handbrake", Vehicle, true, Key(KEY_SPACE), None, World3DVehicle),
        d(171, "INPUT_VEH_HANDBRAKE_ALT", "Handbrake Alt", Vehicle, false, Key(KEY_SPACE), None, World3DVehicle),
        d(177, "INPUT_VEH_HORN", "Horn / Siren / Nitrous", Vehicle, true, Key(b'E' as u16), None, World3DVehicle),
        d(168, "INPUT_VEH_HEADLIGHT", "Headlights / Roof", Vehicle, true, Key(b'H' as u16), None, World3DVehicle),
        d(851, "INPUT_VEH_HEADLIGHT_HOLD", "High Beams", Vehicle, false, Key(b'H' as u16), None, World3DVehicle),
        d(191, "INPUT_VEH_ROOF", "Convertible Roof", Vehicle, false, Key(b'H' as u16), None, World3DVehicle),
        d(167, "INPUT_VEH_DUCK", "Duck in Vehicle", Vehicle, true, Key(b'X' as u16), None, World3DVehicle),
        d(173, "INPUT_VEH_NEXT_RADIO", "Next Radio", Vehicle, true, Key(KEY_PERIOD), None, World3DVehicle),
        d(174, "INPUT_VEH_PREV_RADIO", "Prev Radio", Vehicle, true, Key(KEY_COMMA), None, World3DVehicle),
        d(175, "INPUT_VEH_NEXT_RADIO_TRACK", "Next Track", Vehicle, false, Key(KEY_RBRACKET), None, World3DVehicle),
        d(176, "INPUT_VEH_PREV_RADIO_TRACK", "Prev Track", Vehicle, false, Key(KEY_LBRACKET), None, World3DVehicle),
        d(162, "INPUT_VEH_AIM", "Drive-By Aim", Vehicle, true, MouseBtn(MOUSE_BTN_RIGHT), None, World3DVehicle),
        d(163, "INPUT_VEH_ATTACK", "Drive-By Fire", Vehicle, true, MouseBtn(MOUSE_BTN_LEFT), None, World3DVehicle),
        d(164, "INPUT_VEH_RELOAD", "Drive-By Reload", Vehicle, false, Key(b'R' as u16), None, World3DVehicle),
        d(295, "INPUT_VEH_CAR_AIM", "Car Aim", Vehicle, false, MouseBtn(MOUSE_BTN_RIGHT), None, World3DVehicle),
        d(296, "INPUT_VEH_CAR_ATTACK", "Car Fire", Vehicle, false, MouseBtn(MOUSE_BTN_LEFT), None, World3DVehicle),
        d(186, "INPUT_VEH_PASSENGER_AIM", "Passenger Aim", Vehicle, false, MouseBtn(MOUSE_BTN_RIGHT), None, World3DVehicle),
        d(187, "INPUT_VEH_PASSENGER_ATTACK", "Passenger Fire", Vehicle, false, MouseBtn(MOUSE_BTN_LEFT), None, World3DVehicle),
        d(189, "INPUT_VEH_SELECT_NEXT_WEAPON", "Veh Next Weapon", Vehicle, false, WheelDown, None, World3DVehicle),
        d(190, "INPUT_VEH_SELECT_PREV_WEAPON", "Veh Prev Weapon", Vehicle, false, WheelUp, None, World3DVehicle),
        d(192, "INPUT_VEH_JUMP", "Vehicle Jump", Vehicle, false, Key(b'J' as u16), None, World3DVehicle),
        // Xbox L3 vehicle quick-ability / nitrous boost family (`200..=203` in `data.rpf` `P.bin`
        // `0x22cb6512`/`0xcc86baae`, `arb=false`): unified with `177 INPUT_VEH_HORN` on `E` and
        // atomically mirrored in `sync_derived_bindings` so HUD icon `[E]` and trigger match 1:1.
        d(200, "INPUT_VEH_QUICK_ABILITY_TAP", "Veh Ability", Vehicle, false, Key(b'E' as u16), None, World3DVehicle),
        d(201, "INPUT_VEH_QUICK_ABILITY_HOLD", "Veh Ability Hold", Vehicle, false, Key(b'E' as u16), None, World3DVehicle),
        d(202, "INPUT_VEH_QUICK_ABILITY_ALT", "Veh Ability Alt", Vehicle, false, Key(b'E' as u16), None, World3DVehicle),
        d(203, "INPUT_VEH_QUICK_ABILITY_SEC", "Veh Ability Sec", Vehicle, false, Key(b'E' as u16), None, World3DVehicle),
        d(205, "INPUT_VEHICLE_MENU_RDOWN", "Veh Menu Accept", Vehicle, false, KeyNoAlt(KEY_ENTER), None, World3DVehicle),
        d(207, "INPUT_VEHICLE_MENU_RRIGHT", "Veh Menu Back", Vehicle, false, Key(KEY_BACKSPACE), None, World3DVehicle),
        d(208, "INPUT_VEHICLE_MELEE", "Vehicle Melee", Vehicle, true, Key(b'Q' as u16), None, World3DVehicle),
        d(211, "INPUT_VEH_SMASH_WINDOW", "Smash Car Window", Vehicle, true, Key(b'F' as u16), None, World3D),
        d(297, "INPUT_VEH_CAR_BOOST", "Vehicle Boost", Vehicle, true, Key(KEY_LSHIFT), Key(KEY_RSHIFT), World3DVehicle),
        d(765, "INPUT_VEH_RESET", "Reset Vehicle", Vehicle, false, Key(b'R' as u16), None, World3DVehicle),
        // Pushbike (GTA VI default bike scheme reads `_ALT` actions 256/258 -> primary W/LShift;
        // 259 front brake = S w/ progressive ramp, 260 rear brake = Space, 261 bell = E [0x02234020],
        // 262 bunny-hop = J matching 192 [0x02234080] so Space rear-brake release never hops!)
        d(255, "INPUT_VEH_PUSHBIKE_PEDAL", "Bike Pedal", Vehicle, false, Key(b'W' as u16), Key(KEY_UP), World3DVehicle),
        d(256, "INPUT_VEH_PUSHBIKE_PEDAL_ALT", "Bike Pedal Alt", Vehicle, false, Key(b'W' as u16), Key(KEY_UP), World3DVehicle),
        d(257, "INPUT_VEH_PUSHBIKE_SPRINT", "Bike Sprint", Vehicle, false, Key(KEY_LSHIFT), Key(KEY_RSHIFT), World3DVehicle),
        d(258, "INPUT_VEH_PUSHBIKE_SPRINT_ALT", "Bike Sprint Alt", Vehicle, false, Key(KEY_LSHIFT), Key(KEY_CAPSLOCK), World3DVehicle),
        d(259, "INPUT_VEH_PUSHBIKE_FRONT_BRAKE", "Bike Front Brake", Vehicle, false, Key(b'S' as u16), None, World3DVehicle),
        d(260, "INPUT_VEH_PUSHBIKE_REAR_BRAKE", "Bike Rear Brake", Vehicle, false, Key(KEY_SPACE), None, World3DVehicle),
        d(261, "INPUT_VEH_PUSHBIKE_BELL", "Bike Bell", Vehicle, false, Key(b'E' as u16), None, World3DVehicle),
        d(262, "INPUT_VEH_PUSHBIKE_JUMP", "Bike Jump", Vehicle, false, Key(b'J' as u16), None, World3DVehicle),

        // ===================== 4. AIRCRAFT, BOAT, SUB & PARACHUTE =====================
        // Boat
        d(275, "INPUT_VEH_BOAT_TURN_LEFT_ONLY", "Boat Left", AircraftBoat, false, Key(b'A' as u16), None, World3DVehicle),
        d(276, "INPUT_VEH_BOAT_TURN_RIGHT_ONLY", "Boat Right", AircraftBoat, false, Key(b'D' as u16), None, World3DVehicle),
        d(277, "INPUT_VEH_BOAT_ACCELERATE", "Boat Throttle", AircraftBoat, true, Key(b'W' as u16), None, World3DVehicle),
        d(280, "INPUT_VEH_BOAT_BRAKE", "Boat Brake/Rev", AircraftBoat, true, Key(b'S' as u16), None, World3DVehicle),
        d(281, "INPUT_VEH_BOAT_AIM", "Boat Aim", AircraftBoat, false, MouseBtn(MOUSE_BTN_RIGHT), None, World3DVehicle),
        d(282, "INPUT_VEH_BOAT_ATTACK", "Boat Fire", AircraftBoat, false, MouseBtn(MOUSE_BTN_LEFT), None, World3DVehicle),
        // Aircraft (Plane & Heli) - Numpad primary + Arrows secondary (TKL friendly)
        d(178, "INPUT_VEH_FLY_THROTTLE_UP", "Fly Throttle Up", AircraftBoat, true, Key(b'W' as u16), None, World3DVehicle),
        d(179, "INPUT_VEH_FLY_THROTTLE_DOWN", "Fly Throttle Dn", AircraftBoat, true, Key(b'S' as u16), None, World3DVehicle),
        d(180, "INPUT_VEH_PLANE_THROTTLE_UP", "Plane Throttle+", AircraftBoat, false, Key(b'W' as u16), None, World3DVehicle),
        d(181, "INPUT_VEH_PLANE_THROTTLE_DOWN", "Plane Throttle-", AircraftBoat, false, Key(b'S' as u16), None, World3DVehicle),
        d(182, "INPUT_VEH_FLY_YAW_LEFT", "Fly Yaw Left", AircraftBoat, true, Key(b'A' as u16), None, World3DVehicle),
        d(183, "INPUT_VEH_FLY_YAW_RIGHT", "Fly Yaw Right", AircraftBoat, true, Key(b'D' as u16), None, World3DVehicle),
        d(184, "INPUT_VEH_PLANE_YAW_LEFT", "Plane Yaw Left", AircraftBoat, false, Key(b'A' as u16), None, World3DVehicle),
        d(185, "INPUT_VEH_PLANE_YAW_RIGHT", "Plane Yaw Right", AircraftBoat, false, Key(b'D' as u16), None, World3DVehicle),
        d(219, "INPUT_VEH_FLY_ROLL_LEFT_ONLY", "Fly Roll Left", AircraftBoat, true, Key(KEY_NUMPAD4), Key(KEY_LEFT), World3DVehicle),
        d(220, "INPUT_VEH_FLY_ROLL_RIGHT_ONLY", "Fly Roll Right", AircraftBoat, true, Key(KEY_NUMPAD6), Key(KEY_RIGHT), World3DVehicle),
        d(222, "INPUT_VEH_PLANE_ROLL_LEFT_ONLY", "Plane Roll Left", AircraftBoat, false, Key(KEY_NUMPAD4), Key(KEY_LEFT), World3DVehicle),
        d(223, "INPUT_VEH_PLANE_ROLL_RIGHT_ONLY", "Plane Roll Right", AircraftBoat, false, Key(KEY_NUMPAD6), Key(KEY_RIGHT), World3DVehicle),
        d(225, "INPUT_VEH_FLY_PITCH_UP_ONLY", "Fly Pitch Up", AircraftBoat, true, Key(KEY_NUMPAD5), Key(KEY_DOWN), World3DVehicle),
        d(226, "INPUT_VEH_FLY_PITCH_DOWN_ONLY", "Fly Pitch Down", AircraftBoat, true, Key(KEY_NUMPAD8), Key(KEY_UP), World3DVehicle),
        d(228, "INPUT_VEH_PLANE_PITCH_UP_ONLY", "Plane Pitch Up", AircraftBoat, false, Key(KEY_NUMPAD5), Key(KEY_DOWN), World3DVehicle),
        d(229, "INPUT_VEH_PLANE_PITCH_DOWN_ONLY", "Plane Pitch Down", AircraftBoat, false, Key(KEY_NUMPAD8), Key(KEY_UP), World3DVehicle),
        d(230, "INPUT_VEH_FLY_ATTACK", "Aircraft Fire", AircraftBoat, true, MouseBtn(MOUSE_BTN_LEFT), None, World3DVehicle),
        d(231, "INPUT_VEH_PLANE_AIM", "Plane Aim", AircraftBoat, false, MouseBtn(MOUSE_BTN_RIGHT), None, World3DVehicle),
        d(232, "INPUT_VEH_PLANE_ATTACK", "Plane Fire", AircraftBoat, false, MouseBtn(MOUSE_BTN_LEFT), None, World3DVehicle),
        d(241, "INPUT_VEH_HELI_AIM", "Heli Aim", AircraftBoat, false, MouseBtn(MOUSE_BTN_RIGHT), None, World3DVehicle),
        d(233, "INPUT_VEH_FLY_SELECT_NEXT_WEAPON", "Fly Next Weapon", AircraftBoat, false, WheelDown, None, World3DVehicle),
        d(234, "INPUT_VEH_FLY_SELECT_PREV_WEAPON", "Fly Prev Weapon", AircraftBoat, false, WheelUp, None, World3DVehicle),
        d(235, "INPUT_VEH_FLY_SELECT_TARGET_LEFT", "Fly Target Left", AircraftBoat, false, Key(b'Q' as u16), None, World3DVehicle),
        d(236, "INPUT_VEH_FLY_SELECT_TARGET_RIGHT", "Fly Target Right", AircraftBoat, false, Key(b'E' as u16), None, World3DVehicle),
        d(237, "INPUT_VEH_FLY_VERTICAL_FLIGHT_MODE", "VTOL Toggle", AircraftBoat, true, Key(b'V' as u16), None, World3DVehicle),
        d(238, "INPUT_VEH_FLY_ATTACK_CAMERA", "Attack Camera", AircraftBoat, false, Key(b'C' as u16), None, World3DVehicle),
        d(198, "INPUT_VEH_DROP_PROJECTILE", "Drop Bomb/Counter", AircraftBoat, true, Key(b'G' as u16), None, World3DVehicle),
        // Submersible
        d(244, "INPUT_VEH_SUB_TURN_LEFT_ONLY", "Sub Left", AircraftBoat, false, Key(b'A' as u16), None, World3DVehicle),
        d(245, "INPUT_VEH_SUB_TURN_RIGHT_ONLY", "Sub Right", AircraftBoat, false, Key(b'D' as u16), None, World3DVehicle),
        d(247, "INPUT_VEH_SUB_PITCH_UP_ONLY", "Sub Pitch Up", AircraftBoat, false, Key(KEY_NUMPAD5), Key(KEY_DOWN), World3DVehicle),
        d(248, "INPUT_VEH_SUB_PITCH_DOWN_ONLY", "Sub Pitch Down", AircraftBoat, false, Key(KEY_NUMPAD8), Key(KEY_UP), World3DVehicle),
        d(249, "INPUT_VEH_SUB_THROTTLE_UP", "Sub Forward", AircraftBoat, false, Key(b'W' as u16), None, World3DVehicle),
        d(250, "INPUT_VEH_SUB_THROTTLE_DOWN", "Sub Reverse", AircraftBoat, false, Key(b'S' as u16), None, World3DVehicle),
        d(251, "INPUT_VEH_SUB_ASCEND", "Sub Ascend", AircraftBoat, true, Key(KEY_LSHIFT), None, World3DVehicle),
        d(252, "INPUT_VEH_SUB_DESCEND", "Sub Descend", AircraftBoat, true, Key(KEY_LCTRL), None, World3DVehicle),
        // Parachute
        d(338, "INPUT_PARACHUTE_TURN_LEFT_ONLY", "Chute Left", AircraftBoat, false, Key(b'A' as u16), None, World3D),
        d(339, "INPUT_PARACHUTE_TURN_RIGHT_ONLY", "Chute Right", AircraftBoat, false, Key(b'D' as u16), None, World3D),
        d(341, "INPUT_PARACHUTE_PITCH_UP_ONLY", "Chute Pitch Up", AircraftBoat, false, Key(b'S' as u16), None, World3D),
        d(342, "INPUT_PARACHUTE_PITCH_DOWN_ONLY", "Chute Pitch Dn", AircraftBoat, false, Key(b'W' as u16), None, World3D),
        d(343, "INPUT_PARACHUTE_BRAKE_LEFT", "Chute Brake L", AircraftBoat, false, Key(b'Q' as u16), None, World3D),
        d(344, "INPUT_PARACHUTE_BRAKE_RIGHT", "Chute Brake R", AircraftBoat, false, Key(b'E' as u16), None, World3D),
        d(345, "INPUT_PARACHUTE_SMOKE", "Chute Smoke", AircraftBoat, false, Key(b'X' as u16), None, World3D),
        d(346, "INPUT_PARACHUTE_PRECISION_LANDING", "Chute Precision", AircraftBoat, false, Key(KEY_LSHIFT), None, World3D),
        d(348, "INPUT_PARACHUTE_ATTACK", "Chute Attack", AircraftBoat, false, MouseBtn(MOUSE_BTN_LEFT), None, World3D),

        // ===================== 5. UI, MAP, PHONE, SKIP & HOLD =====================
        d(39, "INPUT_SKIP_CUTSCENE", "Skip Cutscene", UiMapSkip, true, Key(KEY_SPACE), KeyNoAlt(KEY_ENTER), Always),
        d(38, "INPUT_SKIP_CUTSCENE_ALT", "Skip Dialogue", UiMapSkip, false, Key(KEY_SPACE), KeyNoAlt(KEY_ENTER), Always),
        d(460, "INPUT_QUIT", "Hold to Quit", UiMapSkip, true, Key(KEY_ESCAPE), Key(KEY_BACKSPACE), Always),
        d(650, "INPUT_MINIGAME_QUIT", "Minigame Quit", UiMapSkip, false, Key(KEY_ESCAPE), Key(KEY_BACKSPACE), Always),
        d(830, "INPUT_VEH_RACE_RESPAWN", "Hold Respawn", UiMapSkip, false, Key(b'F' as u16), None, Always),
        d(831, "INPUT_VEH_RACE_QUIT", "Race Quit", UiMapSkip, false, Key(b'F' as u16), Key(KEY_BACKSPACE), Always),
        d(362, "INPUT_MAP", "Open Map", UiMapSkip, true, Key(b'M' as u16), None, Always),
        d(375, "INPUT_CELLPHONE_CANCEL", "Phone Back", UiMapSkip, true, Key(KEY_BACKSPACE), Key(KEY_ESCAPE), Always),
        // Map Menu & Cursor UI
        d(517, "INPUT_MAP_MENU_ACCEPT", "Map Waypoint", UiMapSkip, true, KeyNoAlt(KEY_ENTER), MouseBtn(MOUSE_BTN_LEFT), PauseOrMap),
        d(518, "INPUT_MAP_MENU_CANCEL", "Map Back", UiMapSkip, false, Key(KEY_BACKSPACE), Key(KEY_ESCAPE), PauseOrMap),
        d(519, "INPUT_MAP_MENU_OPTION", "Map Option", UiMapSkip, false, Key(b'X' as u16), None, PauseOrMap),
        d(520, "INPUT_MAP_MENU_EXTRA_OPTION", "Map Extra", UiMapSkip, false, Key(b'Y' as u16), None, PauseOrMap),
        d(521, "INPUT_MAP_MENU_LEFT", "Map Prev Blip", UiMapSkip, false, Key(KEY_LEFT), None, PauseOrMap),
        d(522, "INPUT_MAP_MENU_RIGHT", "Map Next Blip", UiMapSkip, false, Key(KEY_RIGHT), None, PauseOrMap),
        d(523, "INPUT_MAP_MENU_LS", "Map Center", UiMapSkip, false, Key(KEY_LCTRL), Key(KEY_RCTRL), PauseOrMap),
        d(524, "INPUT_MAP_MENU_RS", "Map Legend", UiMapSkip, false, Key(KEY_LSHIFT), Key(KEY_RSHIFT), PauseOrMap),
        d(525, "INPUT_MAP_MENU_SELECT", "Map Select", UiMapSkip, false, Key(KEY_TAB), None, PauseOrMap),
        d(526, "INPUT_MAP_POI", "Map POI Marker", UiMapSkip, true, Key(b'Y' as u16), MouseBtn(MOUSE_BTN_MIDDLE), PauseOrMap),
        d(565, "INPUT_CURSOR_ACCEPT", "Cursor Click", UiMapSkip, false, MouseBtn(MOUSE_BTN_LEFT), None, CursorOrOverlay),
        d(566, "INPUT_CURSOR_CANCEL", "Cursor R-Click", UiMapSkip, false, MouseBtn(MOUSE_BTN_RIGHT), None, CursorOrOverlay),
        d(571, "INPUT_CURSOR_SCROLL_UP", "Cursor Scroll Up", UiMapSkip, false, WheelUp, None, CursorOrOverlay),
        d(572, "INPUT_CURSOR_SCROLL_DOWN", "Cursor Scroll Dn", UiMapSkip, false, WheelDown, None, CursorOrOverlay),
        d(573, "INPUT_CURSOR_SCROLL_CLICK", "Cursor Mid Click", UiMapSkip, false, MouseBtn(MOUSE_BTN_MIDDLE), None, CursorOrOverlay),
        // Frontend / Pause / Game Menu Navigation
        d(381, "INPUT_FRONTEND_UP", "Menu Up", UiMapSkip, false, Key(KEY_UP), Key(KEY_NUMPAD8), Always),
        d(380, "INPUT_FRONTEND_DOWN", "Menu Down", UiMapSkip, false, Key(KEY_DOWN), Key(KEY_NUMPAD2), Always),
        d(382, "INPUT_FRONTEND_LEFT", "Menu Left", UiMapSkip, false, Key(KEY_LEFT), Key(KEY_NUMPAD4), Always),
        d(383, "INPUT_FRONTEND_RIGHT", "Menu Right", UiMapSkip, false, Key(KEY_RIGHT), Key(KEY_NUMPAD6), Always),
        d(414, "INPUT_FRONTEND_NAV_UP", "Nav Up", UiMapSkip, false, Key(KEY_UP), Key(KEY_NUMPAD8), Always),
        d(415, "INPUT_FRONTEND_NAV_DOWN", "Nav Down", UiMapSkip, false, Key(KEY_DOWN), Key(KEY_NUMPAD2), Always),
        d(416, "INPUT_FRONTEND_NAV_LEFT", "Nav Left", UiMapSkip, false, Key(KEY_LEFT), Key(KEY_NUMPAD4), Always),
        d(417, "INPUT_FRONTEND_NAV_RIGHT", "Nav Right", UiMapSkip, false, Key(KEY_RIGHT), Key(KEY_NUMPAD6), Always),
        d(429, "INPUT_GAME_MENU_UP", "Game Menu Up", UiMapSkip, false, Key(KEY_UP), Key(KEY_NUMPAD8), Always),
        d(430, "INPUT_GAME_MENU_DOWN", "Game Menu Down", UiMapSkip, false, Key(KEY_DOWN), Key(KEY_NUMPAD2), Always),
        d(431, "INPUT_GAME_MENU_LEFT", "Game Menu Left", UiMapSkip, false, Key(KEY_LEFT), Key(KEY_NUMPAD4), Always),
        d(432, "INPUT_GAME_MENU_RIGHT", "Game Menu Right", UiMapSkip, false, Key(KEY_RIGHT), Key(KEY_NUMPAD6), Always),
        d(803, "INPUT_GAME_MENU_LEFT_ALT", "Game Menu Left Alt", UiMapSkip, false, Key(KEY_LEFT), Key(KEY_NUMPAD4), Always),
        d(804, "INPUT_GAME_MENU_RIGHT_ALT", "Game Menu Right Alt", UiMapSkip, false, Key(KEY_RIGHT), Key(KEY_NUMPAD6), Always),
        d(805, "INPUT_GAME_MENU_UP_ALT", "Game Menu Up Alt", UiMapSkip, false, Key(KEY_UP), Key(KEY_NUMPAD8), Always),
        d(806, "INPUT_GAME_MENU_DOWN_ALT", "Game Menu Down Alt", UiMapSkip, false, Key(KEY_DOWN), Key(KEY_NUMPAD2), Always),
        d(406, "INPUT_FRONTEND_LEADERBOARD", "Menu Leaderboard", UiMapSkip, false, Key(KEY_LEFT), None, MenuNoWheel),
        d(407, "INPUT_FRONTEND_SOCIAL_CLUB", "Menu Social", UiMapSkip, false, Key(KEY_TAB), None, MenuNoWheel),
        d(408, "INPUT_FRONTEND_SOCIAL_CLUB_SECONDARY", "Menu Social 2", UiMapSkip, false, Key(b'E' as u16), None, MenuNoWheel),
        d(400, "INPUT_FRONTEND_LB", "Menu Prev Tab", UiMapSkip, true, Key(b'Q' as u16), None, MenuAny),
        d(401, "INPUT_FRONTEND_RB", "Menu Next Tab", UiMapSkip, true, Key(b'E' as u16), None, MenuAny),
        d(402, "INPUT_FRONTEND_LT", "Menu Page Up", UiMapSkip, true, Key(KEY_PAGE_UP), None, MenuAny),
        d(403, "INPUT_FRONTEND_RT", "Menu Page Down", UiMapSkip, true, Key(KEY_PAGE_DOWN), None, MenuAny),
        d(404, "INPUT_FRONTEND_LS", "Menu LS", UiMapSkip, false, Key(KEY_LCTRL), None, MenuAny),
        d(405, "INPUT_FRONTEND_RS", "Menu RS", UiMapSkip, false, Key(KEY_LSHIFT), None, MenuAny),
        d(398, "INPUT_FRONTEND_X", "Menu Action X", UiMapSkip, true, Key(b'X' as u16), None, MenuAny),
        d(399, "INPUT_FRONTEND_Y", "Menu Action Y", UiMapSkip, true, Key(b'Y' as u16), None, MenuAny),
        d(385, "INPUT_FRONTEND_RUP", "Menu Y Alt", UiMapSkip, false, Key(b'Y' as u16), None, MenuAny),
        d(386, "INPUT_FRONTEND_RLEFT", "Menu X Alt", UiMapSkip, false, Key(b'X' as u16), None, MenuAny),
        d(409, "INPUT_FRONTEND_DELETE", "Menu Delete", UiMapSkip, true, Key(KEY_DELETE), None, MenuAny),
        d(412, "INPUT_FRONTEND_SELECT", "Menu Select", UiMapSkip, false, Key(KEY_TAB), None, MenuNoWheel),
        d(433, "INPUT_GAME_MENU_TAB_LEFT", "Sub-Tab Left", UiMapSkip, false, Key(b'Q' as u16), None, MenuAny),
        d(434, "INPUT_GAME_MENU_TAB_RIGHT", "Sub-Tab Right", UiMapSkip, false, Key(b'E' as u16), None, MenuAny),
        d(453, "INPUT_GAME_MENU_TAB_LEFT_ALT", "Shop Tab Left", UiMapSkip, false, Key(b'Q' as u16), None, MenuAny),
        d(454, "INPUT_GAME_MENU_TAB_RIGHT_ALT", "Shop Tab Right", UiMapSkip, false, Key(b'E' as u16), None, MenuAny),
        d(435, "INPUT_GAME_MENU_TAB_LEFT_SEC", "Sub-Tab PgUp", UiMapSkip, false, Key(KEY_PAGE_UP), None, MenuAny),
        d(436, "INPUT_GAME_MENU_TAB_RIGHT_SEC", "Sub-Tab PgDn", UiMapSkip, false, Key(KEY_PAGE_DOWN), None, MenuAny),
        d(437, "INPUT_GAME_MENU_SCROLL_FWD", "Menu Scroll Up", UiMapSkip, false, WheelUp, None, MenuNoWheel),
        d(438, "INPUT_GAME_MENU_SCROLL_BACK", "Menu Scroll Dn", UiMapSkip, false, WheelDown, None, MenuNoWheel),
        d(439, "INPUT_GAME_MENU_STICK_UP", "Menu Stick Up", UiMapSkip, false, Key(b'W' as u16), None, MenuExclusive),
        d(440, "INPUT_GAME_MENU_STICK_DOWN", "Menu Stick Dn", UiMapSkip, false, Key(b'S' as u16), None, MenuExclusive),
        d(441, "INPUT_GAME_MENU_STICK_LEFT", "Menu Stick Lt", UiMapSkip, false, Key(b'A' as u16), None, MenuExclusive),
        d(442, "INPUT_GAME_MENU_STICK_RIGHT", "Menu Stick Rt", UiMapSkip, false, Key(b'D' as u16), None, MenuExclusive),
        d(447, "INPUT_GAME_MENU_LS", "Game Menu LS", UiMapSkip, false, Key(KEY_LCTRL), None, MenuAny),
        d(448, "INPUT_GAME_MENU_RS", "Game Menu RS", UiMapSkip, false, Key(KEY_LSHIFT), None, MenuAny),
        d(455, "INPUT_GAME_MENU_SELECT", "Game Menu Tab", UiMapSkip, false, Key(KEY_TAB), None, MenuNoWheel),
        d(427, "INPUT_GAME_MENU_OPTION", "Game Menu X", UiMapSkip, false, Key(b'X' as u16), None, MenuAny),
        d(428, "INPUT_GAME_MENU_EXTRA_OPTION", "Game Menu Y", UiMapSkip, false, Key(b'Y' as u16), None, MenuAny),
        // Confirm / Cancel / Pause
        d(396, "INPUT_FRONTEND_ACCEPT", "Menu Accept", UiMapSkip, true, KeyNoAlt(KEY_ENTER), KeyNoAlt(KEY_NUMPAD_ENTER), Always),
        d(425, "INPUT_GAME_MENU_ACCEPT", "Confirm", UiMapSkip, false, KeyNoAlt(KEY_ENTER), KeyNoAlt(KEY_NUMPAD_ENTER), Always),
        d(384, "INPUT_FRONTEND_RDOWN", "Accept Alt", UiMapSkip, false, KeyNoAlt(KEY_ENTER), KeyNoAlt(KEY_NUMPAD_ENTER), Always),
        d(410, "INPUT_FRONTEND_ENDSCREEN_ACCEPT", "Endscreen OK", UiMapSkip, false, KeyNoAlt(KEY_ENTER), KeyNoAlt(KEY_NUMPAD_ENTER), Always),
        d(411, "INPUT_FRONTEND_ENDSCREEN_EXPAND", "Endscreen More", UiMapSkip, false, Key(KEY_SPACE), None, Always),
        d(397, "INPUT_FRONTEND_CANCEL", "Menu Back", UiMapSkip, true, Key(KEY_BACKSPACE), Key(KEY_ESCAPE), Always),
        d(426, "INPUT_GAME_MENU_CANCEL", "Back Alt", UiMapSkip, false, Key(KEY_BACKSPACE), Key(KEY_ESCAPE), Always),
        d(387, "INPUT_FRONTEND_RRIGHT", "Back Esc", UiMapSkip, false, Key(KEY_ESCAPE), Key(KEY_BACKSPACE), Always),
        d(394, "INPUT_FRONTEND_PAUSE", "Pause Menu", UiMapSkip, true, Key(KEY_ESCAPE), None, NotPause),
        d(395, "INPUT_FRONTEND_PAUSE_ALTERNATE", "Pause Alt", UiMapSkip, true, Key(b'P' as u16), None, Always),
        d(413, "INPUT_FRONTEND_PHOTO_MODE", "Photo Mode", UiMapSkip, false, Key(b'R' as u16), Key(0x75), PauseOrMap),
        // Native Modal Warning / Unapplied-Settings Confirmation Dialog (M+0x2530..0x2540)
        d(670, "INPUT_WARNING_ACCEPT", "Dialog Confirm", UiMapSkip, false, KeyNoAlt(KEY_ENTER), KeyNoAlt(KEY_NUMPAD_ENTER), Always),
        d(671, "INPUT_WARNING_CANCEL", "Dialog Cancel", UiMapSkip, false, Key(KEY_ESCAPE), Key(KEY_BACKSPACE), Always),
        d(672, "INPUT_WARNING_OPTION", "Dialog Option X", UiMapSkip, false, Key(b'X' as u16), None, Always),
        d(673, "INPUT_WARNING_EXTRA_OPTION", "Dialog Option Y", UiMapSkip, false, Key(b'Y' as u16), None, Always),
        d(674, "INPUT_WARNING_ALT", "Dialog Alt", UiMapSkip, false, Key(KEY_TAB), None, Always),
    ]
}

pub fn default_axis_bindings() -> Vec<LiveAxisBinding> {
    use ContextGate::*;
    use InputCond::*;

    #[allow(clippy::too_many_arguments)]
    const fn ax(
        action_id: u32,
        name: &'static str,
        neg_primary: InputCond,
        neg_secondary: InputCond,
        pos_primary: InputCond,
        pos_secondary: InputCond,
        gate: ContextGate,
        ramp_channel: Option<u8>,
        mouse_axis: MouseAxisMode,
    ) -> LiveAxisBinding {
        LiveAxisBinding {
            action_id,
            name,
            neg_primary,
            neg_secondary,
            pos_primary,
            pos_secondary,
            gate,
            ramp_channel,
            mouse_axis,
        }
    }

    vec![
        // On-foot movement (instant response)
        ax(65, "INPUT_MOVE_LR", Key(b'A' as u16), None, Key(b'D' as u16), None, Always, Option::None, MouseAxisMode::None),
        ax(66, "INPUT_MOVE_UD", Key(b'W' as u16), None, Key(b'S' as u16), None, Always, Option::None, MouseAxisMode::None),
        // Vehicle steering, lean & mounted weapon aim (progressive keyboard ramp in CVehicle;
        // `154/155/188` use `World3D` so non-CVehicle scissor lifts / booms like `ctx[361]` work!)
        ax(154, "INPUT_VEH_MOVE_LR", Key(b'A' as u16), None, Key(b'D' as u16), None, World3D, Some(RAMP_CH_STEER), MouseAxisMode::None),
        ax(290, "INPUT_VEH_CAR_TURN_LR", Key(b'A' as u16), None, Key(b'D' as u16), None, World3DVehicle, Some(RAMP_CH_STEER), MouseAxisMode::None),
        ax(155, "INPUT_VEH_MOVE_UD", Key(KEY_LSHIFT), Key(KEY_NUMPAD8), Key(KEY_LCTRL), Key(KEY_NUMPAD5), World3D, Option::None, MouseAxisMode::None),
        ax(160, "INPUT_VEH_GUN_LR", Key(KEY_LEFT), None, Key(KEY_RIGHT), None, World3DVehicle, Option::None, MouseAxisMode::X),
        ax(161, "INPUT_VEH_GUN_UD", Key(KEY_UP), None, Key(KEY_DOWN), None, World3DVehicle, Option::None, MouseAxisMode::YCamera),
        ax(188, "INPUT_VEH_STUNT_UD", Key(KEY_LSHIFT), Key(KEY_NUMPAD8), Key(KEY_LCTRL), Key(KEY_NUMPAD5), World3D, Option::None, MouseAxisMode::None),
        // Boat steering (progressive!)
        ax(274, "INPUT_VEH_BOAT_TURN_LR", Key(b'A' as u16), None, Key(b'D' as u16), None, World3DVehicle, Some(RAMP_CH_STEER), MouseAxisMode::None),
        // Aircraft roll & pitch (progressive, Numpad + Arrows secondary!)
        ax(218, "INPUT_VEH_FLY_ROLL_LR", Key(KEY_NUMPAD4), Key(KEY_LEFT), Key(KEY_NUMPAD6), Key(KEY_RIGHT), World3DVehicle, Some(RAMP_CH_ROLL), MouseAxisMode::None),
        ax(221, "INPUT_VEH_PLANE_ROLL_LR", Key(KEY_NUMPAD4), Key(KEY_LEFT), Key(KEY_NUMPAD6), Key(KEY_RIGHT), World3DVehicle, Some(RAMP_CH_ROLL), MouseAxisMode::None),
        ax(224, "INPUT_VEH_FLY_PITCH_UD", Key(KEY_NUMPAD8), Key(KEY_UP), Key(KEY_NUMPAD5), Key(KEY_DOWN), World3DVehicle, Some(RAMP_CH_PITCH), MouseAxisMode::None),
        ax(227, "INPUT_VEH_PLANE_PITCH_UD", Key(KEY_NUMPAD8), Key(KEY_UP), Key(KEY_NUMPAD5), Key(KEY_DOWN), World3DVehicle, Some(RAMP_CH_PITCH), MouseAxisMode::None),
        // Submersible turn & pitch
        ax(243, "INPUT_VEH_SUB_TURN_LR", Key(b'A' as u16), None, Key(b'D' as u16), None, World3DVehicle, Some(RAMP_CH_STEER), MouseAxisMode::None),
        ax(246, "INPUT_VEH_SUB_PITCH_UD", Key(KEY_NUMPAD8), Key(KEY_UP), Key(KEY_NUMPAD5), Key(KEY_DOWN), World3DVehicle, Some(RAMP_CH_PITCH), MouseAxisMode::None),
        // Parachute turn & pitch
        ax(337, "INPUT_PARACHUTE_TURN_LR", Key(b'A' as u16), None, Key(b'D' as u16), None, World3D, Some(RAMP_CH_STEER), MouseAxisMode::None),
        ax(340, "INPUT_PARACHUTE_PITCH_UD", Key(b'W' as u16), None, Key(b'S' as u16), None, World3D, Option::None, MouseAxisMode::None),
        // Frontend / Game Menu / Sniper / Map Zoom axes
        ax(388, "INPUT_FRONTEND_AXIS_X", Key(b'A' as u16), None, Key(b'D' as u16), None, Always, Option::None, MouseAxisMode::None),
        ax(389, "INPUT_FRONTEND_AXIS_Y", Key(b'W' as u16), None, Key(b'S' as u16), None, Always, Option::None, MouseAxisMode::None),
        ax(449, "INPUT_GAME_MENU_RIGHT_AXIS_X", None, None, None, None, MenuAny, Option::None, MouseAxisMode::X),
        ax(450, "INPUT_GAME_MENU_RIGHT_AXIS_Y", None, None, None, None, MenuAny, Option::None, MouseAxisMode::Y),
        ax(451, "INPUT_GAME_MENU_LEFT_AXIS_X", Key(b'A' as u16), None, Key(b'D' as u16), None, MenuExclusive, Option::None, MouseAxisMode::None),
        ax(452, "INPUT_GAME_MENU_LEFT_AXIS_Y", Key(b'W' as u16), None, Key(b'S' as u16), None, MenuExclusive, Option::None, MouseAxisMode::None),
        ax(391, "INPUT_FRONTEND_SCROLL_AXIS_Y", WheelUp, None, WheelDown, None, MenuNoWheel, Option::None, MouseAxisMode::None),
        ax(79, "INPUT_SNIPER_ZOOM", WheelDown, None, WheelUp, None, World3DAiming, Option::None, MouseAxisMode::None),
        ax(422, "INPUT_FRONTEND_MAP_ZOOM", WheelDown, None, WheelUp, None, PauseOrMap, Option::None, MouseAxisMode::None),
        // Scripted scene / inspection / minigame stick axes (`697..700`)
        ax(697, "INPUT_SCRIPT_LEFT_AXIS_X", Key(b'A' as u16), None, Key(b'D' as u16), None, World3D, Option::None, MouseAxisMode::None),
        ax(698, "INPUT_SCRIPT_LEFT_AXIS_Y", Key(b'W' as u16), None, Key(b'S' as u16), None, World3D, Option::None, MouseAxisMode::None),
        ax(699, "INPUT_SCRIPT_RIGHT_AXIS_X", Key(KEY_LEFT), None, Key(KEY_RIGHT), None, World3D, Option::None, MouseAxisMode::X),
        ax(700, "INPUT_SCRIPT_RIGHT_AXIS_Y", Key(KEY_UP), None, Key(KEY_DOWN), None, World3D, Option::None, MouseAxisMode::Y),
        // Lockpick auxiliary directional axes (`357/358`, used alongside `152 INPUT_CONTEXT_RT` LMB)
        ax(357, "INPUT_LOCKPICK_MOVE_X", Key(b'A' as u16), None, Key(b'D' as u16), None, World3D, Option::None, MouseAxisMode::None),
        ax(358, "INPUT_LOCKPICK_MOVE_Y", Key(b'W' as u16), None, Key(b'S' as u16), None, World3D, Option::None, MouseAxisMode::None),
        // Billiards / Pool minigame analog axes (verified from `data.rpf` `P.bin` standard preset `0xf130222b`:
        // `766`=P+0x5538 LS_Y, `767`=P+0x5544 LS_X, `768`=P+0x5550 LS_Y, `770`=P+0x555c RS_X)
        ax(766, "INPUT_MINIGAME_POOL_CUE_SPIN_UD", Key(b'W' as u16), Key(KEY_UP), Key(b'S' as u16), Key(KEY_DOWN), World3D, Option::None, MouseAxisMode::None),
        ax(767, "INPUT_MINIGAME_POOL_CUE_SPIN_LR", Key(b'A' as u16), Key(KEY_LEFT), Key(b'D' as u16), Key(KEY_RIGHT), World3D, Option::None, MouseAxisMode::None),
        ax(768, "INPUT_MINIGAME_POOL_SHOOT_UD", Key(b'W' as u16), Key(KEY_UP), Key(b'S' as u16), Key(KEY_DOWN), World3D, Option::None, MouseAxisMode::None),
        ax(770, "INPUT_MINIGAME_POOL_ADJUST_AIM_LR", Key(b'A' as u16), Key(KEY_LEFT), Key(b'D' as u16), Key(KEY_RIGHT), World3D, Option::None, MouseAxisMode::X),
    ]
}

impl KbmConfig {
    pub fn defaults() -> Self {
        let digital = default_digital_bindings();
        let axes = default_axis_bindings();
        let mut cfg = Self {
            version: CONFIG_VERSION,
            sens_walk: DEFAULT_SENS_WALK,
            sens_aim: DEFAULT_SENS_AIM,
            sens_drive: DEFAULT_SENS_DRIVE,
            invert_y: false,
            prompt_mode: PromptIconMode::Auto,
            keybind_hud_enabled: true,
            digital,
            axes,
            special: SpecialKeys::default(),
            action_index: BTreeMap::new(),
        };
        cfg.rebuild_indices();
        cfg
    }

    pub fn rebuild_indices(&mut self) {
        self.action_index.clear();
        for (i, b) in self.digital.iter().enumerate() {
            self.action_index.insert(b.action_id, i);
        }
        // Keep coupled axis & special bindings synchronized with primary digital actions!
        self.sync_derived_bindings();
    }

    /// Synchronizes derived/coupled action rows (e.g. WASD axes `65/66`, vehicle steer/accel
    /// aliases `154/290/293/294`, enter/exit `50/169`, `G`, `H`) whenever a primary action is rebound.
    pub fn sync_derived_bindings(&mut self) {
        let get_pair = |id: u32, digital: &[LiveDigitalBinding], idx: &BTreeMap<u32, usize>| {
            idx.get(&id).map(|&i| (digital[i].primary, digital[i].secondary))
        };
        if let Some((p, s)) = get_pair(50, &self.digital, &self.action_index) {
            self.special.enter_exit_veh = p;
            self.special.enter_exit_veh_alt = s;
        }
        if let Some((p, _)) = get_pair(109, &self.digital, &self.action_index) {
            self.special.g_action = p;
        }
        if let Some((p, _)) = get_pair(168, &self.digital, &self.action_index) {
            self.special.headlight_roof = p;
        }
        // Sync movement axes 65/66 from 67/68/69/70
        let w = get_pair(67, &self.digital, &self.action_index);
        let s = get_pair(68, &self.digital, &self.action_index);
        let a = get_pair(69, &self.digital, &self.action_index);
        let d_k = get_pair(70, &self.digital, &self.action_index);
        // Sync vehicle steer axes 154/290 from 158/159, lean/wheelie 155/188 from 156/157, and accel/brake aliases
        let vl = get_pair(158, &self.digital, &self.action_index);
        let vr = get_pair(159, &self.digital, &self.action_index);
        let vu = get_pair(156, &self.digital, &self.action_index);
        let vd = get_pair(157, &self.digital, &self.action_index);
        let va = get_pair(165, &self.digital, &self.action_index);
        let vb = get_pair(166, &self.digital, &self.action_index);
        // Sync aircraft roll/pitch from 219/220/225/226
        let rl = get_pair(219, &self.digital, &self.action_index);
        let rr = get_pair(220, &self.digital, &self.action_index);
        let pu = get_pair(225, &self.digital, &self.action_index);
        let pd = get_pair(226, &self.digital, &self.action_index);

        for ax in &mut self.axes {
            match ax.action_id {
                65 => {
                    if let (Some((np, ns)), Some((pp, ps))) = (a, d_k) {
                        ax.neg_primary = np;
                        ax.neg_secondary = ns;
                        ax.pos_primary = pp;
                        ax.pos_secondary = ps;
                    }
                }
                66 => {
                    if let (Some((np, ns)), Some((pp, ps))) = (w, s) {
                        ax.neg_primary = np;
                        ax.neg_secondary = ns;
                        ax.pos_primary = pp;
                        ax.pos_secondary = ps;
                    }
                }
                154 | 290 | 274 | 243 => {
                    if let (Some((np, ns)), Some((pp, ps))) = (vl, vr) {
                        ax.neg_primary = np;
                        ax.neg_secondary = ns;
                        ax.pos_primary = pp;
                        ax.pos_secondary = ps;
                    }
                }
                155 | 188 => {
                    if let (Some((np, ns)), Some((pp, ps))) = (vu, vd) {
                        ax.neg_primary = np;
                        ax.neg_secondary = ns;
                        ax.pos_primary = pp;
                        ax.pos_secondary = ps;
                    }
                }
                218 | 221 => {
                    if let (Some((np, ns)), Some((pp, ps))) = (rl, rr) {
                        ax.neg_primary = np;
                        ax.neg_secondary = ns;
                        ax.pos_primary = pp;
                        ax.pos_secondary = ps;
                    }
                }
                224 | 227 | 246 => {
                    if let (Some((np, ns)), Some((pp, ps))) = (pd, pu) {
                        ax.neg_primary = np;
                        ax.neg_secondary = ns;
                        ax.pos_primary = pp;
                        ax.pos_secondary = ps;
                    }
                }
                _ => {}
            }
        }
        // Mirror coupled digital aliases so rebinding a visible action updates all coupled
        // runtime actions & HUD prompt icons atomically.
        let mirror_pairs: &[(u32, &[u32])] = &[
            (40, &[42]),
            (51, &[53]),
            (56, &[58]),
            (74, &[72, 73, 75]),
            (77, &[101, 147, 153, 533, 535, 542]),
            (86, &[87]),
            (129, &[130]),
            (165, &[293]),
            (166, &[294, 259]),
            (158, &[291]),
            (159, &[292]),
            (170, &[171, 260]),
            (177, &[200, 201, 202, 203, 261]),
            (192, &[262]),
            (162, &[295, 186]),
            (163, &[296, 187]),
            (168, &[191, 851]),
            (39, &[38]),
            (398, &[427, 386]),
            (399, &[428, 385]),
            (400, &[433, 453]),
            (401, &[434, 454]),
            (402, &[435]),
            (403, &[436]),
            (396, &[425, 384]),
            (397, &[426, 387, 375]),
            (36, &[467]),
            (37, &[466]),
            (309, &[308, 310, 312, 321, 322, 323]),
            (311, &[324]),
            (315, &[316]),
        ];
        for &(src_id, dst_ids) in mirror_pairs {
            if let Some((p, s)) = get_pair(src_id, &self.digital, &self.action_index) {
                for &dst_id in dst_ids {
                    if let Some(&di) = self.action_index.get(&dst_id) {
                        self.digital[di].primary = p;
                        self.digital[di].secondary = s;
                    }
                }
            }
        }
        if let Some((p, s)) = va {
            if let Some(&di) = self.action_index.get(&293) {
                self.digital[di].primary = p;
                self.digital[di].secondary = s;
            }
        }
        if let Some((p, s)) = vb {
            if let Some(&di) = self.action_index.get(&294) {
                self.digital[di].primary = p;
                self.digital[di].secondary = s;
            }
        }
    }

    pub fn lookup_action_cond(&self, action_id: u32) -> Option<InputCond> {
        if action_id == 169 {
            return Some(if self.special.enter_exit_veh != InputCond::None {
                self.special.enter_exit_veh
            } else {
                self.special.enter_exit_veh_alt
            });
        }
        if let Some(&idx) = self.action_index.get(&action_id) {
            let b = &self.digital[idx];
            if b.primary != InputCond::None {
                return Some(b.primary);
            }
            if b.secondary != InputCond::None {
                return Some(b.secondary);
            }
            return Some(InputCond::None);
        }
        None
    }

    /// Rebinds `action_id` slot (`secondary=false` -> primary, `true` -> secondary) to `new_cond`.
    /// Detects conflicts within the SAME category & overlapping gate; if another visible action in
    /// the same category already owns `new_cond`, swaps the old binding into the conflicting slot
    /// (returning `Some(swapped_action_id)`) so no action is silently stranded!
    pub fn rebind_action(
        &mut self,
        action_id: u32,
        secondary: bool,
        new_cond: InputCond,
    ) -> Option<u32> {
        let &idx = self.action_index.get(&action_id)?;
        let cat = self.digital[idx].category;
        let self_is_melee = self.digital[idx].gate == ContextGate::World3DUnarmed;
        let old_cond = if secondary {
            self.digital[idx].secondary
        } else {
            self.digital[idx].primary
        };
        if old_cond == new_cond {
            return None;
        }
        let mut swapped_with: Option<u32> = None;
        if new_cond != InputCond::None {
            for (j, other) in self.digital.iter_mut().enumerate() {
                if j == idx
                    || !other.user_visible
                    || other.category != cat
                    || (other.gate == ContextGate::World3DUnarmed) != self_is_melee
                {
                    continue;
                }
                if other.primary == new_cond {
                    other.primary = old_cond;
                    swapped_with = Some(other.action_id);
                    break;
                }
                if other.secondary == new_cond {
                    other.secondary = old_cond;
                    swapped_with = Some(other.action_id);
                    break;
                }
            }
        }
        if secondary {
            self.digital[idx].secondary = new_cond;
        } else {
            self.digital[idx].primary = new_cond;
        }
        self.sync_derived_bindings();
        swapped_with
    }

    pub fn reset_single_action(&mut self, action_id: u32) -> bool {
        let Some(&idx) = self.action_index.get(&action_id) else {
            return false;
        };
        let b = &mut self.digital[idx];
        let changed = b.primary != b.default_primary || b.secondary != b.default_secondary;
        b.primary = b.default_primary;
        b.secondary = b.default_secondary;
        if changed {
            self.sync_derived_bindings();
        }
        changed
    }

    #[allow(dead_code)]
    pub fn reset_category(&mut self, cat: BindCategory) {
        for b in &mut self.digital {
            if b.category == cat {
                b.primary = b.default_primary;
                b.secondary = b.default_secondary;
            }
        }
        self.sync_derived_bindings();
    }

    pub fn reset_all(&mut self) {
        self.sens_walk = DEFAULT_SENS_WALK;
        self.sens_aim = DEFAULT_SENS_AIM;
        self.sens_drive = DEFAULT_SENS_DRIVE;
        self.invert_y = false;
        self.prompt_mode = PromptIconMode::Auto;
        self.keybind_hud_enabled = true;
        for b in &mut self.digital {
            b.primary = b.default_primary;
            b.secondary = b.default_secondary;
        }
        self.sync_derived_bindings();
    }

    /// Returns `true` if `self` and `other` have identical user-configurable settings and bindings.
    pub fn same_values(&self, other: &Self) -> bool {
        if (self.sens_walk - other.sens_walk).abs() > 1e-4
            || (self.sens_aim - other.sens_aim).abs() > 1e-4
            || (self.sens_drive - other.sens_drive).abs() > 1e-4
            || self.invert_y != other.invert_y
            || self.prompt_mode != other.prompt_mode
            || self.keybind_hud_enabled != other.keybind_hud_enabled
            || self.digital.len() != other.digital.len()
        {
            return false;
        }
        for (a, b) in self.digital.iter().zip(other.digital.iter()) {
            if a.action_id != b.action_id || a.primary != b.primary || a.secondary != b.secondary {
                return false;
            }
        }
        true
    }
}

/// Localized Chinese display name for a bind category (used in GTA VI native Settings subheaders).
pub fn category_zh_label(cat: BindCategory) -> &'static str {
    match cat {
        BindCategory::OnFoot => "按键绑定：步行与移动",
        BindCategory::Combat => "按键绑定：战斗与武器",
        BindCategory::Vehicle => "按键绑定：地面载具",
        BindCategory::AircraftBoat => "按键绑定：飞行与船只",
        BindCategory::UiMapSkip => "按键绑定：界面、地图与过场",
    }
}

/// English display name for a bind category (pure ASCII, safe in all Scaleform font libraries).
pub fn category_en_label(cat: BindCategory) -> &'static str {
    match cat {
        BindCategory::OnFoot => "Key Bindings: On-Foot & Movement",
        BindCategory::Combat => "Key Bindings: Combat & Weapons",
        BindCategory::Vehicle => "Key Bindings: Ground Vehicles",
        BindCategory::AircraftBoat => "Key Bindings: Aircraft & Boats",
        BindCategory::UiMapSkip => "Key Bindings: UI, Map & Cutscenes",
    }
}

/// Language-aware bind category display name.
pub fn category_label(lang: crate::pc_i18n::UiLang, cat: BindCategory) -> &'static str {
    if lang.is_zh() {
        category_zh_label(cat)
    } else {
        category_en_label(cat)
    }
}

/// Language-aware action display label (uses English `fallback_en` in `En` mode).
pub fn action_label(
    lang: crate::pc_i18n::UiLang,
    action_id: u32,
    fallback_en: &'static str,
) -> &'static str {
    if lang.is_zh() {
        action_zh_label(action_id, fallback_en)
    } else {
        fallback_en
    }
}

/// Localized Chinese display label for user-visible KBM actions (falls back to English `label`).
pub fn action_zh_label(action_id: u32, fallback_en: &'static str) -> &'static str {
    match action_id {
        // On-Foot
        67 => "向前移动",
        68 => "向后移动",
        69 => "向左移动",
        70 => "向右移动",
        48 => "冲刺",
        49 => "跳跃 / 攀爬",
        71 => "蹲伏 / 潜行",
        86 => "进入掩体",
        77 => "互动 / 拾取",
        50 => "进入 / 离开载具",
        1 => "切换视角",
        55 => "向后看",
        56 => "打开手机",
        59 => "特殊能力",
        40 => "角色切换 / 伴侣菜单",
        105 => "潜水 / 下潜",
        112 => "聚焦 / 兴趣视角",
        129 => "放大雷达",
        // Combat
        51 => "开火 / 攻击",
        52 => "瞄准",
        89 => "装填弹药",
        74 => "武器轮盘",
        25 => "物品轮盘",
        36 => "下一件武器",
        37 => "上一件武器",
        95 => "精确瞄准 / 缩放",
        103 => "武器特殊功能",
        109 => "快速投掷 / 丢弃",
        121 => "投掷物动作",
        309 => "近战攻击 / 反抗挣脱",
        311 => "重近战攻击",
        315 => "近战格挡 / 反击躲闪",
        // Vehicle
        165 => "加速",
        166 => "刹车 / 倒车",
        158 => "向左转向",
        159 => "向右转向",
        156 => "载具前倾 / 压车头",
        157 => "载具后仰 / 翘头",
        170 => "手刹",
        177 => "喇叭 / 警笛 / 氮气加速",
        168 => "车灯 / 敞篷开关",
        162 => "车载瞄准",
        163 => "车载开火",
        164 => "车载装弹",
        167 => "车内低头躲避",
        173 => "下一电台",
        174 => "上一电台",
        198 => "投放炸弹 / 反制措施",
        208 => "载具近战攻击",
        211 => "砸碎车窗",
        297 => "载具氮气加速",
        // Aircraft & Boat
        178 => "飞行油门加大",
        179 => "飞行油门减小",
        182 => "飞行向左偏航",
        183 => "飞行向右偏航",
        219 => "飞行向左滚转",
        220 => "飞行向右滚转",
        225 => "飞行抬头 / 俯仰上",
        226 => "飞行低头 / 俯仰下",
        230 => "飞行器开火",
        237 => "垂直起降模式切换",
        251 => "潜艇上浮",
        252 => "潜艇下潜",
        277 => "船只加速",
        280 => "船只刹车 / 倒船",
        // UI & Map & Skip
        396 => "菜单确认",
        397 => "菜单 / 手机返回",
        375 => "手机返回（跟随菜单返回）",
        394 => "暂停菜单",
        395 => "暂停菜单（备用）",
        362 => "打开大地图",
        517 => "地图标记路径点",
        526 => "地图兴趣点标记",
        398 => "菜单操作 X / 单项重置",
        399 => "菜单操作 Y / 恢复默认",
        402 => "菜单向上翻页",
        403 => "菜单向下翻页",
        409 => "菜单删除",
        427 => "选项 / 单项重置 (X)",
        428 => "附加选项 / 恢复默认 (Y)",
        400 => "上一分页",
        401 => "下一分页",
        460 => "长按退出当前互动",
        39 => "跳过过场 / 对话",
        _ => fallback_en,
    }
}

/// Human-friendly short keycap text for Settings rows (e.g. `Space`, `LMB`, `Unbound`).
#[allow(dead_code)]
pub fn format_cond_pretty(c: InputCond) -> String {
    format_cond_pretty_lang(crate::pc_i18n::UiLang::ZhHans, c)
}

/// Language-aware human-friendly keycap text for Settings rows.
pub fn format_cond_pretty_lang(lang: crate::pc_i18n::UiLang, c: InputCond) -> String {
    if lang.is_zh() {
        match c {
            InputCond::None => "未绑定".to_string(),
            InputCond::MouseBtn(MOUSE_BTN_LEFT) => "鼠标左键".to_string(),
            InputCond::MouseBtn(MOUSE_BTN_RIGHT) => "鼠标右键".to_string(),
            InputCond::MouseBtn(MOUSE_BTN_MIDDLE) => "鼠标中键".to_string(),
            InputCond::MouseBtn(MOUSE_BTN_X1) => "鼠标侧键 4".to_string(),
            InputCond::MouseBtn(MOUSE_BTN_X2) => "鼠标侧键 5".to_string(),
            InputCond::WheelUp => "滚轮上".to_string(),
            InputCond::WheelDown => "滚轮下".to_string(),
            _ => input_cond_to_token(c),
        }
    } else {
        match c {
            InputCond::None => "Unbound".to_string(),
            InputCond::MouseBtn(MOUSE_BTN_LEFT) => "Left Mouse".to_string(),
            InputCond::MouseBtn(MOUSE_BTN_RIGHT) => "Right Mouse".to_string(),
            InputCond::MouseBtn(MOUSE_BTN_MIDDLE) => "Middle Mouse".to_string(),
            InputCond::MouseBtn(MOUSE_BTN_X1) => "Mouse 4".to_string(),
            InputCond::MouseBtn(MOUSE_BTN_X2) => "Mouse 5".to_string(),
            InputCond::WheelUp => "Wheel Up".to_string(),
            InputCond::WheelDown => "Wheel Down".to_string(),
            _ => input_cond_to_token(c),
        }
    }
}

// ============================================================================
// InputCond <-> Stable Human-Readable Token Serialization
// ============================================================================

pub fn input_cond_to_token(c: InputCond) -> String {
    match c {
        InputCond::None => "NONE".to_string(),
        InputCond::MouseBtn(MOUSE_BTN_LEFT) => "LMB".to_string(),
        InputCond::MouseBtn(MOUSE_BTN_RIGHT) => "RMB".to_string(),
        InputCond::MouseBtn(MOUSE_BTN_MIDDLE) => "MMB".to_string(),
        InputCond::MouseBtn(MOUSE_BTN_X1) => "X1".to_string(),
        InputCond::MouseBtn(MOUSE_BTN_X2) => "X2".to_string(),
        InputCond::MouseBtn(b) => format!("MBTN_{b}"),
        InputCond::WheelUp => "WHEEL_UP".to_string(),
        InputCond::WheelDown => "WHEEL_DOWN".to_string(),
        InputCond::ShiftPlus(k) => format!("SHIFT+{}", key_code_to_token(k)),
        InputCond::Key(k) | InputCond::KeyNoAlt(k) | InputCond::KeyNoShift(k) => {
            key_code_to_token(k)
        }
    }
}

pub fn key_code_to_token(k: u16) -> String {
    match k {
        0x41..=0x5A => ((k as u8) as char).to_string(),
        0x30..=0x39 => ((k as u8) as char).to_string(),
        0x70..=0x7B => format!("F{}", k - 0x6F),
        KEY_NUMPAD0 => "NUM0".into(),
        KEY_NUMPAD1 => "NUM1".into(),
        KEY_NUMPAD2 => "NUM2".into(),
        KEY_NUMPAD3 => "NUM3".into(),
        KEY_NUMPAD4 => "NUM4".into(),
        KEY_NUMPAD5 => "NUM5".into(),
        KEY_NUMPAD6 => "NUM6".into(),
        KEY_NUMPAD7 => "NUM7".into(),
        KEY_NUMPAD8 => "NUM8".into(),
        KEY_NUMPAD9 => "NUM9".into(),
        KEY_SPACE => "SPACE".into(),
        KEY_ENTER => "ENTER".into(),
        KEY_NUMPAD_ENTER => "NUM_ENTER".into(),
        KEY_ESCAPE => "ESC".into(),
        KEY_TAB => "TAB".into(),
        KEY_BACKSPACE => "BACKSPACE".into(),
        KEY_LSHIFT => "LSHIFT".into(),
        KEY_RSHIFT => "RSHIFT".into(),
        KEY_LCTRL => "LCTRL".into(),
        KEY_RCTRL => "RCTRL".into(),
        KEY_LALT => "LALT".into(),
        KEY_RALT => "RALT".into(),
        KEY_CAPSLOCK => "CAPSLOCK".into(),
        KEY_INSERT => "INSERT".into(),
        KEY_DELETE => "DELETE".into(),
        KEY_HOME => "HOME".into(),
        KEY_END => "END".into(),
        KEY_PAGE_UP => "PAGEUP".into(),
        KEY_PAGE_DOWN => "PAGEDOWN".into(),
        KEY_UP => "UP".into(),
        KEY_DOWN => "DOWN".into(),
        KEY_LEFT => "LEFT".into(),
        KEY_RIGHT => "RIGHT".into(),
        KEY_COMMA => "COMMA".into(),
        KEY_PERIOD => "PERIOD".into(),
        KEY_LBRACKET => "LBRACKET".into(),
        KEY_RBRACKET => "RBRACKET".into(),
        KEY_MINUS => "MINUS".into(),
        KEY_PLUS => "PLUS".into(),
        other => format!("VK_{other:03X}"),
    }
}

pub fn token_to_key_code(tok: &str) -> Option<u16> {
    let t = tok.trim().to_ascii_uppercase();
    if t.len() == 1 {
        let b = t.as_bytes()[0];
        if b.is_ascii_uppercase() || b.is_ascii_digit() {
            return Some(b as u16);
        }
    }
    if let Some(rest) = t.strip_prefix('F') {
        if let Ok(n) = rest.parse::<u16>() {
            if (1..=12).contains(&n) {
                return Some(0x6F + n);
            }
        }
    }
    if let Some(hex) = t.strip_prefix("VK_") {
        if let Ok(v) = u16::from_str_radix(hex, 16) {
            if (v as usize) < crate::pc_kbm::KEY_TABLE_LEN {
                return Some(v);
            }
        }
    }
    match t.as_str() {
        "SPACE" => Some(KEY_SPACE),
        "ENTER" | "RETURN" => Some(KEY_ENTER),
        "NUM_ENTER" | "NUMPAD_ENTER" => Some(KEY_NUMPAD_ENTER),
        "ESC" | "ESCAPE" => Some(KEY_ESCAPE),
        "TAB" => Some(KEY_TAB),
        "BACKSPACE" | "BKSP" => Some(KEY_BACKSPACE),
        "LSHIFT" | "SHIFT" => Some(KEY_LSHIFT),
        "RSHIFT" => Some(KEY_RSHIFT),
        "LCTRL" | "CTRL" => Some(KEY_LCTRL),
        "RCTRL" => Some(KEY_RCTRL),
        "LALT" | "ALT" => Some(KEY_LALT),
        "RALT" => Some(KEY_RALT),
        "CAPSLOCK" | "CAPS" => Some(KEY_CAPSLOCK),
        "INSERT" | "INS" => Some(KEY_INSERT),
        "DELETE" | "DEL" => Some(KEY_DELETE),
        "HOME" => Some(KEY_HOME),
        "END" => Some(KEY_END),
        "PAGEUP" | "PGUP" => Some(KEY_PAGE_UP),
        "PAGEDOWN" | "PGDN" => Some(KEY_PAGE_DOWN),
        "UP" => Some(KEY_UP),
        "DOWN" => Some(KEY_DOWN),
        "LEFT" => Some(KEY_LEFT),
        "RIGHT" => Some(KEY_RIGHT),
        "COMMA" => Some(KEY_COMMA),
        "PERIOD" => Some(KEY_PERIOD),
        "LBRACKET" => Some(KEY_LBRACKET),
        "RBRACKET" => Some(KEY_RBRACKET),
        "MINUS" => Some(KEY_MINUS),
        "PLUS" | "EQUALS" => Some(KEY_PLUS),
        "NUM0" | "NUMPAD0" => Some(KEY_NUMPAD0),
        "NUM1" | "NUMPAD1" => Some(KEY_NUMPAD1),
        "NUM2" | "NUMPAD2" => Some(KEY_NUMPAD2),
        "NUM3" | "NUMPAD3" => Some(KEY_NUMPAD3),
        "NUM4" | "NUMPAD4" => Some(KEY_NUMPAD4),
        "NUM5" | "NUMPAD5" => Some(KEY_NUMPAD5),
        "NUM6" | "NUMPAD6" => Some(KEY_NUMPAD6),
        "NUM7" | "NUMPAD7" => Some(KEY_NUMPAD7),
        "NUM8" | "NUMPAD8" => Some(KEY_NUMPAD8),
        "NUM9" | "NUMPAD9" => Some(KEY_NUMPAD9),
        _ => None,
    }
}

pub fn token_to_input_cond(tok: &str, preserve_no_alt: bool, preserve_no_shift: bool) -> Option<InputCond> {
    let t = tok.trim().to_ascii_uppercase();
    match t.as_str() {
        "" | "NONE" | "---" => return Some(InputCond::None),
        "LMB" | "MOUSE1" => return Some(InputCond::MouseBtn(MOUSE_BTN_LEFT)),
        "RMB" | "MOUSE2" => return Some(InputCond::MouseBtn(MOUSE_BTN_RIGHT)),
        "MMB" | "MOUSE3" => return Some(InputCond::MouseBtn(MOUSE_BTN_MIDDLE)),
        "X1" | "MOUSE4" => return Some(InputCond::MouseBtn(MOUSE_BTN_X1)),
        "X2" | "MOUSE5" => return Some(InputCond::MouseBtn(MOUSE_BTN_X2)),
        "WHEEL_UP" | "WHEELUP" => return Some(InputCond::WheelUp),
        "WHEEL_DOWN" | "WHEELDOWN" => return Some(InputCond::WheelDown),
        _ => {}
    }
    if let Some(rest) = t.strip_prefix("SHIFT+") {
        return token_to_key_code(rest).map(InputCond::ShiftPlus);
    }
    let k = token_to_key_code(&t)?;
    if preserve_no_alt && (k == KEY_ENTER || k == KEY_NUMPAD_ENTER) {
        Some(InputCond::KeyNoAlt(k))
    } else if preserve_no_shift {
        Some(InputCond::KeyNoShift(k))
    } else {
        Some(InputCond::Key(k))
    }
}

// ============================================================================
// Persistence Paths (`%LocalAppData%\snap\kbm_config.json` + `kbm_prefs.txt`)
// ============================================================================

pub fn config_dir_path() -> PathBuf {
    if let Ok(test_dir) = std::env::var("GTA6_TEST_LOCALAPPDATA") {
        let t = test_dir.trim();
        if !t.is_empty() {
            return PathBuf::from(t).join("Snap");
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let t = local.trim();
        if !t.is_empty() {
            return PathBuf::from(t).join("Snap");
        }
    }
    PathBuf::from("build")
}

pub fn config_json_path() -> PathBuf {
    if let Ok(p) = std::env::var("GTA6_KBM_CONFIG_PATH") {
        let t = p.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    config_dir_path().join("kbm_config.json")
}

pub fn prefs_txt_path() -> PathBuf {
    config_dir_path().join("kbm_prefs.txt")
}

pub fn serialize_config_json(cfg: &KbmConfig) -> String {
    let mut s = String::with_capacity(4096);
    s.push_str("{\n");
    s.push_str(&format!("  \"version\": {},\n", cfg.version));
    s.push_str(&format!("  \"sens_walk\": {:.4},\n", cfg.sens_walk));
    s.push_str(&format!("  \"sens_aim\": {:.4},\n", cfg.sens_aim));
    s.push_str(&format!("  \"sens_drive\": {:.4},\n", cfg.sens_drive));
    s.push_str(&format!(
        "  \"invert_y\": {},\n",
        if cfg.invert_y { "true" } else { "false" }
    ));
    s.push_str(&format!(
        "  \"prompt_mode\": \"{}\",\n",
        cfg.prompt_mode.as_str()
    ));
    s.push_str(&format!(
        "  \"keybind_hud_enabled\": {},\n",
        if cfg.keybind_hud_enabled { "true" } else { "false" }
    ));
    s.push_str("  \"bindings\": {\n");
    // Emit all non-default bindings plus all user-visible bindings for easy inspection/editing.
    let mut rows: Vec<&LiveDigitalBinding> = cfg
        .digital
        .iter()
        .filter(|b| {
            b.user_visible
                || b.primary != b.default_primary
                || b.secondary != b.default_secondary
        })
        .collect();
    rows.sort_by_key(|b| b.action_id);
    for (i, b) in rows.iter().enumerate() {
        let comma = if i + 1 < rows.len() { "," } else { "" };
        s.push_str(&format!(
            "    \"{}\": [\"{}\", \"{}\"]{}\n",
            b.action_id,
            input_cond_to_token(b.primary),
            input_cond_to_token(b.secondary),
            comma
        ));
    }
    s.push_str("  }\n");
    s.push_str("}\n");
    s
}

/// Parses `kbm_config.json` strictly into `cfg`; malformed or truncated JSON fails safely
/// (returning `Err`) so callers fall back to defaults without crashing.
pub fn parse_config_json(text: &str, cfg: &mut KbmConfig) -> Result<(), &'static str> {
    let bytes = text.as_bytes();
    let trimmed = text.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return Err("missing outer JSON object braces");
    }
    let _ = bytes;
    let mut in_bindings = false;
    let mut parsed_any = false;
    let mut loaded_version: u32 = 1;
    for raw_line in trimmed.lines() {
        let line = raw_line.trim().trim_end_matches(',');
        if line.is_empty() || line == "{" || line == "}" {
            if line == "}" && in_bindings {
                in_bindings = false;
            }
            continue;
        }
        if line.starts_with("\"bindings\"") && line.contains('{') {
            in_bindings = true;
            parsed_any = true;
            continue;
        }
        if let Some((k_raw, v_raw)) = line.split_once(':') {
            let k = k_raw.trim().trim_matches('"');
            let v = v_raw.trim();
            if in_bindings {
                if let Ok(aid) = k.parse::<u32>() {
                    if let Some(&idx) = cfg.action_index.get(&aid) {
                        let inner = v.trim_start_matches('[').trim_end_matches(']');
                        let mut parts = inner.split(',');
                        let p_tok = parts.next().unwrap_or("").trim().trim_matches('"');
                        let s_tok = parts.next().unwrap_or("").trim().trim_matches('"');
                        let no_alt = matches!(cfg.digital[idx].default_primary, InputCond::KeyNoAlt(_));
                        let no_shift = matches!(cfg.digital[idx].default_primary, InputCond::KeyNoShift(_));
                        if let Some(p) = token_to_input_cond(p_tok, no_alt, no_shift) {
                            cfg.digital[idx].primary = p;
                        }
                        if let Some(s) = token_to_input_cond(s_tok, no_alt, no_shift) {
                            cfg.digital[idx].secondary = s;
                        }
                        parsed_any = true;
                    }
                }
            } else {
                match k {
                    "version" => {
                        if let Ok(ver) = v.parse::<u32>() {
                            cfg.version = ver;
                            loaded_version = ver;
                            parsed_any = true;
                        }
                    }
                    "sens_walk" => {
                        if let Ok(f) = v.parse::<f32>() {
                            if f.is_finite() {
                                cfg.sens_walk = f.clamp(MIN_SENS, MAX_SENS);
                                parsed_any = true;
                            }
                        }
                    }
                    "sens_aim" => {
                        if let Ok(f) = v.parse::<f32>() {
                            if f.is_finite() {
                                cfg.sens_aim = f.clamp(MIN_SENS, MAX_SENS);
                                parsed_any = true;
                            }
                        }
                    }
                    "sens_drive" => {
                        if let Ok(f) = v.parse::<f32>() {
                            if f.is_finite() {
                                cfg.sens_drive = f.clamp(MIN_SENS, MAX_SENS);
                                parsed_any = true;
                            }
                        }
                    }
                    "invert_y" => {
                        if v == "true" {
                            cfg.invert_y = true;
                            parsed_any = true;
                        } else if v == "false" {
                            cfg.invert_y = false;
                            parsed_any = true;
                        }
                    }
                    "prompt_mode" => {
                        if let Some(m) = PromptIconMode::from_str(v.trim_matches('"')) {
                            cfg.prompt_mode = m;
                            parsed_any = true;
                        }
                    }
                    "keybind_hud_enabled" => {
                        if v == "true" {
                            cfg.keybind_hud_enabled = true;
                            parsed_any = true;
                        } else if v == "false" {
                            cfg.keybind_hud_enabled = false;
                            parsed_any = true;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if !parsed_any {
        return Err("no valid config fields parsed");
    }
    // Migrate v1 configs that saved the old untouched default `40: [LALT, RALT]` / `41: [LALT, NONE]`
    // so Right Alt stays cleanly unbound by default and 41 is driven exclusively by the mouse channel.
    if loaded_version < 2 {
        if let Some(&idx40) = cfg.action_index.get(&40) {
            if cfg.digital[idx40].primary == InputCond::Key(KEY_LALT)
                && cfg.digital[idx40].secondary == InputCond::Key(KEY_RALT)
            {
                cfg.digital[idx40].secondary = InputCond::None;
            }
        }
        if let Some(&idx41) = cfg.action_index.get(&41) {
            if cfg.digital[idx41].primary == InputCond::Key(KEY_LALT)
                && cfg.digital[idx41].secondary == InputCond::None
            {
                cfg.digital[idx41].primary = InputCond::None;
            }
        }
    }
    // Migrate v1..v3 configs that saved the old untouched default `211: ["R", "NONE"]`
    // (`INPUT_VEH_SMASH_WINDOW`) so Smash Window moves cleanly to `F` (pairing with Hold-`R`
    // vehicle Slim Jim / Key Cloner) while preserving any custom non-`R` user rebind on `211`.
    if loaded_version < 4 {
        if let Some(&idx211) = cfg.action_index.get(&211) {
            if cfg.digital[idx211].primary == InputCond::Key(b'R' as u16)
                && cfg.digital[idx211].secondary == InputCond::None
            {
                cfg.digital[idx211].primary = InputCond::Key(b'F' as u16);
            }
        }
    }
    // Migrate v1..v3 configs in place: bumping `version` to `CONFIG_VERSION` (4) preserves all
    // custom user bindings while `sync_derived_bindings()` below automatically re-mirrors `87`
    // (`INPUT_COVER_AIM`) from `86` (`INPUT_COVER`) instead of any stale `"87": ["RMB", ...]`.
    if loaded_version < CONFIG_VERSION {
        cfg.version = CONFIG_VERSION;
    }
    cfg.sync_derived_bindings();
    Ok(())
}

/// Reads launcher's legacy `kbm_prefs.txt` (`mouse_sens=...`, `invert_y=...`) as fallback
/// when `kbm_config.json` does not exist yet.
fn apply_legacy_prefs_txt(path: &Path, cfg: &mut KbmConfig) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let mut loaded = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            match k.trim().to_ascii_lowercase().as_str() {
                "mouse_sens" => {
                    if let Ok(f) = v.trim().parse::<f32>() {
                        if f.is_finite() && f >= MIN_SENS && f <= MAX_SENS {
                            cfg.sens_walk = f;
                            cfg.sens_drive = f;
                            loaded = true;
                        }
                    }
                }
                "invert_y" => {
                    cfg.invert_y = matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON");
                    loaded = true;
                }
                _ => {}
            }
        }
    }
    loaded
}

fn apply_env_overrides(cfg: &mut KbmConfig) {
    if let Ok(s) = std::env::var("GTA6_MOUSE_SENS") {
        if let Ok(v) = s.trim().parse::<f32>() {
            if v.is_finite() && v > 0.0 && v <= 5.0 {
                cfg.sens_walk = v;
                cfg.sens_drive = v;
            }
        }
    }
    if let Ok(s) = std::env::var("GTA6_MOUSE_INVERT_Y") {
        let t = s.trim();
        if !t.is_empty() {
            cfg.invert_y = matches!(t, "1" | "true" | "TRUE" | "on" | "ON");
        }
    }
    if let Ok(s) = std::env::var("GTA6_PROMPT_ICONS") {
        if let Some(m) = PromptIconMode::from_str(&s) {
            cfg.prompt_mode = m;
        }
    }
}

/// One-time silent read-only migration of legacy 0.1.0-0.1.4c `%LOCALAPPDATA%` KBM config files
/// (`kbm_config.json` / `kbm_prefs.txt`) into `%LOCALAPPDATA%\Snap\`.
/// Never deletes or modifies the legacy source file, and never overwrites an existing `Snap` file.
pub fn migrate_legacy_kbm_file_if_missing(dst_path: &Path) -> bool {
    if dst_path.exists() {
        return false;
    }
    let Some(parent) = dst_path.parent() else {
        return false;
    };
    let is_snap_dir = parent
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("Snap"));
    if !is_snap_dir {
        return false;
    }
    let Some(local_root) = parent.parent() else {
        return false;
    };
    let Some(file_name) = dst_path.file_name() else {
        return false;
    };
    let legacy_folder = ["dooms", "day"].concat();
    let legacy_path = local_root.join(legacy_folder).join(file_name);
    if !legacy_path.is_file() {
        return false;
    }
    let Ok(bytes) = std::fs::read(&legacy_path) else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let tmp_name = format!("{}.migtmp", file_name.to_string_lossy());
    let tmp = parent.join(tmp_name);
    if std::fs::write(&tmp, &bytes).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    if std::fs::rename(&tmp, dst_path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    pc_log!(
        "[KBM_CFG] migrated legacy {} -> {}",
        file_name.to_string_lossy(),
        dst_path.display()
    );
    true
}

pub fn load_config_from_disk() -> KbmConfig {
    let mut cfg = KbmConfig::defaults();
    let json_path = config_json_path();
    let _ = migrate_legacy_kbm_file_if_missing(&json_path);
    let mut source = "defaults";
    if let Ok(text) = std::fs::read_to_string(&json_path) {
        if parse_config_json(&text, &mut cfg).is_ok() {
            source = "kbm_config.json";
        } else {
            pc_log!(
                "[KBM_CFG] WARN: corrupt {}, falling back to defaults",
                json_path.display()
            );
            cfg = KbmConfig::defaults();
        }
    } else {
        let prefs_path = prefs_txt_path();
        let _ = migrate_legacy_kbm_file_if_missing(&prefs_path);
        if apply_legacy_prefs_txt(&prefs_path, &mut cfg) {
            source = "kbm_prefs.txt";
        }
    }
    apply_env_overrides(&mut cfg);
    pc_log!(
        "[KBM_CFG] loaded source={source} path={} walk={:.3} aim={:.3} drive={:.3} inv_y={} icons={}",
        json_path.display(),
        cfg.sens_walk,
        cfg.sens_aim,
        cfg.sens_drive,
        u8::from(cfg.invert_y),
        cfg.prompt_mode.as_str(),
    );
    cfg
}

pub fn save_config_to_disk(cfg: &KbmConfig) -> std::io::Result<PathBuf> {
    let json_path = config_json_path();
    if let Some(parent) = json_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = json_path.with_extension("json.tmp");
    let body = serialize_config_json(cfg);
    std::fs::write(&tmp_path, body.as_bytes())?;
    let _ = std::fs::remove_file(&json_path);
    std::fs::rename(&tmp_path, &json_path)?;

    // Mirror walk sensitivity & invert_y back into `kbm_prefs.txt` for launcher compatibility.
    let p_path = prefs_txt_path();
    if let Some(parent) = p_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let prefs_body = format!(
        "mouse_sens={:.4}\ninvert_y={}\n",
        cfg.sens_walk,
        if cfg.invert_y { 1 } else { 0 }
    );
    let _ = std::fs::write(&p_path, prefs_body.as_bytes());
    pc_log!(
        "[KBM_CFG] saved {} (walk={:.3} aim={:.3} drive={:.3} inv_y={} icons={})",
        json_path.display(),
        cfg.sens_walk,
        cfg.sens_aim,
        cfg.sens_drive,
        u8::from(cfg.invert_y),
        cfg.prompt_mode.as_str(),
    );
    Ok(json_path)
}

static LIVE_CONFIG: OnceLock<RwLock<KbmConfig>> = OnceLock::new();
static CONFIG_GENERATION: AtomicU64 = AtomicU64::new(1);

pub fn live_config() -> &'static RwLock<KbmConfig> {
    LIVE_CONFIG.get_or_init(|| RwLock::new(load_config_from_disk()))
}

#[allow(dead_code)]
#[inline]
pub fn config_generation() -> u64 {
    CONFIG_GENERATION.load(Ordering::Acquire)
}

pub fn bump_config_generation() {
    CONFIG_GENERATION.fetch_add(1, Ordering::AcqRel);
}

/// Reloads configuration from disk (used by automated restart/persistence tests).
pub fn reload_live_config_from_disk() {
    let loaded = load_config_from_disk();
    *live_config().write() = loaded;
    bump_config_generation();
}

// ============================================================================
// Progressive Keyboard Vehicle Ramp (`moveTowards`, zero effect on gamepad!)
// ============================================================================

#[derive(Clone, Debug)]
pub struct VehicleKeyboardRamp {
    pub cur: [f32; RAMP_CH_COUNT],
}

impl Default for VehicleKeyboardRamp {
    fn default() -> Self {
        Self {
            cur: [0.0; RAMP_CH_COUNT],
        }
    }
}

impl VehicleKeyboardRamp {
    /// Steering rise rate (`units/sec`): 0 -> 1 in ~0.22s for smooth highway micro-corrections.
    pub const STEER_RISE_RATE: f32 = 4.5;
    /// Steering auto-center rate (`units/sec`): 1 -> 0 in ~0.16s (crisp return without snap).
    pub const STEER_CENTER_RATE: f32 = 6.2;
    /// Opposite-steer snap-center boost (`units/sec`): counter-steering crosses 0 briskly (~0.11s).
    pub const STEER_COUNTER_RATE: f32 = 9.0;
    /// Throttle rise/fall rates (`units/sec`): 0 -> 1 in ~0.24s, release in ~0.18s.
    pub const THROTTLE_RISE_RATE: f32 = 4.2;
    pub const THROTTLE_FALL_RATE: f32 = 5.5;
    /// Brake rise/fall rates (`units/sec`): firmer onset (~0.19s) for responsive stopping.
    pub const BRAKE_RISE_RATE: f32 = 5.2;
    pub const BRAKE_FALL_RATE: f32 = 6.5;
    /// Aircraft pitch/roll rates (`units/sec`).
    pub const FLY_AXIS_RISE_RATE: f32 = 3.8;
    pub const FLY_AXIS_CENTER_RATE: f32 = 5.0;

    #[inline]
    fn move_towards(cur: f32, target: f32, max_delta: f32) -> f32 {
        let diff = target - cur;
        if diff.abs() <= max_delta {
            target
        } else {
            cur + diff.signum() * max_delta
        }
    }

    pub fn reset(&mut self) {
        self.cur = [0.0; RAMP_CH_COUNT];
    }

    /// Advances one bipolar channel (`-1.0..+1.0`, e.g. steer/roll/pitch) by `dt_sec`.
    pub fn step_bipolar(&mut self, ch: u8, target: f32, dt_sec: f32) -> f32 {
        let idx = ch as usize;
        if idx >= RAMP_CH_COUNT {
            return target;
        }
        let dt = dt_sec.clamp(0.001, 0.1);
        let c = self.cur[idx];
        let (rise, center, counter) = match ch {
            RAMP_CH_STEER => (
                Self::STEER_RISE_RATE,
                Self::STEER_CENTER_RATE,
                Self::STEER_COUNTER_RATE,
            ),
            _ => (
                Self::FLY_AXIS_RISE_RATE,
                Self::FLY_AXIS_CENTER_RATE,
                Self::FLY_AXIS_CENTER_RATE * 1.4,
            ),
        };
        let rate = if target == 0.0 {
            center
        } else if c != 0.0 && c.signum() != target.signum() {
            counter
        } else {
            rise
        };
        let next = Self::move_towards(c, target.clamp(-1.0, 1.0), rate * dt);
        self.cur[idx] = next;
        next
    }

    /// Advances one unipolar channel (`0.0..1.0`, throttle or brake) by `dt_sec`.
    pub fn step_unipolar(&mut self, ch: u8, target: f32, dt_sec: f32) -> f32 {
        let idx = ch as usize;
        if idx >= RAMP_CH_COUNT {
            return target;
        }
        let dt = dt_sec.clamp(0.001, 0.1);
        let c = self.cur[idx];
        let (rise, fall) = if ch == RAMP_CH_BRAKE {
            (Self::BRAKE_RISE_RATE, Self::BRAKE_FALL_RATE)
        } else {
            (Self::THROTTLE_RISE_RATE, Self::THROTTLE_FALL_RATE)
        };
        let rate = if target > c { rise } else { fall };
        let next = Self::move_towards(c, target.clamp(0.0, 1.0), rate * dt);
        self.cur[idx] = next;
        next
    }
}

#[cfg(test)]
mod legacy_migration_tests {
    use super::*;

    #[test]
    fn legacy_v010_kbm_config_silent_readonly_migration() {
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("snap_kbm_mig_ut_{pid}"));
        let _ = std::fs::remove_dir_all(&root);
        let legacy_dir = root.join(["dooms", "day"].concat());
        let snap_dir = root.join("Snap");
        std::fs::create_dir_all(&legacy_dir).unwrap();

        let snap_json = snap_dir.join("kbm_config.json");
        assert!(!migrate_legacy_kbm_file_if_missing(&snap_json));

        let mut custom = KbmConfig::defaults();
        custom.sens_walk = 0.23;
        custom.invert_y = true;
        let legacy_json = legacy_dir.join("kbm_config.json");
        let legacy_body = serialize_config_json(&custom);
        std::fs::write(&legacy_json, legacy_body.as_bytes()).unwrap();

        // Migrates read-only without deleting legacy file
        assert!(migrate_legacy_kbm_file_if_missing(&snap_json));
        assert!(snap_json.is_file());
        assert_eq!(std::fs::read_to_string(&legacy_json).unwrap(), legacy_body);

        let mut parsed = KbmConfig::defaults();
        parse_config_json(&std::fs::read_to_string(&snap_json).unwrap(), &mut parsed).unwrap();
        assert!((parsed.sens_walk - 0.23).abs() < 0.001);
        assert!(parsed.invert_y);

        // Does not overwrite existing Snap\kbm_config.json
        let mut newer = KbmConfig::defaults();
        newer.sens_walk = 0.41;
        std::fs::write(&snap_json, serialize_config_json(&newer)).unwrap();
        assert!(!migrate_legacy_kbm_file_if_missing(&snap_json));
        let mut check = KbmConfig::defaults();
        parse_config_json(&std::fs::read_to_string(&snap_json).unwrap(), &mut check).unwrap();
        assert!((check.sens_walk - 0.41).abs() < 0.001);

        let _ = std::fs::remove_dir_all(&root);
    }
}
