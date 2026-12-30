//! Native GTA VI Settings Menu integration for PC Keyboard & Mouse controls.
//!
//! Architecture (zero self-drawn overlay UI, zero runtime translation/emulation):
//! - Hooks GTA VI's native `SettingsMenuDataProvider` (shared by both Title/Main Menu Settings
//!   and Pause Menu Settings) at build time via `tools/pe_relinker` direct call-site patches.
//! - Under native `Settings -> Controls` (`ControlsSetting = 0x1b243adf`), prepends a native
//!   **Input Device** (`输入设备`) mutually-exclusive `NativeIntStepperItem` (`键盘鼠标  1 / 2` / `手柄  2 / 2`):
//!   - Selecting **Gamepad (`手柄`)** preserves 100% of the original Xbox controller presets and
//!     native controller diagram (`ControlConfigVisible = true`).
//!   - Selecting **Keyboard & Mouse (`键盘鼠标`)** hides the Xbox diagram, enables the native
//!     right-hand `InfoPanel` (`InfoPanelVisible = true`), and populates native GTA VI list items:
//!       * Native `FloatSlider`s for Walk / Aim / Drive mouse sensitivity
//!       * Native `Toggle` for Invert Mouse Y (`Converter = 0x471b54f1`)
//!       * Native `NativeIntStepperItem` for Prompt Icon Style (`自动切换 / PC 键鼠 / Xbox 手柄`)
//!       * Grouped native `Button` (`0xb45c2d5a`, zero radio circles) keybinding rows
//!         (On-Foot / Combat / Vehicle / Aircraft & Boat / UI & Map) with live key/mouse-button/wheel
//!         capture, conflict auto-swap, ESC cancel, and DEL clear
//!       * Explicit native `Button` Apply & Save / Restore Defaults rows, plus full integration with
//!         GTA VI's native Unapplied Changes confirmation dialog.
//! - Inserts independent top-level `画质` (`GraphicsSetting`) right beside `显示` (`DisplaySetting`).
//! - Provides native `fwuiValueConversion` lookup (`0x7F10..0x7F17`) and `Button` `FlowOp` dispatch
//!   (`0x7F18..0x7F1F`) with zero `data.rpf` modifications.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::{CString, c_char};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;

use crate::pc_i18n::{UiLang, active_ui_lang, tr, tr_lang};
use crate::pc_kbm::{InputCond, KEY_DELETE, KEY_ESCAPE, kbm_diag_enabled, query_qpc, qpc_freq_hz};
use crate::pc_kbm_config::{
    BindCategory, DEFAULT_SENS_AIM, DEFAULT_SENS_DRIVE, DEFAULT_SENS_WALK, KbmConfig, MAX_SENS,
    MIN_SENS, PromptIconMode, action_label, bump_config_generation, category_label,
    format_cond_pretty_lang, input_cond_to_token, live_config, save_config_to_disk,
};
use crate::pc_log;
use crate::pc_mods::{
    ModManagerSnapshot, ModUiSnapshotItem, ModUiStatus, cancel_pending_delete_for_ui,
    disable_mod_for_ui, enable_or_load_mod_for_ui, load_new_mods_for_ui, refresh_mods_for_ui,
    snapshot_for_ui, uninstall_mod_for_ui, unquarantine_mod_for_ui,
};

// ============================================================================
// Verified RVAs in game_scarlett_master.exe v1.0.2.1
// ============================================================================

const RVA_CTEXT_GET_ORIG: usize = 0x00b8_5cf0;
const RVA_CTEXT_LOOKUP_INNER_ORIG: usize = 0x0375_d280;
const RVA_DP_POPULATE_CAT_ORIG: usize = 0x0239_d1b0;
const RVA_ITEM_SRC_POPULATE_ORIG: usize = 0x0239_d470;
const RVA_RADIO_APPLY_TO_GROUP: usize = 0x023a_cd20;
const RVA_CTRL_PREVIEW_SET_SCHEME: usize = 0x0239_03c0;
const RVA_RESTORE_SINGLE_ORIG: usize = 0x023a_70b0;
const RVA_RESTORE_ALL_ORIG: usize = 0x023a_6f10;
const RVA_APPLY_SETTINGS_ORIG: usize = 0x023a_5ed0;
const RVA_APPLY_CTRL_SCHEME_ORIG: usize = 0x023a_71c0;
const RVA_RESTORE_PREV_ORIG: usize = 0x023a_7250;
const RVA_RESTORE_PREV2_ORIG: usize = 0x023a_7180;
const RVA_HAS_UNAPPLIED_DP_ORIG: usize = 0x0239_abd0;
const RVA_HAS_UNAPPLIED_GEN_ORIG: usize = 0x0224_76b0;
const RVA_DP_OPEN_ORIG: usize = 0x023a_5a50;
const RVA_DP_CLOSE_ORIG: usize = 0x023a_5b90;
const RVA_DP_CLEAR_CATS: usize = 0x0599_9fc0;
const RVA_DP_GET_CAT_CTX: usize = 0x0078_7a40;
const RVA_DP_INIT_CAT_LIST: usize = 0x0038_ab60;
const RVA_DP_HIDE_ACCOUNT_CAT: usize = 0x0220_ee40;
const RVA_DP_ADD_CATEGORY: usize = 0x023a_5790;

const RVA_VALUE_CONV_FIND_ORIG: usize = 0x0187_48b0;
const RVA_FLOW_OP_EXEC_ORIG: usize = 0x0230_bb90;
const RVA_RAGE_CONVERT_VALUE: usize = 0x0059_2930;
const RVA_CLASS_INTDICT_PTR: usize = 0x0685_e5f0;
const RVA_CLASS_INTDICT_INIT: usize = 0x05a5_3250;
const RVA_VC_SLOT1_RET1: usize = 0x0042_6320;
const RVA_VC_SLOT2_CONVERT_PROP: usize = 0x0100_bab0;
const RVA_VC_SLOT4_GET_CLASS: usize = 0x00a9_8420;
const RVA_VC_SLOT6_TARGET_TYPE: usize = 0x008e_1670;
const RVA_VC_SLOT7_TARGET_SUBTYPE: usize = 0x022e_bcf0;

const RVA_DP_ON_FOCUSED: usize = 0x0239_b480;
const RVA_DP_REFRESH: usize = 0x0239_ac30;
const RVA_DP_SET_LAYOUT_STYLE: usize = 0x0239_d460;
const RVA_DP_UPDATE_INFOPANEL_VIS: usize = 0x0239_b7e0;

const RVA_ITEM_SRC_CREATE_GROUP: usize = 0x0239_e120;
const RVA_ITEM_SRC_ADD_CTRL_SCHEME: usize = 0x0239_e1f0;
const RVA_ITEM_SRC_FINALIZE_GROUP: usize = 0x0239_c710;
const RVA_ITEM_SRC_FIND_BY_INDEX: usize = 0x0239_c580;
const RVA_GROUP_GROW_ARRAY: usize = 0x022b_e480;
const RVA_ITEM_SRC_SET_TOTAL_ROWS: usize = 0x0230_f020;
const RVA_ITEM_SRC_SET_SETTING_COUNT: usize = 0x05a0_eca0;

const RVA_SET_BOOL_PROP: usize = 0x00b8_4c10;
const RVA_SET_BOOL_PROP2: usize = 0x00b8_4c30;
const RVA_SET_U32_PROP: usize = 0x0231_fbf0;
const RVA_NOTIFY_BOOL_PROP: usize = 0x0239_eee0;
const RVA_NOTIFY_F32_PROP: usize = 0x023a_3fa0;
const RVA_NOTIFY_I32_PROP: usize = 0x023a_38e0;

// Reflection descriptor globals & lazy initializers
const RVA_CLASS_RADIO_PTR: usize = 0x0687_e030;
const RVA_CLASS_RADIO_INIT: usize = 0x05ca_55a0;
const RVA_CLASS_FLOAT_PTR: usize = 0x0687_ea80;
const RVA_CLASS_FLOAT_INIT: usize = 0x05ca_5720;
const RVA_CLASS_TOGGLE_PTR: usize = 0x0687_ec00;
const RVA_CLASS_TOGGLE_INIT: usize = 0x05ca_5760;
const RVA_CLASS_LABEL_STEPPER_PTR: usize = 0x0687_ddf8;
const RVA_CLASS_LABEL_STEPPER_INIT: usize = 0x05ca_54e0;
const RVA_CLASS_INT_STEPPER_PTR: usize = 0x0687_e480;
const RVA_CLASS_INT_STEPPER_INIT: usize = 0x05ca_5620;
const RVA_CLASS_BUTTON_PTR: usize = 0x0687_d600;
const RVA_CLASS_BUTTON_INIT: usize = 0x0586_2fd0;

// Native RAGE SettingsItem method RVAs (exact entries from game_scarlett_master.exe .rdata)
const RVA_QI_BASE: usize = 0x0239_ef20;
const RVA_QI_OBSERVED: usize = 0x023a_34a0;
const RVA_GET_CLASS_RADIO: usize = 0x0238_1e00;
const RVA_GET_CLASS_FLOAT: usize = 0x0238_18e0;
const RVA_GET_CLASS_TOGGLE: usize = 0x0238_1810;
const RVA_GET_CLASS_INT_STEPPER: usize = 0x0238_1c20;
const RVA_GET_CLASS_BUTTON: usize = 0x0239_fb50;
const RVA_ISA_BASE: usize = 0x0239_ee10;
const RVA_ISA_OBSERVED: usize = 0x023a_34d0;
const RVA_M4_BASE: usize = 0x0239_ee40;
const RVA_M4_OBSERVED: usize = 0x023a_3510;
const RVA_M5_BASE: usize = 0x0018_ab70;
const RVA_M5_OBSERVED: usize = 0x023a_3530;
const RVA_M6_BASE: usize = 0x0224_d620;
const RVA_M6_OBSERVED: usize = 0x022f_bba0;
const RVA_NOP_RET: usize = 0x0000_4380;
const RVA_RET_ZERO: usize = 0x0000_4810;
const RVA_RADIO_UPDATE_VIS: usize = 0x0239_ee60;
const RVA_RADIO_REFRESH: usize = 0x0239_eec0;

const RVA_INFOPANEL_GET_HDR: usize = 0x0239_eca0;
const RVA_INFOPANEL_M2: usize = 0x0042_6320;
const RVA_INFOPANEL_M3: usize = 0x0001_cef0;
const RVA_INFOPANEL_M4: usize = 0x0239_ecb0;

const RVA_DATAOBJ_GET_DESC: usize = 0x0239_eb80;
const RVA_DATAOBJ_M2: usize = 0x0222_1120;
const RVA_DATAOBJ_GET_EXTRA: usize = 0x0239_eb90;

// Settings constants
const CAT_CONTROLS_SETTING: u32 = 0x1b24_3adf;
pub const CAT_MODS_SETTING: u32 = 0x7F20_0000;
const KEY_MODS_SETTING: u32 = 0x7F20_0000;
const LAYOUT_STANDARD_LIST: u32 = 0xe4df_46d5;
const INFOBOX_CONTROLLER_DIAGRAM: u32 = 0xf468_3e38;
const SUBHDR_XBOX_SCHEMES: u32 = 0x2071_8561;

const TEMPLATE_RADIO: u32 = 0x9933_7444;
const TEMPLATE_SLIDER: u32 = 0x80f3_187a;
const TEMPLATE_TOGGLE: u32 = 0x21fd_55a2;
const TEMPLATE_INT_STEPPER: u32 = 0xe870_16bd;
const TEMPLATE_BUTTON: u32 = 0xb45c_2d5a;

const CONVERTER_FLOAT_DEFAULT: u32 = 0x0d2a_5170;
const CONVERTER_TOGGLE_ONOFF: u32 = 0x471b_54f1;
const CONV_SETTINGS_TRANSITION_NAME: u32 = 0x3f66_df14;
/// Lowercase JOAAT of `"pc_settings+button_right_text"` — binds `Transition` -> right-aligned
/// `TXT_RightValue` inside cooked `settings_list_item_value_link` (`data.rpf:602[752]`).
const CONV_PC_BUTTON_RIGHT_TEXT: u32 = 0xcf0d_89bb;

// Disjoint Native ValueConverter & Button Transition namespaces
const KBM_CONV_NS_MIN: u32 = 0x7F11_0000;
const KBM_CONV_NS_MAX: u32 = 0x7F11_FFFF;
const CONV_KBM_INPUT_DEVICE: u32 = 0x7F11_0001;
const CONV_KBM_PROMPT_MODE: u32 = 0x7F11_0002;

const BTN_NS_MIN: u32 = 0x7F18_0000;
const BTN_NS_MAX: u32 = 0x7F1F_FFFF;
const BTN_KBM_APPLY: u32 = 0x7F18_0101;
const BTN_KBM_RESET: u32 = 0x7F18_0102;
const BTN_MOD_QUICK_BASE: u32 = 0x7F18_0200; // +0 refresh, +1 load_new, +2 empty refresh
const BTN_MOD_ACT_BASE: u32 = 0x7F18_0210;   // +0 enable, +1 disable, +2 uninstall
// Alternating-phase keybind transitions so `set_u32_prop(&mut it.transition)` refreshes `TXT_RightValue` in-place!
const BTN_KBM_KEYBIND_P0: u32 = 0x7F19_0000; // | (action_id & 0xFFFF)
const BTN_KBM_KEYBIND_P1: u32 = 0x7F1A_0000; // | (action_id & 0xFFFF)

const PROP_ENABLED: u32 = 0x769b_5cd3;
const PROP_CAN_RESTORE: u32 = 0x654f_7df1;
const PROP_VALUE: u32 = 0xf4e5_3011;
const PROP_MAXIMUM: u32 = 0x2463_6400;
const PROP_INDEX: u32 = 0x3dbc_f2f4;
const PROP_RANGE_SIZE: u32 = 0x3790_f4f2;

// Original 8 Xbox controller preset schemes (exact order from 0x0239d6ff..0x0239d7a7)
const XBOX_CTRL_SCHEMES: [(u32, u32, u8); 8] = [
    (0x5d43_e54a, 0, 1),
    (0x685d_c423, 7, 0),
    (0xce1b_b007, 1, 0),
    (0xab92_a525, 4, 0),
    (0xbfc9_5cfe, 5, 0),
    (0xc3b7_3890, 6, 0),
    (0x1df6_8bdf, 2, 0),
    (0xdf22_1095, 3, 0),
];

// Radio group types inside ControlsSetting & ModsSetting
const RADIO_GRP_XBOX_SCHEME: u32 = 1;
const RADIO_GRP_INPUT_DEVICE: u32 = 2;
const RADIO_GRP_KEYBIND: u32 = 3;
const RADIO_GRP_ACTION: u32 = 4;
const RADIO_GRP_ICON_MODE: u32 = 5;
const RADIO_GRP_MOD_QUICK: u32 = 10;
const RADIO_GRP_MOD_ITEM: u32 = 11;
const RADIO_GRP_MOD_ACTION: u32 = 12;
const RADIO_GRP_MOD_EMPTY: u32 = 13;

const ITEM_MAGIC_RADIO: u32 = 0x4B42_4D52; // "KBMR"
const ITEM_MAGIC_FLOAT: u32 = 0x4B42_4D46; // "KBMF"
const ITEM_MAGIC_TOGGLE: u32 = 0x4B42_4D54; // "KBMT"
const ITEM_MAGIC_INT_STEPPER: u32 = 0x4B42_4D49; // "KBMI"
const ITEM_MAGIC_BUTTON: u32 = 0x4B42_4D42; // "KBMB"

// Disjoint CText::Get hash namespaces:
// - `0x7F00_0001..=0x7F09_FFFF`: PC KBM Settings (`0x7F01..0x7F08`)
// - `0x7F0A_0000..=0x7F0F_FFFF`: PC Display/Graphics Settings (`pc_gfx_settings_ui.rs`)
// - `0x7F20_0001..=0x7F2F_FFFF`: Native Mod Management Page (Phase 2)
const HASH_NS_MIN: u32 = 0x7F00_0001;
const HASH_NS_MAX: u32 = 0x7F09_FFFF;
const MOD_HASH_NS_MIN: u32 = 0x7F20_0001;
const MOD_HASH_NS_MAX: u32 = 0x7F2F_FFFF;

// Mod Management static hashes (`0x7F20_xxxx`)
const H_MODS_TAB_TITLE: u32 = 0x7F20_0001;
pub const H_PHONE_MOD_APP_LABEL: u32 = 0x7F20_0002;
const H_MOD_GRP_QUICK: u32 = 0x7F20_0010;
const H_MOD_GRP_LIST: u32 = 0x7F20_0011;
const H_MOD_GRP_ACTIONS: u32 = 0x7F20_0012;
const H_MOD_QUICK_REFRESH_NAME: u32 = 0x7F20_0020;
const H_MOD_QUICK_LOAD_NEW_NAME: u32 = 0x7F20_0021;
const H_MOD_EMPTY_NAME: u32 = 0x7F20_0030;

// Mod Management dual-phase dynamic hashes (P0 <-> P1 forces in-place fwui redraw with ZERO scroll reset)
const H_MOD_QUICK_DESC_P0: u32 = 0x7F21_0000;
const H_MOD_QUICK_DESC_P1: u32 = 0x7F22_0000;
const H_MOD_ITEM_NAME_P0: u32 = 0x7F23_0000;
const H_MOD_ITEM_NAME_P1: u32 = 0x7F24_0000;
const H_MOD_ITEM_DESC_P0: u32 = 0x7F25_0000;
const H_MOD_ITEM_DESC_P1: u32 = 0x7F26_0000;
const H_MOD_ACT_NAME_P0: u32 = 0x7F27_0000;
const H_MOD_ACT_NAME_P1: u32 = 0x7F28_0000;
const H_MOD_ACT_DESC_P0: u32 = 0x7F29_0000;
const H_MOD_ACT_DESC_P1: u32 = 0x7F2A_0000;

// Static headers & item titles (`0x7F01_xxxx`)
const H_GRP_INPUT_DEVICE: u32 = 0x7F01_0001;
const H_GRP_MOUSE: u32 = 0x7F01_0002;
const H_GRP_ICONS: u32 = 0x7F01_0003;
const H_GRP_CAT_BASE: u32 = 0x7F01_0010; // +0..=4 for BindCategory
const H_GRP_ACTIONS: u32 = 0x7F01_0020;

const H_DEV_GAMEPAD_NAME: u32 = 0x7F01_0101;
const H_DEV_GAMEPAD_DESC: u32 = 0x7F01_0102;
const H_DEV_KBM_NAME: u32 = 0x7F01_0103;
const H_DEV_KBM_DESC: u32 = 0x7F01_0104;
const H_DEV_STEPPER_KBM_NAME: u32 = 0x7F01_0105;
const H_DEV_STEPPER_GAMEPAD_NAME: u32 = 0x7F01_0106;

const H_SENS_WALK_NAME: u32 = 0x7F01_0110;
const H_SENS_AIM_NAME: u32 = 0x7F01_0111;
const H_SENS_DRIVE_NAME: u32 = 0x7F01_0112;
const H_INVERT_Y_NAME: u32 = 0x7F01_0113;
const H_KEYBIND_HUD_NAME: u32 = 0x7F01_0114;

const H_ICON_AUTO_NAME: u32 = 0x7F01_0120;
const H_ICON_PC_NAME: u32 = 0x7F01_0121;
const H_ICON_XBOX_NAME: u32 = 0x7F01_0122;
const H_ICON_STEPPER_NAME: u32 = 0x7F01_0123;
const H_ICON_VAL_AUTO: u32 = 0x7F01_0124;
const H_ICON_VAL_PC: u32 = 0x7F01_0125;
const H_ICON_VAL_XBOX: u32 = 0x7F01_0126;

const H_ACT_APPLY_NAME: u32 = 0x7F01_0130;
const H_ACT_RESET_NAME: u32 = 0x7F01_0131;

const H_HINT_REBIND: u32 = 0x7F01_0140;
const H_HINT_APPLY: u32 = 0x7F01_0141;
const H_HINT_RESET: u32 = 0x7F01_0142;
const H_HINT_SELECT: u32 = 0x7F01_0143;
const H_HINT_CONFIRM: u32 = 0x7F01_0144;
const H_EMPTY_STR: u32 = 0x7F01_014F;

// Dynamic alternating-phase hashes (`phase 0` vs `phase 1` forces fwui text reload!)
const H_BIND_KEY_P0: u32 = 0x7F02_0000; // | (action_id & 0xFFFF) — right-aligned PC keycap icons
const H_BIND_NAME_P0: u32 = 0x7F03_0000;
const H_BIND_NAME_P1: u32 = 0x7F04_0000;
const H_BIND_DESC_P0: u32 = 0x7F05_0000;
const H_BIND_DESC_P1: u32 = 0x7F06_0000;
const H_DYN_DESC_P0: u32 = 0x7F07_0000;
const H_DYN_DESC_P1: u32 = 0x7F08_0000;
const H_BIND_KEY_P1: u32 = 0x7F09_0000; // | (action_id & 0xFFFF) — right-aligned PC keycap icons

const DYN_DESC_SENS_WALK: u32 = 1;
const DYN_DESC_SENS_AIM: u32 = 2;
const DYN_DESC_SENS_DRIVE: u32 = 3;
const DYN_DESC_INVERT_Y: u32 = 4;
const DYN_DESC_ICON_AUTO: u32 = 5;
const DYN_DESC_ICON_PC: u32 = 6;
const DYN_DESC_ICON_XBOX: u32 = 7;
const DYN_DESC_ACT_APPLY: u32 = 8;
const DYN_DESC_ACT_RESET: u32 = 9;
const DYN_DESC_PROMPT_MODE: u32 = 10;
const DYN_DESC_KEYBIND_HUD: u32 = 11;

// ============================================================================
// Executable Base & Static Dispatch Tables
// ============================================================================

static EXE_BASE_CACHE: AtomicUsize = AtomicUsize::new(0);
static UI_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static CAPTURE_ACTIVE_FAST: AtomicBool = AtomicBool::new(false);
static PENDING_UI_REFRESH: AtomicBool = AtomicBool::new(false);
static PENDING_CONTROLS_REPOPULATE: AtomicBool = AtomicBool::new(false);
static SELECTED_DEVICE_FAST: AtomicU8 = AtomicU8::new(1); // 0 = Gamepad, 1 = KBM
static SETTINGS_OPEN_FAST: AtomicBool = AtomicBool::new(false);

#[inline]
pub(crate) fn exe_base_pub() -> usize {
    exe_base()
}

#[inline]
fn exe_base() -> usize {
    let cached = EXE_BASE_CACHE.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    let h = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
    if h != 0 {
        EXE_BASE_CACHE.store(h, Ordering::Relaxed);
    }
    h
}

#[inline]
pub fn is_settings_open() -> bool {
    SETTINGS_OPEN_FAST.load(Ordering::Acquire)
}

#[inline]
pub fn is_rebind_capturing() -> bool {
    CAPTURE_ACTIVE_FAST.load(Ordering::Acquire)
}

#[inline]
pub fn is_kbm_tab_selected() -> bool {
    SELECTED_DEVICE_FAST.load(Ordering::Acquire) == 1
}

/// Fallback lifecycle sync when Pause Menu closes back to active 3D gameplay without invoking
/// `SettingsDP_Close (0x023a5b90)` directly.
pub fn auto_close_on_world_resume() {
    crate::pc_gfx_settings_ui::on_settings_closed();
    PENDING_CONTROLS_REPOPULATE.store(false, Ordering::Release);
    if !SETTINGS_OPEN_FAST.swap(false, Ordering::AcqRel) {
        return;
    }
    let mut st = state().lock();
    st.cancel_capture_inner("");
    st.mods.confirm_uninstall_id = None;
    st.session_open = false;
    st.current_dp = 0;
    pc_log!("[KBM_SET] settings_auto_closed (3D camera resumed)");
}

/// Returns `true` for 180ms after a keybind capture finishes/cancels so releasing the captured
/// key (e.g. ESC, Enter, Backspace, Mouse Button) cannot accidentally trigger menu navigation.
pub fn is_capture_guard_active() -> bool {
    if is_rebind_capturing() {
        return true;
    }
    let st = state().lock();
    if st.capture.ended_qpc <= 0 {
        return false;
    }
    let now = query_qpc();
    let elapsed_ms = ((now - st.capture.ended_qpc) as f64) * 1000.0 / qpc_freq_hz();
    elapsed_ms >= 0.0 && elapsed_ms < 180.0
}

struct DispatchTables {
    info_panel: [usize; 6],
    data_obj: [usize; 10],
    radio: [usize; 10],
    float_slider: [usize; 10],
    float_obs: [usize; 2],
    toggle: [usize; 10],
    toggle_obs: [usize; 2],
    int_stepper: [usize; 10],
    int_stepper_obs: [usize; 2],
    button: [usize; 10],
    value_conv: [usize; 8],
}

static DISPATCH_TABLES: OnceLock<DispatchTables> = OnceLock::new();

fn dispatch_tables(base: usize) -> &'static DispatchTables {
    DISPATCH_TABLES.get_or_init(|| DispatchTables {
        info_panel: [
            kbm_item_dtor as *const () as usize,
            base + RVA_INFOPANEL_GET_HDR,
            base + RVA_INFOPANEL_M2,
            base + RVA_INFOPANEL_M3,
            base + RVA_INFOPANEL_M4,
            0,
        ],
        data_obj: [
            kbm_item_dtor as *const () as usize,
            base + RVA_DATAOBJ_GET_DESC,
            base + RVA_DATAOBJ_M2,
            base + RVA_DATAOBJ_GET_EXTRA,
            base + RVA_DATAOBJ_M2,
            base + RVA_RET_ZERO,
            base + RVA_NOP_RET,
            base + RVA_RET_ZERO,
            base + RVA_NOP_RET,
            0,
        ],
        radio: [
            kbm_item_dtor as *const () as usize,
            base + RVA_QI_BASE,
            base + RVA_GET_CLASS_RADIO,
            base + RVA_ISA_BASE,
            base + RVA_M4_BASE,
            base + RVA_M5_BASE,
            base + RVA_M6_BASE,
            base + RVA_NOP_RET,
            base + RVA_RADIO_UPDATE_VIS,
            base + RVA_RADIO_REFRESH,
        ],
        float_slider: [
            kbm_item_dtor as *const () as usize,
            base + RVA_QI_OBSERVED,
            base + RVA_GET_CLASS_FLOAT,
            base + RVA_ISA_OBSERVED,
            base + RVA_M4_OBSERVED,
            base + RVA_M5_OBSERVED,
            base + RVA_M6_OBSERVED,
            kbm_item_init as *const () as usize,
            kbm_item_update_vis as *const () as usize,
            kbm_float_refresh as *const () as usize,
        ],
        float_obs: [
            kbm_item_dtor as *const () as usize,
            kbm_float_on_value_changed as *const () as usize,
        ],
        toggle: [
            kbm_item_dtor as *const () as usize,
            base + RVA_QI_OBSERVED,
            base + RVA_GET_CLASS_TOGGLE,
            base + RVA_ISA_OBSERVED,
            base + RVA_M4_OBSERVED,
            base + RVA_M5_OBSERVED,
            base + RVA_M6_OBSERVED,
            kbm_item_init as *const () as usize,
            kbm_item_update_vis as *const () as usize,
            kbm_toggle_refresh as *const () as usize,
        ],
        toggle_obs: [
            kbm_item_dtor as *const () as usize,
            kbm_toggle_on_value_changed as *const () as usize,
        ],
        int_stepper: [
            kbm_item_dtor as *const () as usize,
            base + RVA_QI_OBSERVED,
            base + RVA_GET_CLASS_INT_STEPPER,
            base + RVA_ISA_OBSERVED,
            base + RVA_M4_OBSERVED,
            base + RVA_M5_OBSERVED,
            base + RVA_M6_OBSERVED,
            kbm_item_init as *const () as usize,
            kbm_item_update_vis as *const () as usize,
            kbm_int_stepper_refresh as *const () as usize,
        ],
        int_stepper_obs: [
            kbm_item_dtor as *const () as usize,
            kbm_int_stepper_on_changed as *const () as usize,
        ],
        button: [
            kbm_item_dtor as *const () as usize,
            base + RVA_QI_BASE,
            base + RVA_GET_CLASS_BUTTON,
            base + RVA_ISA_BASE,
            base + RVA_M4_BASE,
            base + RVA_M5_BASE,
            base + RVA_M6_BASE,
            base + RVA_NOP_RET,
            base + RVA_RADIO_UPDATE_VIS,
            base + RVA_RADIO_REFRESH,
        ],
        value_conv: [
            vc_dtor as *const () as usize,
            base + RVA_VC_SLOT1_RET1,
            base + RVA_VC_SLOT2_CONVERT_PROP,
            vc_convert as *const () as usize,
            base + RVA_VC_SLOT4_GET_CLASS,
            vc_can_convert as *const () as usize,
            base + RVA_VC_SLOT6_TARGET_TYPE,
            base + RVA_VC_SLOT7_TARGET_SUBTYPE,
        ],
    })
}

