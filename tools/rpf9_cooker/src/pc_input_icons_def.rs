//! Single source of truth for offline-cooked PC keycap & mouse prompt icons
//! (`pc.input_icons.<Sym>` + dual-registered `platform_xbsx.input_icons.Main_Button_<100..200>`).
//!
//! Included by BOTH `tools/rpf9_cooker` (offline `input_icons.gfx` Scaleform vector builder)
//! and `runtime/platform` (build-time hooked dynamic prompt icon resolver) so symbol names
//! and numeric icon IDs (`100..=200`) can never drift.

pub const PC_ICON_BASE: u32 = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcIconKind {
    /// Standard square-ish rounded keycap (`A..Z`, `0..9`, punctuation, `F1..F12`, `N0..N9`).
    KeySquare,
    /// Medium-wide pill keycap (`ESC`, `TAB`, `LALT`, `RALT`, `DEL`, `INS`, `HOME`, `END`, `CAPS`, `CTRL`, `PGUP`, `PGDN`, `BKSP`, `WASD`, `A/D`, `W/S`, `N4/6`, `N5/8`).
    KeyWide,
    /// Extra-wide pill keycap (`SPACE`, `ENTER`, `SHIFT`).
    KeyExtraWide,
    /// Mouse silhouette with highlighted button/wheel/motion motif.
    MouseLmb,
    MouseRmb,
    MouseMmb,
    MouseX1,
    MouseX2,
    MouseWheelUp,
    MouseWheelDn,
    MouseWheel,
    MouseMove,
    /// Directional arrow keycap with vector chevron/triangle.
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Arrows4,
}

#[derive(Clone, Copy, Debug)]
pub struct PcIconSpec {
    pub id: u32,
    pub sym: &'static str,
    pub label: &'static str,
    pub kind: PcIconKind,
}

const fn ic(id: u32, sym: &'static str, label: &'static str, kind: PcIconKind) -> PcIconSpec {
    PcIconSpec {
        id,
        sym,
        label,
        kind,
    }
}

pub const PC_ICON_UNBOUND: u32 = 100;
pub const PC_ICON_MOUSE_LMB: u32 = 101;
pub const PC_ICON_MOUSE_RMB: u32 = 102;
pub const PC_ICON_MOUSE_MMB: u32 = 103;
pub const PC_ICON_MOUSE_X1: u32 = 104;
pub const PC_ICON_MOUSE_X2: u32 = 105;
pub const PC_ICON_MOUSE_WHEEL_UP: u32 = 106;
pub const PC_ICON_MOUSE_WHEEL_DN: u32 = 107;
pub const PC_ICON_MOUSE_WHEEL: u32 = 108;
pub const PC_ICON_MOUSE_MOVE: u32 = 109;
pub const PC_ICON_WASD: u32 = 110;
pub const PC_ICON_ARROWS: u32 = 111;
pub const PC_ICON_AD: u32 = 112;
pub const PC_ICON_WS: u32 = 113;

pub const PC_ICON_KEY_A: u32 = 114;
pub const PC_ICON_KEY_0: u32 = 140;
pub const PC_ICON_KEY_F1: u32 = 150;

pub const PC_ICON_SPACE: u32 = 162;
pub const PC_ICON_ENTER: u32 = 163;
pub const PC_ICON_ESC: u32 = 164;
pub const PC_ICON_TAB: u32 = 165;
pub const PC_ICON_BACKSPACE: u32 = 166;
pub const PC_ICON_SHIFT: u32 = 167;
pub const PC_ICON_CTRL: u32 = 168;
pub const PC_ICON_LALT: u32 = 169;
pub const PC_ICON_CAPSLOCK: u32 = 170;
pub const PC_ICON_INSERT: u32 = 171;
pub const PC_ICON_DELETE: u32 = 172;
pub const PC_ICON_HOME: u32 = 173;
pub const PC_ICON_END: u32 = 174;
pub const PC_ICON_PAGEUP: u32 = 175;
pub const PC_ICON_PAGEDOWN: u32 = 176;
pub const PC_ICON_SHIFT_V: u32 = 177;

pub const PC_ICON_UP: u32 = 178;
pub const PC_ICON_DOWN: u32 = 179;
pub const PC_ICON_LEFT: u32 = 180;
pub const PC_ICON_RIGHT: u32 = 181;

pub const PC_ICON_COMMA: u32 = 182;
pub const PC_ICON_PERIOD: u32 = 183;
pub const PC_ICON_LBRACKET: u32 = 184;
pub const PC_ICON_RBRACKET: u32 = 185;
pub const PC_ICON_MINUS: u32 = 186;
pub const PC_ICON_PLUS: u32 = 187;

