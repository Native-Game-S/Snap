//! Native GTA VI Settings Menu integration for PC Keyboard & Mouse controls.
//!
//! Architecture (zero self-drawn overlay UI, zero runtime translation/emulation):
//! - Hooks GTA VI's native `SettingsMenuDataProvider` (shared by both Title/Main Menu Settings
//!   and Pause Menu Settings) at build time via `tools/pe_relinker` direct call-site patches.
//! - Under native `Settings -> Controls` (`ControlsSetting = 0x1b243adf`), prepends a native
//!   **Input Device** (`输入设备`) `RadioToggle` group (`手柄` vs `键盘鼠标`):
//!   - Selecting **Gamepad (`手柄`)** preserves 100% of the original Xbox controller presets and
//!     native controller diagram (`ControlConfigVisible = true`).
//!   - Selecting **Keyboard & Mouse (`键盘鼠标`)** hides the Xbox diagram, enables the native
//!     right-hand `InfoPanel` (`InfoPanelVisible = true`), and populates native GTA VI list items:
//!       * Native `FloatSlider`s for Walk / Aim / Drive mouse sensitivity
//!       * Native `Toggle` for Invert Mouse Y (`Converter = 0x471b54f1`)
//!       * Native `RadioToggle`s for Prompt Icon Style (`Auto` / `PC` / `Xbox`)
//!       * Grouped native keybinding rows (On-Foot / Combat / Vehicle / Aircraft & Boat / UI & Map)
//!         with live key/mouse-button/wheel capture, conflict auto-swap, ESC cancel, DEL clear,
//!         and native Single-Option Reset (`X` / `RESET_SETTING_SINGLE`)
//!       * Explicit native Apply & Save / Restore Defaults rows, plus full integration with GTA VI's
//!         native Unapplied Changes confirmation dialog (`StateHasUnappliedSettings` /
//!         `ApplySettings` / `RestorePreviousSettings` / `RestoreAllDefaults`).
//! - Dynamic UTF-8 labels and InfoPanel descriptions are resolved cleanly via `CText::Get`
//!   (`0x00b85cf0`) for a disjoint hash range (`0x7F00_0001..=0x7F0F_FFFF`), requiring zero
//!   modifications to `data.rpf` text tables.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::{CString, c_char};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;

use crate::pc_kbm::{InputCond, KEY_DELETE, KEY_ESCAPE, kbm_diag_enabled, query_qpc, qpc_freq_hz};
use crate::pc_kbm_config::{
    BindCategory, DEFAULT_SENS_AIM, DEFAULT_SENS_DRIVE, DEFAULT_SENS_WALK, KbmConfig, MAX_SENS,
    MIN_SENS, PromptIconMode, action_zh_label, bump_config_generation, category_zh_label,
    format_cond_pretty, input_cond_to_token, live_config, save_config_to_disk,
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
const RVA_DP_BUILD_CATEGORIES_ORIG: usize = 0x023a_5590;
const RVA_DP_ADD_CATEGORY: usize = 0x023a_5790;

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

// Reflection descriptor globals & lazy initializers
const RVA_CLASS_RADIO_PTR: usize = 0x0687_e030;
const RVA_CLASS_RADIO_INIT: usize = 0x05ca_55a0;
const RVA_CLASS_FLOAT_PTR: usize = 0x0687_ea80;
const RVA_CLASS_FLOAT_INIT: usize = 0x05ca_5720;
const RVA_CLASS_TOGGLE_PTR: usize = 0x0687_ec00;
const RVA_CLASS_TOGGLE_INIT: usize = 0x05ca_5760;

// Native RAGE SettingsItem method RVAs (exact entries from game_scarlett_master.exe .rdata)
const RVA_QI_BASE: usize = 0x0239_ef20;
const RVA_QI_OBSERVED: usize = 0x023a_34a0;
const RVA_GET_CLASS_RADIO: usize = 0x0238_1e00;
const RVA_GET_CLASS_FLOAT: usize = 0x0238_18e0;
const RVA_GET_CLASS_TOGGLE: usize = 0x0238_1810;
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

const CONVERTER_FLOAT_DEFAULT: u32 = 0x0d2a_5170;
const CONVERTER_TOGGLE_ONOFF: u32 = 0x471b_54f1;

const PROP_ENABLED: u32 = 0x769b_5cd3;
const PROP_CAN_RESTORE: u32 = 0x654f_7df1;
const PROP_VALUE: u32 = 0xf4e5_3011;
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

// Disjoint CText::Get hash namespaces:
// - `0x7F00_0001..=0x7F0F_FFFF`: PC KBM Settings (unchanged)
// - `0x7F20_0001..=0x7F2F_FFFF`: Native Mod Management Page (Phase 2)
const HASH_NS_MIN: u32 = 0x7F00_0001;
const HASH_NS_MAX: u32 = 0x7F0F_FFFF;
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

const H_SENS_WALK_NAME: u32 = 0x7F01_0110;
const H_SENS_AIM_NAME: u32 = 0x7F01_0111;
const H_SENS_DRIVE_NAME: u32 = 0x7F01_0112;
const H_INVERT_Y_NAME: u32 = 0x7F01_0113;

const H_ICON_AUTO_NAME: u32 = 0x7F01_0120;
const H_ICON_PC_NAME: u32 = 0x7F01_0121;
const H_ICON_XBOX_NAME: u32 = 0x7F01_0122;

const H_ACT_APPLY_NAME: u32 = 0x7F01_0130;
const H_ACT_RESET_NAME: u32 = 0x7F01_0131;

// Dynamic alternating-phase hashes (`phase 0` vs `phase 1` forces fwui text reload!)
const H_BIND_NAME_P0: u32 = 0x7F03_0000;
const H_BIND_NAME_P1: u32 = 0x7F04_0000;
const H_BIND_DESC_P0: u32 = 0x7F05_0000;
const H_BIND_DESC_P1: u32 = 0x7F06_0000;
const H_DYN_DESC_P0: u32 = 0x7F07_0000;
const H_DYN_DESC_P1: u32 = 0x7F08_0000;

const DYN_DESC_SENS_WALK: u32 = 1;
const DYN_DESC_SENS_AIM: u32 = 2;
const DYN_DESC_SENS_DRIVE: u32 = 3;
const DYN_DESC_INVERT_Y: u32 = 4;
const DYN_DESC_ICON_AUTO: u32 = 5;
const DYN_DESC_ICON_PC: u32 = 6;
const DYN_DESC_ICON_XBOX: u32 = 7;
const DYN_DESC_ACT_APPLY: u32 = 8;
const DYN_DESC_ACT_RESET: u32 = 9;

// ============================================================================
// Executable Base & Static Dispatch Tables
// ============================================================================

static EXE_BASE_CACHE: AtomicUsize = AtomicUsize::new(0);
static UI_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static CAPTURE_ACTIVE_FAST: AtomicBool = AtomicBool::new(false);
static PENDING_UI_REFRESH: AtomicBool = AtomicBool::new(false);
static SELECTED_DEVICE_FAST: AtomicU8 = AtomicU8::new(0); // 0 = Gamepad, 1 = KBM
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
    })
}