unsafe fn ensure_reflection_classes_initialized(base: usize) {
    type FnInit = unsafe extern "C" fn();
    let pairs = [
        (RVA_CLASS_RADIO_PTR, RVA_CLASS_RADIO_INIT),
        (RVA_CLASS_FLOAT_PTR, RVA_CLASS_FLOAT_INIT),
        (RVA_CLASS_TOGGLE_PTR, RVA_CLASS_TOGGLE_INIT),
        (RVA_CLASS_LABEL_STEPPER_PTR, RVA_CLASS_LABEL_STEPPER_INIT),
        (RVA_CLASS_INT_STEPPER_PTR, RVA_CLASS_INT_STEPPER_INIT),
        (RVA_CLASS_BUTTON_PTR, RVA_CLASS_BUTTON_INIT),
        (RVA_CLASS_INTDICT_PTR, RVA_CLASS_INTDICT_INIT),
    ];
    for (p_rva, init_rva) in pairs {
        unsafe {
            if *((base + p_rva) as *const usize) == 0 {
                let f: FnInit = std::mem::transmute(base + init_rva);
                f();
            }
        }
    }
}

// ============================================================================
// Native RAGE SettingsItem Binary Layouts (100% reflection-verified offsets)
// ============================================================================

#[repr(C)]
struct NativeRadioItem {
    dispatch_tbl: *const usize, // +0x00
    info_panel_tbl: *const usize, // +0x08
    data_obj_tbl: *const usize, // +0x10
    pad_18: u32,                // +0x18
    name_hash: u32,             // +0x1c
    desc_hash: u32,             // +0x20
    custom_info_box: u32,       // +0x24
    tip_hash: u32,              // +0x28
    extra_2c: u32,              // +0x2c
    extra_30: u32,              // +0x30
    template_hash: u32,         // +0x34
    vis_state: u8,              // +0x38 (0=visible)
    enabled: u8,                // +0x39
    can_restore_default: u8,    // +0x3a
    pad_3b: [u8; 5],            // +0x3b..0x40
    flags_40: [u8; 8],          // +0x40..0x48
    group_type: u32,            // +0x48
    item_id: u32,               // +0x4c
    value: u8,                  // +0x50
    pad_51: [u8; 7],            // +0x51..0x58
    // Private metadata beyond Rockstar's 0x58 size:
    magic: u32,                 // +0x58
    row_idx: u32,               // +0x5c
}

#[repr(C)]
struct NativeFloatSliderItem {
    dispatch_tbl: *const usize, // +0x00
    info_panel_tbl: *const usize, // +0x08
    data_obj_tbl: *const usize, // +0x10
    pad_18: u32,                // +0x18
    name_hash: u32,             // +0x1c
    desc_hash: u32,             // +0x20
    custom_info_box: u32,       // +0x24
    tip_hash: u32,              // +0x28
    extra_2c: u32,              // +0x2c
    extra_30: u32,              // +0x30
    template_hash: u32,         // +0x34
    vis_state: u8,              // +0x38
    enabled: u8,                // +0x39
    can_restore_default: u8,    // +0x3a
    pad_3b: [u8; 5],            // +0x3b..0x40
    setting_hdr: [u64; 3],      // +0x40..0x58 (zeroed; handled by our Rust methods)
    converter: u32,             // +0x58
    pad_5c: u32,                // +0x5c
    obs_tbl: *const usize,      // +0x60
    value: f32,                 // +0x68
    minimum: f32,               // +0x6c
    maximum: f32,               // +0x70
    step: f32,                  // +0x74
    index: f32,                 // +0x78
    range_size: f32,            // +0x7c
    // Private metadata beyond Rockstar's 0x80 size:
    magic: u32,                 // +0x80
    field_id: u32,              // +0x84 (0=walk, 1=aim, 2=drive)
}

#[repr(C)]
struct NativeToggleItem {
    dispatch_tbl: *const usize, // +0x00
    info_panel_tbl: *const usize, // +0x08
    data_obj_tbl: *const usize, // +0x10
    pad_18: u32,                // +0x18
    name_hash: u32,             // +0x1c
    desc_hash: u32,             // +0x20
    custom_info_box: u32,       // +0x24
    tip_hash: u32,              // +0x28
    extra_2c: u32,              // +0x2c
    extra_30: u32,              // +0x30
    template_hash: u32,         // +0x34
    vis_state: u8,              // +0x38
    enabled: u8,                // +0x39
    can_restore_default: u8,    // +0x3a
    pad_3b: [u8; 5],            // +0x3b..0x40
    setting_hdr: [u64; 3],      // +0x40..0x58
    converter: u32,             // +0x58
    pad_5c: u32,                // +0x5c
    obs_tbl: *const usize,      // +0x60
    value: u8,                  // +0x68
    minimum: u8,                // +0x69
    maximum: u8,                // +0x6a
    step: u8,                   // +0x6b
    index: u8,                  // +0x6c
    range_size: u8,             // +0x6d
    pad_6e: [u8; 2],            // +0x6e..0x70
    // Private metadata beyond Rockstar's 0x70 size:
    magic: u32,                 // +0x70
    field_id: u32,              // +0x74 (0=invert_y, 1=keybind_hud_enabled)
}

#[repr(C)]
struct NativeIntStepperItem {
    dispatch_tbl: *const usize,   // +0x00
    info_panel_tbl: *const usize, // +0x08
    data_obj_tbl: *const usize,   // +0x10
    pad_18: u32,                  // +0x18
    name_hash: u32,               // +0x1c
    desc_hash: u32,               // +0x20
    custom_info_box: u32,         // +0x24
    tip_hash: u32,                // +0x28
    extra_2c: u32,                // +0x2c
    extra_30: u32,                // +0x30
    template_hash: u32,           // +0x34 (= 0xe87016bd)
    vis_state: u8,                // +0x38
    enabled: u8,                  // +0x39
    can_restore_default: u8,      // +0x3a
    pad_3b: [u8; 5],              // +0x3b..0x40
    setting_hdr: [u64; 3],        // +0x40..0x58
    converter: u32,               // +0x58
    pad_5c: u32,                  // +0x5c
    obs_tbl: *const usize,        // +0x60
    value: i32,                   // +0x68
    minimum: i32,                 // +0x6c
    maximum: i32,                 // +0x70
    step: i32,                    // +0x74
    index: i32,                   // +0x78
    range_size: i32,              // +0x7c
    // Private metadata beyond Rockstar's 0x80 size:
    magic: u32,                   // +0x80
    field_id: u32,                // +0x84 (0 = InputDevice, 1 = PromptIconMode)
}

#[repr(C)]
struct NativeButtonItem {
    dispatch_tbl: *const usize,   // +0x00
    info_panel_tbl: *const usize, // +0x08
    data_obj_tbl: *const usize,   // +0x10
    pad_18: u32,                  // +0x18
    name_hash: u32,               // +0x1c
    desc_hash: u32,               // +0x20
    custom_info_box: u32,         // +0x24
    tip_hash: u32,                // +0x28
    extra_2c: u32,                // +0x2c
    extra_30: u32,                // +0x30
    template_hash: u32,           // +0x34 (= 0xb45c2d5a "Button")
    vis_state: u8,                // +0x38
    enabled: u8,                  // +0x39
    can_restore_default: u8,      // +0x3a
    pad_3b: [u8; 5],              // +0x3b..0x40
    flags_40: [u8; 8],            // +0x40..0x48
    transition: u32,              // +0x48 (PROP_TRANSITION = 0x47eb954c)
    pad_4c: u32,                  // +0x4c
    // Private metadata beyond Rockstar's 0x50 size:
    magic: u32,                   // +0x50
    row_idx: u32,                 // +0x54
}

/// Native RAGE `fwuiValueConversion` compatible object (matching `0x061ae530` 8-slot vtable).
/// Permanently cached by `conv_id` so RAGE `BindingLink` pointers remain valid for process lifetime.
#[repr(C)]
struct NativeValueConverter {
    vtbl: *const usize, // +0x00
    conv_id: u32,       // +0x08
    kind: u32,          // +0x0c (0 = GFX, 1 = KBM, 2 = settings+transition_name wrapper)
    orig_vc: usize,     // +0x10 (original converter pointer for kind == 2 fallback)
}

static VC_CACHE: OnceLock<Mutex<HashMap<u32, usize>>> = OnceLock::new();

fn resolve_kbm_converter_hash(conv_id: u32, raw_val: i32) -> u32 {
    match conv_id {
        CONV_KBM_INPUT_DEVICE => {
            if raw_val == 0 {
                H_DEV_KBM_NAME
            } else {
                H_DEV_GAMEPAD_NAME
            }
        }
        CONV_KBM_PROMPT_MODE => match raw_val {
            1 => H_ICON_VAL_PC,
            2 => H_ICON_VAL_XBOX,
            _ => H_ICON_VAL_AUTO,
        },
        _ => 0,
    }
}

#[inline]
fn is_keybind_transition(tr: u32) -> bool {
    (BTN_KBM_KEYBIND_P0..=BTN_KBM_KEYBIND_P0 + 0xFFFF).contains(&tr)
        || (BTN_KBM_KEYBIND_P1..=BTN_KBM_KEYBIND_P1 + 0xFFFF).contains(&tr)
}

fn resolve_button_right_text_hash(transition: u32) -> u32 {
    if (BTN_KBM_KEYBIND_P0..=BTN_KBM_KEYBIND_P0 + 0xFFFF).contains(&transition) {
        H_BIND_KEY_P0 | (transition & 0xFFFF)
    } else if (BTN_KBM_KEYBIND_P1..=BTN_KBM_KEYBIND_P1 + 0xFFFF).contains(&transition) {
        H_BIND_KEY_P1 | (transition & 0xFFFF)
    } else {
        H_EMPTY_STR
    }
}

fn format_cond_keycap_rich(cond: InputCond, lang: UiLang) -> Option<String> {
    if cond == InputCond::None {
        return None;
    }
    let icon_id = crate::pc_kbm_icons::pc_icon_for_input_cond(cond);
    if icon_id > crate::pc_input_icons_def::PC_ICON_UNBOUND {
        Some(format!("~INPUT_PCKEY_{icon_id}~"))
    } else {
        Some(format!("[{}]", format_cond_pretty_lang(lang, cond)))
    }
}

fn format_bind_right_rich(primary: InputCond, secondary: InputCond, lang: UiLang) -> String {
    let p_id = if primary != InputCond::None {
        crate::pc_kbm_icons::pc_icon_for_input_cond(primary)
    } else {
        0
    };
    let s_id = if secondary != InputCond::None {
        crate::pc_kbm_icons::pc_icon_for_input_cond(secondary)
    } else {
        0
    };
    match (
        format_cond_keycap_rich(primary, lang),
        format_cond_keycap_rich(secondary, lang),
    ) {
        (None, None) => tr_lang(lang, "未绑定", "Unbound").to_string(),
        (Some(p), None) => p,
        (None, Some(s)) => s,
        (Some(p), Some(s)) => {
            // Avoid duplicating identical keycaps (e.g. LSHIFT + RSHIFT -> single [SHIFT] icon).
            if p == s || (p_id > crate::pc_input_icons_def::PC_ICON_UNBOUND && p_id == s_id) {
                p
            } else {
                format!("{p} / {s}")
            }
        }
    }
}

fn resolve_transition_hint_hash(transition: u32) -> Option<u32> {
    if !(BTN_NS_MIN..=BTN_NS_MAX).contains(&transition) {
        return None;
    }
    if is_keybind_transition(transition) {
        return Some(H_HINT_REBIND);
    }
    match transition {
        crate::pc_gfx_settings_ui::GFX_BTN_APPLY | BTN_KBM_APPLY => Some(H_HINT_APPLY),
        crate::pc_gfx_settings_ui::GFX_BTN_RESET | BTN_KBM_RESET => Some(H_HINT_RESET),
        crate::pc_gfx_settings_ui::GFX_BTN_CONFIRM_DISPLAY
        | crate::pc_gfx_settings_ui::GFX_BTN_REVERT_DISPLAY => Some(H_HINT_CONFIRM),
        _ => Some(H_HINT_SELECT),
    }
}

unsafe extern "C" fn vc_dtor(this: *mut u8, _free_flag: u32) -> *mut u8 {
    this
}

unsafe extern "C" fn vc_can_convert(this: *mut u8, src_ty: u8, src_sub: *const [u8; 6]) -> u8 {
    if this.is_null() {
        return 0;
    }
    let vc = unsafe { &*(this as *const NativeValueConverter) };
    if vc.kind == 3 {
        return u8::from(src_ty == 0x0b);
    }
    if vc.kind == 2 {
        if src_ty == 0x0b {
            return 1;
        }
        if vc.orig_vc != 0 {
            let orig = vc.orig_vc as *mut u8;
            let vtbl = unsafe { *(orig as *const *const usize) };
            type FnCan = unsafe extern "C" fn(*mut u8, u8, *const [u8; 6]) -> u8;
            let f: FnCan = unsafe { std::mem::transmute(*vtbl.add(5)) };
            return unsafe { f(orig, src_ty, src_sub) };
        }
        return 0;
    }
    u8::from(src_ty <= 6)
}

unsafe extern "C" fn vc_convert(
    this: *mut u8,
    dst: *mut u8,
    dst_size: usize,
    dst_type: u8,
    dst_sub: *const [u8; 6],
    src: *const u8,
    src_size: usize,
    src_type: u8,
    src_sub: *const [u8; 6],
) -> u8 {
    if this.is_null() || dst.is_null() {
        return 0;
    }
    let base = exe_base();
    if base == 0 {
        return 0;
    }
    let vc = unsafe { &*(this as *const NativeValueConverter) };
    type FnConvertVal = unsafe extern "C" fn(
        *mut u8,
        usize,
        u8,
        *const [u8; 6],
        *const u8,
        usize,
        u8,
        *const [u8; 6],
    ) -> u8;
    let convert_val: FnConvertVal = unsafe { std::mem::transmute(base + RVA_RAGE_CONVERT_VALUE) };
    let hash_sub: [u8; 6] = [9, 0, 0, 0, 1, 0];

    if vc.kind == 3 {
        // `pc_settings+button_right_text (0xcf0d89bb)`: maps Button `Transition` -> right-aligned
        // `TXT_RightValue` CText hash (keycap icons for keybinds; empty string for all other buttons).
        let mut tr: u32 = 0;
        let ok = if src_type == 0x0b && !src.is_null() && src_size >= 4 {
            tr = unsafe { *(src as *const u32) };
            1u8
        } else {
            unsafe {
                convert_val(
                    (&mut tr as *mut u32).cast::<u8>(),
                    4,
                    0x0b,
                    &hash_sub,
                    src,
                    src_size,
                    src_type,
                    src_sub,
                )
            }
        };
        let out_hash = if ok != 0 {
            resolve_button_right_text_hash(tr)
        } else {
            H_EMPTY_STR
        };
        return unsafe {
            convert_val(
                dst,
                dst_size,
                dst_type,
                dst_sub,
                (&out_hash as *const u32).cast::<u8>(),
                4,
                0x0b,
                &hash_sub,
            )
        };
    }

    if vc.kind == 2 {
        // Wrapper around `settings+transition_name (0x3f66df14)` for bottom-bar button hints
        let mut tr: u32 = 0;
        let ok = if src_type == 0x0b && !src.is_null() && src_size >= 4 {
            tr = unsafe { *(src as *const u32) };
            1u8
        } else {
            unsafe {
                convert_val(
                    (&mut tr as *mut u32).cast::<u8>(),
                    4,
                    0x0b,
                    &hash_sub,
                    src,
                    src_size,
                    src_type,
                    src_sub,
                )
            }
        };
        if ok != 0 {
            if let Some(out_hash) = resolve_transition_hint_hash(tr) {
                return unsafe {
                    convert_val(
                        dst,
                        dst_size,
                        dst_type,
                        dst_sub,
                        (&out_hash as *const u32).cast::<u8>(),
                        4,
                        0x0b,
                        &hash_sub,
                    )
                };
            }
        }
        // Vanilla transition links (`gamma`, `safeframes`, `hdr`, etc.): delegate untouched!
        if vc.orig_vc != 0 {
            let orig = vc.orig_vc as *mut u8;
            let vtbl = unsafe { *(orig as *const *const usize) };
            type FnOrigConvert = unsafe extern "C" fn(
                *mut u8,
                *mut u8,
                usize,
                u8,
                *const [u8; 6],
                *const u8,
                usize,
                u8,
                *const [u8; 6],
            ) -> u8;
            let f: FnOrigConvert = unsafe { std::mem::transmute(*vtbl.add(3)) };
            return unsafe { f(orig, dst, dst_size, dst_type, dst_sub, src, src_size, src_type, src_sub) };
        }
        return 0;
    }

    // Numeric / bool converter (`kind == 0` GFX, `kind == 1` KBM)
    let raw_val: i32 = if src_type == 0 && !src.is_null() && src_size >= 1 {
        i32::from(unsafe { *src != 0 })
    } else {
        let mut v: i32 = 0;
        let int_sub: [u8; 6] = [0, 0, 0, 0, 1, 0xff];
        let ok = unsafe {
            convert_val(
                (&mut v as *mut i32).cast::<u8>(),
                4,
                5,
                &int_sub,
                src,
                src_size,
                src_type,
                src_sub,
            )
        };
        if ok != 0 {
            v
        } else if !src.is_null() && src_size == 1 {
            i32::from(unsafe { *src != 0 })
        } else {
            return 0;
        }
    };

    let out_hash = if vc.kind == 0 {
        crate::pc_gfx_settings_ui::resolve_converter_hash(vc.conv_id, raw_val)
    } else {
        resolve_kbm_converter_hash(vc.conv_id, raw_val)
    };
    if out_hash == 0 {
        return 0;
    }
    unsafe {
        convert_val(
            dst,
            dst_size,
            dst_type,
            dst_sub,
            (&out_hash as *const u32).cast::<u8>(),
            4,
            0x0b,
            &hash_sub,
        )
    }
}

enum OwnedNativeItem {
    Radio(Box<NativeRadioItem>),
    FloatSlider(Box<NativeFloatSliderItem>),
    Toggle(Box<NativeToggleItem>),
    IntStepper(Box<NativeIntStepperItem>),
    Button(Box<NativeButtonItem>),
}

// SAFETY: OwnedNativeItem pointers are only created, mutated, and dropped on the game UI thread
// while SettingsMenuDataProvider owns references to them; Mutex guards cross-thread metadata reads.
unsafe impl Send for OwnedNativeItem {}

impl OwnedNativeItem {
    fn as_ptr(&mut self) -> *mut u8 {
        match self {
            OwnedNativeItem::Radio(b) => (&mut **b as *mut NativeRadioItem).cast::<u8>(),
            OwnedNativeItem::FloatSlider(b) => (&mut **b as *mut NativeFloatSliderItem).cast::<u8>(),
            OwnedNativeItem::Toggle(b) => (&mut **b as *mut NativeToggleItem).cast::<u8>(),
            OwnedNativeItem::IntStepper(b) => (&mut **b as *mut NativeIntStepperItem).cast::<u8>(),
            OwnedNativeItem::Button(b) => (&mut **b as *mut NativeButtonItem).cast::<u8>(),
        }
    }
}

#[inline]
fn dev_to_stepper_idx(selected_device: u8) -> u32 {
    if selected_device == 1 { 0 } else { 1 }
}

#[inline]
fn stepper_idx_to_dev(idx: u32) -> u8 {
    if idx == 0 { 1 } else { 0 }
}

#[inline]
fn sens_to_slider(sens: f32) -> f32 {
    (sens * 100.0).round().clamp(1.0, 100.0)
}

#[inline]
fn slider_to_sens(val: f32) -> f32 {
    (val / 100.0).clamp(MIN_SENS, MAX_SENS)
}

// ============================================================================
// Staged Session & Text Cache State
// ============================================================================

#[derive(Clone, Debug, Default)]
struct CaptureState {
    active: bool,
    action_id: u32,
    row_idx: u32,
    started_qpc: i64,
    ended_qpc: i64,
}

#[derive(Clone, Debug)]
struct VisibleKeyRowMeta {
    row_idx: u32,
    action_id: u32,
    #[allow(dead_code)]
    category: BindCategory,
    en_label: &'static str,
    item_ptr: usize,
}

#[derive(Clone, Debug)]
struct ModRowMeta {
    row_idx: u32,
    mod_id: String,
    item_ptr: usize,
}

struct ModUiState {
    snapshot: ModManagerSnapshot,
    selected_mod_id: Option<String>,
    confirm_uninstall_id: Option<String>,
    status_note: String,
    text_phase: u8,
    quick_ptrs: [usize; 2],
    empty_ptr: usize,
    item_rows: Vec<ModRowMeta>,
    action_ptrs: [usize; 3],
}

impl ModUiState {
    fn new() -> Self {
        Self {
            snapshot: ModManagerSnapshot {
                bypassed: false,
                bypass_reason: String::new(),
                mods_dir: String::new(),
                items: Vec::new(),
                pending_restart_count: 0,
                unloaded_new_count: 0,
            },
            selected_mod_id: None,
            confirm_uninstall_id: None,
            status_note: String::new(),
            text_phase: 0,
            quick_ptrs: [0; 2],
            empty_ptr: 0,
            item_rows: Vec::new(),
            action_ptrs: [0; 3],
        }
    }

    fn clear_ptrs(&mut self) {
        self.quick_ptrs = [0; 2];
        self.empty_ptr = 0;
        self.item_rows.clear();
        self.action_ptrs = [0; 3];
    }

    fn sync_selection(&mut self) {
        if let Some(ref sel) = self.selected_mod_id {
            if self.snapshot.items.iter().any(|it| it.id == *sel) {
                return;
            }
        }
        self.selected_mod_id = self.snapshot.items.first().map(|it| it.id.clone());
        self.confirm_uninstall_id = None;
    }

    fn selected_item(&self) -> Option<&ModUiSnapshotItem> {
        let sel = self.selected_mod_id.as_deref()?;
        self.snapshot.items.iter().find(|it| it.id == sel)
    }

    fn quick_desc_hash(&self, idx: u32) -> u32 {
        (if self.text_phase == 0 {
            H_MOD_QUICK_DESC_P0
        } else {
            H_MOD_QUICK_DESC_P1
        }) + idx
    }

    fn item_name_hash(&self, row_idx: u32) -> u32 {
        (if self.text_phase == 0 {
            H_MOD_ITEM_NAME_P0
        } else {
            H_MOD_ITEM_NAME_P1
        }) + row_idx
    }

    fn item_desc_hash(&self, row_idx: u32) -> u32 {
        (if self.text_phase == 0 {
            H_MOD_ITEM_DESC_P0
        } else {
            H_MOD_ITEM_DESC_P1
        }) + row_idx
    }

    fn act_name_hash(&self, idx: u32) -> u32 {
        (if self.text_phase == 0 {
            H_MOD_ACT_NAME_P0
        } else {
            H_MOD_ACT_NAME_P1
        }) + idx
    }

    fn act_desc_hash(&self, idx: u32) -> u32 {
        (if self.text_phase == 0 {
            H_MOD_ACT_DESC_P0
        } else {
            H_MOD_ACT_DESC_P1
        }) + idx
    }
}

fn mod_status_short(item: &ModUiSnapshotItem, lang: UiLang) -> &'static str {
    if lang.is_zh() {
        match item.status {
            ModUiStatus::LoadedActive => "已装载/已开启",
            ModUiStatus::EnabledPendingRestart => "已开启/需重启",
            ModUiStatus::Disabled => "已关闭",
            ModUiStatus::DisabledPendingRestart => "已关闭/需重启",
            ModUiStatus::NotLoaded => "未装载",
            ModUiStatus::PendingDelete => "待卸载/需重启",
            ModUiStatus::Quarantined => "已隔离",
            ModUiStatus::Incompatible => "版本不兼容",
            ModUiStatus::LoadFailed => "加载失败",
        }
    } else {
        match item.status {
            ModUiStatus::LoadedActive => "Active",
            ModUiStatus::EnabledPendingRestart => "Enabled / Restart",
            ModUiStatus::Disabled => "Disabled",
            ModUiStatus::DisabledPendingRestart => "Disabled / Restart",
            ModUiStatus::NotLoaded => "Not Loaded",
            ModUiStatus::PendingDelete => "Pending Delete",
            ModUiStatus::Quarantined => "Quarantined",
            ModUiStatus::Incompatible => "Incompatible",
            ModUiStatus::LoadFailed => "Load Failed",
        }
    }
}

fn mod_status_detail(item: &ModUiSnapshotItem, lang: UiLang) -> String {
    if lang.is_zh() {
        match item.status {
            ModUiStatus::LoadedActive => {
                format!("已装载 - 已开启（启动耗时 {} ms）", item.last_load_ms)
            }
            ModUiStatus::EnabledPendingRestart => "已开启 - 需重启游戏后生效".to_owned(),
            ModUiStatus::Disabled => "已关闭".to_owned(),
            ModUiStatus::DisabledPendingRestart => {
                "已关闭 - 需重启游戏后彻底停用（本 Mod 不支持热停用）".to_owned()
            }
            ModUiStatus::NotLoaded => "未装载（新发现目录，可立即装载）".to_owned(),
            ModUiStatus::PendingDelete => "待卸载 - 已停用，下次启动游戏前自动删除目录".to_owned(),
            ModUiStatus::Quarantined => {
                format!("已隔离（连续崩溃保护，累计崩溃 {} 次）", item.crash_count)
            }
            ModUiStatus::Incompatible => "版本不兼容（与当前游戏构建 1.0.2.1 或 ABI v1 不匹配）".to_owned(),
            ModUiStatus::LoadFailed => "加载失败".to_owned(),
        }
    } else {
        match item.status {
            ModUiStatus::LoadedActive => {
                format!("Loaded & Active (startup {} ms)", item.last_load_ms)
            }
            ModUiStatus::EnabledPendingRestart => "Enabled - Restart game to take effect".to_owned(),
            ModUiStatus::Disabled => "Disabled".to_owned(),
            ModUiStatus::DisabledPendingRestart => {
                "Disabled - Restart game to unload (hot-stop not supported)".to_owned()
            }
            ModUiStatus::NotLoaded => "Not Loaded (newly discovered folder, ready to load)".to_owned(),
            ModUiStatus::PendingDelete => "Pending Uninstall - Disabled; folder will be deleted before next launch".to_owned(),
            ModUiStatus::Quarantined => {
                format!("Quarantined (crash protection, {} crashes)", item.crash_count)
            }
            ModUiStatus::Incompatible => "Incompatible (mismatch with game build 1.0.2.1 or ABI v1)".to_owned(),
            ModUiStatus::LoadFailed => "Load Failed".to_owned(),
        }
    }
}

