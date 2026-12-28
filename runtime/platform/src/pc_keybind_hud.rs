//! PUBG-style contextual right-side Keybind Guide HUD state & C-ABI snapshot provider.
//!
//! Architecture (`AGENTS.md §2` pure Windows platform service — zero D3D12/Xbox/bridge code):
//! - Updated once per gameplay tick by `pc_kbm::gta6_pc_kbm_eval_and_commit` from RAGE's live
//!   `MainPlayerControl` (`ActionNode` active contexts + local ped / vehicle / UI states).
//! - Automatically adapts displayed rows to the active gameplay state (`步行操作`, `战斗瞄准`,
//!   `载具驾驶`, `骑行操作`, `飞行操控`, `水上航行`, `潜艇操控`, `游泳 / 潜水`, `跳伞操控`)
//!   using the player's **live custom keybindings** from `pc_kbm_config::live_config()`.
//! - Automatically hides in title/loading screens, Pause/Settings/Map/Phone/Weapon Wheel/Cutscenes,
//!   or when playing on Xbox Gamepad (`!should_show_pc_icons()`), or when toggled off via `F1`
//!   or `设置 → 控制方案 → 屏幕按键提示 HUD`.
//! - Exposes a zero-allocation generation-gated C-ABI snapshot (`gta6_pc_kbm_get_hud_snapshot`)
//!   consumed by `doomsday_native.dll::keybind_hud` so steady-state frames do ZERO text formatting
//!   and ZERO texture uploads.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use crate::pc_kbm::{
    InputCond, KEY_BACKSPACE, KEY_CAPSLOCK, KEY_COMMA, KEY_DELETE, KEY_DOWN, KEY_END, KEY_ENTER,
    KEY_ESCAPE, KEY_HOME, KEY_INSERT, KEY_LALT, KEY_LBRACKET, KEY_LCTRL, KEY_LEFT, KEY_LSHIFT,
    KEY_MINUS, KEY_NUMPAD0, KEY_NUMPAD9, KEY_NUMPAD_ENTER, KEY_PAGE_DOWN, KEY_PAGE_UP, KEY_PERIOD,
    KEY_PLUS, KEY_RALT, KEY_RBRACKET, KEY_RCTRL, KEY_RIGHT, KEY_RSHIFT, KEY_SPACE, KEY_TAB, KEY_UP,
    MOUSE_BTN_LEFT, MOUSE_BTN_MIDDLE, MOUSE_BTN_RIGHT, MOUSE_BTN_X1, MOUSE_BTN_X2,
};
use crate::pc_kbm_config::{
    KbmConfig, bump_config_generation, config_generation, live_config, save_config_to_disk,
};
use crate::pc_kbm_icons::should_show_pc_icons;
use crate::pc_log;

pub const KEYBIND_HUD_ABI_VER: u32 = 1;
pub const KEYBIND_HUD_MAX_ROWS: usize = 14;

pub const KEY_KIND_NONE: u8 = 0;
pub const KEY_KIND_KEY: u8 = 1;
pub const KEY_KIND_MOUSE_LMB: u8 = 2;
pub const KEY_KIND_MOUSE_RMB: u8 = 3;
pub const KEY_KIND_MOUSE_MMB: u8 = 4;
pub const KEY_KIND_MOUSE_WHEEL: u8 = 5;
pub const KEY_KIND_MOUSE_X1: u8 = 6;
pub const KEY_KIND_MOUSE_X2: u8 = 7;
pub const KEY_KIND_ARROW_UP: u8 = 8;
pub const KEY_KIND_ARROW_DOWN: u8 = 9;
pub const KEY_KIND_ARROW_LEFT: u8 = 10;
pub const KEY_KIND_ARROW_RIGHT: u8 = 11;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum HudMode {
    Hidden = 0,
    OnFoot = 1,
    Aiming = 2,
    VehicleCar = 3,
    VehicleBike = 4,
    VehicleAircraft = 5,
    VehicleBoat = 6,
    VehicleSub = 7,
    Swimming = 8,
    Parachute = 9,
}