unsafe fn ensure_reflection_classes_initialized(base: usize) {
    type FnInit = unsafe extern "C" fn();
    unsafe {
        if *((base + RVA_CLASS_RADIO_PTR) as *const usize) == 0 {
            let f: FnInit = std::mem::transmute(base + RVA_CLASS_RADIO_INIT);
            f();
        }
        if *((base + RVA_CLASS_FLOAT_PTR) as *const usize) == 0 {
            let f: FnInit = std::mem::transmute(base + RVA_CLASS_FLOAT_INIT);
            f();
        }
        if *((base + RVA_CLASS_TOGGLE_PTR) as *const usize) == 0 {
            let f: FnInit = std::mem::transmute(base + RVA_CLASS_TOGGLE_INIT);
            f();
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
    field_id: u32,              // +0x74 (0=invert_y)
}

enum OwnedNativeItem {
    Radio(Box<NativeRadioItem>),
    FloatSlider(Box<NativeFloatSliderItem>),
    Toggle(Box<NativeToggleItem>),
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
        }
    }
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

fn mod_status_short_zh(item: &ModUiSnapshotItem) -> &'static str {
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
}

fn mod_status_detail_zh(item: &ModUiSnapshotItem) -> String {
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
}

fn format_mod_text_for_hash(mods: &ModUiState, hash: u32) -> Option<String> {
    let static_s: Option<&'static str> = match hash {
        H_MODS_TAB_TITLE => Some("Mod 管理"),
        H_PHONE_MOD_APP_LABEL => Some("Mod"),
        H_MOD_GRP_QUICK => Some("快捷操作"),
        H_MOD_GRP_LIST => Some("已发现的 Mod"),
        H_MOD_GRP_ACTIONS => Some("当前选中项操作"),
        H_MOD_QUICK_REFRESH_NAME => Some("刷新扫描 Mods 目录"),
        H_MOD_QUICK_LOAD_NEW_NAME => Some("装载新发现的 Mod"),
        H_MOD_EMPTY_NAME => Some("当前未发现任何 Mod"),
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
            0 => format!(
                "重新扫描 {} 目录，识别新放入或已修复的 Mod（不会自动加载未启用项）。当前共发现 {} 项，已开启 {} 项，已隔离 {} 项，需重启 {} 项。",
                snap.mods_dir,
                snap.items.len(),
                loaded_cnt,
                quar_cnt,
                snap.pending_restart_count
            ),
            1 => format!(
                "刷新扫描 {} 并立即装载所有新放入的有效非早期 Mod（当前待装载新项：{}）。支持混合即时生效；ZIP 压缩包导入将在后续阶段提供。",
                snap.mods_dir, snap.unloaded_new_count
            ),
            2 => format!(
                "请将包含 mod.json 与 x64 DLL 的 Mod 文件夹放入 {} 后，点击上方“刷新扫描 Mods 目录”或“装载新发现的 Mod”。",
                snap.mods_dir
            ),
            _ => return None,
        };
        if snap.bypassed {
            text.push_str(&format!(
                "\n[安全模式：{}] 本会话不加载任何 Mod，但可在此关闭、解除隔离或卸载故障 Mod 进行救援。",
                snap.bypass_reason
            ));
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
        let badge = mod_status_short_zh(item);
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
        let hot_str = if item.supports_hot_stop {
            "支持热停用"
        } else {
            "关闭需重启"
        };
        let mut text = format!(
            "{} ({})\n版本：{}  作者：{}  许可：{}\n状态：{}\n加载阶段：{}  热停用：{}",
            item.name,
            item.id,
            item.version,
            item.author,
            item.license,
            mod_status_detail_zh(item),
            item.load_stage,
            hot_str
        );
        if !item.last_error_code.is_empty() || !item.last_error_msg.is_empty() {
            text.push_str(&format!(
                "\n失败/隔离原因：{} - {}",
                item.last_error_code, item.last_error_msg
            ));
        }
        if !item.description.is_empty() {
            text.push_str("\n简介：");
            text.push_str(&item.description);
        }
        text.push_str("\n提示：按 Enter/A 选中并在下方操作，按 X 快捷切换开启/关闭。");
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
        let label = match idx {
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
        };
        return Some(label);
    }

    // Selected Mod action row InfoPanel descriptions (`0x7F29_xxxx` / `0x7F2A_xxxx`)
    if (H_MOD_ACT_DESC_P0..H_MOD_ACT_DESC_P0 + 0x1000).contains(&hash)
        || (H_MOD_ACT_DESC_P1..H_MOD_ACT_DESC_P1 + 0x1000).contains(&hash)
    {
        let idx = hash & 0x0FFF;
        let item = mods.selected_item()?;
        let mut text = match idx {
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
    icon_radio_ptrs: [usize; 3],
    slider_ptrs: [usize; 3],
    toggle_ptr: usize,
    action_radio_ptrs: [usize; 2],
    mods: ModUiState,
    /// Persistent UTF-8 CString cache keyed by CText hash so returned pointers stay valid
    /// across alternating text phases without dangling.
    text_cache: HashMap<u32, CString>,
}

impl NativeSettingsState {
    fn new() -> Self {
        let cur = live_config().read().clone();
        Self {
            selected_device: 0,
            session_open: false,
            snapshot: cur.clone(),
            staged: cur,
            capture: CaptureState::default(),
            text_phase: 0,
            status_note: String::new(),
            current_dp: 0,
            owned_items: Vec::new(),
            key_rows: Vec::new(),
            icon_radio_ptrs: [0; 3],
            slider_ptrs: [0; 3],
            toggle_ptr: 0,
            action_radio_ptrs: [0; 2],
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
        self.icon_radio_ptrs = [0; 3];
        self.slider_ptrs = [0; 3];
        self.toggle_ptr = 0;
        self.action_radio_ptrs = [0; 2];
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
        if (MOD_HASH_NS_MIN..=MOD_HASH_NS_MAX).contains(&hash) {
            return format_mod_text_for_hash(&self.mods, hash);
        }
        // 1. Static headers & item names (matching GTA VI's crisp Simplified Chinese Settings style)
        let static_str: Option<&'static str> = match hash {
            H_GRP_INPUT_DEVICE => Some("输入设备"),
            H_GRP_MOUSE => Some("鼠标设置"),
            H_GRP_ICONS => Some("按键提示图标"),
            H_GRP_ACTIONS => Some("键鼠配置操作"),
            H_DEV_GAMEPAD_NAME => Some("手柄"),
            H_DEV_GAMEPAD_DESC => Some(
                "使用 Xbox 手柄游玩并查看原版手柄控制方案。切换至“键盘鼠标”可调整鼠标灵敏度、反转 Y 轴、按键提示图标与全部按键绑定。",
            ),
            H_DEV_KBM_NAME => Some("键盘鼠标"),
            H_DEV_KBM_DESC => Some(
                "使用原生 Windows 键盘与鼠标控制，可在此页直接配置鼠标灵敏度、反转 Y 轴、按键提示图标与各类玩法按键绑定。",
            ),
            H_SENS_WALK_NAME => Some("步行鼠标灵敏度"),
            H_SENS_AIM_NAME => Some("瞄准鼠标灵敏度"),
            H_SENS_DRIVE_NAME => Some("驾驶鼠标灵敏度"),
            H_INVERT_Y_NAME => Some("反转鼠标 Y 轴"),
            H_ICON_AUTO_NAME => Some("自动切换（按最近输入设备）"),
            H_ICON_PC_NAME => Some("始终显示 PC 键鼠图标"),
            H_ICON_XBOX_NAME => Some("始终显示 Xbox 手柄图标"),
            H_ACT_APPLY_NAME => Some("应用并保存键鼠设置"),
            H_ACT_RESET_NAME => Some("恢复默认键鼠设置"),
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
                .map(|&cat| category_zh_label(cat).to_string());
        }

        // 3. Dynamic Keybind row Name (`0x7F03_xxxx` / `0x7F04_xxxx`)
        if (H_BIND_NAME_P0..H_BIND_NAME_P0 + 0x1000).contains(&hash)
            || (H_BIND_NAME_P1..H_BIND_NAME_P1 + 0x1000).contains(&hash)
        {
            let row_idx = hash & 0x0FFF;
            let meta = self.key_rows.iter().find(|m| m.row_idx == row_idx)?;
            let zh = action_zh_label(meta.action_id, meta.en_label);
            if self.capture.active && self.capture.action_id == meta.action_id {
                return Some(format!("{zh}  [请按任意键... ESC取消 / DEL清除]"));
            }
            let bind_str = if let Some(&idx) = self.staged.action_index.get(&meta.action_id) {
                let b = &self.staged.digital[idx];
                let pri = format_cond_pretty(b.primary);
                if b.secondary != InputCond::None {
                    format!("{pri} / {}", format_cond_pretty(b.secondary))
                } else {
                    pri
                }
            } else {
                "未绑定".to_string()
            };
            return Some(format!("{zh}  [{bind_str}]"));
        }

        // 4. Dynamic Keybind row InfoPanel Description (`0x7F05_xxxx` / `0x7F06_xxxx`)
        if (H_BIND_DESC_P0..H_BIND_DESC_P0 + 0x1000).contains(&hash)
            || (H_BIND_DESC_P1..H_BIND_DESC_P1 + 0x1000).contains(&hash)
        {
            let row_idx = hash & 0x0FFF;
            let meta = self.key_rows.iter().find(|m| m.row_idx == row_idx)?;
            let zh = action_zh_label(meta.action_id, meta.en_label);
            let (pri_s, sec_s, def_s) =
                if let Some(&idx) = self.staged.action_index.get(&meta.action_id) {
                    let b = &self.staged.digital[idx];
                    (
                        format_cond_pretty(b.primary),
                        format_cond_pretty(b.secondary),
                        format_cond_pretty(b.default_primary),
                    )
                } else {
                    ("未绑定".into(), "未绑定".into(), "未绑定".into())
                };
            let mut text = if self.capture.active && self.capture.action_id == meta.action_id {
                format!(
                    "正在为“{zh}”捕获新按键：请按任意键盘键、鼠标按键或滚轮进行绑定；按 ESC 取消捕获，按 DEL 清除绑定。"
                )
            } else {
                format!(
                    "{zh} ({})。当前主按键：{pri_s}，副按键：{sec_s}，默认：{def_s}。按 Enter 或点击重新绑定（同类别冲突将自动交换）；按 X 恢复此项默认。",
                    meta.en_label
                )
            };
            if !self.status_note.is_empty() {
                text.push_str("\n");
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
                DYN_DESC_SENS_WALK => format!(
                    "调整步行视角旋转的鼠标灵敏度。当前：{}% ({:.3})，默认：{}%。左右方向键或鼠标拖动滑条调整，按 X 恢复默认。",
                    sens_to_slider(self.staged.sens_walk) as i32,
                    self.staged.sens_walk,
                    sens_to_slider(DEFAULT_SENS_WALK) as i32
                ),
                DYN_DESC_SENS_AIM => format!(
                    "调整持枪瞄准时的鼠标灵敏度。当前：{}% ({:.3})，默认：{}%。左右方向键或鼠标拖动滑条调整，按 X 恢复默认。",
                    sens_to_slider(self.staged.sens_aim) as i32,
                    self.staged.sens_aim,
                    sens_to_slider(DEFAULT_SENS_AIM) as i32
                ),
                DYN_DESC_SENS_DRIVE => format!(
                    "调整驾驶载具时环顾镜头的鼠标灵敏度。当前：{}% ({:.3})，默认：{}%。左右方向键或鼠标拖动滑条调整，按 X 恢复默认。",
                    sens_to_slider(self.staged.sens_drive) as i32,
                    self.staged.sens_drive,
                    sens_to_slider(DEFAULT_SENS_DRIVE) as i32
                ),
                DYN_DESC_INVERT_Y => format!(
                    "开启后鼠标向上移动将使镜头向下看。当前：{}，默认：关闭。按 Enter/左右键切换，按 X 恢复默认。",
                    if self.staged.invert_y { "开启" } else { "关闭" }
                ),
                DYN_DESC_ICON_AUTO => {
                    "自动根据最近使用的真实输入设备实时切换 HUD 与菜单按键提示图标（键鼠/手柄无缝热切）。".to_string()
                }
                DYN_DESC_ICON_PC => {
                    "始终在界面与玩法提示中显示 PC 键盘与鼠标图标（实时同步自定义改键结果）。".to_string()
                }
                DYN_DESC_ICON_XBOX => {
                    "始终在界面与玩法提示中显示 Xbox 手柄图标。".to_string()
                }
                DYN_DESC_ACT_APPLY => {
                    if self.has_unapplied() {
                        "当前有未保存的键鼠修改。按 Enter 立即生效并原子保存到 %LocalAppData%\\doomsday\\kbm_config.json（退出设置页也会弹出原生应用确认框）。".to_string()
                    } else {
                        "所有键鼠设置已应用并同步至 %LocalAppData%\\doomsday\\kbm_config.json。".to_string()
                    }
                }
                DYN_DESC_ACT_RESET => {
                    "将所有鼠标灵敏度、反转 Y 轴、提示图标模式与按键绑定恢复为 PC 默认配置（按“应用并保存”或退出确认后落盘）。".to_string()
                }
                _ => return None,
            };
            if !self.status_note.is_empty() {
                text.push_str("\n");
                text.push_str(&self.status_note);
            }
            return Some(text);
        }

        None
    }

    fn resolve_cstr_ptr(&mut self, hash: u32) -> *const c_char {
        let text = match self.format_text_for_hash(hash) {
            Some(s) => s,
            None => return std::ptr::null(),
        };
        // Sanitize interior NULs if any, then store in text_cache keyed by hash.
        // Because dynamic hashes alternate between phase 0 and phase 1, writing a new phase
        // never frees/moves a previously returned phase pointer.
        let clean = text.replace('\0', " ");
        let cstr = CString::new(clean).unwrap_or_else(|_| CString::new("").unwrap());
        let entry = self.text_cache.entry(hash).or_insert_with(|| cstr.clone());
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
    let zh = action_zh_label(action_id, en_label);

    st.capture.active = false;
    st.capture.ended_qpc = query_qpc();
    CAPTURE_ACTIVE_FAST.store(false, Ordering::Release);

    if is_escape || cond == InputCond::Key(KEY_ESCAPE) {
        st.status_note = format!("已取消“{zh}”的按键捕获。");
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
        st.status_note = format!("已清除“{zh}”的主按键绑定。");
        pc_log!("[KBM_SET] rebind cleared action_id={action_id}");
    } else {
        let tok = input_cond_to_token(target_cond);
        let pretty = format_cond_pretty(target_cond);
        if let Some(other_id) = swapped {
            let other_en = st
                .staged
                .action_index
                .get(&other_id)
                .map_or("Other", |&i| st.staged.digital[i].label);
            let other_zh = action_zh_label(other_id, other_en);
            st.status_note =
                format!("已将“{zh}”绑定为 [{pretty}]，并与冲突项“{other_zh}”自动交换。");
        } else {
            st.status_note = format!("已将“{zh}”绑定为 [{pretty}]。");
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
            st.status_note = format!("已应用并保存至 {}", path.display());
            st.text_phase ^= 1;
            pc_log!("[KBM_SET] apply_and_save ok ({reason}) path={}", path.display());
            true
        }
        Err(e) => {
            st.status_note = format!("已应用到内存，但写入配置失败：{e}");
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
    let inv = state().lock().staged.invert_y;
    let val = u8::from(inv);
    type FnNotifyBool = unsafe extern "C" fn(*mut u8, u8, *mut u8, u32);
    let notify_bool: FnNotifyBool = unsafe { std::mem::transmute(base + RVA_NOTIFY_BOOL_PROP) };
    unsafe {
        notify_bool(&mut item.can_restore_default, val, notify_ctx, PROP_CAN_RESTORE);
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
        st.staged.invert_y = val;
        st.status_note.clear();
        st.text_phase ^= 1;
        (st.dyn_desc_hash(DYN_DESC_INVERT_Y), st.current_dp)
    };
    pc_log!("[KBM_SET] toggle invert_y={}", u8::from(val));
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

/// Refreshes all in-place KBM item labels, descriptions, radio dots, sliders, and InfoPanel
/// WITHOUT resetting the list scroll position. Must be called on the UI thread!
unsafe fn refresh_kbm_items_in_place_on_ui_thread(base: usize) {
    let (dp, key_updates, icon_mode, icon_ptrs, slider_ptrs, toggle_ptr, action_ptrs, dyn_descs) = {
        let st = state().lock();
        if !st.session_open || st.current_dp == 0 || st.selected_device != 1 {
            return;
        }
        let mut ku = Vec::with_capacity(st.key_rows.len());
        for m in &st.key_rows {
            let cap_on = st.capture.active && st.capture.action_id == m.action_id;
            ku.push((
                m.item_ptr,
                st.bind_name_hash(m.row_idx),
                st.bind_desc_hash(m.row_idx),
                u8::from(cap_on),
            ));
        }
        let dd = [
            st.dyn_desc_hash(DYN_DESC_SENS_WALK),
            st.dyn_desc_hash(DYN_DESC_SENS_AIM),
            st.dyn_desc_hash(DYN_DESC_SENS_DRIVE),
            st.dyn_desc_hash(DYN_DESC_INVERT_Y),
            st.dyn_desc_hash(DYN_DESC_ICON_AUTO),
            st.dyn_desc_hash(DYN_DESC_ICON_PC),
            st.dyn_desc_hash(DYN_DESC_ICON_XBOX),
            st.dyn_desc_hash(DYN_DESC_ACT_APPLY),
            st.dyn_desc_hash(DYN_DESC_ACT_RESET),
        ];
        (
            st.current_dp,
            ku,
            st.staged.prompt_mode as usize,
            st.icon_radio_ptrs,
            st.slider_ptrs,
            st.toggle_ptr,
            st.action_radio_ptrs,
            dd,
        )
    };

    unsafe {
        for (ptr, name_h, desc_h, cap_dot) in key_updates {
            if ptr != 0 {
                let it = &mut *(ptr as *mut NativeRadioItem);
                if it.magic == ITEM_MAGIC_RADIO {
                    set_u32_prop(base, &mut it.name_hash, name_h, 2);
                    set_u32_prop(base, &mut it.desc_hash, desc_h, 2);
                    set_bool_prop2(base, &mut it.value, cap_dot, 2);
                }
            }
        }
        for (i, ptr) in icon_ptrs.iter().enumerate() {
            if *ptr != 0 {
                let it = &mut *(*ptr as *mut NativeRadioItem);
                if it.magic == ITEM_MAGIC_RADIO {
                    set_bool_prop2(base, &mut it.value, u8::from(i == icon_mode), 2);
                    set_u32_prop(base, &mut it.desc_hash, dyn_descs[4 + i], 2);
                }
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
        if toggle_ptr != 0 {
            let it = &mut *(toggle_ptr as *mut NativeToggleItem);
            if it.magic == ITEM_MAGIC_TOGGLE {
                set_u32_prop(base, &mut it.desc_hash, dyn_descs[3], 2);
            }
        }
        for (i, ptr) in action_ptrs.iter().enumerate() {
            if *ptr != 0 {
                let it = &mut *(*ptr as *mut NativeRadioItem);
                if it.magic == ITEM_MAGIC_RADIO {
                    set_bool_prop2(base, &mut it.value, 0, 2);
                    set_u32_prop(base, &mut it.desc_hash, dyn_descs[7 + i], 2);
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
        let confirm_armed = sel_id.is_some()
            && st.mods.confirm_uninstall_id.as_deref() == sel_id;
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
                0u8,
            ),
            (
                st.mods.action_ptrs[1],
                st.mods.act_name_hash(1),
                st.mods.act_desc_hash(1),
                0u8,
            ),
            (
                st.mods.action_ptrs[2],
                st.mods.act_name_hash(2),
                st.mods.act_desc_hash(2),
                u8::from(confirm_armed),
            ),
        ];
        (st.current_dp, q, emp, iu, au)
    };

    unsafe {
        for (ptr, desc_h) in quick_updates {
            if ptr != 0 {
                let it = &mut *(ptr as *mut NativeRadioItem);
                if it.magic == ITEM_MAGIC_RADIO {
                    set_u32_prop(base, &mut it.desc_hash, desc_h, 2);
                    set_bool_prop2(base, &mut it.value, 0, 2);
                }
            }
        }
        if empty_update.0 != 0 {
            let it = &mut *(empty_update.0 as *mut NativeRadioItem);
            if it.magic == ITEM_MAGIC_RADIO {
                set_u32_prop(base, &mut it.desc_hash, empty_update.1, 2);
                set_bool_prop2(base, &mut it.value, 0, 2);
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
        for (ptr, name_h, desc_h, dot) in action_updates {
            if ptr != 0 {
                let it = &mut *(ptr as *mut NativeRadioItem);
                if it.magic == ITEM_MAGIC_RADIO {
                    set_u32_prop(base, &mut it.name_hash, name_h, 2);
                    set_u32_prop(base, &mut it.desc_hash, desc_h, 2);
                    set_bool_prop2(base, &mut it.value, dot, 2);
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

/// Car Hotwire idle help prompt override (`CTaskHotwireVehicle @ 0x036f4f0e`).
/// In PC KBM mode, replaces the Xbox dual-stick help sentence (identified unambiguously by the
/// simultaneous presence of both `INPUTGROUP_LOCKPICK_LSTICK_ALL` and
/// `INPUTGROUP_LOCKPICK_RSTICK_ALL` tokens in the localized CText string) with a native Hold-`R`
/// prompt while still embedding `~INPUTGROUP_LOCKPICK_LSTICK_ALL~` so the `[R]` keycap icon comes
/// from `pc_kbm_icons` single source of truth. In Xbox Gamepad mode, passes original text untouched.
const HOTWIRE_HELP_ZH_NUL: &[u8] =
    "长按 ~INPUTGROUP_LOCKPICK_LSTICK_ALL~ 搭线启动载具。\0".as_bytes();
const HOTWIRE_HELP_EN_NUL: &[u8] =
    b"Hold ~INPUTGROUP_LOCKPICK_LSTICK_ALL~ to hotwire the vehicle.\0";
const TOK_LOCKPICK_LSTICK_NAME: &[u8] = b"INPUTGROUP_LOCKPICK_LSTICK_ALL";
const TOK_LOCKPICK_RSTICK_NAME: &[u8] = b"INPUTGROUP_LOCKPICK_RSTICK_ALL";
const TOK_LOCKPICK_LSTICK_HASH: &[u8] = b"INPUTGROUPHC_0xc5d72e5d";
const TOK_LOCKPICK_RSTICK_HASH: &[u8] = b"INPUTGROUPHC_0x4f6b0e92";

#[inline]
fn bytes_contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

/// Pure resolver for the dual-stick Car Hotwire help prompt across both CText pathways
/// (`CText::Get 0x00b85cf0` and `LocalizedText::ExpandTokens 0x00c3fa80`).
pub fn resolve_hotwire_help_text_override(
    orig_bytes: &[u8],
    show_pc_icons: bool,
) -> Option<&'static [u8]> {
    if !show_pc_icons || !orig_bytes.contains(&b'~') {
        return None;
    }
    let has_lstick = bytes_contains_ascii_ci(orig_bytes, TOK_LOCKPICK_LSTICK_NAME)
        || bytes_contains_ascii_ci(orig_bytes, TOK_LOCKPICK_LSTICK_HASH);
    if !has_lstick {
        return None;
    }
    let has_rstick = bytes_contains_ascii_ci(orig_bytes, TOK_LOCKPICK_RSTICK_NAME)
        || bytes_contains_ascii_ci(orig_bytes, TOK_LOCKPICK_RSTICK_HASH);
    if !has_rstick {
        return None;
    }
    let is_cjk = std::str::from_utf8(orig_bytes)
        .map(|s| s.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c)))
        .unwrap_or(false);
    Some(if is_cjk {
        HOTWIRE_HELP_ZH_NUL
    } else {
        HOTWIRE_HELP_EN_NUL
    })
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
        if let Some(nul_bytes) = resolve_hotwire_help_text_override(bytes, true) {
            if kbm_diag_enabled() {
                let lang = if nul_bytes.as_ptr() == HOTWIRE_HELP_ZH_NUL.as_ptr() {
                    "zh"
                } else {
                    "en"
                };
                pc_log!(
                    "[KBM_DIAG] hotwire_help_text_override path=ctext hash=0x{label_hash:08x} lang={lang}"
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
        if let Some(nul_bytes) = resolve_hotwire_help_text_override(bytes, true) {
            if kbm_diag_enabled() {
                let label_hash = if !loc_text.is_null() {
                    unsafe { *(loc_text.add(0x28) as *const u32) }
                } else {
                    0
                };
                let lang = if nul_bytes.as_ptr() == HOTWIRE_HELP_ZH_NUL.as_ptr() {
                    "zh"
                } else {
                    "en"
                };
                pc_log!(
                    "[KBM_DIAG] hotwire_help_text_override path=expand hash=0x{label_hash:08x} lang={lang}"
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

/// Hook for `SettingsDP_BuildCategories (0x023a5590)` (sole caller `0x023a551c`).
/// Preserves all vanilla Settings categories and appends our native `"Mod 管理"` tab
/// (shared by both Title Main Menu -> Settings and Pause Menu -> Settings).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_settings_build_categories(dp: *mut u8) {
    let base = exe_base();
    if base == 0 || dp.is_null() {
        return;
    }
    type FnOrig = unsafe extern "C" fn(*mut u8);
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_DP_BUILD_CATEGORIES_ORIG) };
    unsafe { orig(dp) };

    type FnAddCat = unsafe extern "C" fn(*mut u8, *const u32, u32, u32, u32);
    let add_cat: FnAddCat = unsafe { std::mem::transmute(base + RVA_DP_ADD_CATEGORY) };
    let count_before = unsafe { *(dp.add(0xef4) as *const u32) };
    let cat_hash: u32 = CAT_MODS_SETTING;
    unsafe {
        add_cat(
            dp,
            &cat_hash,
            KEY_MODS_SETTING,
            H_MODS_TAB_TITLE,
            LAYOUT_STANDARD_LIST,
        );
    }
    let count_after = unsafe { *(dp.add(0xef4) as *const u32) };
    pc_log!(
        "[MOD_UI] appended native Settings category tab 'Mod 管理' (cat={CAT_MODS_SETTING:#010x} tabs={count_before}->{count_after})"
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

        // 1. Destroy previous groups cleanly via original `0x0239d470(item_source, &0u32)`.
        let zero_cat: u32 = 0;
        unsafe {
            orig(item_source, &zero_cat);
            *(item_source.add(0x22c) as *mut u32) = CAT_MODS_SETTING;
        }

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

            // Group 0: Quick Operations (`刷新扫描 Mods 目录` + `装载新发现的 Mod`)
            let mut q_items = Vec::with_capacity(2);
            let q_specs = [
                (H_MOD_QUICK_REFRESH_NAME, 0u32),
                (H_MOD_QUICK_LOAD_NEW_NAME, 1u32),
            ];
            for (i, (name_h, qid)) in q_specs.into_iter().enumerate() {
                let desc_h = st.mods.quick_desc_hash(qid);
                let mut r = make_radio_item(
                    tbls,
                    name_h,
                    desc_h,
                    0,
                    false,
                    RADIO_GRP_MOD_QUICK,
                    qid,
                    false,
                    qid,
                );
                let ptr = r.as_ptr();
                st.mods.quick_ptrs[i] = ptr as usize;
                st.owned_items.push(r);
                q_items.push(ptr);
            }
            plans.push(ModGroupPlan {
                subheader_hash: H_MOD_GRP_QUICK,
                order: 0,
                items: q_items,
            });

            // Group 1: Discovered Mods list (or empty placeholder)
            let mut list_items = Vec::with_capacity(mod_cnt.max(1));
            if mod_cnt == 0 {
                let desc_h = st.mods.quick_desc_hash(2);
                let mut r = make_radio_item(
                    tbls,
                    H_MOD_EMPTY_NAME,
                    desc_h,
                    0,
                    false,
                    RADIO_GRP_MOD_EMPTY,
                    0,
                    false,
                    0,
                );
                let ptr = r.as_ptr();
                st.mods.empty_ptr = ptr as usize;
                st.owned_items.push(r);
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

            // Group 2: Fixed 3 Action Rows for Selected Mod (in-place updatable with ZERO scroll reset)
            if mod_cnt > 0 {
                let confirm_armed = st.mods.selected_mod_id.is_some()
                    && st.mods.confirm_uninstall_id == st.mods.selected_mod_id;
                let mut act_items = Vec::with_capacity(3);
                for act_id in 0..3u32 {
                    let name_h = st.mods.act_name_hash(act_id);
                    let desc_h = st.mods.act_desc_hash(act_id);
                    let dot = act_id == 2 && confirm_armed;
                    let mut r = make_radio_item(
                        tbls,
                        name_h,
                        desc_h,
                        0,
                        true,
                        RADIO_GRP_MOD_ACTION,
                        act_id,
                        dot,
                        act_id,
                    );
                    let ptr = r.as_ptr();
                    st.mods.action_ptrs[act_id as usize] = ptr as usize;
                    st.owned_items.push(r);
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
    // Switching into Controls from Display/Graphics: clear GFX pool after `orig(&0)` below.
    crate::pc_gfx_settings_ui::clear_owned_items();

    UI_THREAD_ID.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
    unsafe { ensure_reflection_classes_initialized(base) };
    let tbls = dispatch_tables(base);

    // 1. Call original `0x0239d470(item_source, &0u32)` to cleanly destroy all existing groups/items!
    let zero_cat: u32 = 0;
    unsafe {
        orig(item_source, &zero_cat);
        *(item_source.add(0x22c) as *mut u32) = CAT_CONTROLS_SETTING;
    }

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

        // Group 0: Input Device (`输入设备`) — always visible at the top of Controls!
        let mut item_pad = make_radio_item(
            tbls,
            H_DEV_GAMEPAD_NAME,
            H_DEV_GAMEPAD_DESC,
            info_box_for_dev,
            false,
            RADIO_GRP_INPUT_DEVICE,
            0,
            !kbm_mode,
            0,
        );
        let p_pad = item_pad.as_ptr();
        st.owned_items.push(item_pad);

        let mut item_kbm = make_radio_item(
            tbls,
            H_DEV_KBM_NAME,
            H_DEV_KBM_DESC,
            info_box_for_dev,
            false,
            RADIO_GRP_INPUT_DEVICE,
            1,
            kbm_mode,
            1,
        );
        let p_kbm = item_kbm.as_ptr();
        st.owned_items.push(item_kbm);
        plans.push(GroupPlan {
            subheader_hash: H_GRP_INPUT_DEVICE,
            order: 0,
            items: vec![p_pad, p_kbm],
        });

        let mut next_row_idx: u32 = 0;
        if kbm_mode {
            // Group 1: Mouse Settings (`FloatSlider` x3 + `Toggle` x1)
            let mut mouse_items = Vec::with_capacity(4);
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
            st.toggle_ptr = p_inv as usize;
            st.owned_items.push(inv_toggle);
            mouse_items.push(p_inv);
            plans.push(GroupPlan {
                subheader_hash: H_GRP_MOUSE,
                order: 1,
                items: mouse_items,
            });

            // Group 2: Prompt Icon Style (`RadioToggle` x3)
            let mut icon_items = Vec::with_capacity(3);
            let icon_specs = [
                (H_ICON_AUTO_NAME, DYN_DESC_ICON_AUTO, PromptIconMode::Auto, 0u32),
                (H_ICON_PC_NAME, DYN_DESC_ICON_PC, PromptIconMode::Pc, 1u32),
                (H_ICON_XBOX_NAME, DYN_DESC_ICON_XBOX, PromptIconMode::Xbox, 2u32),
            ];
            for (i, (name_h, desc_kind, mode, id)) in icon_specs.into_iter().enumerate() {
                let desc_h = st.dyn_desc_hash(desc_kind);
                let mut r = make_radio_item(
                    tbls,
                    name_h,
                    desc_h,
                    0,
                    true,
                    RADIO_GRP_ICON_MODE,
                    id,
                    st.staged.prompt_mode == mode,
                    id,
                );
                let ptr = r.as_ptr();
                st.icon_radio_ptrs[i] = ptr as usize;
                st.owned_items.push(r);
                icon_items.push(ptr);
            }
            plans.push(GroupPlan {
                subheader_hash: H_GRP_ICONS,
                order: 2,
                items: icon_items,
            });

            // Groups 3..7: Grouped Keybindings (5 categories)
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
                    let cap_on = st.capture.active && st.capture.action_id == action_id;
                    let mut r = make_radio_item(
                        tbls,
                        name_h,
                        desc_h,
                        0,
                        true,
                        RADIO_GRP_KEYBIND,
                        action_id,
                        cap_on,
                        row_idx,
                    );
                    let ptr = r.as_ptr();
                    st.key_rows.push(VisibleKeyRowMeta {
                        row_idx,
                        action_id,
                        category: cat,
                        en_label,
                        item_ptr: ptr as usize,
                    });
                    st.owned_items.push(r);
                    cat_items.push(ptr);
                }
                plans.push(GroupPlan {
                    subheader_hash: H_GRP_CAT_BASE + cat_i as u32,
                    order: 3 + cat_i as u32,
                    items: cat_items,
                });
            }

            // Group 8: Explicit KBM Actions (`应用并保存` + `恢复默认`)
            let mut act_items = Vec::with_capacity(2);
            let act_specs = [
                (H_ACT_APPLY_NAME, DYN_DESC_ACT_APPLY, 0u32),
                (H_ACT_RESET_NAME, DYN_DESC_ACT_RESET, 1u32),
            ];
            for (i, (name_h, desc_kind, id)) in act_specs.into_iter().enumerate() {
                let desc_h = st.dyn_desc_hash(desc_kind);
                let mut r = make_radio_item(
                    tbls,
                    name_h,
                    desc_h,
                    0,
                    false,
                    RADIO_GRP_ACTION,
                    id,
                    false,
                    id,
                );
                let ptr = r.as_ptr();
                st.action_radio_ptrs[i] = ptr as usize;
                st.owned_items.push(r);
                act_items.push(ptr);
            }
            plans.push(GroupPlan {
                subheader_hash: H_GRP_ACTIONS,
                order: 8,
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
            pc_log!(
                "[KBM_SET] input_device_select dev={} (changed={})",
                if new_dev == 1 { "KBM" } else { "Gamepad" },
                u8::from(changed)
            );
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
                st.status_note = format!("提示图标模式已切换为：{}", match mode {
                    PromptIconMode::Auto => "自动切换",
                    PromptIconMode::Pc => "PC 键鼠图标",
                    PromptIconMode::Xbox => "Xbox 手柄图标",
                });
                st.text_phase ^= 1;
            }
            pc_log!("[KBM_SET] prompt_icon_mode -> {}", mode.as_str());
            unsafe { refresh_kbm_items_in_place_on_ui_thread(base) };
        }
        RADIO_GRP_KEYBIND => {
            let action_id = item_id;
            {
                let mut st = state().lock();
                st.current_dp = dp as usize;
                let row_idx = st
                    .key_rows
                    .iter()
                    .find(|m| m.action_id == action_id)
                    .map_or(0, |m| m.row_idx);
                let en_label = st
                    .key_rows
                    .iter()
                    .find(|m| m.action_id == action_id)
                    .map_or("Action", |m| m.en_label);
                let zh = action_zh_label(action_id, en_label);
                st.capture.active = true;
                st.capture.action_id = action_id;
                st.capture.row_idx = row_idx;
                st.capture.started_qpc = query_qpc();
                st.status_note = format!(
                    "正在捕获“{zh}”的新按键：请按任意键/鼠标键/滚轮，ESC 取消，DEL 清除。"
                );
                st.text_phase ^= 1;
                CAPTURE_ACTIVE_FAST.store(true, Ordering::Release);
            }
            pc_log!("[KBM_SET] rebind_capture_start action_id={action_id} focused={focused_idx}");
            unsafe { refresh_kbm_items_in_place_on_ui_thread(base) };
        }
        RADIO_GRP_ACTION => {
            if item_id == 0 {
                // Explicit Apply & Save
                {
                    let mut st = state().lock();
                    st.current_dp = dp as usize;
                    commit_staged_and_save(&mut st, "explicit_apply_row");
                }
                unsafe { refresh_kbm_items_in_place_on_ui_thread(base) };
            } else if item_id == 1 {
                // Explicit Restore Defaults
                {
                    let mut st = state().lock();
                    st.current_dp = dp as usize;
                    st.cancel_capture_inner("");
                    st.staged.reset_all();
                    st.status_note = "已将键鼠设置恢复为默认值（选择“应用并保存”或退出确认后生效）。".to_string();
                    st.text_phase ^= 1;
                }
                pc_log!("[KBM_SET] restore_defaults via explicit action row");
                unsafe { refresh_kbm_items_in_place_on_ui_thread(base) };
            }
        }
        RADIO_GRP_MOD_QUICK => {
            let rep = if item_id == 0 {
                refresh_mods_for_ui()
            } else {
                load_new_mods_for_ui()
            };
            let snap = snapshot_for_ui();
            {
                let mut st = state().lock();
                st.current_dp = dp as usize;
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
            if rep.list_changed {
                unsafe {
                    gta6_pc_settings_dp_populate_cat(dp);
                    call_dp_on_focused(base, dp);
                }
            } else {
                unsafe { refresh_mod_items_in_place_on_ui_thread(base) };
            }
        }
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
                    st.mods.status_note =
                        format!("已选中 “{display_name}”，可在下方执行装载/开启/关闭/卸载。");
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
        RADIO_GRP_MOD_ACTION => {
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
                // Step 1 of 2-step Uninstall confirmation (ZERO scroll reset).
                let is_pending = sel_status_opt.as_ref().is_some_and(|s| s.2);
                let name = sel_status_opt
                    .as_ref()
                    .map(|s| s.1.clone())
                    .unwrap_or_else(|| sel_id.clone());
                {
                    let mut st = state().lock();
                    st.current_dp = dp as usize;
                    if is_pending {
                        st.mods.status_note =
                            format!("“{name}” 已处于待卸载状态，下次启动将自动删除。");
                    } else {
                        st.mods.confirm_uninstall_id = Some(sel_id.clone());
                        st.mods.status_note = format!(
                            "二次确认：再次按 Enter/A 确认卸载 “{name}”；按 X 或选择其他项取消。"
                        );
                    }
                    st.mods.text_phase ^= 1;
                }
                pc_log!("[MOD_UI] uninstall_arm_confirm id={sel_id} (in-place)");
                unsafe { refresh_mod_items_in_place_on_ui_thread(base) };
                return;
            }

            let rep = match item_id {
                0 => {
                    if sel_status_opt.as_ref().is_some_and(|s| s.0 == ModUiStatus::PendingDelete) {
                        cancel_pending_delete_for_ui(&sel_id)
                    } else {
                        enable_or_load_mod_for_ui(&sel_id)
                    }
                }
                1 => {
                    if sel_status_opt.as_ref().is_some_and(|s| s.0 == ModUiStatus::Quarantined) {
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
                st.current_dp = dp as usize;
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
            if rep.list_changed {
                unsafe {
                    gta6_pc_settings_dp_populate_cat(dp);
                    call_dp_on_focused(base, dp);
                }
            } else {
                unsafe { refresh_mod_items_in_place_on_ui_thread(base) };
            }
        }
        RADIO_GRP_MOD_EMPTY => {
            let rep = refresh_mods_for_ui();
            let snap = snapshot_for_ui();
            {
                let mut st = state().lock();
                st.current_dp = dp as usize;
                st.mods.snapshot = snap;
                st.mods.sync_selection();
                st.mods.status_note = rep.message_zh.clone();
                st.mods.text_phase ^= 1;
            }
            if rep.list_changed {
                unsafe {
                    gta6_pc_settings_dp_populate_cat(dp);
                    call_dp_on_focused(base, dp);
                }
            } else {
                unsafe { refresh_mod_items_in_place_on_ui_thread(base) };
            }
        }
        _ => {
            if group_type == crate::pc_gfx_settings_ui::RADIO_GRP_GFX_SUBPAGE
                || group_type == crate::pc_gfx_settings_ui::RADIO_GRP_GFX_ACTION
            {
                let _ = unsafe {
                    crate::pc_gfx_settings_ui::on_radio_pressed(base, dp, group_type, item_id)
                };
            }
        }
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
                st.mods.status_note = "已取消卸载确认。".to_owned();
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
                let ptr_u = out_item as usize;
                if let Some(i) = st.slider_ptrs.iter().position(|&p| p == ptr_u) {
                    match i {
                        0 => {
                            st.staged.sens_walk = DEFAULT_SENS_WALK;
                            st.status_note = "已恢复“步行鼠标灵敏度”为默认值。".into();
                        }
                        1 => {
                            st.staged.sens_aim = DEFAULT_SENS_AIM;
                            st.status_note = "已恢复“瞄准鼠标灵敏度”为默认值。".into();
                        }
                        _ => {
                            st.staged.sens_drive = DEFAULT_SENS_DRIVE;
                            st.status_note = "已恢复“驾驶鼠标灵敏度”为默认值。".into();
                        }
                    }
                    st.text_phase ^= 1;
                    pc_log!("[KBM_SET] restore_single slider={i}");
                    true
                } else if st.toggle_ptr == ptr_u {
                    st.staged.invert_y = false;
                    st.status_note = "已恢复“反转鼠标 Y 轴”为默认（关闭）。".into();
                    st.text_phase ^= 1;
                    pc_log!("[KBM_SET] restore_single invert_y");
                    true
                } else if st.icon_radio_ptrs.contains(&ptr_u) {
                    st.staged.prompt_mode = PromptIconMode::Auto;
                    st.status_note = "已恢复“按键提示图标”为默认（自动切换）。".into();
                    st.text_phase ^= 1;
                    pc_log!("[KBM_SET] restore_single prompt_mode");
                    true
                } else if let Some(meta) = st.key_rows.iter().find(|m| m.item_ptr == ptr_u).cloned()
                {
                    let _ = st.staged.reset_single_action(meta.action_id);
                    let zh = action_zh_label(meta.action_id, meta.en_label);
                    st.status_note = format!("已将“{zh}”恢复为默认按键。");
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
            st.status_note = "已将全部键鼠设置恢复为默认配置。".to_string();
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
            st.status_note = "已放弃未保存的键鼠修改。".to_string();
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
            st.status_note = "已放弃未保存的键鼠修改。".to_string();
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

        // Normal keybind row shows `[SPACE]`
        let h_norm = st.bind_name_hash(0);
        let t_norm = st.format_text_for_hash(h_norm).unwrap();
        assert!(t_norm.contains("跳跃") && t_norm.contains("[SPACE]"), "got {t_norm}");

        // Active capture row shows capture prompt
        st.capture.active = true;
        st.capture.action_id = 49;
        st.text_phase ^= 1;
        let h_cap = st.bind_name_hash(0);
        assert_ne!(h_norm, h_cap);
        let t_cap = st.format_text_for_hash(h_cap).unwrap();
        assert!(t_cap.contains("请按任意键"), "got {t_cap}");

        // Rebinding to mouse X1 updates label cleanly
        st.capture.active = false;
        let _ = st.staged.rebind_action(49, false, InputCond::MouseBtn(MOUSE_BTN_X1));
        st.text_phase ^= 1;
        let t_x1 = st.format_text_for_hash(st.bind_name_hash(0)).unwrap();
        assert!(t_x1.contains("鼠标侧键 4"), "got {t_x1}");

        // Clearing via None shows 未绑定
        let _ = st.staged.rebind_action(49, false, InputCond::None);
        let t_none = st.format_text_for_hash(st.bind_name_hash(0)).unwrap();
        assert!(t_none.contains("未绑定"), "got {t_none}");

        // CString pointer resolution returns valid NUL-terminated UTF-8
        let p = st.resolve_cstr_ptr(H_GRP_MOUSE);
        assert!(!p.is_null());
        let s = unsafe { std::ffi::CStr::from_ptr(p) }.to_str().unwrap();
        assert!(s.contains("鼠标设置"));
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
    }

    #[test]
    fn test_mod_management_ctext_hashes_zero_missing_glyphs_and_confirm_flow() {
        let mut st = NativeSettingsState::new();
        st.mods.snapshot = ModManagerSnapshot {
            bypassed: false,
            bypass_reason: String::new(),
            mods_dir: r"C:\Games\doomsday\Mods".to_owned(),
            pending_restart_count: 1,
            unloaded_new_count: 1,
            items: vec![
                ModUiSnapshotItem {
                    id: "mod_hello".to_owned(),
                    name: "doomsday 示例 Mod".to_owned(),
                    version: "1.0.0".to_owned(),
                    author: "doomsday".to_owned(),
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
                    author: "doomsday".to_owned(),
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

        // Check static tab & headers in disjoint 0x7F20_xxxx namespace
        assert_eq!(st.format_text_for_hash(H_MODS_TAB_TITLE).as_deref(), Some("Mod 管理"));
        assert_eq!(st.format_text_for_hash(H_PHONE_MOD_APP_LABEL).as_deref(), Some("Mod"));
        assert_eq!(st.format_text_for_hash(H_MOD_GRP_QUICK).as_deref(), Some("快捷操作"));
        assert_eq!(st.format_text_for_hash(H_MOD_GRP_LIST).as_deref(), Some("已发现的 Mod"));
        assert_eq!(st.format_text_for_hash(H_MOD_GRP_ACTIONS).as_deref(), Some("当前选中项操作"));

        // Verify item formatting includes name, version, author, status, and ZERO missing glyphs 「」
        let row0 = st.format_text_for_hash(st.mods.item_name_hash(0)).unwrap();
        assert!(row0.contains("doomsday 示例 Mod") && row0.contains("1.0.0") && row0.contains("已装载/已开启"), "got {row0}");
        let row1 = st.format_text_for_hash(st.mods.item_name_hash(1)).unwrap();
        assert!(row1.contains("SEH 故障测试") && row1.contains("已隔离"), "got {row1}");
        let desc1 = st.format_text_for_hash(st.mods.item_desc_hash(1)).unwrap();
        assert!(desc1.contains("ERR_MOD_FAULTED_START") && desc1.contains("0xc0000005"), "got {desc1}");

        // Verify dual-phase alternation + 2-step uninstall confirmation text
        let uninst_before = st.format_text_for_hash(st.mods.act_name_hash(2)).unwrap();
        assert!(uninst_before.contains("卸载此 Mod"), "got {uninst_before}");
        st.mods.confirm_uninstall_id = Some("mod_hello".to_owned());
        st.mods.text_phase ^= 1;
        let uninst_armed = st.format_text_for_hash(st.mods.act_name_hash(2)).unwrap();
        assert!(uninst_armed.contains("再次按 Enter/A 确认卸载"), "got {uninst_armed}");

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
}