fn format_mod_text_for_hash(mods: &ModUiState, hash: u32, lang: UiLang) -> Option<String> {
    let zh = lang.is_zh();
    let static_s: Option<&'static str> = match hash {
        H_MODS_TAB_TITLE => Some(tr_lang(lang, "Mod 管理", "Mods")),
        H_PHONE_MOD_APP_LABEL => Some("Mod"),
        H_MOD_GRP_QUICK => Some(tr_lang(lang, "快捷操作", "Quick Actions")),
        H_MOD_GRP_LIST => Some(tr_lang(lang, "已发现的 Mod", "Discovered Mods")),
        H_MOD_GRP_ACTIONS => Some(tr_lang(lang, "当前选中项操作", "Selected Mod Actions")),
        H_MOD_QUICK_REFRESH_NAME => Some(tr_lang(lang, "刷新扫描 Mods 目录", "Refresh Mods Folder")),
        H_MOD_QUICK_LOAD_NEW_NAME => Some(tr_lang(lang, "装载新发现的 Mod", "Load New Mods")),
        H_MOD_EMPTY_NAME => Some(tr_lang(lang, "当前未发现任何 Mod", "No Mods Found")),
        _ => None,
    };
    if let Some(s) = static_s {
        return Some(s.to_owned());
    }

    // Quick action & empty placeholder InfoPanel descriptions (`0x7F21_xxxx` / `0x7F22_xxxx`)
    if (H_MOD_QUICK_DESC_P0..H_MOD_QUICK_DESC_P0 + 0x1000).contains(&hash)
        || (H_MOD_QUICK_DESC_P1..H_MOD_QUICK_DESC_P1 + 0x1000).contains(&hash)
    {
        let idx = hash & 0x0FFF;
        let snap = &mods.snapshot;
        let loaded_cnt = snap
            .items
            .iter()
            .filter(|i| i.status == ModUiStatus::LoadedActive)
            .count();
        let quar_cnt = snap
            .items
            .iter()
            .filter(|i| i.status == ModUiStatus::Quarantined)
            .count();
        let mut text = match idx {
            0 => {
                if zh {
                    format!(
                        "重新扫描 {} 目录，识别新放入或已修复的 Mod（不会自动加载未启用项）。当前共发现 {} 项，已开启 {} 项，已隔离 {} 项，需重启 {} 项。",
                        snap.mods_dir,
                        snap.items.len(),
                        loaded_cnt,
                        quar_cnt,
                        snap.pending_restart_count
                    )
                } else {
                    format!(
                        "Rescan {} for newly added or repaired mods (disabled items are not auto-loaded). Found {}, active {}, quarantined {}, pending restart {}.",
                        snap.mods_dir,
                        snap.items.len(),
                        loaded_cnt,
                        quar_cnt,
                        snap.pending_restart_count
                    )
                }
            }
            1 => {
                if zh {
                    format!(
                        "刷新扫描 {} 并立即装载所有新放入的有效非早期 Mod（当前待装载新项：{}）。支持混合即时生效；ZIP 压缩包导入将在后续阶段提供。",
                        snap.mods_dir, snap.unloaded_new_count
                    )
                } else {
                    format!(
                        "Rescan {} and immediately load all valid newly added non-early mods (pending new: {}).",
                        snap.mods_dir, snap.unloaded_new_count
                    )
                }
            }
            2 => {
                if zh {
                    format!(
                        "请将包含 mod.json 与 x64 DLL 的 Mod 文件夹放入 {} 后，点击上方“刷新扫描 Mods 目录”或“装载新发现的 Mod”。",
                        snap.mods_dir
                    )
                } else {
                    format!(
                        "Place mod folders containing mod.json and an x64 DLL into {}, then select \"Refresh Mods Folder\" or \"Load New Mods\" above.",
                        snap.mods_dir
                    )
                }
            }
            _ => return None,
        };
        if snap.bypassed {
            if zh {
                text.push_str(&format!(
                    "\n[安全模式：{}] 本会话不加载任何 Mod，但可在此关闭、解除隔离或卸载故障 Mod 进行救援。",
                    snap.bypass_reason
                ));
            } else {
                text.push_str(&format!(
                    "\n[Safe Mode: {}] No mods are loaded this session, but you can disable, unquarantine, or uninstall faulty mods here.",
                    snap.bypass_reason
                ));
            }
        }
        if !mods.status_note.is_empty() {
            text.push('\n');
            text.push_str(&mods.status_note);
        }
        return Some(text);
    }

    // Mod item list titles (`0x7F23_xxxx` / `0x7F24_xxxx`)
    if (H_MOD_ITEM_NAME_P0..H_MOD_ITEM_NAME_P0 + 0x1000).contains(&hash)
        || (H_MOD_ITEM_NAME_P1..H_MOD_ITEM_NAME_P1 + 0x1000).contains(&hash)
    {
        let row_idx = (hash & 0x0FFF) as usize;
        let item = mods.snapshot.items.get(row_idx)?;
        let badge = mod_status_short(item, lang);
        return Some(format!(
            "{} v{} ({})  [{}]",
            item.name, item.version, item.author, badge
        ));
    }

    // Mod item InfoPanel descriptions (`0x7F25_xxxx` / `0x7F26_xxxx`)
    if (H_MOD_ITEM_DESC_P0..H_MOD_ITEM_DESC_P0 + 0x1000).contains(&hash)
        || (H_MOD_ITEM_DESC_P1..H_MOD_ITEM_DESC_P1 + 0x1000).contains(&hash)
    {
        let row_idx = (hash & 0x0FFF) as usize;
        let item = mods.snapshot.items.get(row_idx)?;
        let mut text = if zh {
            let hot_str = if item.supports_hot_stop {
                "支持热停用"
            } else {
                "关闭需重启"
            };
            format!(
                "{} ({})\n版本：{}  作者：{}  许可：{}\n状态：{}\n加载阶段：{}  热停用：{}",
                item.name,
                item.id,
                item.version,
                item.author,
                item.license,
                mod_status_detail(item, lang),
                item.load_stage,
                hot_str
            )
        } else {
            let hot_str = if item.supports_hot_stop {
                "Supported"
            } else {
                "Restart Required"
            };
            format!(
                "{} ({})\nVersion: {}  Author: {}  License: {}\nStatus: {}\nLoad Stage: {}  Hot-Stop: {}",
                item.name,
                item.id,
                item.version,
                item.author,
                item.license,
                mod_status_detail(item, lang),
                item.load_stage,
                hot_str
            )
        };
        if !item.last_error_code.is_empty() || !item.last_error_msg.is_empty() {
            if zh {
                text.push_str(&format!(
                    "\n失败/隔离原因：{} - {}",
                    item.last_error_code, item.last_error_msg
                ));
            } else {
                text.push_str(&format!(
                    "\nError / Quarantine Reason: {} - {}",
                    item.last_error_code, item.last_error_msg
                ));
            }
        }
        if !item.description.is_empty() {
            text.push_str(if zh { "\n简介：" } else { "\nDescription: " });
            text.push_str(&item.description);
        }
        text.push_str(if zh {
            "\n提示：按 Enter/A 选中并在下方操作，按 X 快捷切换开启/关闭。"
        } else {
            "\nTip: Press Enter/A to select and manage below, or X to quickly toggle On/Off."
        });
        if !mods.status_note.is_empty() {
            text.push('\n');
            text.push_str(&mods.status_note);
        }
        return Some(text);
    }

    // Selected Mod action row titles (`0x7F27_xxxx` / `0x7F28_xxxx`)
    if (H_MOD_ACT_NAME_P0..H_MOD_ACT_NAME_P0 + 0x1000).contains(&hash)
        || (H_MOD_ACT_NAME_P1..H_MOD_ACT_NAME_P1 + 0x1000).contains(&hash)
    {
        let idx = hash & 0x0FFF;
        let item = mods.selected_item()?;
        let label = if zh {
            match idx {
                0 => match item.status {
                    ModUiStatus::NotLoaded => format!("装载并开启：{}", item.name),
                    ModUiStatus::Quarantined => format!("解除隔离并开启：{}", item.name),
                    ModUiStatus::PendingDelete => format!("取消待卸载：{}", item.name),
                    ModUiStatus::LoadFailed => format!("重试装载：{}", item.name),
                    ModUiStatus::Incompatible => format!("无法开启（版本不兼容）：{}", item.name),
                    ModUiStatus::LoadedActive | ModUiStatus::EnabledPendingRestart => {
                        format!("开启：{} (当前已开启)", item.name)
                    }
                    ModUiStatus::Disabled | ModUiStatus::DisabledPendingRestart => {
                        format!("开启：{}", item.name)
                    }
                },
                1 => match item.status {
                    ModUiStatus::Quarantined => {
                        format!("仅解除隔离（保持关闭）：{}", item.name)
                    }
                    ModUiStatus::LoadedActive if item.supports_hot_stop => {
                        format!("关闭（立即停用）：{}", item.name)
                    }
                    ModUiStatus::LoadedActive => format!("关闭（需重启生效）：{}", item.name),
                    ModUiStatus::EnabledPendingRestart => format!("关闭：{}", item.name),
                    _ => format!("关闭：{} (当前未开启)", item.name),
                },
                2 => {
                    if item.pending_delete {
                        format!("卸载：{} (已标记重启清理)", item.name)
                    } else if mods.confirm_uninstall_id.as_deref() == Some(item.id.as_str()) {
                        format!("[!] 再次按 Enter/A 确认卸载：{}", item.name)
                    } else {
                        format!("卸载此 Mod：{}", item.name)
                    }
                }
                _ => return None,
            }
        } else {
            match idx {
                0 => match item.status {
                    ModUiStatus::NotLoaded => format!("Load & Enable: {}", item.name),
                    ModUiStatus::Quarantined => format!("Unquarantine & Enable: {}", item.name),
                    ModUiStatus::PendingDelete => format!("Cancel Pending Uninstall: {}", item.name),
                    ModUiStatus::LoadFailed => format!("Retry Load: {}", item.name),
                    ModUiStatus::Incompatible => format!("Incompatible (Cannot Enable): {}", item.name),
                    ModUiStatus::LoadedActive | ModUiStatus::EnabledPendingRestart => {
                        format!("Enable: {} (Already Enabled)", item.name)
                    }
                    ModUiStatus::Disabled | ModUiStatus::DisabledPendingRestart => {
                        format!("Enable: {}", item.name)
                    }
                },
                1 => match item.status {
                    ModUiStatus::Quarantined => {
                        format!("Unquarantine Only (Keep Disabled): {}", item.name)
                    }
                    ModUiStatus::LoadedActive if item.supports_hot_stop => {
                        format!("Disable (Stop Now): {}", item.name)
                    }
                    ModUiStatus::LoadedActive => format!("Disable (Restart Required): {}", item.name),
                    ModUiStatus::EnabledPendingRestart => format!("Disable: {}", item.name),
                    _ => format!("Disable: {} (Already Disabled)", item.name),
                },
                2 => {
                    if item.pending_delete {
                        format!("Uninstall: {} (Scheduled on Restart)", item.name)
                    } else if mods.confirm_uninstall_id.as_deref() == Some(item.id.as_str()) {
                        format!("[!] Press Enter/A Again to Uninstall: {}", item.name)
                    } else {
                        format!("Uninstall Mod: {}", item.name)
                    }
                }
                _ => return None,
            }
        };
        return Some(label);
    }

    // Selected Mod action row InfoPanel descriptions (`0x7F29_xxxx` / `0x7F2A_xxxx`)
    if (H_MOD_ACT_DESC_P0..H_MOD_ACT_DESC_P0 + 0x1000).contains(&hash)
        || (H_MOD_ACT_DESC_P1..H_MOD_ACT_DESC_P1 + 0x1000).contains(&hash)
    {
        let idx = hash & 0x0FFF;
        let item = mods.selected_item()?;
        let mut text = if zh {
            match idx {
                0 => match item.status {
                    ModUiStatus::Quarantined => format!(
                        "解除 “{}” 的自动隔离（清零崩溃计数）并尝试重新装载。原隔离原因：{} - {}",
                        item.name, item.last_error_code, item.last_error_msg
                    ),
                    ModUiStatus::PendingDelete => format!(
                        "取消 “{}” 的待卸载标记，避免下次启动游戏时删除其目录。",
                        item.name
                    ),
                    ModUiStatus::Incompatible => format!(
                        "“{}” 与当前版本不兼容（{} - {}），请更新 Mod 后刷新。",
                        item.name, item.last_error_code, item.last_error_msg
                    ),
                    _ => format!(
                        "开启并立即装载 “{}”（若 load_stage=early 或需重入重启则标记重启后生效）。",
                        item.name
                    ),
                },
                1 => {
                    if item.status == ModUiStatus::Quarantined {
                        format!(
                            "仅解除 “{}” 的崩溃隔离并清零崩溃计数，保持已关闭状态（不会立即重新装载 DLL）。",
                            item.name
                        )
                    } else if item.supports_hot_stop {
                        format!(
                            "关闭 “{}”：立即调用 Gta6ModStop 停用功能并注销回调（安全起见不调用 FreeLibrary，DLL 于退出时释放）。",
                            item.name
                        )
                    } else {
                        format!(
                            "关闭 “{}”：持久化为已关闭状态；因该 Mod 未声明热停用，本次运行期间保持稳定，下次启动不再加载。",
                            item.name
                        )
                    }
                }
                2 => {
                    if mods.confirm_uninstall_id.as_deref() == Some(item.id.as_str()) {
                        if item.mapped_in_session {
                            format!(
                                "二次确认：即将卸载运行/已映射的 “{}”（{}）。确认后将停用并写入 pending_delete，下次启动前自动删除 Mods\\{} 目录。按 Enter/A 确认，按 X 或选择其他项取消。",
                                item.name, item.id, item.id
                            )
                        } else {
                            format!(
                                "二次确认：即将立即永久删除未加载的 “{}”（Mods\\{} 目录）。按 Enter/A 确认删除，按 X 或选择其他项取消。",
                                item.name, item.id
                            )
                        }
                    } else if item.pending_delete {
                        format!(
                            "“{}” 已排入待卸载队列，将在下次启动游戏前自动删除目录；如需撤销请点击上方“取消待卸载”。",
                            item.name
                        )
                    } else if item.mapped_in_session {
                        format!(
                            "卸载 “{}” 需要二次确认：因 DLL 本会话已映射，确认后将先停用并标记待卸载，在下次启动前自动安全删盘。",
                            item.name
                        )
                    } else {
                        format!(
                            "卸载 “{}” 需要二次确认：因本会话未映射该 DLL，确认后将立即安全删除 Mods\\{} 目录。",
                            item.name, item.id
                        )
                    }
                }
                _ => return None,
            }
        } else {
            match idx {
                0 => match item.status {
                    ModUiStatus::Quarantined => format!(
                        "Clear auto-quarantine for \"{}\" (resets crash count) and retry loading. Previous reason: {} - {}",
                        item.name, item.last_error_code, item.last_error_msg
                    ),
                    ModUiStatus::PendingDelete => format!(
                        "Cancel pending uninstall for \"{}\" so its folder is kept on next launch.",
                        item.name
                    ),
                    ModUiStatus::Incompatible => format!(
                        "\"{}\" is incompatible with the current build ({} - {}). Update the mod and refresh.",
                        item.name, item.last_error_code, item.last_error_msg
                    ),
                    _ => format!(
                        "Enable and load \"{}\" now (early-load mods take effect after restarting the game).",
                        item.name
                    ),
                },
                1 => {
                    if item.status == ModUiStatus::Quarantined {
                        format!(
                            "Clear crash quarantine for \"{}\" and reset its crash counter while keeping it disabled.",
                            item.name
                        )
                    } else if item.supports_hot_stop {
                        format!(
                            "Disable \"{}\": calls Gta6ModStop immediately and unregisters callbacks (DLL stays mapped safely until exit).",
                            item.name
                        )
                    } else {
                        format!(
                            "Disable \"{}\": saves disabled state. This mod does not support hot-stop and will stop loading on next launch.",
                            item.name
                        )
                    }
                }
                2 => {
                    if mods.confirm_uninstall_id.as_deref() == Some(item.id.as_str()) {
                        if item.mapped_in_session {
                            format!(
                                "Confirm uninstall of loaded mod \"{}\" ({}). It will be stopped and Mods\\{} will be deleted before next launch. Press Enter/A to confirm, or X / another item to cancel.",
                                item.name, item.id, item.id
                            )
                        } else {
                            format!(
                                "Confirm permanent deletion of unloaded mod \"{}\" (Mods\\{}). Press Enter/A to delete now, or X / another item to cancel.",
                                item.name, item.id
                            )
                        }
                    } else if item.pending_delete {
                        format!(
                            "\"{}\" is scheduled for deletion before next launch. Select \"Cancel Pending Uninstall\" above to undo.",
                            item.name
                        )
                    } else if item.mapped_in_session {
                        format!(
                            "Uninstalling \"{}\" requires confirmation. Because its DLL is mapped this session, it will be stopped and deleted safely before next launch.",
                            item.name
                        )
                    } else {
                        format!(
                            "Uninstalling \"{}\" requires confirmation. Because its DLL is not loaded, Mods\\{} will be deleted immediately.",
                            item.name, item.id
                        )
                    }
                }
                _ => return None,
            }
        };
        if !mods.status_note.is_empty() {
            text.push('\n');
            text.push_str(&mods.status_note);
        }
        return Some(text);
    }

    None
}

struct NativeSettingsState {
    selected_device: u8, // 0 = Gamepad, 1 = KBM
    session_open: bool,
    snapshot: KbmConfig,
    staged: KbmConfig,
    capture: CaptureState,
    text_phase: u8,
    status_note: String,
    current_dp: usize,
    owned_items: Vec<OwnedNativeItem>,
    key_rows: Vec<VisibleKeyRowMeta>,
    icon_stepper_ptr: usize,
    slider_ptrs: [usize; 3],
    toggle_ptrs: [usize; 2],
    action_btn_ptrs: [usize; 2],
    mods: ModUiState,
    /// Persistent UTF-8 CString cache keyed by `(UiLang, CText hash)` so returned pointers stay
    /// valid across alternating text phases and mid-session language changes without dangling.
    text_cache: HashMap<u64, CString>,
}

impl NativeSettingsState {
    fn new() -> Self {
        let cur = live_config().read().clone();
        Self {
            selected_device: 1,
            session_open: false,
            snapshot: cur.clone(),
            staged: cur,
            capture: CaptureState::default(),
            text_phase: 0,
            status_note: String::new(),
            current_dp: 0,
            owned_items: Vec::new(),
            key_rows: Vec::new(),
            icon_stepper_ptr: 0,
            slider_ptrs: [0; 3],
            toggle_ptrs: [0; 2],
            action_btn_ptrs: [0; 2],
            mods: ModUiState::new(),
            text_cache: HashMap::with_capacity(256),
        }
    }

    fn has_unapplied(&self) -> bool {
        self.session_open && !self.staged.same_values(&self.snapshot)
    }

    fn clear_owned_items(&mut self) {
        self.owned_items.clear();
        self.key_rows.clear();
        self.icon_stepper_ptr = 0;
        self.slider_ptrs = [0; 3];
        self.toggle_ptrs = [0; 2];
        self.action_btn_ptrs = [0; 2];
        self.mods.clear_ptrs();
    }

    fn cancel_capture_inner(&mut self, note: &str) {
        if self.capture.active {
            self.capture.active = false;
            self.capture.ended_qpc = query_qpc();
            CAPTURE_ACTIVE_FAST.store(false, Ordering::Release);
            if !note.is_empty() {
                self.status_note = note.to_string();
            }
            self.text_phase ^= 1;
        }
    }

    fn bind_name_hash(&self, row_idx: u32) -> u32 {
        (if self.text_phase == 0 {
            H_BIND_NAME_P0
        } else {
            H_BIND_NAME_P1
        }) + row_idx
    }

    fn bind_transition_hash(&self, action_id: u32) -> u32 {
        (if self.text_phase == 0 {
            BTN_KBM_KEYBIND_P0
        } else {
            BTN_KBM_KEYBIND_P1
        }) | (action_id & 0xFFFF)
    }

    #[cfg(test)]
    fn bind_key_hash(&self, action_id: u32) -> u32 {
        (if self.text_phase == 0 {
            H_BIND_KEY_P0
        } else {
            H_BIND_KEY_P1
        }) | (action_id & 0xFFFF)
    }

    fn bind_desc_hash(&self, row_idx: u32) -> u32 {
        (if self.text_phase == 0 {
            H_BIND_DESC_P0
        } else {
            H_BIND_DESC_P1
        }) + row_idx
    }

    fn dyn_desc_hash(&self, kind: u32) -> u32 {
        (if self.text_phase == 0 {
            H_DYN_DESC_P0
        } else {
            H_DYN_DESC_P1
        }) + kind
    }

    fn format_text_for_hash(&self, hash: u32) -> Option<String> {
        self.format_text_for_hash_lang(hash, active_ui_lang())
    }

    fn format_text_for_hash_lang(&self, hash: u32, lang: UiLang) -> Option<String> {
        let zh = lang.is_zh();
        if (MOD_HASH_NS_MIN..=MOD_HASH_NS_MAX).contains(&hash) {
            return format_mod_text_for_hash(&self.mods, hash, lang);
        }
        // 1. Static headers & item names (bilingual ZH-Hans / pure-ASCII EN)
        let static_str: Option<&'static str> = match hash {
            H_GRP_INPUT_DEVICE => Some(tr_lang(lang, "输入设备", "Input Device")),
            H_GRP_MOUSE => Some(tr_lang(lang, "鼠标与提示", "Mouse & Prompts")),
            H_GRP_ICONS => Some(tr_lang(lang, "按键提示图标", "Prompt Icons")),
            H_GRP_ACTIONS => Some(tr_lang(lang, "键鼠配置操作", "Controls Actions")),
            H_DEV_GAMEPAD_NAME => Some(tr_lang(lang, "手柄", "Gamepad")),
            H_DEV_GAMEPAD_DESC => Some(tr_lang(
                lang,
                "当前查看：手柄。按左右方向键或点击左右箭头可在“键盘鼠标”与“手柄”之间互斥切换；选择“手柄”可查看原版 Xbox 控制方案，切换至“键盘鼠标”可配置鼠标灵敏度、反转 Y 轴、提示图标与全部改键。",
                "Viewing: Gamepad. Use Left/Right or click arrows to switch between Keyboard & Mouse and Gamepad. Select Gamepad for native Xbox presets, or Keyboard & Mouse to configure mouse sensitivity, Invert Y, prompt icons, and key bindings.",
            )),
            H_DEV_KBM_NAME => Some(tr_lang(lang, "键盘鼠标", "Keyboard & Mouse")),
            H_DEV_KBM_DESC => Some(tr_lang(
                lang,
                "当前查看：键盘鼠标。按左右方向键或点击左右箭头可在“键盘鼠标”与“手柄”之间互斥切换；选择“键盘鼠标”可配置鼠标灵敏度、反转 Y 轴、提示图标与各类玩法按键绑定。",
                "Viewing: Keyboard & Mouse. Use Left/Right or click arrows to switch between Keyboard & Mouse and Gamepad. Configure mouse sensitivity, Invert Y, prompt icons, and custom key bindings below.",
            )),
            H_DEV_STEPPER_KBM_NAME => Some(tr_lang(lang, "输入设备：键盘鼠标", "Input Device: Keyboard & Mouse")),
            H_DEV_STEPPER_GAMEPAD_NAME => Some(tr_lang(lang, "输入设备：手柄", "Input Device: Gamepad")),
            H_SENS_WALK_NAME => Some(tr_lang(lang, "步行鼠标灵敏度", "On-Foot Mouse Sensitivity")),
            H_SENS_AIM_NAME => Some(tr_lang(lang, "瞄准鼠标灵敏度", "Aim Mouse Sensitivity")),
            H_SENS_DRIVE_NAME => Some(tr_lang(lang, "驾驶鼠标灵敏度", "Driving Mouse Sensitivity")),
            H_INVERT_Y_NAME => Some(tr_lang(lang, "反转鼠标 Y 轴", "Invert Mouse Y-Axis")),
            H_KEYBIND_HUD_NAME => Some(tr_lang(lang, "屏幕按键提示 HUD", "On-Screen Keybind HUD")),
            H_ICON_AUTO_NAME => Some(tr_lang(lang, "自动切换（按最近输入设备）", "Auto (Last Input Device)")),
            H_ICON_PC_NAME => Some(tr_lang(lang, "始终显示 PC 键鼠图标", "Always Show PC Icons")),
            H_ICON_XBOX_NAME => Some(tr_lang(lang, "始终显示 Xbox 手柄图标", "Always Show Xbox Icons")),
            H_ICON_STEPPER_NAME => Some(tr_lang(lang, "按键提示图标", "Prompt Icon Style")),
            H_ICON_VAL_AUTO => Some(tr_lang(lang, "自动切换", "Auto")),
            H_ICON_VAL_PC => Some(tr_lang(lang, "PC 键鼠", "PC KBM")),
            H_ICON_VAL_XBOX => Some(tr_lang(lang, "Xbox 手柄", "Xbox Gamepad")),
            H_ACT_APPLY_NAME => Some(tr_lang(lang, "应用并保存", "Apply & Save")),
            H_ACT_RESET_NAME => Some(tr_lang(lang, "恢复默认设置", "Restore Defaults")),
            H_HINT_REBIND => Some(tr_lang(lang, "修改按键", "Rebind Key")),
            H_HINT_APPLY => Some(tr_lang(lang, "应用并保存", "Apply & Save")),
            H_HINT_RESET => Some(tr_lang(lang, "恢复默认", "Restore Defaults")),
            H_HINT_SELECT => Some(tr_lang(lang, "选择", "Select")),
            H_HINT_CONFIRM => Some(tr_lang(lang, "确认", "Confirm")),
            H_EMPTY_STR => Some(""),
            _ => None,
        };
        if let Some(s) = static_str {
            return Some(s.to_string());
        }

        // 2. Category subheaders
        if (H_GRP_CAT_BASE..H_GRP_CAT_BASE + 5).contains(&hash) {
            let idx = (hash - H_GRP_CAT_BASE) as usize;
            return BindCategory::ALL
                .get(idx)
                .map(|&cat| category_label(lang, cat).to_string());
        }

        // 3a. Dynamic Keybind row LEFT label (`0x7F03_xxxx` / `0x7F04_xxxx`): pure action name only!
        if (H_BIND_NAME_P0..H_BIND_NAME_P0 + 0x1000).contains(&hash)
            || (H_BIND_NAME_P1..H_BIND_NAME_P1 + 0x1000).contains(&hash)
        {
            let row_idx = hash & 0x0FFF;
            let meta = self.key_rows.iter().find(|m| m.row_idx == row_idx)?;
            return Some(action_label(lang, meta.action_id, meta.en_label).to_string());
        }

        // 3b. Dynamic Keybind row RIGHT keycap icon / capture prompt (`0x7F02_xxxx` / `0x7F09_xxxx`)
        if (H_BIND_KEY_P0..=H_BIND_KEY_P0 + 0xFFFF).contains(&hash)
            || (H_BIND_KEY_P1..=H_BIND_KEY_P1 + 0xFFFF).contains(&hash)
        {
            let action_id = hash & 0xFFFF;
            if self.capture.active && self.capture.action_id == action_id {
                return Some(tr_lang(lang, "请按任意键...", "Press any key...").to_string());
            }
            if let Some(&idx) = self.staged.action_index.get(&action_id) {
                let b = &self.staged.digital[idx];
                return Some(format_bind_right_rich(b.primary, b.secondary, lang));
            }
            return Some(tr_lang(lang, "未绑定", "Unbound").to_string());
        }

        // 4. Dynamic Keybind row InfoPanel Description (`0x7F05_xxxx` / `0x7F06_xxxx`)
        if (H_BIND_DESC_P0..H_BIND_DESC_P0 + 0x1000).contains(&hash)
            || (H_BIND_DESC_P1..H_BIND_DESC_P1 + 0x1000).contains(&hash)
        {
            let row_idx = hash & 0x0FFF;
            let meta = self.key_rows.iter().find(|m| m.row_idx == row_idx)?;
            let name = action_label(lang, meta.action_id, meta.en_label);
            let unbound = tr_lang(lang, "未绑定", "Unbound");
            let (pri_s, sec_s, def_s) =
                if let Some(&idx) = self.staged.action_index.get(&meta.action_id) {
                    let b = &self.staged.digital[idx];
                    (
                        format_cond_pretty_lang(lang, b.primary),
                        format_cond_pretty_lang(lang, b.secondary),
                        format_cond_pretty_lang(lang, b.default_primary),
                    )
                } else {
                    (unbound.into(), unbound.into(), unbound.into())
                };
            let mut text = if self.capture.active && self.capture.action_id == meta.action_id {
                if zh {
                    format!(
                        "正在为“{name}”捕获新按键：请按任意键盘键、鼠标按键或滚轮进行绑定；按 ESC 取消捕获，按 DEL 清除绑定。"
                    )
                } else {
                    format!(
                        "Capturing new binding for \"{name}\": press any key, mouse button, or scroll wheel. Press ESC to cancel or DEL to clear."
                    )
                }
            } else if zh {
                format!(
                    "{name} ({})。当前主按键：{pri_s}，副按键：{sec_s}，默认：{def_s}。按 Enter 或鼠标点击重新绑定（同类别冲突自动交换）；捕获时按 ESC 取消，按 DEL 清除。",
                    meta.en_label
                )
            } else {
                format!(
                    "{name}. Primary: {pri_s}, Secondary: {sec_s}, Default: {def_s}. Press Enter or click to rebind (auto-swaps conflicts in the same category); press ESC to cancel or DEL to clear."
                )
            };
            if !self.status_note.is_empty() {
                text.push('\n');
                text.push_str(&self.status_note);
            }
            return Some(text);
        }