pub const PC_ICON_NUM0: u32 = 188;
pub const PC_ICON_NUM46: u32 = 198;
pub const PC_ICON_NUM58: u32 = 199;
pub const PC_ICON_RALT: u32 = 200;

/// Complete 101-entry PC icon catalog (`id = 100..=200`, indexed by `id - PC_ICON_BASE`).
pub const PC_ICON_CATALOG: &[PcIconSpec] = &[
    // 100: unbound
    ic(100, "Key_Unbound", "---", PcIconKind::KeyWide),
    // 101..109: mouse
    ic(101, "Mouse_LMB", "LMB", PcIconKind::MouseLmb),
    ic(102, "Mouse_RMB", "RMB", PcIconKind::MouseRmb),
    ic(103, "Mouse_MMB", "MMB", PcIconKind::MouseMmb),
    ic(104, "Mouse_X1", "M4", PcIconKind::MouseX1),
    ic(105, "Mouse_X2", "M5", PcIconKind::MouseX2),
    ic(106, "Mouse_WheelUp", "WU", PcIconKind::MouseWheelUp),
    ic(107, "Mouse_WheelDn", "WD", PcIconKind::MouseWheelDn),
    ic(108, "Mouse_Wheel", "WHL", PcIconKind::MouseWheel),
    ic(109, "Mouse_Move", "XY", PcIconKind::MouseMove),
    // 110..113: compound movement keys
    ic(110, "Key_WASD", "WASD", PcIconKind::KeyExtraWide),
    ic(111, "Key_Arrows", "ARR", PcIconKind::Arrows4),
    ic(112, "Key_AD", "A/D", PcIconKind::KeyWide),
    ic(113, "Key_WS", "W/S", PcIconKind::KeyWide),
    // 114..139: A..Z
    ic(114, "Key_A", "A", PcIconKind::KeySquare),
    ic(115, "Key_B", "B", PcIconKind::KeySquare),
    ic(116, "Key_C", "C", PcIconKind::KeySquare),
    ic(117, "Key_D", "D", PcIconKind::KeySquare),
    ic(118, "Key_E", "E", PcIconKind::KeySquare),
    ic(119, "Key_F", "F", PcIconKind::KeySquare),
    ic(120, "Key_G", "G", PcIconKind::KeySquare),
    ic(121, "Key_H", "H", PcIconKind::KeySquare),
    ic(122, "Key_I", "I", PcIconKind::KeySquare),
    ic(123, "Key_J", "J", PcIconKind::KeySquare),
    ic(124, "Key_K", "K", PcIconKind::KeySquare),
    ic(125, "Key_L", "L", PcIconKind::KeySquare),
    ic(126, "Key_M", "M", PcIconKind::KeySquare),
    ic(127, "Key_N", "N", PcIconKind::KeySquare),
    ic(128, "Key_O", "O", PcIconKind::KeySquare),
    ic(129, "Key_P", "P", PcIconKind::KeySquare),
    ic(130, "Key_Q", "Q", PcIconKind::KeySquare),
    ic(131, "Key_R", "R", PcIconKind::KeySquare),
    ic(132, "Key_S", "S", PcIconKind::KeySquare),
    ic(133, "Key_T", "T", PcIconKind::KeySquare),
    ic(134, "Key_U", "U", PcIconKind::KeySquare),
    ic(135, "Key_V", "V", PcIconKind::KeySquare),
    ic(136, "Key_W", "W", PcIconKind::KeySquare),
    ic(137, "Key_X", "X", PcIconKind::KeySquare),
    ic(138, "Key_Y", "Y", PcIconKind::KeySquare),
    ic(139, "Key_Z", "Z", PcIconKind::KeySquare),
    // 140..149: 0..9
    ic(140, "Key_0", "0", PcIconKind::KeySquare),
    ic(141, "Key_1", "1", PcIconKind::KeySquare),
    ic(142, "Key_2", "2", PcIconKind::KeySquare),
    ic(143, "Key_3", "3", PcIconKind::KeySquare),
    ic(144, "Key_4", "4", PcIconKind::KeySquare),
    ic(145, "Key_5", "5", PcIconKind::KeySquare),
    ic(146, "Key_6", "6", PcIconKind::KeySquare),
    ic(147, "Key_7", "7", PcIconKind::KeySquare),
    ic(148, "Key_8", "8", PcIconKind::KeySquare),
    ic(149, "Key_9", "9", PcIconKind::KeySquare),
    // 150..161: F1..F12
    ic(150, "Key_F1", "F1", PcIconKind::KeySquare),
    ic(151, "Key_F2", "F2", PcIconKind::KeySquare),
    ic(152, "Key_F3", "F3", PcIconKind::KeySquare),
    ic(153, "Key_F4", "F4", PcIconKind::KeySquare),
    ic(154, "Key_F5", "F5", PcIconKind::KeySquare),
    ic(155, "Key_F6", "F6", PcIconKind::KeySquare),
    ic(156, "Key_F7", "F7", PcIconKind::KeySquare),
    ic(157, "Key_F8", "F8", PcIconKind::KeySquare),
    ic(158, "Key_F9", "F9", PcIconKind::KeySquare),
    ic(159, "Key_F10", "F10", PcIconKind::KeyWide),
    ic(160, "Key_F11", "F11", PcIconKind::KeyWide),
    ic(161, "Key_F12", "F12", PcIconKind::KeyWide),
    // 162..177: modifiers & special keys
    ic(162, "Key_Space", "SPACE", PcIconKind::KeyExtraWide),
    ic(163, "Key_Enter", "ENTER", PcIconKind::KeyExtraWide),
    ic(164, "Key_Esc", "ESC", PcIconKind::KeyWide),
    ic(165, "Key_Tab", "TAB", PcIconKind::KeyWide),
    ic(166, "Key_Backspace", "BKSP", PcIconKind::KeyWide),
    ic(167, "Key_Shift", "SHIFT", PcIconKind::KeyExtraWide),
    ic(168, "Key_Ctrl", "CTRL", PcIconKind::KeyWide),
    ic(169, "Key_LAlt", "LALT", PcIconKind::KeyWide),
    ic(170, "Key_CapsLock", "CAPS", PcIconKind::KeyWide),
    ic(171, "Key_Insert", "INS", PcIconKind::KeyWide),
    ic(172, "Key_Delete", "DEL", PcIconKind::KeyWide),
    ic(173, "Key_Home", "HOME", PcIconKind::KeyWide),
    ic(174, "Key_End", "END", PcIconKind::KeyWide),
    ic(175, "Key_PageUp", "PGUP", PcIconKind::KeyWide),
    ic(176, "Key_PageDown", "PGDN", PcIconKind::KeyWide),
    ic(177, "Key_ShiftV", "SH+V", PcIconKind::KeyWide),
    // 178..181: arrows
    ic(178, "Key_Up", "UP", PcIconKind::ArrowUp),
    ic(179, "Key_Down", "DN", PcIconKind::ArrowDown),
    ic(180, "Key_Left", "LT", PcIconKind::ArrowLeft),
    ic(181, "Key_Right", "RT", PcIconKind::ArrowRight),
    // 182..187: punctuation
    ic(182, "Key_Comma", ",", PcIconKind::KeySquare),
    ic(183, "Key_Period", ".", PcIconKind::KeySquare),
    ic(184, "Key_LBracket", "[", PcIconKind::KeySquare),
    ic(185, "Key_RBracket", "]", PcIconKind::KeySquare),
    ic(186, "Key_Minus", "-", PcIconKind::KeySquare),
    ic(187, "Key_Plus", "+", PcIconKind::KeySquare),
    // 188..199: numpad
    ic(188, "Key_Num0", "N0", PcIconKind::KeySquare),
    ic(189, "Key_Num1", "N1", PcIconKind::KeySquare),
    ic(190, "Key_Num2", "N2", PcIconKind::KeySquare),
    ic(191, "Key_Num3", "N3", PcIconKind::KeySquare),
    ic(192, "Key_Num4", "N4", PcIconKind::KeySquare),
    ic(193, "Key_Num5", "N5", PcIconKind::KeySquare),
    ic(194, "Key_Num6", "N6", PcIconKind::KeySquare),
    ic(195, "Key_Num7", "N7", PcIconKind::KeySquare),
    ic(196, "Key_Num8", "N8", PcIconKind::KeySquare),
    ic(197, "Key_Num9", "N9", PcIconKind::KeySquare),
    ic(198, "Key_Num46", "N4/6", PcIconKind::KeyWide),
    ic(199, "Key_Num58", "N5/8", PcIconKind::KeyWide),
    // 200: distinct Right Alt keycap (visually separate from Left Alt `169`)
    ic(200, "Key_RAlt", "RALT", PcIconKind::KeyWide),
];