impl HudMode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::OnFoot,
            2 => Self::Aiming,
            3 => Self::VehicleCar,
            4 => Self::VehicleBike,
            5 => Self::VehicleAircraft,
            6 => Self::VehicleBoat,
            7 => Self::VehicleSub,
            8 => Self::Swimming,
            9 => Self::Parachute,
            _ => Self::Hidden,
        }
    }

    pub fn header_zh(self) -> &'static str {
        match self {
            Self::Hidden => "",
            Self::OnFoot => "步行操作",
            Self::Aiming => "战斗瞄准",
            Self::VehicleCar => "载具驾驶",
            Self::VehicleBike => "骑行操作",
            Self::VehicleAircraft => "飞行操控",
            Self::VehicleBoat => "水上航行",
            Self::VehicleSub => "潜艇操控",
            Self::Swimming => "游泳 / 潜水",
            Self::Parachute => "跳伞操控",
        }
    }

    pub fn header_en(self) -> &'static str {
        match self {
            Self::Hidden => "",
            Self::OnFoot => "On Foot",
            Self::Aiming => "Combat & Aim",
            Self::VehicleCar => "Driving",
            Self::VehicleBike => "Cycling",
            Self::VehicleAircraft => "Aircraft",
            Self::VehicleBoat => "Boat",
            Self::VehicleSub => "Submarine",
            Self::Swimming => "Swimming / Diving",
            Self::Parachute => "Parachute",
        }
    }

    pub fn header_for_lang(self, lang: crate::pc_i18n::UiLang) -> &'static str {
        if lang.is_zh() {
            self.header_zh()
        } else {
            self.header_en()
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PcKeybindHudRowC {
    pub label_utf8: [u8; 48],
    pub key1_utf8: [u8; 16],
    pub key2_utf8: [u8; 16],
    pub key1_kind: u8,
    pub key2_kind: u8,
    pub _pad: [u8; 2],
}

impl Default for PcKeybindHudRowC {
    fn default() -> Self {
        Self {
            label_utf8: [0; 48],
            key1_utf8: [0; 16],
            key2_utf8: [0; 16],
            key1_kind: KEY_KIND_NONE,
            key2_kind: KEY_KIND_NONE,
            _pad: [0; 2],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PcKeybindHudSnapshotC {
    pub abi_version: u32,
    pub visible: u8,
    pub mode: u8,
    pub row_count: u8,
    pub _pad: u8,
    pub generation: u64,
    pub header_utf8: [u8; 48],
    pub rows: [PcKeybindHudRowC; KEYBIND_HUD_MAX_ROWS],
}

impl Default for PcKeybindHudSnapshotC {
    fn default() -> Self {
        Self {
            abi_version: KEYBIND_HUD_ABI_VER,
            visible: 0,
            mode: 0,
            row_count: 0,
            _pad: 0,
            generation: 0,
            header_utf8: [0; 48],
            rows: [PcKeybindHudRowC::default(); KEYBIND_HUD_MAX_ROWS],
        }
    }
}

static LIVE_HUD_MODE: AtomicU8 = AtomicU8::new(HudMode::Hidden as u8);
static LIVE_HUD_LOCAL_GEN: AtomicU64 = AtomicU64::new(1);

fn env_hud_override() -> Option<bool> {
    static OVR: OnceLock<Option<bool>> = OnceLock::new();
    *OVR.get_or_init(|| {
        std::env::var("GTA6_KEYBIND_HUD").ok().and_then(|v| {
            match v.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "on" | "yes" => Some(true),
                "0" | "false" | "off" | "no" => Some(false),
                _ => None,
            }
        })
    })
}

#[derive(Clone, Copy, Debug, Default)]
pub struct HudContextInputs {
    pub in_3d_world: bool,
    pub cam_active: bool,
    pub look_ctx_active: bool,
    pub ui_blocked: bool,
    pub in_vehicle: bool,
    pub aiming_rmb: bool,
    pub fly_ctx_active: bool,
    pub sub_ctx_active: bool,
    pub bike_ctx_active: bool,
    pub boat_ctx_active: bool,
    pub parachute_ctx_active: bool,
    pub swim_ctx_active: bool,
    pub jump_ctx_active: bool,
}

/// Pure testable classifier mapping live RAGE gameplay context bits into the exact HUD mode.
pub fn classify_hud_mode(inp: HudContextInputs) -> HudMode {
    if !inp.in_3d_world || !inp.cam_active || !inp.look_ctx_active || inp.ui_blocked {
        return HudMode::Hidden;
    }
    if inp.in_vehicle {
        if inp.fly_ctx_active {
            HudMode::VehicleAircraft
        } else if inp.sub_ctx_active {
            HudMode::VehicleSub
        } else if inp.bike_ctx_active {
            HudMode::VehicleBike
        } else if inp.boat_ctx_active {
            HudMode::VehicleBoat
        } else {
            HudMode::VehicleCar
        }
    } else if inp.parachute_ctx_active {
        HudMode::Parachute
    } else if inp.swim_ctx_active && !inp.jump_ctx_active {
        HudMode::Swimming
    } else if inp.aiming_rmb {
        HudMode::Aiming
    } else {
        HudMode::OnFoot
    }
}

/// Called once per gameplay tick from `pc_kbm::gta6_pc_kbm_eval_and_commit` (single atomic fast-path).
#[inline]
pub fn update_gameplay_context(inp: HudContextInputs) {
    let mode = classify_hud_mode(inp) as u8;
    let prev = LIVE_HUD_MODE.swap(mode, Ordering::AcqRel);
    if prev != mode {
        LIVE_HUD_LOCAL_GEN.fetch_add(1, Ordering::AcqRel);
    }
}

/// Called when overlay font availability or language changes so the next HUD poll redraws.
pub fn bump_hud_language_generation() {
    LIVE_HUD_LOCAL_GEN.fetch_add(1, Ordering::AcqRel);
}

fn copy_utf8_cstr<const N: usize>(dst: &mut [u8; N], s: &str) {
    dst.fill(0);
    let b = s.as_bytes();
    let mut n = b.len().min(N - 1);
    while n > 0 && !s.is_char_boundary(n) {
        n -= 1;
    }
    dst[..n].copy_from_slice(&b[..n]);
}

/// Converts a live `InputCond` into `(key_kind, short_badge_text)` for crisp HUD rendering.
fn cond_to_badge(c: InputCond, lang: crate::pc_i18n::UiLang) -> (u8, String) {
    match c {
        InputCond::None => (KEY_KIND_NONE, String::new()),
        InputCond::MouseBtn(MOUSE_BTN_LEFT) => (KEY_KIND_MOUSE_LMB, "LMB".to_string()),
        InputCond::MouseBtn(MOUSE_BTN_RIGHT) => (KEY_KIND_MOUSE_RMB, "RMB".to_string()),
        InputCond::MouseBtn(MOUSE_BTN_MIDDLE) => (KEY_KIND_MOUSE_MMB, "MMB".to_string()),
        InputCond::MouseBtn(MOUSE_BTN_X1) => (KEY_KIND_MOUSE_X1, "M4".to_string()),
        InputCond::MouseBtn(MOUSE_BTN_X2) => (KEY_KIND_MOUSE_X2, "M5".to_string()),
        InputCond::MouseBtn(_) => (KEY_KIND_MOUSE_LMB, "LMB".to_string()),
        InputCond::WheelUp | InputCond::WheelDown => (
            KEY_KIND_MOUSE_WHEEL,
            if lang.is_zh() { "滚轮" } else { "WHEEL" }.to_string(),
        ),
        InputCond::ShiftPlus(k) => {
            let (_, s) = key_code_to_badge(k);
            (KEY_KIND_KEY, format!("SHIFT+{s}"))
        }
        InputCond::Key(k) | InputCond::KeyNoAlt(k) | InputCond::KeyNoShift(k) => {
            key_code_to_badge(k)
        }
    }
}

fn key_code_to_badge(k: u16) -> (u8, String) {
    match k {
        KEY_UP => (KEY_KIND_ARROW_UP, "UP".to_string()),
        KEY_DOWN => (KEY_KIND_ARROW_DOWN, "DN".to_string()),
        KEY_LEFT => (KEY_KIND_ARROW_LEFT, "LT".to_string()),
        KEY_RIGHT => (KEY_KIND_ARROW_RIGHT, "RT".to_string()),
        KEY_SPACE => (KEY_KIND_KEY, "SPACE".to_string()),
        KEY_ENTER | KEY_NUMPAD_ENTER => (KEY_KIND_KEY, "ENTER".to_string()),
        KEY_ESCAPE => (KEY_KIND_KEY, "ESC".to_string()),
        KEY_TAB => (KEY_KIND_KEY, "TAB".to_string()),
        KEY_BACKSPACE => (KEY_KIND_KEY, "BKSP".to_string()),
        KEY_LSHIFT | KEY_RSHIFT => (KEY_KIND_KEY, "SHIFT".to_string()),
        KEY_LCTRL | KEY_RCTRL => (KEY_KIND_KEY, "CTRL".to_string()),
        KEY_LALT => (KEY_KIND_KEY, "LALT".to_string()),
        KEY_RALT => (KEY_KIND_KEY, "RALT".to_string()),
        KEY_CAPSLOCK => (KEY_KIND_KEY, "CAPS".to_string()),
        KEY_INSERT => (KEY_KIND_KEY, "INS".to_string()),
        KEY_DELETE => (KEY_KIND_KEY, "DEL".to_string()),
        KEY_HOME => (KEY_KIND_KEY, "HOME".to_string()),
        KEY_END => (KEY_KIND_KEY, "END".to_string()),
        KEY_PAGE_UP => (KEY_KIND_KEY, "PGUP".to_string()),
        KEY_PAGE_DOWN => (KEY_KIND_KEY, "PGDN".to_string()),
        KEY_COMMA => (KEY_KIND_KEY, ",".to_string()),
        KEY_PERIOD => (KEY_KIND_KEY, ".".to_string()),
        KEY_LBRACKET => (KEY_KIND_KEY, "[".to_string()),
        KEY_RBRACKET => (KEY_KIND_KEY, "]".to_string()),
        KEY_MINUS => (KEY_KIND_KEY, "-".to_string()),
        KEY_PLUS => (KEY_KIND_KEY, "+".to_string()),
        0x41..=0x5A => (KEY_KIND_KEY, ((k as u8) as char).to_string()),
        0x30..=0x39 => (KEY_KIND_KEY, ((k as u8) as char).to_string()),
        0x70..=0x7B => (KEY_KIND_KEY, format!("F{}", k - 0x6F)),
        KEY_NUMPAD0..=KEY_NUMPAD9 => (KEY_KIND_KEY, format!("N{}", k - KEY_NUMPAD0)),
        _ => (KEY_KIND_KEY, format!("K{k:02X}")),
    }
}

fn action_primary_badge(
    cfg: &KbmConfig,
    action_id: u32,
    lang: crate::pc_i18n::UiLang,
) -> (u8, String) {
    if let Some(&idx) = cfg.action_index.get(&action_id) {
        let b = &cfg.digital[idx];
        let cond = if b.primary != InputCond::None {
            b.primary
        } else {
            b.secondary
        };
        if cond != InputCond::None {
            return cond_to_badge(cond, lang);
        }
    }
    (KEY_KIND_NONE, String::new())
}

fn push_row(
    rows: &mut [PcKeybindHudRowC; KEYBIND_HUD_MAX_ROWS],
    cnt: &mut usize,
    label: &str,
    k1: (u8, String),
    k2: (u8, String),
) {
    if *cnt >= KEYBIND_HUD_MAX_ROWS {
        return;
    }
    if k1.0 == KEY_KIND_NONE && k2.0 == KEY_KIND_NONE {
        return;
    }
    let row = &mut rows[*cnt];
    *row = PcKeybindHudRowC::default();
    copy_utf8_cstr(&mut row.label_utf8, label);
    if k1.0 != KEY_KIND_NONE {
        row.key1_kind = k1.0;
        copy_utf8_cstr(&mut row.key1_utf8, &k1.1);
        if k2.0 != KEY_KIND_NONE && (k2.0 != k1.0 || k2.1 != k1.1) {
            row.key2_kind = k2.0;
            copy_utf8_cstr(&mut row.key2_utf8, &k2.1);
        }
    } else {
        row.key1_kind = k2.0;
        copy_utf8_cstr(&mut row.key1_utf8, &k2.1);
    }
    *cnt += 1;
}

fn is_default_wasd(cfg: &KbmConfig) -> bool {
    let check = |aid: u32, ch: u8| {
        cfg.action_index.get(&aid).is_some_and(|&i| {
            matches!(
                cfg.digital[i].primary,
                InputCond::Key(k) | InputCond::KeyNoAlt(k) | InputCond::KeyNoShift(k) if k == ch as u16
            )
        })
    };
    check(67, b'W') && check(68, b'S') && check(69, b'A') && check(70, b'D')
}

#[allow(dead_code)]
pub fn build_hud_snapshot_for_mode(
    cfg: &KbmConfig,
    mode: HudMode,
    generation: u64,
) -> PcKeybindHudSnapshotC {
    build_hud_snapshot_for_mode_lang(cfg, mode, generation, crate::pc_i18n::active_overlay_lang())
}

pub fn build_hud_snapshot_for_mode_lang(
    cfg: &KbmConfig,
    mode: HudMode,
    generation: u64,
    lang: crate::pc_i18n::UiLang,
) -> PcKeybindHudSnapshotC {
    let mut snap = PcKeybindHudSnapshotC {
        abi_version: KEYBIND_HUD_ABI_VER,
        visible: u8::from(mode != HudMode::Hidden),
        mode: mode as u8,
        row_count: 0,
        _pad: 0,
        generation,
        header_utf8: [0; 48],
        rows: [PcKeybindHudRowC::default(); KEYBIND_HUD_MAX_ROWS],
    };
    if mode == HudMode::Hidden {
        return snap;
    }
    copy_utf8_cstr(&mut snap.header_utf8, mode.header_for_lang(lang));

    let none = || (KEY_KIND_NONE, String::new());
    let key = |s: &str| (KEY_KIND_KEY, s.to_string());
    let act = |aid: u32| action_primary_badge(cfg, aid, lang);
    let lbl = |zh: &'static str, en: &'static str| crate::pc_i18n::tr_lang(lang, zh, en);
    let wheel_lbl = if lang.is_zh() { "滚轮" } else { "WHEEL" };
    let mut n = 0usize;

    match mode {
        HudMode::Hidden => {}
        HudMode::OnFoot => {
            if is_default_wasd(cfg) {
                push_row(&mut snap.rows, &mut n, lbl("移动", "Move"), key("WASD"), none());
            } else {
                push_row(&mut snap.rows, &mut n, lbl("前 / 后移动", "Move Fwd / Back"), act(67), act(68));
            }
            push_row(&mut snap.rows, &mut n, lbl("冲刺", "Sprint"), act(48), none());
            push_row(&mut snap.rows, &mut n, lbl("跳跃 / 攀爬", "Jump / Climb"), act(49), none());
            push_row(&mut snap.rows, &mut n, lbl("蹲伏 / 潜行", "Crouch / Stealth"), act(71), none());
            push_row(&mut snap.rows, &mut n, lbl("寻找掩体", "Take Cover"), act(86), none());
            push_row(&mut snap.rows, &mut n, lbl("互动 / 拾取", "Interact / Pick Up"), act(77), none());
            push_row(&mut snap.rows, &mut n, lbl("进入载具", "Enter Vehicle"), act(50), none());
            push_row(&mut snap.rows, &mut n, lbl("武器轮盘", "Weapon Wheel"), act(74), none());
            push_row(&mut snap.rows, &mut n, lbl("瞄准 / 开火", "Aim / Fire"), act(52), act(51));
            push_row(&mut snap.rows, &mut n, lbl("打开手机", "Phone"), act(56), none());
            push_row(&mut snap.rows, &mut n, lbl("大地图 / 视角", "Map / Camera"), act(362), act(1));
        }
        HudMode::Aiming => {
            push_row(&mut snap.rows, &mut n, lbl("开火", "Fire"), act(51), none());
            push_row(&mut snap.rows, &mut n, lbl("瞄准", "Aim"), act(52), none());
            push_row(&mut snap.rows, &mut n, lbl("精准瞄准", "Fine Aim / Zoom"), act(95), none());
            push_row(&mut snap.rows, &mut n, lbl("换弹", "Reload"), act(89), none());
            push_row(
                &mut snap.rows,
                &mut n,
                lbl("切换武器", "Switch Weapon"),
                (KEY_KIND_MOUSE_WHEEL, wheel_lbl.to_string()),
                none(),
            );
            push_row(&mut snap.rows, &mut n, lbl("武器轮盘", "Weapon Wheel"), act(74), none());
            push_row(&mut snap.rows, &mut n, lbl("快速投掷", "Quick Throw"), act(109), none());
            push_row(&mut snap.rows, &mut n, lbl("掩体 / 蹲伏", "Cover / Crouch"), act(86), act(71));
            push_row(&mut snap.rows, &mut n, lbl("切换视角", "Switch Camera"), act(1), none());
        }
        HudMode::VehicleCar => {
            push_row(&mut snap.rows, &mut n, lbl("油门 / 刹车", "Gas / Brake"), act(165), act(166));
            push_row(&mut snap.rows, &mut n, lbl("左转 / 右转", "Steer Left / Right"), act(158), act(159));
            push_row(&mut snap.rows, &mut n, lbl("手刹", "Handbrake"), act(170), none());
            push_row(&mut snap.rows, &mut n, lbl("喇叭 / 警笛", "Horn / Siren"), act(177), none());
            push_row(&mut snap.rows, &mut n, lbl("车灯 / 车顶", "Lights / Roof"), act(168), none());
            push_row(&mut snap.rows, &mut n, lbl("切换电台", "Switch Radio"), act(174), act(173));
            push_row(&mut snap.rows, &mut n, lbl("车内瞄准 / 射击", "Drive-By Aim / Fire"), act(162), act(163));
            push_row(&mut snap.rows, &mut n, lbl("俯身躲避", "Duck in Vehicle"), act(167), none());
            push_row(&mut snap.rows, &mut n, lbl("离开载具", "Exit Vehicle"), act(50), none());
            push_row(&mut snap.rows, &mut n, lbl("视角 / 大地图", "Camera / Map"), act(1), act(362));
        }
        HudMode::VehicleBike => {
            push_row(&mut snap.rows, &mut n, lbl("蹬踏 / 冲刺", "Pedal / Sprint"), act(255), act(257));
            push_row(&mut snap.rows, &mut n, lbl("前刹 / 后刹", "Front / Rear Brake"), act(259), act(260));
            push_row(&mut snap.rows, &mut n, lbl("转向", "Steer"), act(158), act(159));
            push_row(&mut snap.rows, &mut n, lbl("车铃", "Bell"), act(261), none());
            push_row(&mut snap.rows, &mut n, lbl("兔跳", "Bunny Hop"), act(192), none());
            push_row(&mut snap.rows, &mut n, lbl("离开自行车", "Exit Bike"), act(50), none());
            push_row(&mut snap.rows, &mut n, lbl("视角 / 大地图", "Camera / Map"), act(1), act(362));
        }
        HudMode::VehicleAircraft => {
            push_row(&mut snap.rows, &mut n, lbl("油门升 / 降", "Throttle Up / Down"), key("W"), key("S"));
            push_row(&mut snap.rows, &mut n, lbl("偏航左 / 右", "Yaw Left / Right"), key("A"), key("D"));
            push_row(&mut snap.rows, &mut n, lbl("俯仰", "Pitch"), act(226), act(225));
            push_row(&mut snap.rows, &mut n, lbl("滚转", "Roll"), act(219), act(220));
            push_row(&mut snap.rows, &mut n, lbl("机载武器", "Aircraft Weapon"), act(230), none());
            push_row(&mut snap.rows, &mut n, lbl("垂直起降", "VTOL Mode"), act(237), none());
            push_row(&mut snap.rows, &mut n, lbl("离开载具", "Exit Vehicle"), act(50), none());
            push_row(&mut snap.rows, &mut n, lbl("大地图", "Map"), act(362), none());
        }
        HudMode::VehicleBoat => {
            push_row(&mut snap.rows, &mut n, lbl("加速 / 倒退", "Throttle / Reverse"), act(165), act(166));
            push_row(&mut snap.rows, &mut n, lbl("转向", "Steer"), act(158), act(159));
            push_row(&mut snap.rows, &mut n, lbl("瞄准 / 射击", "Aim / Fire"), act(162), act(163));
            push_row(&mut snap.rows, &mut n, lbl("离开船只", "Exit Boat"), act(50), none());
            push_row(&mut snap.rows, &mut n, lbl("视角 / 大地图", "Camera / Map"), act(1), act(362));
        }
        HudMode::VehicleSub => {
            push_row(&mut snap.rows, &mut n, lbl("前进 / 后退", "Forward / Reverse"), act(249), act(250));
            push_row(&mut snap.rows, &mut n, lbl("转向", "Steer"), act(244), act(245));
            push_row(&mut snap.rows, &mut n, lbl("上浮 / 下潜", "Surface / Dive"), act(251), act(252));
            push_row(&mut snap.rows, &mut n, lbl("俯仰", "Pitch"), act(248), act(247));
            push_row(&mut snap.rows, &mut n, lbl("离开潜艇", "Exit Sub"), act(50), none());
            push_row(&mut snap.rows, &mut n, lbl("切换视角", "Switch Camera"), act(1), none());
        }
        HudMode::Swimming => {
            if is_default_wasd(cfg) {
                push_row(&mut snap.rows, &mut n, lbl("游动", "Swim"), key("WASD"), none());
            } else {
                push_row(&mut snap.rows, &mut n, lbl("游动", "Swim"), act(67), act(68));
            }
            push_row(&mut snap.rows, &mut n, lbl("加速游动", "Swim Fast"), act(724), none());
            push_row(&mut snap.rows, &mut n, lbl("潜水 / 下潜", "Dive"), act(105), act(71));
            push_row(&mut snap.rows, &mut n, lbl("切换视角", "Switch Camera"), act(1), none());
            push_row(&mut snap.rows, &mut n, lbl("大地图", "Map"), act(362), none());
        }
        HudMode::Parachute => {
            push_row(&mut snap.rows, &mut n, lbl("转向", "Steer"), act(338), act(339));
            push_row(&mut snap.rows, &mut n, lbl("滑翔俯仰", "Glide Pitch"), act(342), act(341));
            push_row(&mut snap.rows, &mut n, lbl("左 / 右减速", "Brake Left / Right"), act(343), act(344));
            push_row(&mut snap.rows, &mut n, lbl("精准着陆", "Precision Land"), act(346), none());
            push_row(&mut snap.rows, &mut n, lbl("彩烟", "Smoke Trail"), act(345), none());
        }
    }

    snap.row_count = n as u8;
    snap
}

/// Exported C-ABI query called by `doomsday_native.dll::keybind_hud` once per Present frame.
/// Returns:
/// - `0`: hidden (caller draws nothing)
/// - `1`: visible and unchanged (`generation == last_gen`; caller reuses cached VRAM texture)
/// - `2`: visible and updated (`*out` filled with new header/rows/generation)
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_kbm_get_hud_snapshot(
    out: *mut PcKeybindHudSnapshotC,
    last_gen: u64,
) -> u32 {
    let raw_mode = HudMode::from_u8(LIVE_HUD_MODE.load(Ordering::Acquire));
    if raw_mode == HudMode::Hidden {
        return 0;
    }
    if !should_show_pc_icons() {
        return 0;
    }
    let user_enabled = match env_hud_override() {
        Some(v) => v,
        None => live_config().read().keybind_hud_enabled,
    };
    if !user_enabled {
        return 0;
    }
    let cfg_gen = config_generation();
    let local_gen = LIVE_HUD_LOCAL_GEN.load(Ordering::Acquire);
    let lang = crate::pc_i18n::active_overlay_lang();
    let combined_gen = (cfg_gen << 32)
        ^ (local_gen.wrapping_mul(0x9E37_79B9_7F4A_7C15))
        ^ ((lang.as_u8() as u64) << 8)
        ^ (raw_mode as u64);
    let combined_gen = if combined_gen == 0 { 1 } else { combined_gen };
    if combined_gen == last_gen {
        return 1;
    }
    if !out.is_null() {
        let cfg = live_config().read();
        let snap = build_hud_snapshot_for_mode_lang(&cfg, raw_mode, combined_gen, lang);
        unsafe { *out = snap };
    }
    2
}

/// Exported C-ABI hotkey toggle called by `doomsday_native.dll::present` on `F1` press.
/// Toggles `keybind_hud_enabled`, bumps generation, persists to `kbm_config.json`, and returns:
/// - `0`: toggled OFF (key handled)
/// - `1`: toggled ON (key handled)
/// - `0xFF`: ignored because live keybind capture is active in Settings (caller must forward `F1`)
#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_kbm_toggle_keybind_hud() -> u8 {
    // Allow binding `F1` inside Settings keybind capture instead of toggling HUD!
    if crate::pc_settings_ui::is_rebind_capturing() {
        return 0xFF;
    }
    let (new_val, snapshot) = {
        let mut cfg = live_config().write();
        cfg.keybind_hud_enabled = !cfg.keybind_hud_enabled;
        bump_config_generation();
        LIVE_HUD_LOCAL_GEN.fetch_add(1, Ordering::AcqRel);
        (cfg.keybind_hud_enabled, cfg.clone())
    };
    let _ = save_config_to_disk(&snapshot);
    pc_log!(
        "[KBM_HUD] toggled keybind_hud_enabled={} (hotkey=F1)",
        new_val
    );
    u8::from(new_val)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hud_context_classification_all_modes() {
        let base = HudContextInputs {
            in_3d_world: true,
            cam_active: true,
            look_ctx_active: true,
            ..Default::default()
        };
        assert_eq!(classify_hud_mode(base), HudMode::OnFoot);
        assert_eq!(
            classify_hud_mode(HudContextInputs { ui_blocked: true, ..base }),
            HudMode::Hidden
        );
        assert_eq!(
            classify_hud_mode(HudContextInputs { aiming_rmb: true, ..base }),
            HudMode::Aiming
        );
        assert_eq!(
            classify_hud_mode(HudContextInputs { in_vehicle: true, ..base }),
            HudMode::VehicleCar
        );
        assert_eq!(
            classify_hud_mode(HudContextInputs { in_vehicle: true, bike_ctx_active: true, ..base }),
            HudMode::VehicleBike
        );
        assert_eq!(
            classify_hud_mode(HudContextInputs { in_vehicle: true, fly_ctx_active: true, ..base }),
            HudMode::VehicleAircraft
        );
        assert_eq!(
            classify_hud_mode(HudContextInputs { in_vehicle: true, boat_ctx_active: true, ..base }),
            HudMode::VehicleBoat
        );
        assert_eq!(
            classify_hud_mode(HudContextInputs { in_vehicle: true, sub_ctx_active: true, ..base }),
            HudMode::VehicleSub
        );
        assert_eq!(
            classify_hud_mode(HudContextInputs { swim_ctx_active: true, jump_ctx_active: false, ..base }),
            HudMode::Swimming
        );
        assert_eq!(
            classify_hud_mode(HudContextInputs { parachute_ctx_active: true, ..base }),
            HudMode::Parachute
        );
    }

    #[test]
    fn test_hud_snapshot_reflects_live_custom_keybinds() {
        let mut cfg = KbmConfig::defaults();
        let snap = build_hud_snapshot_for_mode_lang(&cfg, HudMode::OnFoot, 42, crate::pc_i18n::UiLang::ZhHans);
        assert_eq!(snap.visible, 1);
        assert_eq!(snap.mode, HudMode::OnFoot as u8);
        assert!(snap.row_count >= 10);
        // Verify jump row starts with SPACE
        let jump_row = snap.rows[..snap.row_count as usize]
            .iter()
            .find(|r| {
                std::ffi::CStr::from_bytes_until_nul(&r.label_utf8)
                    .ok()
                    .and_then(|c| c.to_str().ok())
                    .is_some_and(|s| s.contains("跳跃"))
            })
            .expect("jump row");
        assert_eq!(
            std::ffi::CStr::from_bytes_until_nul(&jump_row.key1_utf8)
                .unwrap()
                .to_str()
                .unwrap(),
            "SPACE"
        );
        // Rebind Jump (49) -> B and confirm HUD updates immediately
        let _ = cfg.rebind_action(49, false, InputCond::Key(b'B' as u16));
        let snap2 = build_hud_snapshot_for_mode_lang(&cfg, HudMode::OnFoot, 43, crate::pc_i18n::UiLang::ZhHans);
        let jump_row2 = snap2.rows[..snap2.row_count as usize]
            .iter()
            .find(|r| {
                std::ffi::CStr::from_bytes_until_nul(&r.label_utf8)
                    .ok()
                    .and_then(|c| c.to_str().ok())
                    .is_some_and(|s| s.contains("跳跃"))
            })
            .expect("jump row after rebind");
        assert_eq!(
            std::ffi::CStr::from_bytes_until_nul(&jump_row2.key1_utf8)
                .unwrap()
                .to_str()
                .unwrap(),
            "B"
        );
    }

    #[test]
    fn test_hud_all_modes_english_pure_ascii_and_fits_cabi_buffer() {
        let cfg = KbmConfig::defaults();
        let modes = [
            HudMode::OnFoot,
            HudMode::Aiming,
            HudMode::VehicleCar,
            HudMode::VehicleBike,
            HudMode::VehicleAircraft,
            HudMode::VehicleBoat,
            HudMode::VehicleSub,
            HudMode::Swimming,
            HudMode::Parachute,
        ];
        for mode in modes {
            let snap = build_hud_snapshot_for_mode_lang(&cfg, mode, 100, crate::pc_i18n::UiLang::En);
            assert_eq!(snap.visible, 1);
            assert!(snap.row_count > 0, "mode={mode:?} has 0 rows");
            let hdr = std::ffi::CStr::from_bytes_until_nul(&snap.header_utf8)
                .unwrap()
                .to_str()
                .unwrap();
            assert!(!hdr.is_empty() && hdr.is_ascii(), "non-ASCII EN header: {hdr:?}");
            for r in &snap.rows[..snap.row_count as usize] {
                let lbl = std::ffi::CStr::from_bytes_until_nul(&r.label_utf8)
                    .unwrap()
                    .to_str()
                    .unwrap();
                let k1 = std::ffi::CStr::from_bytes_until_nul(&r.key1_utf8)
                    .unwrap()
                    .to_str()
                    .unwrap();
                let k2 = std::ffi::CStr::from_bytes_until_nul(&r.key2_utf8)
                    .unwrap()
                    .to_str()
                    .unwrap();
                assert!(!lbl.is_empty() && lbl.is_ascii(), "mode={mode:?} non-ASCII label: {lbl:?}");
                assert!(k1.is_ascii() && k2.is_ascii(), "mode={mode:?} non-ASCII badge: {k1:?} / {k2:?}");
                assert!(lbl.len() < 40, "mode={mode:?} label too long for HUD panel: {lbl:?}");
            }
        }
    }

    #[test]
    fn test_keybind_hud_distinguishes_lalt_and_ralt() {
        assert_eq!(key_code_to_badge(KEY_LALT), (KEY_KIND_KEY, "LALT".to_string()));
        assert_eq!(key_code_to_badge(KEY_RALT), (KEY_KIND_KEY, "RALT".to_string()));
    }
}