        // 5. Dynamic Mouse / Icon / Action InfoPanel Description (`0x7F07_xxxx` / `0x7F08_xxxx`)
        if (H_DYN_DESC_P0..H_DYN_DESC_P0 + 0x1000).contains(&hash)
            || (H_DYN_DESC_P1..H_DYN_DESC_P1 + 0x1000).contains(&hash)
        {
            let kind = hash & 0x0FFF;
            let mut text = match kind {
                DYN_DESC_SENS_WALK => {
                    if zh {
                        format!(
                            "调整步行视角旋转的鼠标灵敏度。当前：{}% ({:.3})，默认：{}%。左右方向键或鼠标拖动滑条调整，按 X 恢复默认。",
                            sens_to_slider(self.staged.sens_walk) as i32,
                            self.staged.sens_walk,
                            sens_to_slider(DEFAULT_SENS_WALK) as i32
                        )
                    } else {
                        format!(
                            "Adjust on-foot camera mouse sensitivity. Current: {}% ({:.3}), Default: {}%. Use Left/Right or drag slider; press X to reset.",
                            sens_to_slider(self.staged.sens_walk) as i32,
                            self.staged.sens_walk,
                            sens_to_slider(DEFAULT_SENS_WALK) as i32
                        )
                    }
                }
                DYN_DESC_SENS_AIM => {
                    if zh {
                        format!(
                            "调整持枪瞄准时的鼠标灵敏度。当前：{}% ({:.3})，默认：{}%。左右方向键或鼠标拖动滑条调整，按 X 恢复默认。",
                            sens_to_slider(self.staged.sens_aim) as i32,
                            self.staged.sens_aim,
                            sens_to_slider(DEFAULT_SENS_AIM) as i32
                        )
                    } else {
                        format!(
                            "Adjust aiming mouse sensitivity. Current: {}% ({:.3}), Default: {}%. Use Left/Right or drag slider; press X to reset.",
                            sens_to_slider(self.staged.sens_aim) as i32,
                            self.staged.sens_aim,
                            sens_to_slider(DEFAULT_SENS_AIM) as i32
                        )
                    }
                }
                DYN_DESC_SENS_DRIVE => {
                    if zh {
                        format!(
                            "调整驾驶载具时环顾镜头的鼠标灵敏度。当前：{}% ({:.3})，默认：{}%。左右方向键或鼠标拖动滑条调整，按 X 恢复默认。",
                            sens_to_slider(self.staged.sens_drive) as i32,
                            self.staged.sens_drive,
                            sens_to_slider(DEFAULT_SENS_DRIVE) as i32
                        )
                    } else {
                        format!(
                            "Adjust driving camera mouse sensitivity. Current: {}% ({:.3}), Default: {}%. Use Left/Right or drag slider; press X to reset.",
                            sens_to_slider(self.staged.sens_drive) as i32,
                            self.staged.sens_drive,
                            sens_to_slider(DEFAULT_SENS_DRIVE) as i32
                        )
                    }
                }
                DYN_DESC_INVERT_Y => {
                    if zh {
                        format!(
                            "开启后鼠标向上移动将使镜头向下看。当前：{}，默认：关闭。按 Enter/左右键切换，按 X 恢复默认。",
                            if self.staged.invert_y { "开启" } else { "关闭" }
                        )
                    } else {
                        format!(
                            "Invert vertical mouse look direction. Current: {}, Default: Off. Press Enter or Left/Right to toggle; press X to reset.",
                            if self.staged.invert_y { "On" } else { "Off" }
                        )
                    }
                }
                DYN_DESC_KEYBIND_HUD => {
                    if zh {
                        format!(
                            "在 3D 游玩画面右侧显示实时场景按键提示（随步行、瞄准、载具、游泳等状态自动切换并同步自定义改键）。游戏中按 F1 可随时快速显隐。当前：{}，默认：开启。按 Enter/左右键切换，按 X 恢复默认。",
                            if self.staged.keybind_hud_enabled { "开启" } else { "关闭" }
                        )
                    } else {
                        format!(
                            "Show contextual keybind hints on the right side during gameplay (adapts automatically to On-Foot, Aiming, Vehicles, Swimming, and reflects custom bindings). Press F1 in-game to toggle anytime. Current: {}, Default: On.",
                            if self.staged.keybind_hud_enabled { "On" } else { "Off" }
                        )
                    }
                }
                DYN_DESC_ICON_AUTO => tr_lang(
                    lang,
                    "自动根据最近使用的真实输入设备实时切换 HUD 与菜单按键提示图标（键鼠/手柄无缝热切）。",
                    "Automatically switch HUD and menu prompt icons based on the last used input device (seamless KBM/Gamepad hot-swap).",
                )
                .to_string(),
                DYN_DESC_ICON_PC => tr_lang(
                    lang,
                    "始终在界面与玩法提示中显示 PC 键盘与鼠标图标（实时同步自定义改键结果）。",
                    "Always show PC keyboard and mouse icons in menus and gameplay prompts (reflects custom keybindings).",
                )
                .to_string(),
                DYN_DESC_ICON_XBOX => tr_lang(
                    lang,
                    "始终在界面与玩法提示中显示 Xbox 手柄图标。",
                    "Always show Xbox gamepad icons in menus and gameplay prompts.",
                )
                .to_string(),
                DYN_DESC_PROMPT_MODE => match self.staged.prompt_mode {
                    PromptIconMode::Auto => tr_lang(
                        lang,
                        "控制 HUD 与菜单按键提示样式。当前：自动切换（按最近使用的真实输入设备无缝热切键鼠/手柄图标）。左右方向键切换，按 X 恢复默认。",
                        "Choose HUD and menu button prompt style. Current: Auto (switches seamlessly based on active device). Use Left/Right to change; press X to reset.",
                    )
                    .to_string(),
                    PromptIconMode::Pc => tr_lang(
                        lang,
                        "控制 HUD 与菜单按键提示样式。当前：PC 键鼠（始终显示 PC 键盘与鼠标图标，实时同步自定义改键）。左右方向键切换，按 X 恢复默认。",
                        "Choose HUD and menu button prompt style. Current: PC KBM (always displays PC keyboard/mouse icons). Use Left/Right to change; press X to reset.",
                    )
                    .to_string(),
                    PromptIconMode::Xbox => tr_lang(
                        lang,
                        "控制 HUD 与菜单按键提示样式。当前：Xbox 手柄（始终显示 Xbox 手柄按键图标）。左右方向键切换，按 X 恢复默认。",
                        "Choose HUD and menu button prompt style. Current: Xbox Gamepad (always displays Xbox controller icons). Use Left/Right to change; press X to reset.",
                    )
                    .to_string(),
                },
                DYN_DESC_ACT_APPLY => {
                    if self.has_unapplied() {
                        tr_lang(
                            lang,
                            "当前有未保存的键鼠修改。按 Enter 立即生效并原子保存到 %LocalAppData%\\Snap\\kbm_config.json（退出设置页也会弹出原生应用确认框）。",
                            "You have unsaved KBM changes. Press Enter to apply now and save atomically to %LocalAppData%\\Snap\\kbm_config.json (exiting Settings also prompts to apply).",
                        )
                        .to_string()
                    } else {
                        tr_lang(
                            lang,
                            "所有键鼠设置已应用并同步至 %LocalAppData%\\Snap\\kbm_config.json。",
                            "All KBM settings are applied and saved to %LocalAppData%\\Snap\\kbm_config.json.",
                        )
                        .to_string()
                    }
                }
                DYN_DESC_ACT_RESET => tr_lang(
                    lang,
                    "将所有鼠标灵敏度、反转 Y 轴、提示图标模式与按键绑定恢复为 PC 默认配置（按“应用并保存”或退出确认后落盘）。",
                    "Restore all mouse sensitivities, Invert Y, prompt icon mode, and key bindings to PC defaults (select \"Apply & Save\" or confirm on exit to save).",
                )
                .to_string(),
                _ => return None,
            };
            if !self.status_note.is_empty() {
                text.push('\n');
                text.push_str(&self.status_note);
            }
            return Some(text);
        }

        None
    }

    fn resolve_cstr_ptr(&mut self, hash: u32) -> *const c_char {
        let lang = active_ui_lang();
        let text = match self.format_text_for_hash_lang(hash, lang) {
            Some(s) => s,
            None => return std::ptr::null(),
        };
        // Sanitize interior NULs if any, then store in text_cache keyed by (lang, hash).
        // Dynamic hashes alternate between phase 0 and phase 1, and language flips use a disjoint
        // upper key bit so previously returned pointers never dangle.
        let clean = text.replace('\0', " ");
        let cstr = CString::new(clean).unwrap_or_else(|_| CString::new("").unwrap());
        let cache_key = ((lang.as_u8() as u64) << 32) | (hash as u64);
        let entry = self.text_cache.entry(cache_key).or_insert_with(|| cstr.clone());
        if entry.as_bytes() != cstr.as_bytes() {
            *entry = cstr;
        }
        entry.as_ptr()
    }
}

static SETTINGS_STATE: OnceLock<Mutex<NativeSettingsState>> = OnceLock::new();

fn state() -> &'static Mutex<NativeSettingsState> {
    SETTINGS_STATE.get_or_init(|| Mutex::new(NativeSettingsState::new()))
}

// ============================================================================
// Pure Staged Session Operations (unit-testable without game EXE)
// ============================================================================

/// Consumes a Raw Input key/mouse-button/wheel press while live rebind capture is active.
/// Safe to call from `WndProc` thread (never touches RAGE `fwui` directly; sets `PENDING_UI_REFRESH`).
pub fn try_consume_rebind_input(cond: InputCond, is_escape: bool) -> bool {
    if !CAPTURE_ACTIVE_FAST.load(Ordering::Acquire) {
        return false;
    }
    let mut st = state().lock();
    if !st.capture.active {
        CAPTURE_ACTIVE_FAST.store(false, Ordering::Release);
        return false;
    }
    // Debounce the trigger key/click (Enter / LMB) for 120ms right after entering capture so
    // the press that started capture cannot immediately bind itself.
    let now_qpc = query_qpc();
    let since_start_ms = ((now_qpc - st.capture.started_qpc) as f64) * 1000.0 / qpc_freq_hz();
    if since_start_ms >= 0.0
        && since_start_ms < 120.0
        && matches!(
            cond,
            InputCond::Key(crate::pc_kbm::KEY_ENTER)
                | InputCond::Key(crate::pc_kbm::KEY_NUMPAD_ENTER)
                | InputCond::MouseBtn(crate::pc_kbm::MOUSE_BTN_LEFT)
        )
    {
        return true;
    }
    let action_id = st.capture.action_id;
    let en_label = st
        .key_rows
        .iter()
        .find(|m| m.action_id == action_id)
        .map_or("Action", |m| m.en_label);
    let lang = active_ui_lang();
    let label = action_label(lang, action_id, en_label);

    st.capture.active = false;
    st.capture.ended_qpc = query_qpc();
    CAPTURE_ACTIVE_FAST.store(false, Ordering::Release);

    if is_escape || cond == InputCond::Key(KEY_ESCAPE) {
        st.status_note = if lang.is_zh() {
            format!("已取消“{label}”的按键捕获。")
        } else {
            format!("Cancelled key capture for \"{label}\".")
        };
        st.text_phase ^= 1;
        PENDING_UI_REFRESH.store(true, Ordering::Release);
        pc_log!("[KBM_SET] rebind cancelled action_id={action_id}");
        return true;
    }

    let target_cond = if cond == InputCond::Key(KEY_DELETE) {
        InputCond::None
    } else {
        cond
    };
    let swapped = st.staged.rebind_action(action_id, false, target_cond);
    st.text_phase ^= 1;

    if target_cond == InputCond::None {
        st.status_note = if lang.is_zh() {
            format!("已清除“{label}”的主按键绑定。")
        } else {
            format!("Cleared primary binding for \"{label}\".")
        };
        pc_log!("[KBM_SET] rebind cleared action_id={action_id}");
    } else {
        let tok = input_cond_to_token(target_cond);
        let pretty = format_cond_pretty_lang(lang, target_cond);
        if let Some(other_id) = swapped {
            let other_en = st
                .staged
                .action_index
                .get(&other_id)
                .map_or("Other", |&i| st.staged.digital[i].label);
            let other_lbl = action_label(lang, other_id, other_en);
            st.status_note = if lang.is_zh() {
                format!("已将“{label}”绑定为 [{pretty}]，并与冲突项“{other_lbl}”自动交换。")
            } else {
                format!("Bound \"{label}\" to [{pretty}] and swapped conflict with \"{other_lbl}\".")
            };
        } else {
            st.status_note = if lang.is_zh() {
                format!("已将“{label}”绑定为 [{pretty}]。")
            } else {
                format!("Bound \"{label}\" to [{pretty}].")
            };
        }
        pc_log!(
            "[KBM_SET] rebind action_id={action_id} -> {tok} (swapped={swapped:?})"
        );
    }
    PENDING_UI_REFRESH.store(true, Ordering::Release);
    true
}

fn commit_staged_and_save(st: &mut NativeSettingsState, reason: &str) -> bool {
    st.cancel_capture_inner("");
    let to_save = st.staged.clone();
    {
        let mut live = live_config().write();
        *live = to_save.clone();
    }
    bump_config_generation();
    st.snapshot = to_save.clone();
    match save_config_to_disk(&to_save) {
        Ok(path) => {
            st.status_note = if active_ui_lang().is_zh() {
                format!("已应用并保存至 {}", path.display())
            } else {
                format!("Applied and saved to {}", path.display())
            };
            st.text_phase ^= 1;
            pc_log!("[KBM_SET] apply_and_save ok ({reason}) path={}", path.display());
            true
        }
        Err(e) => {
            st.status_note = if active_ui_lang().is_zh() {
                format!("已应用到内存，但写入配置失败：{e}")
            } else {
                format!("Applied in memory, but failed to save config: {e}")
            };
            st.text_phase ^= 1;
            pc_log!("[KBM_SET] apply_and_save WARN ({reason}): {e}");
            false
        }
    }
}

// ============================================================================
// Native SettingsItem Virtual Callbacks (called by RAGE fwui on UI thread)
// ============================================================================

unsafe extern "C" fn kbm_item_dtor(this: *mut u8, _free_flag: u32) -> *mut u8 {
    // Rust owns item backing storage in `NativeSettingsState::owned_items` and drops it
    // cleanly right after `ItemSrc_Populate(&0)` clears RAGE's Group arrays.
    this
}

unsafe extern "C" fn kbm_item_init(_this: *mut u8) {}

unsafe extern "C" fn kbm_item_update_vis(this: *mut u8) -> u8 {
    if !this.is_null() {
        unsafe {
            *this.add(0x38) = 0; // visible & enabled
        }
    }
    1
}

unsafe extern "C" fn kbm_float_refresh(this: *mut u8, notify_ctx: *mut u8) {
    if this.is_null() {
        return;
    }
    let base = exe_base();
    if base == 0 {
        return;
    }
    let item = unsafe { &mut *(this as *mut NativeFloatSliderItem) };
    if item.magic != ITEM_MAGIC_FLOAT {
        return;
    }
    let (sens, def_sens) = {
        let st = state().lock();
        match item.field_id {
            0 => (st.staged.sens_walk, DEFAULT_SENS_WALK),
            1 => (st.staged.sens_aim, DEFAULT_SENS_AIM),
            _ => (st.staged.sens_drive, DEFAULT_SENS_DRIVE),
        }
    };
    let val = sens_to_slider(sens);
    let can_reset = u8::from((val - sens_to_slider(def_sens)).abs() > 0.01);
    let idx = val - item.minimum;
    let range = item.maximum - item.minimum;

    type FnNotifyBool = unsafe extern "C" fn(*mut u8, u8, *mut u8, u32);
    type FnNotifyF32 = unsafe extern "C" fn(*mut f32, f32, *mut u8, u32);
    let notify_bool: FnNotifyBool = unsafe { std::mem::transmute(base + RVA_NOTIFY_BOOL_PROP) };
    let notify_f32: FnNotifyF32 = unsafe { std::mem::transmute(base + RVA_NOTIFY_F32_PROP) };
    unsafe {
        notify_bool(&mut item.can_restore_default, can_reset, notify_ctx, PROP_CAN_RESTORE);
        notify_bool(&mut item.enabled, 1, notify_ctx, PROP_ENABLED);
        notify_f32(&mut item.value, val, notify_ctx, PROP_VALUE);
        notify_f32(&mut item.index, idx, notify_ctx, PROP_INDEX);
        notify_f32(&mut item.range_size, range, notify_ctx, PROP_RANGE_SIZE);
    }
}

unsafe extern "C" fn kbm_float_on_value_changed(obs_ptr: *mut u8) {
    if obs_ptr.is_null() {
        return;
    }
    let item_ptr = unsafe { obs_ptr.sub(0x60) } as *mut NativeFloatSliderItem;
    let item = unsafe { &mut *item_ptr };
    if item.magic != ITEM_MAGIC_FLOAT {
        return;
    }
    let v = item.value.clamp(item.minimum, item.maximum);
    item.value = v;
    item.index = v - item.minimum;
    let sens = slider_to_sens(v);
    let (desc_kind, new_desc_hash, dp) = {
        let mut st = state().lock();
        let kind = match item.field_id {
            0 => {
                st.staged.sens_walk = sens;
                DYN_DESC_SENS_WALK
            }
            1 => {
                st.staged.sens_aim = sens;
                DYN_DESC_SENS_AIM
            }
            _ => {
                st.staged.sens_drive = sens;
                DYN_DESC_SENS_DRIVE
            }
        };
        st.status_note.clear();
        st.text_phase ^= 1;
        (kind, st.dyn_desc_hash(kind), st.current_dp)
    };
    if kbm_diag_enabled() {
        pc_log!(
            "[KBM_SET] slider field={} val={v:.1} -> sens={sens:.4}",
            item.field_id
        );
    }
    let base = exe_base();
    if base != 0 && desc_kind != 0 {
        unsafe {
            set_u32_prop(base, &mut item.desc_hash, new_desc_hash, 2);
            if dp != 0 {
                call_dp_on_focused(base, dp as *mut u8);
            }
        }
    }
}

unsafe extern "C" fn kbm_toggle_refresh(this: *mut u8, notify_ctx: *mut u8) {
    if this.is_null() {
        return;
    }
    let base = exe_base();
    if base == 0 {
        return;
    }
    let item = unsafe { &mut *(this as *mut NativeToggleItem) };
    if item.magic != ITEM_MAGIC_TOGGLE {
        return;
    }
    let (val, can_reset) = {
        let st = state().lock();
        if item.field_id == 1 {
            let on = st.staged.keybind_hud_enabled;
            (u8::from(on), u8::from(!on))
        } else {
            let inv = st.staged.invert_y;
            (u8::from(inv), u8::from(inv))
        }
    };
    type FnNotifyBool = unsafe extern "C" fn(*mut u8, u8, *mut u8, u32);
    let notify_bool: FnNotifyBool = unsafe { std::mem::transmute(base + RVA_NOTIFY_BOOL_PROP) };
    unsafe {
        notify_bool(&mut item.can_restore_default, can_reset, notify_ctx, PROP_CAN_RESTORE);
        notify_bool(&mut item.enabled, 1, notify_ctx, PROP_ENABLED);
        notify_bool(&mut item.value, val, notify_ctx, PROP_VALUE);
        notify_bool(&mut item.index, val, notify_ctx, PROP_INDEX);
        notify_bool(&mut item.range_size, 1, notify_ctx, PROP_RANGE_SIZE);
    }
}

unsafe extern "C" fn kbm_toggle_on_value_changed(obs_ptr: *mut u8) {
    if obs_ptr.is_null() {
        return;
    }
    let item_ptr = unsafe { obs_ptr.sub(0x60) } as *mut NativeToggleItem;
    let item = unsafe { &mut *item_ptr };
    if item.magic != ITEM_MAGIC_TOGGLE {
        return;
    }
    let val = item.value != 0;
    item.index = u8::from(val);
    let (new_desc_hash, dp) = {
        let mut st = state().lock();
        let kind = if item.field_id == 1 {
            st.staged.keybind_hud_enabled = val;
            DYN_DESC_KEYBIND_HUD
        } else {
            st.staged.invert_y = val;
            DYN_DESC_INVERT_Y
        };
        st.status_note.clear();
        st.text_phase ^= 1;
        (st.dyn_desc_hash(kind), st.current_dp)
    };
    if item.field_id == 1 {
        pc_log!("[KBM_SET] toggle keybind_hud_enabled={}", u8::from(val));
    } else {
        pc_log!("[KBM_SET] toggle invert_y={}", u8::from(val));
    }
    let base = exe_base();
    if base != 0 {
        unsafe {
            set_u32_prop(base, &mut item.desc_hash, new_desc_hash, 2);
            if dp != 0 {
                call_dp_on_focused(base, dp as *mut u8);
            }
        }
    }
}

unsafe extern "C" fn kbm_int_stepper_refresh(this: *mut u8, notify_ctx: *mut u8) {
    if this.is_null() {
        return;
    }
    let base = exe_base();
    if base == 0 {
        return;
    }
    let item = unsafe { &mut *(this as *mut NativeIntStepperItem) };
    if item.magic != ITEM_MAGIC_INT_STEPPER {
        return;
    }
    let (val, max, can_reset) = {
        let st = state().lock();
        if item.field_id == 0 {
            (dev_to_stepper_idx(st.selected_device) as i32, 1i32, 0u8)
        } else {
            let v = st.staged.prompt_mode as i32;
            (v.clamp(0, 2), 2i32, u8::from(v != 0))
        }
    };
    item.minimum = 0;
    item.step = 1;
    type FnNotifyBool = unsafe extern "C" fn(*mut u8, u8, *mut u8, u32);
    type FnNotifyI32 = unsafe extern "C" fn(*mut i32, i32, *mut u8, u32);
    let notify_bool: FnNotifyBool = unsafe { std::mem::transmute(base + RVA_NOTIFY_BOOL_PROP) };
    let notify_i32: FnNotifyI32 = unsafe { std::mem::transmute(base + RVA_NOTIFY_I32_PROP) };
    unsafe {
        notify_bool(&mut item.can_restore_default, can_reset, notify_ctx, PROP_CAN_RESTORE);
        notify_bool(&mut item.enabled, 1, notify_ctx, PROP_ENABLED);
        notify_i32(&mut item.maximum, max, notify_ctx, PROP_MAXIMUM);
        notify_i32(&mut item.value, val, notify_ctx, PROP_VALUE);
        notify_i32(&mut item.index, val, notify_ctx, PROP_INDEX);
        notify_i32(&mut item.range_size, max, notify_ctx, PROP_RANGE_SIZE);
    }
}

unsafe extern "C" fn kbm_int_stepper_on_changed(obs_ptr: *mut u8) {
    if obs_ptr.is_null() {
        return;
    }
    let item_ptr = unsafe { obs_ptr.sub(0x60) } as *mut NativeIntStepperItem;
    let item = unsafe { &mut *item_ptr };
    if item.magic != ITEM_MAGIC_INT_STEPPER {
        return;
    }
    let raw_idx = item.value.clamp(item.minimum, item.maximum);
    item.value = raw_idx;
    // Do NOT raw-write `item.index`: let `notify_i32` in `kbm_int_stepper_refresh` push `X / Y`!

    if item.field_id == 0 {
        // Input Device mutually-exclusive switcher (`0 = 键盘鼠标`, `1 = 手柄`)
        let new_dev = stepper_idx_to_dev(raw_idx as u32);
        let changed = {
            let mut st = state().lock();
            st.cancel_capture_inner("");
            let prev = st.selected_device;
            st.selected_device = new_dev;
            SELECTED_DEVICE_FAST.store(new_dev, Ordering::Release);
            st.status_note.clear();
            st.text_phase ^= 1;
            prev != new_dev
        };
        pc_log!(
            "[KBM_SET] input_device_stepper -> {} (idx={raw_idx}, changed={})",
            if new_dev == 1 { "KBM" } else { "Gamepad" },
            u8::from(changed)
        );
        if changed {
            let base = exe_base();
            if base != 0 {
                let desc_h = if new_dev == 1 {
                    H_DEV_KBM_DESC
                } else {
                    H_DEV_GAMEPAD_DESC
                };
                unsafe {
                    set_u32_prop(base, &mut item.desc_hash, desc_h, 2);
                }
            }
            // Defer repopulation to the next UI-thread tick so StepperWidget completes safely.
            PENDING_CONTROLS_REPOPULATE.store(true, Ordering::Release);
        }
    } else if item.field_id == 1 {
        // Prompt Icon Mode (`0 = Auto`, `1 = PC`, `2 = Xbox`)
        let mode = match raw_idx {
            1 => PromptIconMode::Pc,
            2 => PromptIconMode::Xbox,
            _ => PromptIconMode::Auto,
        };
        {
            let mut st = state().lock();
            st.staged.prompt_mode = mode;
            let lang = active_ui_lang();
            st.status_note = if lang.is_zh() {
                format!(
                    "提示图标模式已切换为：{}",
                    match mode {
                        PromptIconMode::Auto => "自动切换",
                        PromptIconMode::Pc => "PC 键鼠",
                        PromptIconMode::Xbox => "Xbox 手柄",
                    }
                )
            } else {
                format!(
                    "Prompt icon style changed to: {}",
                    match mode {
                        PromptIconMode::Auto => "Auto",
                        PromptIconMode::Pc => "PC KBM",
                        PromptIconMode::Xbox => "Xbox Gamepad",
                    }
                )
            };
            st.text_phase ^= 1;
        }
        pc_log!("[KBM_SET] prompt_icon_stepper -> {}", mode.as_str());
        let base = exe_base();
        if base != 0 {
            unsafe { refresh_kbm_items_in_place_on_ui_thread(base) };
        }
    }
}

// ============================================================================
// Low-Level RAGE Settings Helpers (called strictly on UI thread)
// ============================================================================

#[inline]
unsafe fn set_bool_prop(base: usize, field: *mut u8, val: u8, flags: u32) {
    type FnSetBool = unsafe extern "C" fn(*mut u8, u8, u32);
    let f: FnSetBool = unsafe { std::mem::transmute(base + RVA_SET_BOOL_PROP) };
    unsafe { f(field, val, flags) };
}

#[inline]
unsafe fn set_bool_prop2(base: usize, field: *mut u8, val: u8, flags: u32) {
    type FnSetBool2 = unsafe extern "C" fn(*mut u8, u8, u32) -> u8;
    let f: FnSetBool2 = unsafe { std::mem::transmute(base + RVA_SET_BOOL_PROP2) };
    unsafe {
        let _ = f(field, val, flags);
    }
}

#[inline]
unsafe fn set_u32_prop(base: usize, field: *mut u32, val: u32, flags: u32) {
    type FnSetU32 = unsafe extern "C" fn(*mut u32, u32, u32) -> u8;
    let f: FnSetU32 = unsafe { std::mem::transmute(base + RVA_SET_U32_PROP) };
    unsafe {
        let _ = f(field, val, flags);
    }
}

#[inline]
unsafe fn call_dp_on_focused(base: usize, dp: *mut u8) {
    type FnOnFocused = unsafe extern "C" fn(*mut u8);
    let f: FnOnFocused = unsafe { std::mem::transmute(base + RVA_DP_ON_FOCUSED) };
    unsafe { f(dp) };
}

#[inline]
unsafe fn call_dp_refresh(base: usize, dp: *mut u8) {
    type FnRefresh = unsafe extern "C" fn(*mut u8);
    let f: FnRefresh = unsafe { std::mem::transmute(base + RVA_DP_REFRESH) };
    unsafe { f(dp) };
}

unsafe fn create_group(base: usize, item_source: *mut u8, subheader_hash: u32, order: u32) -> *mut u8 {
    #[repr(C)]
    struct GroupHdr {
        subheader_hash: u32,
        order: u32,
    }
    let hdr = GroupHdr {
        subheader_hash,
        order,
    };
    type FnCreateGroup = unsafe extern "C" fn(*mut u8, *const GroupHdr) -> *mut u8;
    let f: FnCreateGroup = unsafe { std::mem::transmute(base + RVA_ITEM_SRC_CREATE_GROUP) };
    unsafe { f(item_source, &hdr) }
}

unsafe fn append_item_to_group(base: usize, group: *mut u8, item_ptr: *mut u8) {
    if group.is_null() || item_ptr.is_null() {
        return;
    }
    // Run item->slot[7]() (Init) and item->slot[8]() (UpdateVisibility), identical to 0x0239e28a
    unsafe {
        let tbl = *(item_ptr as *const *const usize);
        let fn_init: unsafe extern "C" fn(*mut u8) = std::mem::transmute(*tbl.add(7));
        let fn_vis: unsafe extern "C" fn(*mut u8) -> u8 = std::mem::transmute(*tbl.add(8));
        fn_init(item_ptr);
        let _ = fn_vis(item_ptr);

        let cap = *(group as *const u32);
        let count = *(group.add(4) as *const u32);
        if count == cap {
            let add = if count >= 2 { count >> 1 } else { 1 };
            type FnGrow = unsafe extern "C" fn(*mut u8, u32);
            let grow: FnGrow = std::mem::transmute(base + RVA_GROUP_GROW_ARRAY);
            grow(group, count + add);
        }
        let cur_count = *(group.add(4) as *const u32);
        let items_arr = *(group.add(8) as *const *mut *mut u8);
        *(group.add(4) as *mut u32) = cur_count + 1;
        if !items_arr.is_null() {
            *items_arr.add(cur_count as usize) = item_ptr;
        }
    }
}

unsafe fn finalize_group(base: usize, group: *mut u8) -> u32 {
    type FnFin = unsafe extern "C" fn(*mut u8) -> u32;
    let f: FnFin = unsafe { std::mem::transmute(base + RVA_ITEM_SRC_FINALIZE_GROUP) };
    unsafe { f(group) }
}

unsafe fn finalize_item_source_counts(
    base: usize,
    item_source: *mut u8,
    total_rows: u32,
    setting_count: u32,
) {
    // Matches 0x0239dc44: cmp edi, 2; adc edi, -1 -> if total_rows >= 2 { total_rows - 1 } else { total_rows }
    let adjusted = if total_rows >= 2 {
        total_rows - 1
    } else {
        total_rows
    };
    type FnSetRows = unsafe extern "C" fn(*mut u8, u32);
    type FnSetCount = unsafe extern "C" fn(*mut u8, u32, u32);
    let set_rows: FnSetRows = unsafe { std::mem::transmute(base + RVA_ITEM_SRC_SET_TOTAL_ROWS) };
    let set_cnt: FnSetCount = unsafe { std::mem::transmute(base + RVA_ITEM_SRC_SET_SETTING_COUNT) };
    unsafe {
        set_rows(item_source, adjusted);
        set_cnt(item_source.add(0x228), setting_count, 0);
    }
}

fn make_radio_item(
    tbls: &DispatchTables,
    name_hash: u32,
    desc_hash: u32,
    custom_info_box: u32,
    can_restore: bool,
    group_type: u32,
    item_id: u32,
    value: bool,
    row_idx: u32,
) -> OwnedNativeItem {
    OwnedNativeItem::Radio(Box::new(NativeRadioItem {
        dispatch_tbl: tbls.radio.as_ptr(),
        info_panel_tbl: tbls.info_panel.as_ptr(),
        data_obj_tbl: tbls.data_obj.as_ptr(),
        pad_18: 0,
        name_hash,
        desc_hash,
        custom_info_box,
        tip_hash: 0,
        extra_2c: 0,
        extra_30: 0,
        template_hash: TEMPLATE_RADIO,
        vis_state: 0,
        enabled: 1,
        can_restore_default: u8::from(can_restore),
        pad_3b: [0; 5],
        flags_40: [0; 8],
        group_type,
        item_id,
        value: u8::from(value),
        pad_51: [0; 7],
        magic: ITEM_MAGIC_RADIO,
        row_idx,
    }))
}