#[inline]
pub fn pc_icon_by_id(id: u32) -> Option<&'static PcIconSpec> {
    let idx = id.checked_sub(PC_ICON_BASE)? as usize;
    PC_ICON_CATALOG.get(idx)
}

#[inline]
pub fn pc_icon_symbol_name(id: u32) -> Option<&'static str> {
    pc_icon_by_id(id).map(|s| s.sym)
}

/// Maps a canonical PC key code (`0..512`, matching `pc_kbm::KEY_*`) to its PC icon ID (`100..=200`).
pub fn pc_icon_id_for_key(key: u16) -> u32 {
    match key {
        0x41..=0x5A => PC_ICON_KEY_A + (key - 0x41) as u32,
        0x30..=0x39 => PC_ICON_KEY_0 + (key - 0x30) as u32,
        0x70..=0x7B => PC_ICON_KEY_F1 + (key - 0x70) as u32,
        0x60..=0x69 => PC_ICON_NUM0 + (key - 0x60) as u32,
        0x20 => PC_ICON_SPACE,
        0x0D | 0x10D => PC_ICON_ENTER,
        0x1B => PC_ICON_ESC,
        0x09 => PC_ICON_TAB,
        0x08 => PC_ICON_BACKSPACE,
        0x10 | 0xA0 | 0xA1 => PC_ICON_SHIFT,
        0x11 | 0xA2 | 0xA3 => PC_ICON_CTRL,
        0x12 | 0xA4 => PC_ICON_LALT,
        0xA5 => PC_ICON_RALT,
        0x14 => PC_ICON_CAPSLOCK,
        0x2D => PC_ICON_INSERT,
        0x2E => PC_ICON_DELETE,
        0x24 => PC_ICON_HOME,
        0x23 => PC_ICON_END,
        0x21 => PC_ICON_PAGEUP,
        0x22 => PC_ICON_PAGEDOWN,
        0x26 => PC_ICON_UP,
        0x28 => PC_ICON_DOWN,
        0x25 => PC_ICON_LEFT,
        0x27 => PC_ICON_RIGHT,
        0xBC => PC_ICON_COMMA,
        0xBE => PC_ICON_PERIOD,
        0xDB => PC_ICON_LBRACKET,
        0xDD => PC_ICON_RBRACKET,
        0xBD | 0x6D => PC_ICON_MINUS,
        0xBB | 0x6B => PC_ICON_PLUS,
        _ => PC_ICON_UNBOUND,
    }
}