fn make_float_slider_item(
    tbls: &DispatchTables,
    name_hash: u32,
    desc_hash: u32,
    value: f32,
    field_id: u32,
) -> OwnedNativeItem {
    let min = 1.0f32;
    let max = 100.0f32;
    let v = value.clamp(min, max);
    OwnedNativeItem::FloatSlider(Box::new(NativeFloatSliderItem {
        dispatch_tbl: tbls.float_slider.as_ptr(),
        info_panel_tbl: tbls.info_panel.as_ptr(),
        data_obj_tbl: tbls.data_obj.as_ptr(),
        pad_18: 0,
        name_hash,
        desc_hash,
        custom_info_box: 0,
        tip_hash: 0,
        extra_2c: 0,
        extra_30: 0,
        template_hash: TEMPLATE_SLIDER,
        vis_state: 0,
        enabled: 1,
        can_restore_default: 1,
        pad_3b: [0; 5],
        setting_hdr: [0; 3],
        converter: CONVERTER_FLOAT_DEFAULT,
        pad_5c: 0,
        obs_tbl: tbls.float_obs.as_ptr(),
        value: v,
        minimum: min,
        maximum: max,
        step: 1.0,
        index: v - min,
        range_size: max - min,
        magic: ITEM_MAGIC_FLOAT,
        field_id,
    }))
}

fn make_toggle_item(
    tbls: &DispatchTables,
    name_hash: u32,
    desc_hash: u32,
    value: bool,
    field_id: u32,
) -> OwnedNativeItem {
    let v = u8::from(value);
    OwnedNativeItem::Toggle(Box::new(NativeToggleItem {
        dispatch_tbl: tbls.toggle.as_ptr(),
        info_panel_tbl: tbls.info_panel.as_ptr(),
        data_obj_tbl: tbls.data_obj.as_ptr(),
        pad_18: 0,
        name_hash,
        desc_hash,
        custom_info_box: 0,
        tip_hash: 0,
        extra_2c: 0,
        extra_30: 0,
        template_hash: TEMPLATE_TOGGLE,
        vis_state: 0,
        enabled: 1,
        can_restore_default: 1,
        pad_3b: [0; 5],
        setting_hdr: [0; 3],
        converter: CONVERTER_TOGGLE_ONOFF,
        pad_5c: 0,
        obs_tbl: tbls.toggle_obs.as_ptr(),
        value: v,
        minimum: 0,
        maximum: 1,
        step: 1,
        index: v,
        range_size: 1,
        pad_6e: [0; 2],
        magic: ITEM_MAGIC_TOGGLE,
        field_id,
    }))
}

fn make_int_stepper_item(
    tbls: &DispatchTables,
    name_hash: u32,
    desc_hash: u32,
    custom_info_box: u32,
    can_restore: bool,
    converter: u32,
    value: i32,
    maximum: i32,
    field_id: u32,
) -> OwnedNativeItem {
    let v = value.clamp(0, maximum);
    OwnedNativeItem::IntStepper(Box::new(NativeIntStepperItem {
        dispatch_tbl: tbls.int_stepper.as_ptr(),
        info_panel_tbl: tbls.info_panel.as_ptr(),
        data_obj_tbl: tbls.data_obj.as_ptr(),
        pad_18: 0,
        name_hash,
        desc_hash,
        custom_info_box,
        tip_hash: 0,
        extra_2c: 0,
        extra_30: 0,
        template_hash: TEMPLATE_INT_STEPPER,
        vis_state: 0,
        enabled: 1,
        can_restore_default: u8::from(can_restore),
        pad_3b: [0; 5],
        setting_hdr: [0; 3],
        converter,
        pad_5c: 0,
        obs_tbl: tbls.int_stepper_obs.as_ptr(),
        value: v,
        minimum: 0,
        maximum,
        step: 1,
        index: v,
        range_size: maximum,
        magic: ITEM_MAGIC_INT_STEPPER,
        field_id,
    }))
}

fn make_button_item(
    tbls: &DispatchTables,
    name_hash: u32,
    desc_hash: u32,
    transition: u32,
    row_idx: u32,
) -> OwnedNativeItem {
    OwnedNativeItem::Button(Box::new(NativeButtonItem {
        dispatch_tbl: tbls.button.as_ptr(),
        info_panel_tbl: tbls.info_panel.as_ptr(),
        data_obj_tbl: tbls.data_obj.as_ptr(),
        pad_18: 0,
        name_hash,
        desc_hash,
        custom_info_box: 0,
        tip_hash: 0,
        extra_2c: 0,
        extra_30: 0,
        template_hash: TEMPLATE_BUTTON,
        vis_state: 0,
        enabled: 1,
        can_restore_default: 0,
        pad_3b: [0; 5],
        flags_40: [0; 8],
        transition,
        pad_4c: 0,
        magic: ITEM_MAGIC_BUTTON,
        row_idx,
    }))
}

/// Refreshes all in-place KBM item labels, descriptions, sliders, stepper, and InfoPanel
/// WITHOUT resetting the list scroll position. Must be called on the UI thread!
unsafe fn refresh_kbm_items_in_place_on_ui_thread(base: usize) {
    let (dp, key_updates, icon_ptr, slider_ptrs, toggle_ptrs, action_ptrs, dyn_descs) = {
        let st = state().lock();
        if !st.session_open || st.current_dp == 0 || st.selected_device != 1 {
            return;
        }
        let mut ku = Vec::with_capacity(st.key_rows.len());
        for m in &st.key_rows {
            ku.push((
                m.item_ptr,
                st.bind_name_hash(m.row_idx),
                st.bind_desc_hash(m.row_idx),
                st.bind_transition_hash(m.action_id),
            ));
        }
        let dd = [
            st.dyn_desc_hash(DYN_DESC_SENS_WALK),
            st.dyn_desc_hash(DYN_DESC_SENS_AIM),
            st.dyn_desc_hash(DYN_DESC_SENS_DRIVE),
            st.dyn_desc_hash(DYN_DESC_INVERT_Y),
            st.dyn_desc_hash(DYN_DESC_PROMPT_MODE),
            st.dyn_desc_hash(DYN_DESC_ACT_APPLY),
            st.dyn_desc_hash(DYN_DESC_ACT_RESET),
            st.dyn_desc_hash(DYN_DESC_KEYBIND_HUD),
        ];
        (
            st.current_dp,
            ku,
            st.icon_stepper_ptr,
            st.slider_ptrs,
            st.toggle_ptrs,
            st.action_btn_ptrs,
            dd,
        )
    };

    unsafe {
        for (ptr, name_h, desc_h, tr_h) in key_updates {
            if ptr != 0 {
                let it = &mut *(ptr as *mut NativeButtonItem);
                if it.magic == ITEM_MAGIC_BUTTON {
                    set_u32_prop(base, &mut it.name_hash, name_h, 2);
                    set_u32_prop(base, &mut it.desc_hash, desc_h, 2);
                    set_u32_prop(base, &mut it.transition, tr_h, 2);
                }
            }
        }
        if icon_ptr != 0 {
            let it = &mut *(icon_ptr as *mut NativeIntStepperItem);
            if it.magic == ITEM_MAGIC_INT_STEPPER {
                set_u32_prop(base, &mut it.desc_hash, dyn_descs[4], 2);
            }
        }
        for (i, ptr) in slider_ptrs.iter().enumerate() {
            if *ptr != 0 {
                let it = &mut *(*ptr as *mut NativeFloatSliderItem);
                if it.magic == ITEM_MAGIC_FLOAT {
                    set_u32_prop(base, &mut it.desc_hash, dyn_descs[i], 2);
                }
            }
        }
        if toggle_ptrs[0] != 0 {
            let it = &mut *(toggle_ptrs[0] as *mut NativeToggleItem);
            if it.magic == ITEM_MAGIC_TOGGLE {
                set_u32_prop(base, &mut it.desc_hash, dyn_descs[3], 2);
            }
        }
        if toggle_ptrs[1] != 0 {
            let it = &mut *(toggle_ptrs[1] as *mut NativeToggleItem);
            if it.magic == ITEM_MAGIC_TOGGLE {
                set_u32_prop(base, &mut it.desc_hash, dyn_descs[7], 2);
            }
        }
        for (i, ptr) in action_ptrs.iter().enumerate() {
            if *ptr != 0 {
                let it = &mut *(*ptr as *mut NativeButtonItem);
                if it.magic == ITEM_MAGIC_BUTTON {
                    set_u32_prop(base, &mut it.desc_hash, dyn_descs[5 + i], 2);
                }
            }
        }
        call_dp_refresh(base, dp as *mut u8);
        call_dp_on_focused(base, dp as *mut u8);
    }
}

/// Refreshes all in-place Mod Management item labels, descriptions, radio dots, and InfoPanel
/// WITHOUT resetting the list scroll position. Must be called on the UI thread!
unsafe fn refresh_mod_items_in_place_on_ui_thread(base: usize) {
    let (dp, quick_updates, empty_update, item_updates, action_updates) = {
        let st = state().lock();
        if st.current_dp == 0 {
            return;
        }
        let q = [
            (st.mods.quick_ptrs[0], st.mods.quick_desc_hash(0)),
            (st.mods.quick_ptrs[1], st.mods.quick_desc_hash(1)),
        ];
        let emp = (st.mods.empty_ptr, st.mods.quick_desc_hash(2));
        let sel_id = st.mods.selected_mod_id.as_deref();
        let mut iu = Vec::with_capacity(st.mods.item_rows.len());
        for m in &st.mods.item_rows {
            let is_sel = sel_id == Some(m.mod_id.as_str());
            iu.push((
                m.item_ptr,
                st.mods.item_name_hash(m.row_idx),
                st.mods.item_desc_hash(m.row_idx),
                u8::from(is_sel),
            ));
        }
        let au = [
            (
                st.mods.action_ptrs[0],
                st.mods.act_name_hash(0),
                st.mods.act_desc_hash(0),
            ),
            (
                st.mods.action_ptrs[1],
                st.mods.act_name_hash(1),
                st.mods.act_desc_hash(1),
            ),
            (
                st.mods.action_ptrs[2],
                st.mods.act_name_hash(2),
                st.mods.act_desc_hash(2),
            ),
        ];
        (st.current_dp, q, emp, iu, au)
    };

    unsafe {
        for (ptr, desc_h) in quick_updates {
            if ptr != 0 {
                let it = &mut *(ptr as *mut NativeButtonItem);
                if it.magic == ITEM_MAGIC_BUTTON {
                    set_u32_prop(base, &mut it.desc_hash, desc_h, 2);
                }
            }
        }
        if empty_update.0 != 0 {
            let it = &mut *(empty_update.0 as *mut NativeButtonItem);
            if it.magic == ITEM_MAGIC_BUTTON {
                set_u32_prop(base, &mut it.desc_hash, empty_update.1, 2);
            }
        }
        for (ptr, name_h, desc_h, dot) in item_updates {
            if ptr != 0 {
                let it = &mut *(ptr as *mut NativeRadioItem);
                if it.magic == ITEM_MAGIC_RADIO {
                    set_u32_prop(base, &mut it.name_hash, name_h, 2);
                    set_u32_prop(base, &mut it.desc_hash, desc_h, 2);
                    set_bool_prop2(base, &mut it.value, dot, 2);
                }
            }
        }
        for (ptr, name_h, desc_h) in action_updates {
            if ptr != 0 {
                let it = &mut *(ptr as *mut NativeButtonItem);
                if it.magic == ITEM_MAGIC_BUTTON {
                    set_u32_prop(base, &mut it.name_hash, name_h, 2);
                    set_u32_prop(base, &mut it.desc_hash, desc_h, 2);
                }
            }
        }
        call_dp_refresh(base, dp as *mut u8);
        call_dp_on_focused(base, dp as *mut u8);
    }
}

/// Called once per game tick from `gta6_pc_kbm_eval_and_commit` (main update thread) so any
/// keybind capture completed on the `WndProc` Raw Input thread refreshes the native UI cleanly
/// on the UI thread with zero cross-thread races.
pub fn poll_ui_refresh_on_game_thread() {
    let ui_tid = UI_THREAD_ID.load(Ordering::Acquire);
    let cur_tid = unsafe { GetCurrentThreadId() };
    if ui_tid != 0 && cur_tid != ui_tid {
        return;
    }
    let base = exe_base();
    if base != 0 {
        unsafe { crate::pc_gfx_settings_ui::poll_periodic_refresh(base) };
    }
    if PENDING_CONTROLS_REPOPULATE.swap(false, Ordering::AcqRel) {
        if base != 0 {
            let dp = {
                let st = state().lock();
                if st.session_open { st.current_dp } else { 0 }
            };
            if dp != 0 {
                let dp_ptr = dp as *mut u8;
                let cur_cat = unsafe { *(dp_ptr.add(0x1234) as *const u32) };
                if cur_cat == CAT_CONTROLS_SETTING {
                    unsafe {
                        gta6_pc_settings_dp_populate_cat(dp_ptr);
                        call_dp_on_focused(base, dp_ptr);
                    }
                }
            }
        }
    }
    if !PENDING_UI_REFRESH.load(Ordering::Acquire) {
        return;
    }
    if PENDING_UI_REFRESH.swap(false, Ordering::AcqRel) {
        if base != 0 {
            unsafe { refresh_kbm_items_in_place_on_ui_thread(base) };
        }
    }
}

// ============================================================================
// Exported Native Hook Entry Points (called via pe_relinker direct call sites)
// ============================================================================

/// Vehicle Lockpick / Key Cloner / Car Hotwire idle help prompt overrides (`0x8f1b645e`,
/// `0x70cfaa70`, `0x5b3a34a6`, and `0x1cea3606`/`0x5356edc7` strictly while Vehicle Break-In
/// Lockpick `ltype 1/2/3` is active).
/// In PC KBM mode, replaces the Xbox stick help sentences with native Hold-`R` prompts embedding
/// `~INPUTGROUP_LOCKPICK_LSTICK_ALL~` so the `[R]` keycap icon comes from `pc_kbm_icons` single
/// source of truth. In Xbox Gamepad mode or non-vehicle world door/safe lockpick (`ltype 7/9`),
/// passes original localized text 100% untouched.
const HOTWIRE_HELP_ZH_NUL: &[u8] =
    "长按 ~INPUTGROUP_LOCKPICK_LSTICK_ALL~ 搭线启动载具。\0".as_bytes();
const HOTWIRE_HELP_EN_NUL: &[u8] =
    b"Hold ~INPUTGROUP_LOCKPICK_LSTICK_ALL~ to hotwire the vehicle.\0";
const KEY_CLONER_HELP_ZH_NUL: &[u8] =
    "长按 ~INPUTGROUP_LOCKPICK_LSTICK_ALL~ 复制钥匙并闯入车内。\0".as_bytes();
const KEY_CLONER_HELP_EN_NUL: &[u8] =
    b"Hold ~INPUTGROUP_LOCKPICK_LSTICK_ALL~ to clone the key and break into the car.\0";
const VEH_LOCKPICK_HELP_ZH_NUL: &[u8] =
    "长按 ~INPUTGROUP_LOCKPICK_LSTICK_ALL~ 撬开锁定的车门。\0".as_bytes();
const VEH_LOCKPICK_HELP_EN_NUL: &[u8] =
    b"Hold ~INPUTGROUP_LOCKPICK_LSTICK_ALL~ to pick the vehicle lock.\0";
const TOK_LOCKPICK_LSTICK_NAME: &[u8] = b"INPUTGROUP_LOCKPICK_LSTICK_ALL";
const TOK_LOCKPICK_RSTICK_NAME: &[u8] = b"INPUTGROUP_LOCKPICK_RSTICK_ALL";
const TOK_LOCKPICK_SINGLE_NAME: &[u8] = b"INPUTGROUP_LOCKPICK_SINGLE_STICK_ALL";
const TOK_LOCKPICK_LSTICK_HASH: &[u8] = b"INPUTGROUPHC_0xc5d72e5d";
const TOK_LOCKPICK_RSTICK_HASH: &[u8] = b"INPUTGROUPHC_0x4f6b0e92";
const TOK_LOCKPICK_SINGLE_HASH: &[u8] = b"INPUTGROUPHC_0x54be5b81";
const HASH_TXT_KEY_CLONER_HELP: u32 = 0x5b3a_34a6;
const HASH_TXT_HOTWIRE_SINGLE_HELP: u32 = 0x70cf_aa70;
const HASH_TXT_LOCKPICK_SINGLE_HELP_1: u32 = 0x1cea_3606;
const HASH_TXT_LOCKPICK_SINGLE_HELP_2: u32 = 0x5356_edc7;

#[inline]
fn bytes_contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

#[inline]
fn text_is_cjk(orig_bytes: &[u8]) -> bool {
    std::str::from_utf8(orig_bytes)
        .map(|s| s.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c)))
        .unwrap_or(false)
}

/// Pure resolver for Vehicle Lockpick / Key Cloner / Car Hotwire help prompts across both CText
/// pathways (`CText::Get 0x00b85cf0` and `LocalizedText::ExpandTokens 0x00c3fa80`).
/// Non-vehicle door/safe lockpick strings stay 100% untouched when `veh_breakin_lockpick_active`
/// is `false`, and all strings stay 100% untouched in Xbox Gamepad mode (`!show_pc_icons`).
pub fn resolve_veh_lockpick_help_text_override(
    label_hash: u32,
    orig_bytes: &[u8],
    show_pc_icons: bool,
    veh_breakin_lockpick_active: bool,
) -> Option<&'static [u8]> {
    if !show_pc_icons || !orig_bytes.contains(&b'~') {
        return None;
    }
    let has_lstick = bytes_contains_ascii_ci(orig_bytes, TOK_LOCKPICK_LSTICK_NAME)
        || bytes_contains_ascii_ci(orig_bytes, TOK_LOCKPICK_LSTICK_HASH);
    let has_rstick = bytes_contains_ascii_ci(orig_bytes, TOK_LOCKPICK_RSTICK_NAME)
        || bytes_contains_ascii_ci(orig_bytes, TOK_LOCKPICK_RSTICK_HASH);
    if has_lstick && has_rstick {
        return Some(if text_is_cjk(orig_bytes) {
            HOTWIRE_HELP_ZH_NUL
        } else {
            HOTWIRE_HELP_EN_NUL
        });
    }
    let has_single = bytes_contains_ascii_ci(orig_bytes, TOK_LOCKPICK_SINGLE_NAME)
        || bytes_contains_ascii_ci(orig_bytes, TOK_LOCKPICK_SINGLE_HASH);
    if !has_single {
        return None;
    }
    let is_cjk = text_is_cjk(orig_bytes);
    // 1. Key Cloner (`0x5b3a34a6`, strictly vehicle!)
    let is_key_cloner = label_hash == HASH_TXT_KEY_CLONER_HELP
        || bytes_contains_ascii_ci(orig_bytes, b"clone the key")
        || std::str::from_utf8(orig_bytes)
            .is_ok_and(|s| s.contains("复制钥匙") || s.contains("複製車鑰匙"));
    if is_key_cloner {
        return Some(if is_cjk {
            KEY_CLONER_HELP_ZH_NUL
        } else {
            KEY_CLONER_HELP_EN_NUL
        });
    }
    // 2. Accessibility single-stick Car Hotwire (`0x70cfaa70`, strictly vehicle; exclude multi-paragraph tutorial)
    let is_single_hotwire = label_hash == HASH_TXT_HOTWIRE_SINGLE_HELP
        || (!bytes_contains_ascii_ci(orig_bytes, b"BLIP_STYLE_VEH_STAT_KEY_OFF")
            && (bytes_contains_ascii_ci(orig_bytes, b"hotwire")
                || std::str::from_utf8(orig_bytes)
                    .is_ok_and(|s| s.contains("搭线启动") || s.contains("短路發動"))));
    if is_single_hotwire {
        return Some(if is_cjk {
            HOTWIRE_HELP_ZH_NUL
        } else {
            HOTWIRE_HELP_EN_NUL
        });
    }
    // 3. Single-stick lockpick help (`0x1cea3606` / `0x5356edc7`): override ONLY while Vehicle
    //    Break-In Lockpick (`ltype 1/2/3`) is active so non-vehicle doors/safes (`ltype 7/9`) keep
    //    their original Mouse-2D help text 100% untouched.
    if veh_breakin_lockpick_active {
        let is_lockpick_help =
            matches!(label_hash, HASH_TXT_LOCKPICK_SINGLE_HELP_1 | HASH_TXT_LOCKPICK_SINGLE_HELP_2)
                || bytes_contains_ascii_ci(orig_bytes, b"break the lock")
                || bytes_contains_ascii_ci(orig_bytes, b"pick the lock")
                || std::str::from_utf8(orig_bytes)
                    .is_ok_and(|s| s.contains("撬锁") || s.contains("撬開鎖"));
        if is_lockpick_help {
            return Some(if is_cjk {
                VEH_LOCKPICK_HELP_ZH_NUL
            } else {
                VEH_LOCKPICK_HELP_EN_NUL
            });
        }
    }
    None
}

/// Backward-compatible pure resolver for Car Hotwire / Key Cloner help prompts (with
/// `veh_breakin_lockpick_active = false`, leaving non-vehicle lockpick strings untouched).
#[allow(dead_code)]
pub fn resolve_hotwire_help_text_override(
    orig_bytes: &[u8],
    show_pc_icons: bool,
) -> Option<&'static [u8]> {
    resolve_veh_lockpick_help_text_override(0, orig_bytes, show_pc_icons, false)
}

/// Hook for `CText::Get (0x00b85cf0)` (all 4 call/jmp sites).
/// Fast-paths all normal game hashes straight to original `0x00b85cf0`; resolves our disjoint
/// `0x7F00_0001..=0x7F0F_FFFF` PC KBM Settings hashes to live UTF-8 strings, and adapts the
/// dual-stick Car Hotwire help string to Hold-`R` when PC icons are active.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_ctext_get(
    text_db: *mut u8,
    label_hash: u32,
    fallback_empty: u8,
) -> *const c_char {
    if (crate::pc_gfx_settings_ui::GFX_HASH_NS_MIN..=crate::pc_gfx_settings_ui::GFX_HASH_NS_MAX)
        .contains(&label_hash)
    {
        let ptr = crate::pc_gfx_settings_ui::resolve_ctext_ptr(label_hash);
        if !ptr.is_null() {
            return ptr;
        }
    }
    if (HASH_NS_MIN..=HASH_NS_MAX).contains(&label_hash)
        || (MOD_HASH_NS_MIN..=MOD_HASH_NS_MAX).contains(&label_hash)
    {
        let mut st = state().lock();
        let ptr = st.resolve_cstr_ptr(label_hash);
        if !ptr.is_null() {
            return ptr;
        }
    }
    let base = exe_base();
    if base == 0 {
        return std::ptr::null();
    }
    type FnOrig = unsafe extern "C" fn(*mut u8, u32, u8) -> *const c_char;
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_CTEXT_GET_ORIG) };
    let orig_ptr = unsafe { orig(text_db, label_hash, fallback_empty) };
    if !orig_ptr.is_null() && crate::pc_kbm_icons::should_show_pc_icons() {
        let bytes = unsafe { std::ffi::CStr::from_ptr(orig_ptr).to_bytes() };
        let veh_lp_active = crate::pc_kbm::is_veh_breakin_lockpick_kbm_active();
        if let Some(nul_bytes) =
            resolve_veh_lockpick_help_text_override(label_hash, bytes, true, veh_lp_active)
        {
            if kbm_diag_enabled() {
                let lang = if text_is_cjk(nul_bytes) { "zh" } else { "en" };
                pc_log!(
                    "[KBM_DIAG] veh_lockpick_help_text_override path=ctext hash=0x{label_hash:08x} veh_lp={} lang={lang}",
                    u8::from(veh_lp_active)
                );
            }
            return nul_bytes.as_ptr() as *const c_char;
        }
    }
    orig_ptr
}

/// Hook at `0x00c3f4e6` (immediately before the sole `call 0x00c3fa80` inside
/// `LocalizedText::Resolve 0x00c3f3e0`, the only other caller of `CTextDatabase::LookupRaw`).
/// Returns the effective NUL-terminated UTF-8 string pointer (updating caller's `rdi`, `rdx`
/// before native `ExpandTokens 0x00c3fa80` runs, so both `al == 0` borrowed/pool-copy and
/// `al == 1` expanded ownership paths in `0x00c3f3e0` use our Hold-`R` string cleanly with zero
/// custom pool allocation). In Xbox Gamepad mode or for any non-hotwire string, returns `raw_str`
/// bit-identically untouched.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_expand_tokens(
    loc_text: *mut u8,
    raw_str: *const c_char,
) -> *const c_char {
    if !raw_str.is_null() && crate::pc_kbm_icons::should_show_pc_icons() {
        let bytes = unsafe { std::ffi::CStr::from_ptr(raw_str).to_bytes() };
        let label_hash = if !loc_text.is_null() {
            unsafe { *(loc_text.add(0x28) as *const u32) }
        } else {
            0
        };
        let veh_lp_active = crate::pc_kbm::is_veh_breakin_lockpick_kbm_active();
        if let Some(nul_bytes) =
            resolve_veh_lockpick_help_text_override(label_hash, bytes, true, veh_lp_active)
        {
            if kbm_diag_enabled() {
                let lang = if text_is_cjk(nul_bytes) { "zh" } else { "en" };
                pc_log!(
                    "[KBM_DIAG] veh_lockpick_help_text_override path=expand hash=0x{label_hash:08x} veh_lp={} lang={lang}",
                    u8::from(veh_lp_active)
                );
            }
            return nul_bytes.as_ptr() as *const c_char;
        }
    }
    raw_str
}

/// Hook for `CText::LookupInner (0x0375d280)` at all 3 `DoesTextLabelExist*` call sites
/// (`0x012b7d28`, `0x01cd529f`, `0x0375e623`). Ensures `fwui` label-existence checks (e.g.,
/// Settings top tab bar measurement/visibility at `0x02a90d71` and `0x02a9d446`) recognize our
/// disjoint PC Settings & Mod Management CText ranges (`0x7F00_0001..=0x7F0F_FFFF` and
/// `0x7F20_0001..=0x7F2F_FFFF`) as first-class native text entries.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_ctext_lookup_inner(
    text_db: *mut u8,
    label_hash: u32,
    search_flag: u8,
) -> *const c_char {
    if (crate::pc_gfx_settings_ui::GFX_HASH_NS_MIN..=crate::pc_gfx_settings_ui::GFX_HASH_NS_MAX)
        .contains(&label_hash)
    {
        let ptr = crate::pc_gfx_settings_ui::resolve_ctext_ptr(label_hash);
        if !ptr.is_null() {
            return ptr;
        }
    }
    if (HASH_NS_MIN..=HASH_NS_MAX).contains(&label_hash)
        || (MOD_HASH_NS_MIN..=MOD_HASH_NS_MAX).contains(&label_hash)
    {
        let mut st = state().lock();
        let ptr = st.resolve_cstr_ptr(label_hash);
        if !ptr.is_null() {
            return ptr;
        }
    }
    let base = exe_base();
    if base == 0 {
        return std::ptr::null();
    }
    type FnOrig = unsafe extern "C" fn(*mut u8, u32, u8) -> *const c_char;
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_CTEXT_LOOKUP_INNER_ORIG) };
    unsafe { orig(text_db, label_hash, search_flag) }
}

/// Hook for `CommitGeneralSettings (0x023a5a50)` (2 call sites: `0x0131d0f1` and `OnClose` `0x023a59eb`).
/// Commits staged KBM settings if unapplied when Rockstar commits profile settings.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_dp_open(dp: *mut u8) {
    let base = exe_base();
    if base == 0 {
        return;
    }
    type FnOrig = unsafe extern "C" fn(*mut u8);
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_DP_OPEN_ORIG) };
    unsafe { orig(dp) };

    {
        let mut st = state().lock();
        if st.has_unapplied() {
            commit_staged_and_save(&mut st, "native_commit_general_settings");
        }
    }
    crate::pc_gfx_settings_ui::on_commit_general_or_apply("native_commit_general_settings");
}

/// Hook for `SettingsDP_Close (0x023a5b90)` (2 call/jmp sites).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_dp_close(dp: *mut u8) {
    SETTINGS_OPEN_FAST.store(false, Ordering::Release);
    PENDING_CONTROLS_REPOPULATE.store(false, Ordering::Release);
    crate::pc_gfx_settings_ui::on_settings_closed();
    {
        let mut st = state().lock();
        st.cancel_capture_inner("");
        st.mods.confirm_uninstall_id = None;
        st.session_open = false;
        st.current_dp = 0;
        pc_log!("[KBM_SET] settings_close");
    }
    let base = exe_base();
    if base == 0 {
        return;
    }
    type FnOrig = unsafe extern "C" fn(*mut u8);
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_DP_CLOSE_ORIG) };
    unsafe { orig(dp) };
}

/// Hook for `fwuiValueConversionRegistry::Find (0x018748b0)` (all 3 call/jmp sites:
/// `0x0100ba31`, `0x01874806`, `0x022e4c0e`).
/// Provides native `fwuiValueConversion` objects for our PC Graphics/Display (`0x7F10_xxxx`),
/// PC Controls (`0x7F11_xxxx`), and wraps `settings+transition_name (0x3f66df14)` for clean
/// bottom-bar button hints while delegating all vanilla converters straight to `0x018748b0`.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_find_value_converter(conv_id: u32) -> *mut u8 {
    let base = exe_base();
    if base == 0 {
        return std::ptr::null_mut();
    }
    type FnOrig = unsafe extern "C" fn(u32) -> *mut u8;
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_VALUE_CONV_FIND_ORIG) };

    let kind_opt: Option<u32> = if (crate::pc_gfx_settings_ui::GFX_CONV_NS_MIN
        ..=crate::pc_gfx_settings_ui::GFX_CONV_NS_MAX)
        .contains(&conv_id)
    {
        Some(0)
    } else if (KBM_CONV_NS_MIN..=KBM_CONV_NS_MAX).contains(&conv_id) {
        Some(1)
    } else if conv_id == CONV_SETTINGS_TRANSITION_NAME {
        Some(2)
    } else if conv_id == CONV_PC_BUTTON_RIGHT_TEXT {
        Some(3)
    } else {
        None
    };

    let Some(kind) = kind_opt else {
        return unsafe { orig(conv_id) };
    };

    unsafe {
        if *((base + RVA_CLASS_INTDICT_PTR) as *const usize) == 0 {
            type FnInit = unsafe extern "C" fn();
            let init: FnInit = std::mem::transmute(base + RVA_CLASS_INTDICT_INIT);
            init();
        }
    }
    let tbls = dispatch_tables(base);
    let cache = VC_CACHE.get_or_init(|| Mutex::new(HashMap::with_capacity(128)));
    let mut map = cache.lock();
    if let Some(&ptr) = map.get(&conv_id) {
        return ptr as *mut u8;
    }
    let orig_vc = if kind == 2 {
        unsafe { orig(conv_id) as usize }
    } else {
        0
    };
    let boxed = Box::new(NativeValueConverter {
        vtbl: tbls.value_conv.as_ptr(),
        conv_id,
        kind,
        orig_vc,
    });
    let raw = Box::into_raw(boxed) as usize;
    map.insert(conv_id, raw);
    raw as *mut u8
}

/// Hook for `rage__fwuiFlowOp::Execute (0x0230bb90)` (all 4 callers: `0x02329e8d`, `0x02332c2d`,
/// `0x02339555`, `0x02a261d5`).
/// Intercepts native `Button` (`0xb45c2d5a`, `settings_list_item_value_link`) transitions in
/// `0x7F18_0000..=0x7F1F_FFFF`, dispatching ONLY on `OP_TRIGGER_FLAGS_ON_SELECT/ACTIVATE (0x48)`
/// (exact match to `0x0230bb98`) while delegating all vanilla transitions untouched.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_on_flow_op(
    flow_op: *const u32,
    page: *mut u8,
    trigger_flags: u32,
) -> u32 {
    let base = exe_base();
    if base == 0 {
        return 0;
    }
    let link_hash = if flow_op.is_null() {
        0
    } else {
        unsafe { *flow_op }
    };
    if (BTN_NS_MIN..=BTN_NS_MAX).contains(&link_hash) {
        if (trigger_flags & 0x48) == 0 {
            return 0;
        }
        if kbm_diag_enabled() {
            pc_log!("[SETTINGS_UI] flow_op link={link_hash:#010x} flags={trigger_flags:#x}");
        }
        if is_rebind_capturing() {
            return 1;
        }
        if (crate::pc_gfx_settings_ui::GFX_BTN_TRANSITION_MIN
            ..=crate::pc_gfx_settings_ui::GFX_BTN_TRANSITION_MAX)
            .contains(&link_hash)
        {
            let _ = unsafe { crate::pc_gfx_settings_ui::on_button_pressed(base, link_hash) };
            return 1;
        }
        let dp_ptr = state().lock().current_dp as *mut u8;
        if link_hash == BTN_KBM_APPLY {
            unsafe { dispatch_kbm_action(base, dp_ptr, 0) };
            return 1;
        }
        if link_hash == BTN_KBM_RESET {
            unsafe { dispatch_kbm_action(base, dp_ptr, 1) };
            return 1;
        }
        if is_keybind_transition(link_hash) {
            let action_id = link_hash & 0xFFFF;
            unsafe { start_keybind_capture(base, dp_ptr, action_id) };
            return 1;
        }
        if (BTN_MOD_QUICK_BASE..BTN_MOD_QUICK_BASE + 3).contains(&link_hash) {
            let qid = link_hash - BTN_MOD_QUICK_BASE;
            unsafe { dispatch_mod_quick(base, dp_ptr, qid) };
            return 1;
        }
        if (BTN_MOD_ACT_BASE..BTN_MOD_ACT_BASE + 3).contains(&link_hash) {
            let act_id = link_hash - BTN_MOD_ACT_BASE;
            unsafe { dispatch_mod_action(base, dp_ptr, act_id) };
            return 1;
        }
        return 1;
    }

    type FnOrig = unsafe extern "C" fn(*const u32, *mut u8, u32) -> u32;
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_FLOW_OP_EXEC_ORIG) };
    unsafe { orig(flow_op, page, trigger_flags) }
}

/// Hook for `SettingsDP_BuildCategories (0x023a5590)` (sole caller `0x023a551c`).
/// Preserves all vanilla Settings categories verbatim, inserts our independent native `"画质"`
/// (`GraphicsSetting = 0x7a62ca2d`) tab right after `"显示"` (`DisplaySetting = 0x8cb118f1`),
/// and appends our native `"Mod 管理"` tab at the end.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_build_categories(dp: *mut u8) {
    let base = exe_base();
    if base == 0 || dp.is_null() {
        return;
    }
    type FnClear = unsafe extern "C" fn(*mut u8);
    type FnGetCtx = unsafe extern "C" fn() -> *mut u8;
    type FnInitList = unsafe extern "C" fn(*mut u8, u32, *mut u8, *mut u8, *const u32);
    type FnHideAcct = unsafe extern "C" fn() -> u8;
    type FnAddCat = unsafe extern "C" fn(*mut u8, *const u32, u32, u32, u32);

    let clear_cats: FnClear = unsafe { std::mem::transmute(base + RVA_DP_CLEAR_CATS) };
    let get_ctx: FnGetCtx = unsafe { std::mem::transmute(base + RVA_DP_GET_CAT_CTX) };
    let init_list: FnInitList = unsafe { std::mem::transmute(base + RVA_DP_INIT_CAT_LIST) };
    let hide_acct: FnHideAcct = unsafe { std::mem::transmute(base + RVA_DP_HIDE_ACCOUNT_CAT) };
    let add_cat: FnAddCat = unsafe { std::mem::transmute(base + RVA_DP_ADD_CATEGORY) };

    unsafe {
        clear_cats(dp.add(0xed8));
        let ctx = get_ctx();
        let tag: u32 = 0xb565_da65;
        init_list(dp.add(0x1b6c), 0xffff_ffffu32, ctx, dp.add(0xe00), &tag);

        // Exact vanilla order from 0x023a5590, with independent `画质` right after `显示`!
        let cats: [(u32, u32, u32, u32); 9] = [
            (0x1b24_3adf, 0x2368_3a0d, 0x67e1_9153, 0x2368_3a0d), // 控制方案
            (0x8555_6c49, 0xf06f_c956, 0x3516_8db3, LAYOUT_STANDARD_LIST), // 控制
            (0xbd09_c566, 0x1723_e64b, 0x614b_2d9f, LAYOUT_STANDARD_LIST), // 音频
            (0x8cb1_18f1, 0x17d8_2a47, 0xc399_a717, LAYOUT_STANDARD_LIST), // 显示
            (
                crate::pc_gfx_settings_ui::CAT_GRAPHICS_SETTING,
                crate::pc_gfx_settings_ui::H_GFX_TAB_TITLE,
                crate::pc_gfx_settings_ui::H_GFX_TAB_TITLE,
                LAYOUT_STANDARD_LIST,
            ), // 画质 (independent PC Graphics tab!)
            (0xe1fa_e40b, 0x1b2d_32db, 0xbf61_eca3, LAYOUT_STANDARD_LIST), // 视角/显示界面
            (0xb2a8_1841, 0x2558_4db6, 0x41e8_3561, LAYOUT_STANDARD_LIST), // 通知/保存
            (0xb866_13ff, 0xb80c_6ae8, 0x4f40_a50d, LAYOUT_STANDARD_LIST), // 辅助功能/语言
            (CAT_MODS_SETTING, KEY_MODS_SETTING, H_MODS_TAB_TITLE, LAYOUT_STANDARD_LIST), // Mod 管理
        ];
        // Insert vanilla Account tab right before Mod 管理 when active
        let include_acct = hide_acct() == 0;
        for (i, &(cat_h, key_h, title_h, layout_h)) in cats.iter().enumerate() {
            if i == cats.len() - 1 && include_acct {
                let acct_cat: u32 = 0x5926_d505;
                add_cat(dp, &acct_cat, 0x3618_24b3, 0x0bbb_bcb8, 0x3618_24b3);
            }
            let c = cat_h;
            add_cat(dp, &c, key_h, title_h, layout_h);
        }
    }
    let count_after = unsafe { *(dp.add(0xef4) as *const u32) };
    pc_log!(
        "[SETTINGS_UI] built native Settings categories with independent '画质' & 'Mod 管理' tabs (total={count_after})"
    );
}

/// Hook for `ItemSource_PopulateForCategory (0x0239d470)` (3 call sites).
/// Leaves all non-Controls categories 100% untouched. For `ControlsSetting (0x1b243adf)`:
/// - Always creates Group 0 `输入设备` (`手柄` vs `键盘鼠标`).
/// - If `手柄` selected: builds the original 8 Xbox controller schemes via Rockstar's `0x0239e1f0`.
/// - If `键盘鼠标` selected: builds native `FloatSlider`s, `Toggle`, `RadioToggle`s for Prompt
///   Icons, grouped Keybind rows, and explicit Apply/Restore action rows.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_item_src_populate(
    item_source: *mut u8,
    category_hash_ptr: *const u32,
) {
    let base = exe_base();
    if base == 0 || item_source.is_null() || category_hash_ptr.is_null() {
        return;
    }
    type FnOrig = unsafe extern "C" fn(*mut u8, *const u32);
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_ITEM_SRC_POPULATE_ORIG) };

    let cat = unsafe { *category_hash_ptr };
    if cat == crate::pc_gfx_settings_ui::CAT_DISPLAY_SETTING
        || cat == crate::pc_gfx_settings_ui::CAT_GRAPHICS_SETTING
    {
        UI_THREAD_ID.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
        {
            let mut st = state().lock();
            st.cancel_capture_inner("");
        }
        unsafe {
            crate::pc_gfx_settings_ui::populate_item_source(base, item_source, cat, orig);
        }
        {
            let mut st = state().lock();
            st.clear_owned_items();
        }
        return;
    }

    if cat == CAT_MODS_SETTING {
        UI_THREAD_ID.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
        unsafe { ensure_reflection_classes_initialized(base) };
        let tbls = dispatch_tables(base);

        // 1. Destroy previous groups cleanly via original `0x0239d470(item_source, &0u32)`
        //    BEFORE releasing GFX owned items so RAGE teardown never sees dangling pointers.
        let zero_cat: u32 = 0;
        unsafe {
            orig(item_source, &zero_cat);
            *(item_source.add(0x22c) as *mut u32) = CAT_MODS_SETTING;
        }
        crate::pc_gfx_settings_ui::clear_owned_items();

        // 2. Fetch fresh snapshot OUTSIDE `SETTINGS_STATE` lock to prevent any lock nesting.
        let snap = snapshot_for_ui();
        struct ModGroupPlan {
            subheader_hash: u32,
            order: u32,
            items: Vec<*mut u8>,
        }
        let (plans, mod_cnt, pending_cnt, unloaded_cnt): (Vec<ModGroupPlan>, usize, usize, usize) = {
            let mut st = state().lock();
            st.cancel_capture_inner("");
            st.clear_owned_items();
            if !st.session_open {
                let cur = live_config().read().clone();
                st.snapshot = cur.clone();
                st.staged = cur;
                st.session_open = true;
                SETTINGS_OPEN_FAST.store(true, Ordering::Release);
            }
            st.mods.snapshot = snap;
            st.mods.sync_selection();
            st.mods.text_phase ^= 1;

            let mod_cnt = st.mods.snapshot.items.len();
            let pending_cnt = st.mods.snapshot.pending_restart_count;
            let unloaded_cnt = st.mods.snapshot.unloaded_new_count;
            let mut plans: Vec<ModGroupPlan> = Vec::with_capacity(3);

            // Group 0: Quick Operations (`刷新扫描 Mods 目录` + `装载新发现的 Mod`) — native Button (0 circles!)
            let mut q_items = Vec::with_capacity(2);
            let q_specs = [
                (H_MOD_QUICK_REFRESH_NAME, 0u32),
                (H_MOD_QUICK_LOAD_NEW_NAME, 1u32),
            ];
            for (i, (name_h, qid)) in q_specs.into_iter().enumerate() {
                let desc_h = st.mods.quick_desc_hash(qid);
                let mut b = make_button_item(tbls, name_h, desc_h, BTN_MOD_QUICK_BASE + qid, qid);
                let ptr = b.as_ptr();
                st.mods.quick_ptrs[i] = ptr as usize;
                st.owned_items.push(b);
                q_items.push(ptr);
            }
            plans.push(ModGroupPlan {
                subheader_hash: H_MOD_GRP_QUICK,
                order: 0,
                items: q_items,
            });

            // Group 1: Discovered Mods list (RadioToggle ONLY for true selection list; Button for empty hint)
            let mut list_items = Vec::with_capacity(mod_cnt.max(1));
            if mod_cnt == 0 {
                let desc_h = st.mods.quick_desc_hash(2);
                let mut b = make_button_item(tbls, H_MOD_EMPTY_NAME, desc_h, BTN_MOD_QUICK_BASE + 2, 0);
                let ptr = b.as_ptr();
                st.mods.empty_ptr = ptr as usize;
                st.owned_items.push(b);
                list_items.push(ptr);
            } else {
                let sel_id = st.mods.selected_mod_id.clone();
                let ids: Vec<String> = st.mods.snapshot.items.iter().map(|i| i.id.clone()).collect();
                for (row_i, id) in ids.into_iter().enumerate() {
                    let row_idx = row_i as u32;
                    let name_h = st.mods.item_name_hash(row_idx);
                    let desc_h = st.mods.item_desc_hash(row_idx);
                    let is_sel = sel_id.as_deref() == Some(id.as_str());
                    let mut r = make_radio_item(
                        tbls,
                        name_h,
                        desc_h,
                        0,
                        true,
                        RADIO_GRP_MOD_ITEM,
                        row_idx,
                        is_sel,
                        row_idx,
                    );
                    let ptr = r.as_ptr();
                    st.mods.item_rows.push(ModRowMeta {
                        row_idx,
                        mod_id: id,
                        item_ptr: ptr as usize,
                    });
                    st.owned_items.push(r);
                    list_items.push(ptr);
                }
            }
            plans.push(ModGroupPlan {
                subheader_hash: H_MOD_GRP_LIST,
                order: 1,
                items: list_items,
            });

            // Group 2: Fixed 3 Action Rows for Selected Mod — native Button (zero radio circles!)
            if mod_cnt > 0 {
                let mut act_items = Vec::with_capacity(3);
                for act_id in 0..3u32 {
                    let name_h = st.mods.act_name_hash(act_id);
                    let desc_h = st.mods.act_desc_hash(act_id);
                    let mut b = make_button_item(tbls, name_h, desc_h, BTN_MOD_ACT_BASE + act_id, act_id);
                    let ptr = b.as_ptr();
                    st.mods.action_ptrs[act_id as usize] = ptr as usize;
                    st.owned_items.push(b);
                    act_items.push(ptr);
                }
                plans.push(ModGroupPlan {
                    subheader_hash: H_MOD_GRP_ACTIONS,
                    order: 2,
                    items: act_items,
                });
            }

            (plans, mod_cnt, pending_cnt, unloaded_cnt)
        };

        // 3. Populate RAGE Groups with ZERO Mutex held (re-entrancy safe for CText::Get!).
        let mut total_rows: u32 = 0;
        let mut setting_count: u32 = 0;
        for plan in &plans {
            let grp = unsafe { create_group(base, item_source, plan.subheader_hash, plan.order) };
            for &ptr in &plan.items {
                unsafe { append_item_to_group(base, grp, ptr) };
            }
            let vis = unsafe { finalize_group(base, grp) };
            if vis > 0 {
                setting_count += vis;
                total_rows += vis + 2;
            }
        }
        unsafe { finalize_item_source_counts(base, item_source, total_rows, setting_count) };
        pc_log!(
            "[MOD_UI] populate Mods tab: mods={mod_cnt} pending_restart={pending_cnt} unloaded_new={unloaded_cnt} rows={total_rows} settings={setting_count}"
        );
        return;
    }

    if cat != CAT_CONTROLS_SETTING {
        // Switching away from Controls/Display/Graphics: cancel capture, let Rockstar clear old groups first, then drop our pools.
        {
            let mut st = state().lock();
            st.cancel_capture_inner("");
        }
        unsafe { orig(item_source, category_hash_ptr) };
        {
            let mut st = state().lock();
            st.clear_owned_items();
        }
        crate::pc_gfx_settings_ui::clear_owned_items();
        return;
    }
    UI_THREAD_ID.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
    unsafe { ensure_reflection_classes_initialized(base) };
    let tbls = dispatch_tables(base);

    // 1. Call original `0x0239d470(item_source, &0u32)` to cleanly destroy all existing groups/items
    //    BEFORE clearing GFX owned items so Display/Graphics -> Controls teardown is 100% UAF-free.
    let zero_cat: u32 = 0;
    unsafe {
        orig(item_source, &zero_cat);
        *(item_source.add(0x22c) as *mut u32) = CAT_CONTROLS_SETTING;
    }
    crate::pc_gfx_settings_ui::clear_owned_items();

    // 2. Build all Rust-owned native items & group plans under the lock, then DROP the lock
    //    BEFORE calling any RAGE fwui functions (which may re-entrantly invoke CText::Get or Refresh!).
    struct GroupPlan {
        subheader_hash: u32,
        order: u32,
        items: Vec<*mut u8>,
    }
    let (kbm_mode, plans, key_row_count): (bool, Vec<GroupPlan>, u32) = {
        let mut st = state().lock();
        st.clear_owned_items();
        if !st.session_open {
            let cur = live_config().read().clone();
            st.snapshot = cur.clone();
            st.staged = cur;
            let initial_dev = u8::from(crate::pc_kbm_icons::should_show_pc_icons());
            st.selected_device = initial_dev;
            SELECTED_DEVICE_FAST.store(initial_dev, Ordering::Release);
            st.session_open = true;
            SETTINGS_OPEN_FAST.store(true, Ordering::Release);
        }
        let kbm_mode = st.selected_device == 1;
        let info_box_for_dev = if kbm_mode {
            0
        } else {
            INFOBOX_CONTROLLER_DIAGRAM
        };
        let mut plans: Vec<GroupPlan> = Vec::with_capacity(9);

        // Group 0: Input Device (`输入设备`) — native Stepper (`键盘鼠标 1/2` / `手柄 2/2`)!
        let dev_desc = if kbm_mode { H_DEV_KBM_DESC } else { H_DEV_GAMEPAD_DESC };
        let mut item_dev = make_int_stepper_item(
            tbls,
            H_GRP_INPUT_DEVICE,
            dev_desc,
            info_box_for_dev,
            false,
            CONV_KBM_INPUT_DEVICE,
            dev_to_stepper_idx(st.selected_device) as i32,
            1,
            0,
        );
        let p_dev = item_dev.as_ptr();
        st.owned_items.push(item_dev);
        plans.push(GroupPlan {
            subheader_hash: H_GRP_INPUT_DEVICE,
            order: 0,
            items: vec![p_dev],
        });

        let mut next_row_idx: u32 = 0;
        if kbm_mode {
            // Group 1: Mouse & Prompt Icon Settings (`FloatSlider` x3 + `Toggle` x2 + `Stepper` x1)
            let mut mouse_items = Vec::with_capacity(6);
            let sens_specs = [
                (H_SENS_WALK_NAME, DYN_DESC_SENS_WALK, st.staged.sens_walk, 0u32),
                (H_SENS_AIM_NAME, DYN_DESC_SENS_AIM, st.staged.sens_aim, 1u32),
                (H_SENS_DRIVE_NAME, DYN_DESC_SENS_DRIVE, st.staged.sens_drive, 2u32),
            ];
            for (i, (name_h, desc_kind, sens_val, field_id)) in sens_specs.into_iter().enumerate() {
                let desc_h = st.dyn_desc_hash(desc_kind);
                let mut sl =
                    make_float_slider_item(tbls, name_h, desc_h, sens_to_slider(sens_val), field_id);
                let ptr = sl.as_ptr();
                st.slider_ptrs[i] = ptr as usize;
                st.owned_items.push(sl);
                mouse_items.push(ptr);
            }
            let inv_desc_h = st.dyn_desc_hash(DYN_DESC_INVERT_Y);
            let mut inv_toggle =
                make_toggle_item(tbls, H_INVERT_Y_NAME, inv_desc_h, st.staged.invert_y, 0);
            let p_inv = inv_toggle.as_ptr();
            st.toggle_ptrs[0] = p_inv as usize;
            st.owned_items.push(inv_toggle);
            mouse_items.push(p_inv);

            let icon_desc_h = st.dyn_desc_hash(DYN_DESC_PROMPT_MODE);
            let mut icon_stepper = make_int_stepper_item(
                tbls,
                H_ICON_STEPPER_NAME,
                icon_desc_h,
                0,
                true,
                CONV_KBM_PROMPT_MODE,
                st.staged.prompt_mode as i32,
                2,
                1,
            );
            let p_icon = icon_stepper.as_ptr();
            st.icon_stepper_ptr = p_icon as usize;
            st.owned_items.push(icon_stepper);
            mouse_items.push(p_icon);

            let hud_desc_h = st.dyn_desc_hash(DYN_DESC_KEYBIND_HUD);
            let mut hud_toggle = make_toggle_item(
                tbls,
                H_KEYBIND_HUD_NAME,
                hud_desc_h,
                st.staged.keybind_hud_enabled,
                1,
            );
            let p_hud = hud_toggle.as_ptr();
            st.toggle_ptrs[1] = p_hud as usize;
            st.owned_items.push(hud_toggle);
            mouse_items.push(p_hud);

            plans.push(GroupPlan {
                subheader_hash: H_GRP_MOUSE,
                order: 1,
                items: mouse_items,
            });

            // Groups 2..6: Grouped Keybindings (5 categories) — native Button (ZERO radio circles!)
            for (cat_i, &cat) in BindCategory::ALL.iter().enumerate() {
                let visible_actions: Vec<(u32, &'static str)> = st
                    .staged
                    .digital
                    .iter()
                    .filter(|b| b.user_visible && b.category == cat)
                    .map(|b| (b.action_id, b.label))
                    .collect();
                if visible_actions.is_empty() {
                    continue;
                }
                let mut cat_items = Vec::with_capacity(visible_actions.len());
                for (action_id, en_label) in visible_actions {
                    let row_idx = next_row_idx;
                    next_row_idx += 1;
                    let name_h = st.bind_name_hash(row_idx);
                    let desc_h = st.bind_desc_hash(row_idx);
                    let tr_h = st.bind_transition_hash(action_id);
                    let mut b = make_button_item(tbls, name_h, desc_h, tr_h, row_idx);
                    let ptr = b.as_ptr();
                    st.key_rows.push(VisibleKeyRowMeta {
                        row_idx,
                        action_id,
                        category: cat,
                        en_label,
                        item_ptr: ptr as usize,
                    });
                    st.owned_items.push(b);
                    cat_items.push(ptr);
                }
                plans.push(GroupPlan {
                    subheader_hash: H_GRP_CAT_BASE + cat_i as u32,
                    order: 2 + cat_i as u32,
                    items: cat_items,
                });
            }

            // Group 7: Explicit KBM Actions (`应用并保存` + `恢复默认设置`) — native Button (zero circles!)
            let mut act_items = Vec::with_capacity(2);
            let act_specs = [
                (H_ACT_APPLY_NAME, DYN_DESC_ACT_APPLY, BTN_KBM_APPLY, 0u32),
                (H_ACT_RESET_NAME, DYN_DESC_ACT_RESET, BTN_KBM_RESET, 1u32),
            ];
            for (i, (name_h, desc_kind, tr, id)) in act_specs.into_iter().enumerate() {
                let desc_h = st.dyn_desc_hash(desc_kind);
                let mut b = make_button_item(tbls, name_h, desc_h, tr, id);
                let ptr = b.as_ptr();
                st.action_btn_ptrs[i] = ptr as usize;
                st.owned_items.push(b);
                act_items.push(ptr);
            }
            plans.push(GroupPlan {
                subheader_hash: H_GRP_ACTIONS,
                order: 7,
                items: act_items,
            });
        }
        (kbm_mode, plans, next_row_idx)
    }; // <--- LOCK RELEASED HERE before ANY RAGE fwui calls!

    // 3. Populate RAGE Groups with ZERO Mutex held (re-entrancy safe for CText::Get & Refresh!).
    let mut total_rows: u32 = 0;
    let mut setting_count: u32 = 0;

    for plan in &plans {
        let grp = unsafe { create_group(base, item_source, plan.subheader_hash, plan.order) };
        for &ptr in &plan.items {
            unsafe { append_item_to_group(base, grp, ptr) };
        }
        let vis = unsafe { finalize_group(base, grp) };
        if vis > 0 {
            setting_count += vis;
            total_rows += vis + 2;
        }
    }

    if !kbm_mode {
        // Gamepad mode: append the exact 8 authentic Xbox controller presets via Rockstar's helper!
        let grp_xbox = unsafe { create_group(base, item_source, SUBHDR_XBOX_SCHEMES, 1) };
        type FnAddScheme = unsafe extern "C" fn(*mut u8, u32, u32, u8);
        let add_scheme: FnAddScheme =
            unsafe { std::mem::transmute(base + RVA_ITEM_SRC_ADD_CTRL_SCHEME) };
        for &(label_hash, scheme_id, is_def) in &XBOX_CTRL_SCHEMES {
            unsafe { add_scheme(grp_xbox, label_hash, scheme_id, is_def) };
        }
        let vis_xbox = unsafe { finalize_group(base, grp_xbox) };
        if vis_xbox > 0 {
            setting_count += vis_xbox;
            total_rows += vis_xbox + 2;
        }
    }

    unsafe { finalize_item_source_counts(base, item_source, total_rows, setting_count) };
    if kbm_mode {
        pc_log!(
            "[KBM_SET] populate Controls mode=KBM groups={} key_rows={key_row_count} rows={total_rows} settings={setting_count}",
            plans.len()
        );
    } else {
        pc_log!(
            "[KBM_SET] populate Controls mode=Gamepad groups=2 rows={total_rows} settings={setting_count}"
        );
    }
}

/// Hook for `SettingsDP_PopulateCat (0x0239d1b0)` (4 call/jmp sites).
/// When in `ControlsSetting` with `键盘鼠标` selected, switches layout to standard list,
/// hides the Xbox controller diagram (`ControlConfigVisible = false`), and activates InfoPanel.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_dp_populate_cat(dp: *mut u8) {
    let base = exe_base();
    if base == 0 || dp.is_null() {
        return;
    }
    UI_THREAD_ID.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
    {
        let mut st = state().lock();
        st.current_dp = dp as usize;
    }
    type FnOrig = unsafe extern "C" fn(*mut u8);
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_DP_POPULATE_CAT_ORIG) };
    unsafe { orig(dp) };

    let cur_cat = unsafe { *(dp.add(0x1234) as *const u32) };
    if cur_cat == crate::pc_gfx_settings_ui::CAT_DISPLAY_SETTING
        || cur_cat == crate::pc_gfx_settings_ui::CAT_GRAPHICS_SETTING
    {
        unsafe { crate::pc_gfx_settings_ui::on_dp_populate_cat(base, dp, cur_cat) };
        return;
    }
    let kbm_mode = SELECTED_DEVICE_FAST.load(Ordering::Acquire) == 1;
    if (cur_cat == CAT_CONTROLS_SETTING && kbm_mode) || cur_cat == CAT_MODS_SETTING {
        unsafe {
            // Hide Xbox controller diagram (`ControlConfigVisible = 0`)
            set_bool_prop(base, dp.add(0x1b87), 0, 2);
            // Use standard list layout style (`0xe4df46d5`) so InfoPanel renders cleanly on the right
            type FnSetLayout = unsafe extern "C" fn(*mut u8, u32) -> u8;
            let set_layout: FnSetLayout =
                std::mem::transmute(base + RVA_DP_SET_LAYOUT_STYLE);
            let _ = set_layout(dp.add(0x1b64), LAYOUT_STANDARD_LIST);
            // Update focused item & InfoPanel visibility
            call_dp_on_focused(base, dp);
            type FnUpdateVis = unsafe extern "C" fn(*mut u8);
            let upd_vis: FnUpdateVis =
                std::mem::transmute(base + RVA_DP_UPDATE_INFOPANEL_VIS);
            upd_vis(dp);
        }
    }
}