/// Fallback mapping from Xbox `Main_Button_4..59` icon IDs (verified both from
/// `game_scarlett_master.exe` `.rdata` `0x0619d150..0x0619d1bf` / `0x01b4e7c0` AND directly from
/// rendered vector sprites in `data.rpf/sub[513]/fi=2` `input_icons.gfx`) to default PC keycap /
/// mouse icons. Used ONLY when an unmapped action or raw Xbox button token (`~INPUT_30~`) is
/// resolved while in PC prompt mode.
pub fn pc_icon_id_for_xbox_fallback(xbox_id: u32) -> u32 {
    match xbox_id {
        // 4..11: Xbox D-Pad sprites in `input_icons.gfx` (`0x0619d170[0..4]` = 4,7,5,6)
        4 => PC_ICON_UP,               // D-Pad Up
        5 => PC_ICON_DOWN,             // D-Pad Down
        6 => PC_ICON_LEFT,             // D-Pad Left
        7 => PC_ICON_RIGHT,            // D-Pad Right
        8 | 9 | 10 | 11 => PC_ICON_ARROWS, // D-Pad Base / All / Up+Down / Left+Right
        // 12..20, 58: Left Stick sprites
        12 => PC_ICON_KEY_A + 22,      // LS Up -> W
        13 => PC_ICON_KEY_A + 18,      // LS Down -> S
        14 => PC_ICON_KEY_A,           // LS Left -> A
        15 => PC_ICON_KEY_A + 3,       // LS Right -> D
        16 => PC_ICON_CTRL,            // L3 (LS Click) -> Ctrl
        17 | 20 | 58 => PC_ICON_WASD,  // LS All / Rotate CCW / Rotate CW -> WASD
        18 => PC_ICON_WS,              // LS Up/Down -> W/S
        19 => PC_ICON_AD,              // LS Left/Right -> A/D
        // 21..29, 59: Right Stick sprites
        21..=24 | 26..=29 | 59 => PC_ICON_MOUSE_MOVE, // RS Dir / All / Axes / Rotate -> Mouse
        25 => PC_ICON_KEY_A + 2,       // R3 (RS Click) -> C
        // 30..33: Face buttons
        30 => PC_ICON_ENTER,           // A -> Enter
        31 => PC_ICON_ESC,             // B -> Esc (UI cancel 397/426/387 resolve directly to BKSP)
        32 => PC_ICON_KEY_A + 17,      // X -> R
        33 => PC_ICON_KEY_A + 5,       // Y -> F
        // 34..39: Bumpers, Triggers, Menu, View (`input_icons.gfx` verified!)
        34 => PC_ICON_KEY_A + 16,      // LB -> Q
        35 => PC_ICON_MOUSE_RMB,       // LT -> RMB
        36 => PC_ICON_KEY_A + 4,       // RB -> E
        37 => PC_ICON_MOUSE_LMB,       // RT -> LMB
        38 => PC_ICON_ESC,             // Menu (Hamburger / Start) -> Esc
        39 => PC_ICON_TAB,             // View (Overlapping Windows / Back) -> Tab
        _ => PC_ICON_UNBOUND,
    }
}