unsafe fn start_keybind_capture(base: usize, dp: *mut u8, action_id: u32) {
    {
        let mut st = state().lock();
        if !dp.is_null() {
            st.current_dp = dp as usize;
        }
        let row_idx = st
            .key_rows
            .iter()
            .find(|m| m.action_id == action_id)
            .map_or(0, |m| m.row_idx);
        st.capture.active = true;
        st.capture.action_id = action_id;
        st.capture.row_idx = row_idx;
        st.capture.started_qpc = query_qpc();
        st.status_note.clear();
        st.text_phase ^= 1;
        CAPTURE_ACTIVE_FAST.store(true, Ordering::Release);
    }
    pc_log!("[KBM_SET] rebind_capture_start action_id={action_id}");
    unsafe { refresh_kbm_items_in_place_on_ui_thread(base) };
}

unsafe fn dispatch_kbm_action(base: usize, dp: *mut u8, item_id: u32) {
    if item_id == 0 {
        {
            let mut st = state().lock();
            if !dp.is_null() {
                st.current_dp = dp as usize;
            }
            commit_staged_and_save(&mut st, "explicit_apply_button");
        }
        unsafe { refresh_kbm_items_in_place_on_ui_thread(base) };
    } else if item_id == 1 {
        {
            let mut st = state().lock();
            if !dp.is_null() {
                st.current_dp = dp as usize;
            }
            st.cancel_capture_inner("");
            st.staged.reset_all();
            st.status_note = tr(
                "已将键鼠设置恢复为默认值（选择“应用并保存”或退出确认后生效）。",
                "Restored KBM settings to defaults (select \"Apply & Save\" or confirm on exit).",
            )
            .to_string();
            st.text_phase ^= 1;
        }
        pc_log!("[KBM_SET] restore_defaults via explicit action button");
        unsafe { refresh_kbm_items_in_place_on_ui_thread(base) };
    }
}

unsafe fn dispatch_mod_quick(base: usize, dp: *mut u8, item_id: u32) {
    let rep = if item_id == 1 {
        load_new_mods_for_ui()
    } else {
        refresh_mods_for_ui()
    };
    let snap = snapshot_for_ui();
    {
        let mut st = state().lock();
        if !dp.is_null() {
            st.current_dp = dp as usize;
        }
        st.mods.snapshot = snap;
        st.mods.sync_selection();
        st.mods.confirm_uninstall_id = None;
        st.mods.status_note = rep.message_zh.clone();
        st.mods.text_phase ^= 1;
    }
    pc_log!(
        "[MOD_UI] quick_action id={item_id} ok={} list_changed={} msg={}",
        rep.ok,
        rep.list_changed,
        rep.message_zh
    );
    if rep.list_changed && !dp.is_null() {
        unsafe {
            gta6_pc_settings_dp_populate_cat(dp);
            call_dp_on_focused(base, dp);
        }
    } else {
        unsafe { refresh_mod_items_in_place_on_ui_thread(base) };
    }
}

unsafe fn dispatch_mod_action(base: usize, dp: *mut u8, item_id: u32) {
    let (sel_id_opt, sel_status_opt, confirm_armed) = {
        let st = state().lock();
        let sel = st.mods.selected_mod_id.clone();
        let status = sel.as_deref().and_then(|id| {
            st.mods
                .snapshot
                .items
                .iter()
                .find(|it| it.id == id)
                .map(|it| (it.status, it.name.clone(), it.pending_delete))
        });
        let armed = sel.is_some() && st.mods.confirm_uninstall_id == sel;
        (sel, status, armed)
    };
    let Some(sel_id) = sel_id_opt else {
        return;
    };
    if item_id == 2 && !confirm_armed {
        let is_pending = sel_status_opt.as_ref().is_some_and(|s| s.2);
        let name = sel_status_opt
            .as_ref()
            .map(|s| s.1.clone())
            .unwrap_or_else(|| sel_id.clone());
        {
            let mut st = state().lock();
            if !dp.is_null() {
                st.current_dp = dp as usize;
            }
            let zh = active_ui_lang().is_zh();
            if is_pending {
                st.mods.status_note = if zh {
                    format!("“{name}” 已处于待卸载状态，下次启动将自动删除。")
                } else {
                    format!("\"{name}\" is already scheduled for uninstall on next launch.")
                };
            } else {
                st.mods.confirm_uninstall_id = Some(sel_id.clone());
                st.mods.status_note = if zh {
                    format!(
                        "二次确认：再次按 Enter/A 确认卸载 “{name}”；按 X 或选择其他项取消。"
                    )
                } else {
                    format!(
                        "Confirm uninstall: press Enter/A again to uninstall \"{name}\", or press X / select another item to cancel."
                    )
                };
            }
            st.mods.text_phase ^= 1;
        }
        pc_log!("[MOD_UI] uninstall_arm_confirm id={sel_id} (in-place)");
        unsafe { refresh_mod_items_in_place_on_ui_thread(base) };
        return;
    }

    let rep = match item_id {
        0 => {
            if sel_status_opt
                .as_ref()
                .is_some_and(|s| s.0 == ModUiStatus::PendingDelete)
            {
                cancel_pending_delete_for_ui(&sel_id)
            } else {
                enable_or_load_mod_for_ui(&sel_id)
            }
        }
        1 => {
            if sel_status_opt
                .as_ref()
                .is_some_and(|s| s.0 == ModUiStatus::Quarantined)
            {
                unquarantine_mod_for_ui(&sel_id, false)
            } else {
                disable_mod_for_ui(&sel_id)
            }
        }
        2 => uninstall_mod_for_ui(&sel_id),
        _ => return,
    };
    let snap = snapshot_for_ui();
    {
        let mut st = state().lock();
        if !dp.is_null() {
            st.current_dp = dp as usize;
        }
        st.mods.snapshot = snap;
        st.mods.sync_selection();
        st.mods.confirm_uninstall_id = None;
        st.mods.status_note = rep.message_zh.clone();
        st.mods.text_phase ^= 1;
    }
    pc_log!(
        "[MOD_UI] mod_action act={item_id} id={sel_id} ok={} list_changed={} needs_restart={} msg={}",
        rep.ok,
        rep.list_changed,
        rep.needs_restart,
        rep.message_zh
    );
    if rep.list_changed && !dp.is_null() {
        unsafe {
            gta6_pc_settings_dp_populate_cat(dp);
            call_dp_on_focused(base, dp);
        }
    } else {
        unsafe { refresh_mod_items_in_place_on_ui_thread(base) };
    }
}

/// Hook for `OnRadioTogglePressed (0x023accd0)` (sole caller `0x02350cd9`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_on_radio_pressed(dp: *mut u8) {
    let base = exe_base();
    if base == 0 || dp.is_null() {
        return;
    }
    if is_rebind_capturing() {
        return;
    }
    let focused_idx = unsafe { *(dp.add(0x1b70) as *const i32) };
    let mut group_type: u32 = 0;
    let mut item_id: u32 = u32::MAX;
    type FnApplyRadio = unsafe extern "C" fn(*mut u8, i32, *mut u32, *mut u32);
    let apply_radio: FnApplyRadio =
        unsafe { std::mem::transmute(base + RVA_RADIO_APPLY_TO_GROUP) };
    unsafe { apply_radio(dp.add(0x1008), focused_idx, &mut group_type, &mut item_id) };

    match group_type {
        RADIO_GRP_XBOX_SCHEME => {
            type FnPreview = unsafe extern "C" fn(*mut u8, u32);
            let set_preview: FnPreview =
                unsafe { std::mem::transmute(base + RVA_CTRL_PREVIEW_SET_SCHEME) };
            unsafe { set_preview(dp.add(0x1550), item_id) };
        }
        RADIO_GRP_INPUT_DEVICE => {
            let new_dev = if item_id == 1 { 1u8 } else { 0u8 };
            let changed = {
                let mut st = state().lock();
                st.current_dp = dp as usize;
                st.cancel_capture_inner("");
                let prev = st.selected_device;
                st.selected_device = new_dev;
                SELECTED_DEVICE_FAST.store(new_dev, Ordering::Release);
                st.status_note.clear();
                prev != new_dev
            };
            if changed {
                unsafe {
                    gta6_pc_settings_dp_populate_cat(dp);
                    call_dp_on_focused(base, dp);
                }
            }
        }
        RADIO_GRP_ICON_MODE => {
            let mode = match item_id {
                1 => PromptIconMode::Pc,
                2 => PromptIconMode::Xbox,
                _ => PromptIconMode::Auto,
            };
            {
                let mut st = state().lock();
                st.staged.prompt_mode = mode;
                st.text_phase ^= 1;
            }
            unsafe { refresh_kbm_items_in_place_on_ui_thread(base) };
        }
        RADIO_GRP_KEYBIND => unsafe { start_keybind_capture(base, dp, item_id) },
        RADIO_GRP_ACTION => unsafe { dispatch_kbm_action(base, dp, item_id) },
        RADIO_GRP_MOD_QUICK => unsafe { dispatch_mod_quick(base, dp, item_id) },
        RADIO_GRP_MOD_ITEM => {
            let selected_info = {
                let mut st = state().lock();
                st.current_dp = dp as usize;
                let picked = st
                    .mods
                    .item_rows
                    .iter()
                    .find(|m| m.row_idx == item_id)
                    .map(|m| m.mod_id.clone());
                if let Some(id) = picked {
                    let display_name = st
                        .mods
                        .snapshot
                        .items
                        .iter()
                        .find(|it| it.id == id)
                        .map(|it| it.name.clone())
                        .unwrap_or_else(|| id.clone());
                    st.mods.selected_mod_id = Some(id.clone());
                    st.mods.confirm_uninstall_id = None;
                    st.mods.status_note = if active_ui_lang().is_zh() {
                        format!("已选中 “{display_name}”，可在下方执行装载/开启/关闭/卸载。")
                    } else {
                        format!("Selected \"{display_name}\". Manage Enable / Disable / Uninstall below.")
                    };
                    st.mods.text_phase ^= 1;
                    Some(id)
                } else {
                    None
                }
            };
            if let Some(id) = selected_info {
                pc_log!("[MOD_UI] select_mod id={id} row={item_id} (in-place, no scroll reset)");
                unsafe { refresh_mod_items_in_place_on_ui_thread(base) };
            }
        }
        RADIO_GRP_MOD_ACTION => unsafe { dispatch_mod_action(base, dp, item_id) },
        RADIO_GRP_MOD_EMPTY => unsafe { dispatch_mod_quick(base, dp, 2) },
        crate::pc_gfx_settings_ui::RADIO_GRP_GFX_SUBPAGE
        | crate::pc_gfx_settings_ui::RADIO_GRP_GFX_ACTION => {
            let _ = unsafe {
                crate::pc_gfx_settings_ui::on_radio_pressed(base, dp, group_type, item_id)
            };
        }
        _ => {}
    }
}

/// Hook for `RestoreDefaultSingleOption (0x023a70b0)` (2 call sites).
/// Resets a single KBM slider, toggle, prompt icon mode, or keybinding to its default.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_restore_single(dp: *mut u8) {
    let base = exe_base();
    if base == 0 || dp.is_null() {
        return;
    }
    let cur_cat = unsafe { *(dp.add(0x1234) as *const u32) };
    if cur_cat == crate::pc_gfx_settings_ui::CAT_DISPLAY_SETTING
        || cur_cat == crate::pc_gfx_settings_ui::CAT_GRAPHICS_SETTING
    {
        if unsafe { crate::pc_gfx_settings_ui::try_restore_single(base, dp) } {
            return;
        }
    }
    if cur_cat == CAT_MODS_SETTING {
        // On Mod Management tab, `X` (Single-Option Reset) cancels armed uninstall confirmation
        // OR quick-toggles the focused Mod row IN-PLACE without resetting scroll position.
        let cancelled = {
            let mut st = state().lock();
            st.current_dp = dp as usize;
            if st.mods.confirm_uninstall_id.take().is_some() {
                st.mods.status_note = tr("已取消卸载确认。", "Uninstall confirmation cancelled.").to_owned();
                st.mods.text_phase ^= 1;
                true
            } else {
                false
            }
        };
        if cancelled {
            pc_log!("[MOD_UI] uninstall_confirm_cancelled via X");
            unsafe { refresh_mod_items_in_place_on_ui_thread(base) };
            return;
        }
        let focused_idx = unsafe { *(dp.add(0x1b70) as *const i32) };
        let mut out_item: *mut u8 = std::ptr::null_mut();
        let mut out_group: *mut u8 = std::ptr::null_mut();
        let mut out_sub: i32 = -1;
        type FnFind = unsafe extern "C" fn(*mut u8, i32, *mut *mut u8, *mut *mut u8, *mut i32) -> u8;
        let find: FnFind = unsafe { std::mem::transmute(base + RVA_ITEM_SRC_FIND_BY_INDEX) };
        let found = unsafe {
            find(
                dp.add(0x1008),
                focused_idx,
                &mut out_item,
                &mut out_group,
                &mut out_sub,
            )
        };
        if found != 0 && !out_item.is_null() {
            let ptr_u = out_item as usize;
            let target = {
                let st = state().lock();
                st.mods.item_rows.iter().find(|m| m.item_ptr == ptr_u).and_then(|m| {
                    let status = st
                        .mods
                        .snapshot
                        .items
                        .iter()
                        .find(|it| it.id == m.mod_id)
                        .map(|it| it.status)?;
                    Some((m.mod_id.clone(), status))
                })
            };
            if let Some((mod_id, status)) = target {
                let rep = match status {
                    ModUiStatus::LoadedActive | ModUiStatus::EnabledPendingRestart => {
                        disable_mod_for_ui(&mod_id)
                    }
                    ModUiStatus::PendingDelete => cancel_pending_delete_for_ui(&mod_id),
                    _ => enable_or_load_mod_for_ui(&mod_id),
                };
                let snap = snapshot_for_ui();
                {
                    let mut st = state().lock();
                    st.mods.snapshot = snap;
                    st.mods.selected_mod_id = Some(mod_id.clone());
                    st.mods.sync_selection();
                    st.mods.status_note = rep.message_zh.clone();
                    st.mods.text_phase ^= 1;
                }
                pc_log!(
                    "[MOD_UI] quick_toggle_x id={mod_id} ok={} msg={}",
                    rep.ok,
                    rep.message_zh
                );
                unsafe { refresh_mod_items_in_place_on_ui_thread(base) };
                return;
            }
        }
        return;
    }
    if cur_cat == CAT_CONTROLS_SETTING && SELECTED_DEVICE_FAST.load(Ordering::Acquire) == 1 {
        let focused_idx = unsafe { *(dp.add(0x1b70) as *const i32) };
        let mut out_item: *mut u8 = std::ptr::null_mut();
        let mut out_group: *mut u8 = std::ptr::null_mut();
        let mut out_sub: i32 = -1;
        type FnFind = unsafe extern "C" fn(*mut u8, i32, *mut *mut u8, *mut *mut u8, *mut i32) -> u8;
        let find: FnFind = unsafe { std::mem::transmute(base + RVA_ITEM_SRC_FIND_BY_INDEX) };
        let found = unsafe {
            find(
                dp.add(0x1008),
                focused_idx,
                &mut out_item,
                &mut out_group,
                &mut out_sub,
            )
        };
        if found != 0 && !out_item.is_null() {
            let handled = {
                let mut st = state().lock();
                st.current_dp = dp as usize;
                st.cancel_capture_inner("");
                let lang = active_ui_lang();
                let ptr_u = out_item as usize;
                if let Some(i) = st.slider_ptrs.iter().position(|&p| p == ptr_u) {
                    match i {
                        0 => {
                            st.staged.sens_walk = DEFAULT_SENS_WALK;
                            st.status_note = tr_lang(
                                lang,
                                "已恢复“步行鼠标灵敏度”为默认值。",
                                "Restored \"On-Foot Mouse Sensitivity\" to default.",
                            )
                            .into();
                        }
                        1 => {
                            st.staged.sens_aim = DEFAULT_SENS_AIM;
                            st.status_note = tr_lang(
                                lang,
                                "已恢复“瞄准鼠标灵敏度”为默认值。",
                                "Restored \"Aim Mouse Sensitivity\" to default.",
                            )
                            .into();
                        }
                        _ => {
                            st.staged.sens_drive = DEFAULT_SENS_DRIVE;
                            st.status_note = tr_lang(
                                lang,
                                "已恢复“驾驶鼠标灵敏度”为默认值。",
                                "Restored \"Driving Mouse Sensitivity\" to default.",
                            )
                            .into();
                        }
                    }
                    st.text_phase ^= 1;
                    pc_log!("[KBM_SET] restore_single slider={i}");
                    true
                } else if st.toggle_ptrs[0] == ptr_u {
                    st.staged.invert_y = false;
                    st.status_note = tr_lang(
                        lang,
                        "已恢复“反转鼠标 Y 轴”为默认（关闭）。",
                        "Restored \"Invert Mouse Y-Axis\" to default (Off).",
                    )
                    .into();
                    st.text_phase ^= 1;
                    pc_log!("[KBM_SET] restore_single invert_y");
                    true
                } else if st.toggle_ptrs[1] == ptr_u {
                    st.staged.keybind_hud_enabled = true;
                    st.status_note = tr_lang(
                        lang,
                        "已恢复“屏幕按键提示 HUD”为默认（开启）。",
                        "Restored \"On-Screen Keybind HUD\" to default (On).",
                    )
                    .into();
                    st.text_phase ^= 1;
                    pc_log!("[KBM_SET] restore_single keybind_hud_enabled");
                    true
                } else if st.icon_stepper_ptr == ptr_u {
                    st.staged.prompt_mode = PromptIconMode::Auto;
                    st.status_note = tr_lang(
                        lang,
                        "已恢复“按键提示图标”为默认（自动切换）。",
                        "Restored \"Prompt Icon Style\" to default (Auto).",
                    )
                    .into();
                    st.text_phase ^= 1;
                    pc_log!("[KBM_SET] restore_single prompt_mode");
                    true
                } else if let Some(meta) = st.key_rows.iter().find(|m| m.item_ptr == ptr_u).cloned()
                {
                    let _ = st.staged.reset_single_action(meta.action_id);
                    let lbl = action_label(lang, meta.action_id, meta.en_label);
                    st.status_note = if lang.is_zh() {
                        format!("已将“{lbl}”恢复为默认按键。")
                    } else {
                        format!("Restored \"{lbl}\" to default key binding.")
                    };
                    st.text_phase ^= 1;
                    pc_log!("[KBM_SET] restore_single action_id={}", meta.action_id);
                    true
                } else {
                    false
                }
            };
            if handled {
                unsafe { refresh_kbm_items_in_place_on_ui_thread(base) };
                return;
            }
        }
    }

    type FnOrig = unsafe extern "C" fn(*mut u8);
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_RESTORE_SINGLE_ORIG) };
    unsafe { orig(dp) };
}

/// Hook for `RestoreAllDefaults (0x023a6f10)` (1 call site).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_restore_all(dp: *mut u8) {
    let base = exe_base();
    if base == 0 {
        return;
    }
    type FnOrig = unsafe extern "C" fn(*mut u8);
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_RESTORE_ALL_ORIG) };
    unsafe { orig(dp) };

    let cur_cat = if !dp.is_null() {
        unsafe { *(dp.add(0x1234) as *const u32) }
    } else {
        0
    };
    if cur_cat == crate::pc_gfx_settings_ui::CAT_DISPLAY_SETTING
        || cur_cat == crate::pc_gfx_settings_ui::CAT_GRAPHICS_SETTING
    {
        unsafe { crate::pc_gfx_settings_ui::on_restore_all(base, dp) };
        return;
    }
    if cur_cat == CAT_CONTROLS_SETTING && SELECTED_DEVICE_FAST.load(Ordering::Acquire) == 1 {
        {
            let mut st = state().lock();
            st.current_dp = dp as usize;
            st.cancel_capture_inner("");
            st.staged.reset_all();
            st.status_note = tr(
                "已将全部键鼠设置恢复为默认配置。",
                "Restored all KBM settings to defaults.",
            )
            .to_string();
            st.text_phase ^= 1;
        }
        pc_log!("[KBM_SET] restore_all_defaults (Controls/KBM)");
        unsafe { refresh_kbm_items_in_place_on_ui_thread(base) };
    }
}

/// Hook for `DP_HasUnapplied (0x0239abd0)` (2 call sites).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_has_unapplied_dp(dp: *mut u8) -> u8 {
    let base = exe_base();
    if base == 0 {
        return 0;
    }
    type FnOrig = unsafe extern "C" fn(*mut u8) -> u8;
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_HAS_UNAPPLIED_DP_ORIG) };
    let r = unsafe { orig(dp) };
    if r != 0 {
        return 1;
    }
    u8::from(state().lock().has_unapplied() || crate::pc_gfx_settings_ui::has_unapplied())
}

/// Hook for `GeneralHasUnapplied (0x022476b0)` (1 call site `0x027d9434`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_has_unapplied_gen(a: *mut u8, b: *mut u8) -> u8 {
    let base = exe_base();
    if base == 0 {
        return 0;
    }
    type FnOrig = unsafe extern "C" fn(*mut u8, *mut u8) -> u8;
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_HAS_UNAPPLIED_GEN_ORIG) };
    let r = unsafe { orig(a, b) };
    if r != 0 {
        return 1;
    }
    u8::from(state().lock().has_unapplied() || crate::pc_gfx_settings_ui::has_unapplied())
}

/// Hook for `ApplyControlScheme (0x023a5ed0)` (1 call site `0x0131d0ff`, command `0xabb7d37d`).
/// Invoked when the player confirms **"是"** on GTA VI's native `更改控制方案?` dialog.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_apply(dp: *mut u8) {
    let base = exe_base();
    if base == 0 {
        return;
    }
    type FnOrig = unsafe extern "C" fn(*mut u8);
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_APPLY_SETTINGS_ORIG) };
    unsafe { orig(dp) };

    {
        let mut st = state().lock();
        if st.has_unapplied() {
            commit_staged_and_save(&mut st, "native_apply_ctrl_scheme");
        }
    }
    crate::pc_gfx_settings_ui::on_commit_general_or_apply("native_apply_settings");
}

/// Hook for `RevertControlScheme (0x023a71c0)` (1 call site `0x0131d0d5`, command `0x7ae93cbf`).
/// Invoked when the player declines (**"否"**) on GTA VI's native `更改控制方案?` dialog:
/// discards staged KBM edits back to the pre-edit snapshot and refreshes visible KBM items.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_apply_ctrl_scheme(dp: *mut u8) {
    let base = exe_base();
    if base == 0 {
        return;
    }
    let discarded = {
        let mut st = state().lock();
        st.cancel_capture_inner("");
        if st.has_unapplied() {
            st.staged = st.snapshot.clone();
            st.status_note = tr(
                "已放弃未保存的键鼠修改。",
                "Discarded unsaved KBM changes.",
            )
            .to_string();
            st.text_phase ^= 1;
            pc_log!("[KBM_SET] revert_ctrl_scheme (discarded staged changes)");
            true
        } else {
            false
        }
    };
    crate::pc_gfx_settings_ui::on_discard_unapplied(base);
    type FnOrig = unsafe extern "C" fn(*mut u8);
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_APPLY_CTRL_SCHEME_ORIG) };
    unsafe { orig(dp) };

    if discarded && SELECTED_DEVICE_FAST.load(Ordering::Acquire) == 1 {
        unsafe { refresh_kbm_items_in_place_on_ui_thread(base) };
    }
}

/// Hook for `ApplyDisplaySetting (0x023a7250)` (1 call site `0x0131d149`, command `0xd207280a`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_restore_prev(dp: *mut u8) {
    let base = exe_base();
    if base == 0 {
        return;
    }
    type FnOrig = unsafe extern "C" fn(*mut u8);
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_RESTORE_PREV_ORIG) };
    unsafe { orig(dp) };
    crate::pc_gfx_settings_ui::on_commit_general_or_apply("native_apply_display_setting");
}

/// Hook for `RestorePreviousSettings (0x023a7180)` (1 call site `0x0131d0c4`, command `0x0283fdd4`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_restore_prev2(dp: *mut u8) {
    let base = exe_base();
    if base == 0 {
        return;
    }
    let discarded = {
        let mut st = state().lock();
        st.cancel_capture_inner("");
        if st.has_unapplied() {
            st.staged = st.snapshot.clone();
            st.status_note = tr(
                "已放弃未保存的键鼠修改。",
                "Discarded unsaved KBM changes.",
            )
            .to_string();
            st.text_phase ^= 1;
            pc_log!("[KBM_SET] restore_previous_settings (discarded staged changes)");
            true
        } else {
            false
        }
    };
    crate::pc_gfx_settings_ui::on_discard_unapplied(base);
    type FnOrig = unsafe extern "C" fn(*mut u8);
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_RESTORE_PREV2_ORIG) };
    unsafe { orig(dp) };

    if discarded && SELECTED_DEVICE_FAST.load(Ordering::Acquire) == 1 {
        unsafe { refresh_kbm_items_in_place_on_ui_thread(base) };
    }
}

// ============================================================================
// Unit Tests (Native Staged Settings Session, Capture, Reset & Text Lookup)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pc_kbm::{KEY_SPACE, MOUSE_BTN_X1};

    #[test]
    fn test_sens_slider_roundtrip() {
        assert_eq!(sens_to_slider(DEFAULT_SENS_WALK), 7.0);
        assert_eq!(sens_to_slider(DEFAULT_SENS_AIM), 5.0);
        assert!((slider_to_sens(7.0) - 0.07).abs() < 1e-6);
        assert!((slider_to_sens(15.0) - 0.15).abs() < 1e-6);
        assert_eq!(sens_to_slider(0.001), 1.0);
        assert_eq!(sens_to_slider(2.5), 100.0);
    }

    #[test]
    fn test_staged_session_unapplied_apply_discard_and_single_reset() {
        let mut st = NativeSettingsState::new();
        st.session_open = true;
        st.snapshot = KbmConfig::defaults();
        st.staged = KbmConfig::defaults();
        assert!(!st.has_unapplied());

        // Edit sensitivity, invert Y, prompt mode, and rebind Jump -> B (swaps Focus 112 -> Space)
        st.staged.sens_walk = 0.18;
        st.staged.invert_y = true;
        st.staged.prompt_mode = PromptIconMode::Pc;
        let swapped = st.staged.rebind_action(49, false, InputCond::Key(b'B' as u16));
        assert_eq!(swapped, Some(112));
        assert!(st.has_unapplied());
        assert_eq!(st.staged.lookup_action_cond(49), Some(InputCond::Key(b'B' as u16)));
        assert_eq!(st.staged.lookup_action_cond(112), Some(InputCond::Key(KEY_SPACE)));

        // Single-action reset restores Jump to Space without losing sensitivity/invert_y
        assert!(st.staged.reset_single_action(49));
        assert_eq!(st.staged.lookup_action_cond(49), Some(InputCond::Key(KEY_SPACE)));
        assert!(st.staged.invert_y);
        assert!(st.has_unapplied());

        // Discard reverts staged back to snapshot
        st.staged = st.snapshot.clone();
        assert!(!st.has_unapplied());
        assert!(!st.staged.invert_y);
        assert!((st.staged.sens_walk - DEFAULT_SENS_WALK).abs() < 1e-6);
    }

    #[test]
    fn test_ctext_dynamic_hashes_and_capture_text() {
        let mut st = NativeSettingsState::new();
        st.session_open = true;
        st.staged = KbmConfig::defaults();
        st.key_rows.push(VisibleKeyRowMeta {
            row_idx: 0,
            action_id: 49,
            category: BindCategory::OnFoot,
            en_label: "Jump / Climb",
            item_ptr: 0,
        });

        // Static headers resolve cleanly
        assert_eq!(
            st.format_text_for_hash(H_GRP_INPUT_DEVICE).as_deref(),
            Some("输入设备")
        );
        assert_eq!(
            st.format_text_for_hash(H_DEV_KBM_NAME).as_deref(),
            Some("键盘鼠标")
        );

        // Left column shows clean action name ONLY (no `[SPACE]` clutter); right column renders vector keycap!
        let h_norm = st.bind_name_hash(0);
        let t_norm = st.format_text_for_hash_lang(h_norm, UiLang::ZhHans).unwrap();
        assert!(t_norm.contains("跳跃") && !t_norm.contains('['), "got {t_norm}");
        let k_norm = st.format_text_for_hash_lang(st.bind_key_hash(49), UiLang::ZhHans).unwrap();
        assert_eq!(k_norm, "~INPUT_PCKEY_162~", "expected SPACE keycap icon, got {k_norm}");
        assert_eq!(
            resolve_button_right_text_hash(st.bind_transition_hash(49)),
            st.bind_key_hash(49)
        );
        assert_eq!(resolve_button_right_text_hash(BTN_KBM_APPLY), H_EMPTY_STR);
        assert_eq!(
            crate::pc_kbm_icons::joaat_lower_bytes(b"pc_settings+button_right_text"),
            CONV_PC_BUTTON_RIGHT_TEXT
        );

        // Active capture row shows capture prompt on right column & alternates transition phase
        let tr_before = st.bind_transition_hash(49);
        st.capture.active = true;
        st.capture.action_id = 49;
        st.text_phase ^= 1;
        let tr_cap = st.bind_transition_hash(49);
        assert_ne!(tr_before, tr_cap);
        let h_cap = st.bind_name_hash(0);
        assert_ne!(h_norm, h_cap);
        let t_cap = st.format_text_for_hash_lang(st.bind_key_hash(49), UiLang::ZhHans).unwrap();
        assert!(t_cap.contains("请按任意键"), "got {t_cap}");
        let t_cap_en = st.format_text_for_hash_lang(st.bind_key_hash(49), UiLang::En).unwrap();
        assert!(t_cap_en.contains("Press any key") && t_cap_en.is_ascii(), "got {t_cap_en}");

        // Rebinding to mouse X1 updates right column to PC mouse side-button icon (`104`)
        st.capture.active = false;
        let _ = st.staged.rebind_action(49, false, InputCond::MouseBtn(MOUSE_BTN_X1));
        st.text_phase ^= 1;
        let t_x1 = st.format_text_for_hash_lang(st.bind_key_hash(49), UiLang::ZhHans).unwrap();
        assert_eq!(t_x1, "~INPUT_PCKEY_104~", "got {t_x1}");

        // Clearing via None shows 未绑定 (ZH) / Unbound (EN) on right column
        let _ = st.staged.rebind_action(49, false, InputCond::None);
        let t_none = st.format_text_for_hash_lang(st.bind_key_hash(49), UiLang::ZhHans).unwrap();
        assert_eq!(t_none, "未绑定", "got {t_none}");
        let t_none_en = st.format_text_for_hash_lang(st.bind_key_hash(49), UiLang::En).unwrap();
        assert_eq!(t_none_en, "Unbound", "got {t_none_en}");

        // CString pointer resolution returns valid NUL-terminated UTF-8 in both languages
        let p_zh = crate::pc_i18n::with_test_lang(UiLang::ZhHans, || {
            st.resolve_cstr_ptr(H_GRP_MOUSE)
        });
        assert!(!p_zh.is_null());
        let s_zh = unsafe { std::ffi::CStr::from_ptr(p_zh) }.to_str().unwrap();
        assert!(s_zh.contains("鼠标"));
        let p_en = crate::pc_i18n::with_test_lang(UiLang::En, || {
            st.resolve_cstr_ptr(H_GRP_MOUSE)
        });
        assert!(!p_en.is_null() && p_en != p_zh);
        let s_en = unsafe { std::ffi::CStr::from_ptr(p_en) }.to_str().unwrap();
        assert_eq!(s_en, "Mouse & Prompts");
    }

    #[test]
    fn test_struct_offsets_match_rage_reflection() {
        use std::mem::offset_of;
        assert_eq!(offset_of!(NativeRadioItem, dispatch_tbl), 0x00);
        assert_eq!(offset_of!(NativeRadioItem, info_panel_tbl), 0x08);
        assert_eq!(offset_of!(NativeRadioItem, data_obj_tbl), 0x10);
        assert_eq!(offset_of!(NativeRadioItem, name_hash), 0x1c);
        assert_eq!(offset_of!(NativeRadioItem, desc_hash), 0x20);
        assert_eq!(offset_of!(NativeRadioItem, custom_info_box), 0x24);
        assert_eq!(offset_of!(NativeRadioItem, template_hash), 0x34);
        assert_eq!(offset_of!(NativeRadioItem, vis_state), 0x38);
        assert_eq!(offset_of!(NativeRadioItem, enabled), 0x39);
        assert_eq!(offset_of!(NativeRadioItem, can_restore_default), 0x3a);
        assert_eq!(offset_of!(NativeRadioItem, group_type), 0x48);
        assert_eq!(offset_of!(NativeRadioItem, item_id), 0x4c);
        assert_eq!(offset_of!(NativeRadioItem, value), 0x50);

        assert_eq!(offset_of!(NativeFloatSliderItem, converter), 0x58);
        assert_eq!(offset_of!(NativeFloatSliderItem, obs_tbl), 0x60);
        assert_eq!(offset_of!(NativeFloatSliderItem, value), 0x68);
        assert_eq!(offset_of!(NativeFloatSliderItem, minimum), 0x6c);
        assert_eq!(offset_of!(NativeFloatSliderItem, maximum), 0x70);
        assert_eq!(offset_of!(NativeFloatSliderItem, step), 0x74);
        assert_eq!(offset_of!(NativeFloatSliderItem, index), 0x78);
        assert_eq!(offset_of!(NativeFloatSliderItem, range_size), 0x7c);

        assert_eq!(offset_of!(NativeToggleItem, converter), 0x58);
        assert_eq!(offset_of!(NativeToggleItem, obs_tbl), 0x60);
        assert_eq!(offset_of!(NativeToggleItem, value), 0x68);
        assert_eq!(offset_of!(NativeToggleItem, minimum), 0x69);
        assert_eq!(offset_of!(NativeToggleItem, maximum), 0x6a);
        assert_eq!(offset_of!(NativeToggleItem, step), 0x6b);
        assert_eq!(offset_of!(NativeToggleItem, index), 0x6c);
        assert_eq!(offset_of!(NativeToggleItem, range_size), 0x6d);

        assert_eq!(offset_of!(NativeIntStepperItem, converter), 0x58);
        assert_eq!(offset_of!(NativeIntStepperItem, obs_tbl), 0x60);
        assert_eq!(offset_of!(NativeIntStepperItem, value), 0x68);
        assert_eq!(offset_of!(NativeIntStepperItem, minimum), 0x6c);
        assert_eq!(offset_of!(NativeIntStepperItem, maximum), 0x70);
        assert_eq!(offset_of!(NativeIntStepperItem, step), 0x74);
        assert_eq!(offset_of!(NativeIntStepperItem, index), 0x78);
        assert_eq!(offset_of!(NativeIntStepperItem, range_size), 0x7c);
        assert_eq!(offset_of!(NativeIntStepperItem, magic), 0x80);

        assert_eq!(offset_of!(NativeButtonItem, dispatch_tbl), 0x00);
        assert_eq!(offset_of!(NativeButtonItem, name_hash), 0x1c);
        assert_eq!(offset_of!(NativeButtonItem, desc_hash), 0x20);
        assert_eq!(offset_of!(NativeButtonItem, template_hash), 0x34);
        assert_eq!(offset_of!(NativeButtonItem, vis_state), 0x38);
        assert_eq!(offset_of!(NativeButtonItem, enabled), 0x39);
        assert_eq!(offset_of!(NativeButtonItem, transition), 0x48);
        assert_eq!(offset_of!(NativeButtonItem, magic), 0x50);
    }

    #[test]
    fn test_input_device_stepper_mapping_and_labels() {
        // Index 0 = 键盘鼠标 (selected_device = 1), Index 1 = 手柄 (selected_device = 0)
        assert_eq!(dev_to_stepper_idx(1), 0);
        assert_eq!(dev_to_stepper_idx(0), 1);
        assert_eq!(stepper_idx_to_dev(0), 1);
        assert_eq!(stepper_idx_to_dev(1), 0);

        // Verify ValueConverter resolution for Input Device & Prompt Icon Mode
        assert_eq!(resolve_kbm_converter_hash(CONV_KBM_INPUT_DEVICE, 0), H_DEV_KBM_NAME);
        assert_eq!(resolve_kbm_converter_hash(CONV_KBM_INPUT_DEVICE, 1), H_DEV_GAMEPAD_NAME);
        assert_eq!(resolve_kbm_converter_hash(CONV_KBM_PROMPT_MODE, 0), H_ICON_VAL_AUTO);
        assert_eq!(resolve_kbm_converter_hash(CONV_KBM_PROMPT_MODE, 1), H_ICON_VAL_PC);
        assert_eq!(resolve_kbm_converter_hash(CONV_KBM_PROMPT_MODE, 2), H_ICON_VAL_XBOX);
        assert_eq!(resolve_transition_hint_hash(BTN_KBM_KEYBIND_P0 | 49), Some(H_HINT_REBIND));
        assert_eq!(resolve_transition_hint_hash(BTN_KBM_KEYBIND_P1 | 49), Some(H_HINT_REBIND));
        assert_eq!(resolve_transition_hint_hash(BTN_KBM_APPLY), Some(H_HINT_APPLY));
        assert_eq!(resolve_transition_hint_hash(BTN_KBM_RESET), Some(H_HINT_RESET));
        assert_eq!(resolve_transition_hint_hash(0x1234_5678), None);

        let st = NativeSettingsState::new();
        for (h, expected_sub) in [
            (H_GRP_INPUT_DEVICE, "输入设备"),
            (H_DEV_KBM_NAME, "键盘鼠标"),
            (H_DEV_GAMEPAD_NAME, "手柄"),
            (H_DEV_KBM_DESC, "互斥切换"),
            (H_DEV_GAMEPAD_DESC, "互斥切换"),
            (H_ICON_STEPPER_NAME, "按键提示图标"),
            (H_ICON_VAL_AUTO, "自动切换"),
            (H_ICON_VAL_PC, "PC 键鼠"),
            (H_ICON_VAL_XBOX, "Xbox 手柄"),
            (H_HINT_REBIND, "修改按键"),
            (st.dyn_desc_hash(DYN_DESC_PROMPT_MODE), "自动切换"),
        ] {
            let s = st.format_text_for_hash_lang(h, UiLang::ZhHans).unwrap();
            assert!(s.contains(expected_sub), "hash {h:#x} got {s}");
            assert!(
                !s.contains('「') && !s.contains('」') && !s.contains('<') && !s.contains('>'),
                "forbidden glyph/html char in {h:#x}: {s}"
            );
        }
        // Exhaustive English Controls + Mods Scaleform pure-ASCII verification (zero tofu in efigs!)
        for h in [
            H_GRP_INPUT_DEVICE,
            H_GRP_MOUSE,
            H_GRP_ICONS,
            H_GRP_ACTIONS,
            H_DEV_GAMEPAD_NAME,
            H_DEV_GAMEPAD_DESC,
            H_DEV_KBM_NAME,
            H_DEV_KBM_DESC,
            H_DEV_STEPPER_KBM_NAME,
            H_DEV_STEPPER_GAMEPAD_NAME,
            H_SENS_WALK_NAME,
            H_SENS_AIM_NAME,
            H_SENS_DRIVE_NAME,
            H_INVERT_Y_NAME,
            H_KEYBIND_HUD_NAME,
            H_ICON_AUTO_NAME,
            H_ICON_PC_NAME,
            H_ICON_XBOX_NAME,
            H_ICON_STEPPER_NAME,
            H_ICON_VAL_AUTO,
            H_ICON_VAL_PC,
            H_ICON_VAL_XBOX,
            H_ACT_APPLY_NAME,
            H_ACT_RESET_NAME,
            H_HINT_REBIND,
            H_HINT_APPLY,
            H_HINT_RESET,
            H_HINT_SELECT,
            H_HINT_CONFIRM,
            H_GRP_CAT_BASE,
            H_GRP_CAT_BASE + 1,
            H_GRP_CAT_BASE + 2,
            H_GRP_CAT_BASE + 3,
            H_GRP_CAT_BASE + 4,
            st.dyn_desc_hash(DYN_DESC_SENS_WALK),
            st.dyn_desc_hash(DYN_DESC_SENS_AIM),
            st.dyn_desc_hash(DYN_DESC_SENS_DRIVE),
            st.dyn_desc_hash(DYN_DESC_INVERT_Y),
            st.dyn_desc_hash(DYN_DESC_KEYBIND_HUD),
            st.dyn_desc_hash(DYN_DESC_ICON_AUTO),
            st.dyn_desc_hash(DYN_DESC_ICON_PC),
            st.dyn_desc_hash(DYN_DESC_ICON_XBOX),
            st.dyn_desc_hash(DYN_DESC_PROMPT_MODE),
            st.dyn_desc_hash(DYN_DESC_ACT_APPLY),
            st.dyn_desc_hash(DYN_DESC_ACT_RESET),
        ] {
            let s = st.format_text_for_hash_lang(h, UiLang::En).unwrap();
            assert!(!s.is_empty(), "empty EN string for {h:#x}");
            assert!(
                s.chars().all(|c| c == '\n' || (c.is_ascii() && (c as u32) >= 0x20 && (c as u32) <= 0x7E))
                    && !s.contains('<')
                    && !s.contains('>')
                    && !s.contains('`'),
                "EN hash {h:#x} has non-efigs-ASCII char: {s:?}"
            );
        }
    }

    #[test]
    fn test_hotwire_help_text_override_kbm_and_gamepad() {
        let zh = "将 ~INPUTGROUP_LOCKPICK_LSTICK_ALL~ 和 ~INPUTGROUP_LOCKPICK_RSTICK_ALL~ 一起放到正确的位置填满半圆，以此来搭线启动载具。".as_bytes();
        let en = b"Hold ~INPUTGROUP_LOCKPICK_LSTICK_ALL~ and ~INPUTGROUP_LOCKPICK_RSTICK_ALL~ in the right position to hotwire the vehicle.";
        let single_lockpick =
            b"Rotate ~INPUTGROUP_LOCKPICK_SINGLE_STICK_ALL~ to unlock the door.";
        let hashed_zh =
            "将 ~INPUTGROUPHC_0xc5d72e5d~ 和 ~INPUTGROUPHC_0x4f6b0e92~ 搭线启动载具。".as_bytes();

        // KBM (PC icons active): ZH and EN dual-stick hotwire prompts map cleanly to Hold-R
        assert_eq!(
            resolve_hotwire_help_text_override(zh, true),
            Some(HOTWIRE_HELP_ZH_NUL)
        );
        assert_eq!(
            resolve_hotwire_help_text_override(en, true),
            Some(HOTWIRE_HELP_EN_NUL)
        );
        assert_eq!(
            resolve_hotwire_help_text_override(hashed_zh, true),
            Some(HOTWIRE_HELP_ZH_NUL)
        );
        // Xbox Gamepad mode: 100% untouched original text
        assert_eq!(resolve_hotwire_help_text_override(zh, false), None);
        assert_eq!(resolve_hotwire_help_text_override(en, false), None);
        // Non-hotwire single-stick lockpick & ordinary strings: 100% untouched
        assert_eq!(resolve_hotwire_help_text_override(single_lockpick, true), None);
        assert_eq!(
            resolve_hotwire_help_text_override(b"Plain UI string without tokens", true),
            None
        );

        // Vehicle Key Cloner (`0x5b3a34a6`, strictly vehicle): Hold-R in PC mode, untouched on Gamepad.
        let kc_zh = "使用~INPUTGROUP_LOCKPICK_SINGLE_STICK_ALL~找准位置并填充圆环，以复制钥匙并闯入车内。".as_bytes();
        let kc_tw = "使用 ~INPUTGROUP_LOCKPICK_SINGLE_STICK_ALL~ 對齊並填滿圓圈計量條，以複製車鑰匙晶片並強行進入車內。".as_bytes();
        let kc_en = b"Use ~INPUTGROUP_LOCKPICK_SINGLE_STICK_ALL~ to line up and fill the circle to clone the key and break into the car.";
        assert_eq!(
            resolve_veh_lockpick_help_text_override(HASH_TXT_KEY_CLONER_HELP, kc_zh, true, false),
            Some(KEY_CLONER_HELP_ZH_NUL)
        );
        assert_eq!(
            resolve_veh_lockpick_help_text_override(0, kc_tw, true, false),
            Some(KEY_CLONER_HELP_ZH_NUL)
        );
        assert_eq!(
            resolve_veh_lockpick_help_text_override(HASH_TXT_KEY_CLONER_HELP, kc_en, true, false),
            Some(KEY_CLONER_HELP_EN_NUL)
        );
        assert_eq!(
            resolve_veh_lockpick_help_text_override(HASH_TXT_KEY_CLONER_HELP, kc_zh, false, true),
            None
        );

        // Accessibility single-stick Hotwire (`0x70cfaa70`): Hold-R in PC mode; multi-paragraph tutorial untouched.
        let hw1_zh = "使用~INPUTGROUP_LOCKPICK_SINGLE_STICK_ALL~填满半圆，以此来搭线启动载具。".as_bytes();
        let hw1_tut = "如果闯入锁定的载具~BLIP_STYLE_VEH_STAT_KEY_OFF~，则需要搭线启动引擎。~n~~n~使用~INPUTGROUP_LOCKPICK_SINGLE_STICK_ALL~填充半圆并发动引擎。".as_bytes();
        assert_eq!(
            resolve_veh_lockpick_help_text_override(HASH_TXT_HOTWIRE_SINGLE_HELP, hw1_zh, true, false),
            Some(HOTWIRE_HELP_ZH_NUL)
        );
        assert_eq!(
            resolve_veh_lockpick_help_text_override(0, hw1_tut, true, false),
            None
        );

        // Single-stick lockpick help (`0x1cea3606`/`0x5356edc7`):
        // - Active Vehicle Break-In Lockpick (`veh_breakin_lockpick_active = true`) -> Hold-R!
        // - Non-vehicle world door/safe (`veh_breakin_lockpick_active = false`) -> 100% untouched!
        let lp_zh = "使用~INPUTGROUP_LOCKPICK_SINGLE_STICK_ALL~找到合适位置，快速填满圆圈并撬锁。".as_bytes();
        let lp_en = b"Use ~INPUTGROUP_LOCKPICK_SINGLE_STICK_ALL~ to find the right spot, quickly fill the circle and break the lock.";
        assert_eq!(
            resolve_veh_lockpick_help_text_override(HASH_TXT_LOCKPICK_SINGLE_HELP_1, lp_zh, true, false),
            None
        );
        assert_eq!(
            resolve_veh_lockpick_help_text_override(HASH_TXT_LOCKPICK_SINGLE_HELP_2, lp_en, true, false),
            None
        );
        assert_eq!(
            resolve_veh_lockpick_help_text_override(HASH_TXT_LOCKPICK_SINGLE_HELP_1, lp_zh, true, true),
            Some(VEH_LOCKPICK_HELP_ZH_NUL)
        );
        assert_eq!(
            resolve_veh_lockpick_help_text_override(HASH_TXT_LOCKPICK_SINGLE_HELP_2, lp_en, true, true),
            Some(VEH_LOCKPICK_HELP_EN_NUL)
        );
        assert_eq!(
            resolve_veh_lockpick_help_text_override(HASH_TXT_LOCKPICK_SINGLE_HELP_1, lp_zh, false, true),
            None
        );
    }

    #[test]
    fn test_mod_management_ctext_hashes_zero_missing_glyphs_and_confirm_flow() {
        let mut st = NativeSettingsState::new();
        st.mods.snapshot = ModManagerSnapshot {
            bypassed: false,
            bypass_reason: String::new(),
            mods_dir: r"D:\Snap\Mods".to_owned(),
            pending_restart_count: 1,
            unloaded_new_count: 1,
            items: vec![
                ModUiSnapshotItem {
                    id: "mod_hello".to_owned(),
                    name: "Snap 示例 Mod".to_owned(),
                    version: "1.0.0".to_owned(),
                    author: "Snap".to_owned(),
                    description: "示例说明".to_owned(),
                    license: "MIT".to_owned(),
                    load_stage: "post_init".to_owned(),
                    supports_hot_stop: true,
                    status: ModUiStatus::LoadedActive,
                    enabled: true,
                    loaded_in_session: true,
                    active_in_session: true,
                    mapped_in_session: true,
                    pending_delete: false,
                    quarantined: false,
                    crash_count: 0,
                    last_load_ms: 3,
                    last_error_code: String::new(),
                    last_error_msg: String::new(),
                    can_enable_or_load: false,
                    can_disable: true,
                    can_uninstall: true,
                    can_cancel_pending_delete: false,
                },
                ModUiSnapshotItem {
                    id: "mod_fault_test".to_owned(),
                    name: "SEH 故障测试".to_owned(),
                    version: "1.0.0".to_owned(),
                    author: "Snap".to_owned(),
                    description: "崩溃测试".to_owned(),
                    license: "MIT".to_owned(),
                    load_stage: "post_init".to_owned(),
                    supports_hot_stop: false,
                    status: ModUiStatus::Quarantined,
                    enabled: false,
                    loaded_in_session: false,
                    active_in_session: false,
                    mapped_in_session: true,
                    pending_delete: false,
                    quarantined: true,
                    crash_count: 2,
                    last_load_ms: 0,
                    last_error_code: "ERR_MOD_FAULTED_START".to_owned(),
                    last_error_msg: "SEH 0xc0000005 at 0x10".to_owned(),
                    can_enable_or_load: true,
                    can_disable: false,
                    can_uninstall: true,
                    can_cancel_pending_delete: false,
                },
            ],
        };
        st.mods.sync_selection();

        // Check static tab & headers in disjoint 0x7F20_xxxx namespace (both ZH and EN)
        assert_eq!(st.format_text_for_hash_lang(H_MODS_TAB_TITLE, UiLang::ZhHans).as_deref(), Some("Mod 管理"));
        assert_eq!(st.format_text_for_hash_lang(H_MODS_TAB_TITLE, UiLang::En).as_deref(), Some("Mods"));
        assert_eq!(st.format_text_for_hash_lang(H_PHONE_MOD_APP_LABEL, UiLang::ZhHans).as_deref(), Some("Mod"));
        assert_eq!(st.format_text_for_hash_lang(H_MOD_GRP_QUICK, UiLang::ZhHans).as_deref(), Some("快捷操作"));
        assert_eq!(st.format_text_for_hash_lang(H_MOD_GRP_LIST, UiLang::ZhHans).as_deref(), Some("已发现的 Mod"));
        assert_eq!(st.format_text_for_hash_lang(H_MOD_GRP_ACTIONS, UiLang::ZhHans).as_deref(), Some("当前选中项操作"));

        // Verify item formatting includes name, version, author, status, and ZERO missing glyphs 「」
        let row0 = st.format_text_for_hash_lang(st.mods.item_name_hash(0), UiLang::ZhHans).unwrap();
        assert!(row0.contains("Snap 示例 Mod") && row0.contains("1.0.0") && row0.contains("已装载/已开启"), "got {row0}");
        let row1 = st.format_text_for_hash_lang(st.mods.item_name_hash(1), UiLang::ZhHans).unwrap();
        assert!(row1.contains("SEH 故障测试") && row1.contains("已隔离"), "got {row1}");
        let desc1 = st.format_text_for_hash_lang(st.mods.item_desc_hash(1), UiLang::ZhHans).unwrap();
        assert!(desc1.contains("ERR_MOD_FAULTED_START") && desc1.contains("0xc0000005"), "got {desc1}");

        // Verify dual-phase alternation + 2-step uninstall confirmation text
        let uninst_before = st.format_text_for_hash_lang(st.mods.act_name_hash(2), UiLang::ZhHans).unwrap();
        assert!(uninst_before.contains("卸载此 Mod"), "got {uninst_before}");
        st.mods.confirm_uninstall_id = Some("mod_hello".to_owned());
        st.mods.text_phase ^= 1;
        let uninst_armed = st.format_text_for_hash_lang(st.mods.act_name_hash(2), UiLang::ZhHans).unwrap();
        assert!(uninst_armed.contains("再次按 Enter/A 确认卸载"), "got {uninst_armed}");
        let uninst_armed_en = st.format_text_for_hash_lang(st.mods.act_name_hash(2), UiLang::En).unwrap();
        assert!(uninst_armed_en.contains("Press Enter/A Again to Uninstall"), "got {uninst_armed_en}");

        // Verify all generated Mod Management strings in English (with ASCII mod metadata) have ZERO CJK!
        st.mods.snapshot.items[0].name = "Sample Mod".to_owned();
        st.mods.snapshot.items[0].description = "Sample description".to_owned();
        st.mods.snapshot.items[1].name = "Fault Test".to_owned();
        st.mods.snapshot.items[1].description = "Crash test".to_owned();
        for h in [
            H_MODS_TAB_TITLE,
            H_PHONE_MOD_APP_LABEL,
            H_MOD_GRP_QUICK,
            H_MOD_GRP_LIST,
            H_MOD_GRP_ACTIONS,
            H_MOD_QUICK_REFRESH_NAME,
            H_MOD_QUICK_LOAD_NEW_NAME,
            H_MOD_EMPTY_NAME,
            st.mods.quick_desc_hash(0),
            st.mods.quick_desc_hash(1),
            st.mods.quick_desc_hash(2),
            st.mods.item_name_hash(0),
            st.mods.item_name_hash(1),
            st.mods.item_desc_hash(0),
            st.mods.item_desc_hash(1),
            st.mods.act_name_hash(0),
            st.mods.act_name_hash(1),
            st.mods.act_name_hash(2),
            st.mods.act_desc_hash(0),
            st.mods.act_desc_hash(1),
            st.mods.act_desc_hash(2),
        ] {
            let s = st.format_text_for_hash_lang(h, UiLang::En).unwrap();
            assert!(
                s.chars().all(|c| c == '\n' || (c.is_ascii() && (c as u32) >= 0x20 && (c as u32) <= 0x7E))
                    && !s.contains('<')
                    && !s.contains('>'),
                "EN mod hash {h:#x} has non-ASCII/HTML char: {s:?}"
            );
        }

        // Verify all generated strings contain ZERO forbidden missing CJK glyphs 「」
        let check_hashes = [
            H_MODS_TAB_TITLE,
            H_PHONE_MOD_APP_LABEL,
            H_MOD_GRP_QUICK,
            H_MOD_GRP_LIST,
            H_MOD_GRP_ACTIONS,
            H_MOD_QUICK_REFRESH_NAME,
            H_MOD_QUICK_LOAD_NEW_NAME,
            H_MOD_EMPTY_NAME,
            st.mods.quick_desc_hash(0),
            st.mods.quick_desc_hash(1),
            st.mods.quick_desc_hash(2),
            st.mods.item_name_hash(0),
            st.mods.item_name_hash(1),
            st.mods.item_desc_hash(0),
            st.mods.item_desc_hash(1),
            st.mods.act_name_hash(0),
            st.mods.act_name_hash(1),
            st.mods.act_name_hash(2),
            st.mods.act_desc_hash(0),
            st.mods.act_desc_hash(1),
            st.mods.act_desc_hash(2),
        ];
        for h in check_hashes {
            let s = st.format_text_for_hash(h).unwrap();
            assert!(!s.contains('「') && !s.contains('」'), "forbidden glyph in {h:#x}: {s}");
        }
    }

    #[test]
    fn test_settings_ui_namespaces_and_radio_groups_strictly_disjoint() {
        // 1. Every RadioGroup ID across Controls/KBM, Mod Management, and Display/Graphics MUST be unique!
        //    (Prevents regressions like 0.0.18 where RADIO_GRP_MOD_QUICK/ITEM=10/11 collided with GFX=10/11.)
        let all_radio_groups: [(&str, u32); 11] = [
            ("RADIO_GRP_XBOX_SCHEME", RADIO_GRP_XBOX_SCHEME),
            ("RADIO_GRP_INPUT_DEVICE", RADIO_GRP_INPUT_DEVICE),
            ("RADIO_GRP_KEYBIND", RADIO_GRP_KEYBIND),
            ("RADIO_GRP_ACTION", RADIO_GRP_ACTION),
            ("RADIO_GRP_ICON_MODE", RADIO_GRP_ICON_MODE),
            ("RADIO_GRP_MOD_QUICK", RADIO_GRP_MOD_QUICK),
            ("RADIO_GRP_MOD_ITEM", RADIO_GRP_MOD_ITEM),
            ("RADIO_GRP_MOD_ACTION", RADIO_GRP_MOD_ACTION),
            ("RADIO_GRP_MOD_EMPTY", RADIO_GRP_MOD_EMPTY),
            (
                "RADIO_GRP_GFX_SUBPAGE",
                crate::pc_gfx_settings_ui::RADIO_GRP_GFX_SUBPAGE,
            ),
            (
                "RADIO_GRP_GFX_ACTION",
                crate::pc_gfx_settings_ui::RADIO_GRP_GFX_ACTION,
            ),
        ];
        for i in 0..all_radio_groups.len() {
            for j in (i + 1)..all_radio_groups.len() {
                assert_ne!(
                    all_radio_groups[i].1, all_radio_groups[j].1,
                    "RADIO_GRP collision between {} ({}) and {} ({})",
                    all_radio_groups[i].0,
                    all_radio_groups[i].1,
                    all_radio_groups[j].0,
                    all_radio_groups[j].1
                );
            }
        }

        // 2. Category hashes across Controls, Display, Graphics, and Mods MUST be unique.
        let all_cats = [
            CAT_CONTROLS_SETTING,
            CAT_MODS_SETTING,
            crate::pc_gfx_settings_ui::CAT_DISPLAY_SETTING,
            crate::pc_gfx_settings_ui::CAT_GRAPHICS_SETTING,
        ];
        for i in 0..all_cats.len() {
            for j in (i + 1)..all_cats.len() {
                assert_ne!(all_cats[i], all_cats[j]);
            }
        }

        // 3. CText hash namespaces across KBM, GFX, and MOD MUST be strictly non-overlapping.
        assert!(HASH_NS_MAX < crate::pc_gfx_settings_ui::GFX_HASH_NS_MIN);
        assert!(crate::pc_gfx_settings_ui::GFX_HASH_NS_MAX < MOD_HASH_NS_MIN);
    }
}
