//! Phase 3 native Phone `"Mod"` App integration (Scheme C-1b) & default-OFF diagnostic probe
//! (`GTA6_DIAG_PHONE_PROBE=1`).
//!
//! Architecture (100% native RAGE9 `fwui` + Script DataBinding, zero bridge, zero self-drawn UI):
//! - Hooks 3 build-time native engine call sites via `tools/pe_relinker`:
//!   1. `0x044c_cf63 -> 0x059d_4340` (`BindScriptClassToUI(root_hash, script_obj_pp)`), which
//!      registers `UiHomeScreenApp` (`0x5af9e133`) into `0x09e24948` and `g_fwuiDataBinding` (`0x09e24da8`).
//!   2. `0x0233_a7bf -> 0x01b9_6760` (`uiFocusedScriptEventBehavior::SendFocusEvent -> fwuiScriptEventQueue::PushEvent`).
//!   3. `0x022f_8f90 -> 0x01b9_6760` (`ScriptEventOp::Execute -> fwuiScriptEventQueue::PushEvent`, incl. `LaunchFocusedApp`).
//! - On Phone HomeScreen open (Main Update Thread inside Rockstar's native `ScriptVmGcScope`):
//!   - Waits until `UiHomeScreenApp._homeScreenDynamicAppList` (`List<UiListItem>`) stabilizes,
//!     dynamically resolves `AppTile` field offsets via `ScriptReflectionMgr` (`0x09e24db0`),
//!     allocates genuine GC-managed `UiListItem` + `AppTile` objects via `ScriptVM::AllocObject`
//!     (`0x05369240`) with RAGE9 card-table write barriers (`0x0abce178`/`0x0abce1e8`/`0x0abce1f8`),
//!     clones the native Settings tile icon, sets `_cellphoneAppId = 0x7F20AA01`,
//!     `_isAppEnabled = 1`, `_notificationVisible = has_error_or_quarantined`, appends to `_items`,
//!     and notifies `WPAN_AppList` via `NOTIFY_SCRIPT_DATA_FIELD_CHANGED` (`0x0133bc10`).
//! - On tile focus (`CELLPHONE` / `ITEM_FOCUSED` / `hash_param == 0x7F20AA01`):
//!   - Consumes the event so the vanilla phone script never hides `_showAppName` or overwrites
//!     the label, and schedules `apply_mod_focus_labels` on `poll_on_game_thread` (zero `fwui`
//!     re-entrancy) to set `_appHomeScreenFocusedAppLabel = 0x7F200002` (`"Mod"`),
//!     `_appNarrationLabel = 0x7F200002`, and `_showAppName = 1` via `0x0133bc10`.
//! - On confirm (`CELLPHONE` / `ITEM_SELECTED` / `LaunchFocusedApp` while `"Mod"` focused):
//!   - Consumes the event and schedules on `poll_on_game_thread`: close `CELLPHONE` via
//!     `CLOSE_UIAPP_BY_HASH (0x044d0b30)`, wait for phone close, then launch standalone
//!     `settings_menu` (`0x72417e17`) via `LaunchUiAppByHash (0x023098a0)` with Rockstar's
//!     native deep-link start-category payload (`CAT_MODS_SETTING = 0x7F200000`), opening directly
//!     into the native `"Mod 管理"` tab.
//! - Diagnostic logging (`GTA6_DIAG_PHONE_PROBE=1`) is strictly OFF by default.

use parking_lot::Mutex;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::Instant;

use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery,
};

use crate::pc_log;
use crate::pc_settings_ui::{CAT_MODS_SETTING, H_PHONE_MOD_APP_LABEL};

// ============================================================================
// Verified RVAs in game_scarlett_master.exe v1.0.2.1
// ============================================================================

const RVA_BIND_SCRIPT_CLASS_ORIG: usize = 0x059d_4340;
const RVA_SCRIPT_EVQ_PUSH_ORIG: usize = 0x01b9_6760;
const RVA_SCRIPT_DB_MAP_GROUPS: usize = 0x09e2_4948;
const RVA_SCRIPT_DB_MAP_TABLE: usize = 0x09e2_4950;
const RVA_FWUI_DATABINDING_MGR: usize = 0x09e2_4da8;
const RVA_SCRIPT_REFLECTION_MGR: usize = 0x09e2_4db0;
const RVA_EXE_IMAGE_SIZE: usize = 0x0b06_d000;

// Native Script GC & DataBinding RVAs (verified via disassembly)
const RVA_ALLOC_SCRIPT_OBJECT: usize = 0x0536_9240;
const RVA_DATABINDING_BUILD_KEY: usize = 0x0038_77d0;
const RVA_DATABINDING_MARK_DIRTY: usize = 0x0078_7a70;
const RVA_SCRIPT_VM_SCOPE_ENTER: usize = 0x0064_4b10;
const RVA_SCRIPT_VM_SCOPE_LEAVE: usize = 0x0064_4920;
const RVA_SCRIPT_GC_SAFEPOINT_ENTER: usize = 0x0064_4ef0;
const RVA_SCRIPT_GC_SAFEPOINT_LEAVE: usize = 0x0064_5130;
const RVA_GC_YOUNG_START: usize = 0x0abc_e178;
const RVA_GC_HEAP_BASE: usize = 0x0abc_e1e8;
const RVA_GC_CARD_TABLE: usize = 0x0abc_e1f8;

// Native UIApp lifecycle RVAs (verified via disassembly)
const RVA_GET_UIAPP_MGR: usize = 0x05f1_83a0;
const RVA_INIT_LAUNCH_PAYLOAD: usize = 0x0230_9db0;
const RVA_LAUNCH_UIAPP_BY_HASH: usize = 0x0230_98a0;

// ============================================================================
// Verified JOAAT Hashes & Custom Disjoint App ID
// ============================================================================

pub const HASH_UI_HOMESCREEN_APP_CS: u32 = 0x5af9_e133;
pub const HASH_UI_HOMESCREEN_APP_LO: u32 = 0x1ad4_5a82;
pub const HASH_DYN_APP_LIST_CS: u32 = 0x5bb4_c195;
pub const HASH_DYN_APP_LIST_LO: u32 = 0x2a26_ed08;
pub const HASH_FOCUSED_APP_LABEL_CS: u32 = 0xd1dd_b326;
pub const HASH_FOCUSED_APP_LABEL_LO: u32 = 0x8d02_158e;
pub const HASH_NARRATION_LABEL_CS: u32 = 0xc76b_4d6f;
pub const HASH_FOCUSED_INDEX_CS: u32 = 0x0992_be21;
pub const HASH_FOCUSED_INDEX_LO: u32 = 0xaf3c_12ed;
pub const HASH_LAUNCH_FOCUSED_APP_CS: u32 = 0x9c7d_ad63;
pub const HASH_LAUNCH_FOCUSED_APP_LO: u32 = 0xe15d_e0a1;
pub const HASH_TEMP_EXIT_SCREEN_LO: u32 = 0xde4d_21cb;
pub const HASH_CELLPHONE_CS: u32 = 0xf8b7_61ce;
pub const HASH_CELLPHONE_LO: u32 = 0xc44a_10d7;
pub const HASH_SHOW_APP_NAME_CS: u32 = 0xfc9c_5015;
pub const HASH_SHOW_APP_NAME_LO: u32 = 0x3c6f_d0f3;
pub const HASH_EV_ITEM_FOCUSED: u32 = 0x9847_50e7;
pub const HASH_EV_ITEM_UNFOCUSED: u32 = 0xda4d_50f6;
pub const HASH_EV_ITEM_SELECTED: u32 = 0xb841_988c;
pub const HASH_SETTINGS_MENU_APP: u32 = 0x7241_7e17;
pub const HASH_APP_TILE_CS: u32 = 0x3559_9aa9;
pub const HASH_CELLPHONE_APP_ID_CS: u32 = 0x6f05_0917;
pub const HASH_CELLPHONE_APP_ID_LO: u32 = 0x3aff_9d00;
pub const HASH_APP_TILED_TEX_ID_CS: u32 = 0xb650_aea9;
pub const HASH_IS_APP_ENABLED_CS: u32 = 0xea35_08ca;
pub const HASH_NOTIF_VISIBLE_CS: u32 = 0xf43e_b017;
pub const HASH_LIST_ITEM_DATA_FIELD: u32 = 0xbe9e_0d90;

// Verified JOAAT hashes for `data.rpf:602#824` (`character_switch` HUD portrait highlight bindings):
//   - `UiHudDataProvider._characterSwitchData._jasonHighlighted` (bool, rage__fwuiBoolHashValueConversion)
//   - `UiHudDataProvider._characterSwitchData._luciaHighlighted` (bool, rage__fwuiBoolHashValueConversion)
pub const HASH_UI_HUD_DATA_PROVIDER_CS: u32 = 0xc725_8f1e;
pub const HASH_UI_HUD_DATA_PROVIDER_LO: u32 = 0x67ba_ad20;
pub const HASH_CHARACTER_SWITCH_DATA_CS: u32 = 0x376f_ec68;
pub const HASH_CHARACTER_SWITCH_DATA_LO: u32 = 0x7d49_096a;
pub const HASH_JASON_HIGHLIGHTED_CS: u32 = 0xe00f_8301;
pub const HASH_JASON_HIGHLIGHTED_LO: u32 = 0xc5a8_3060;
pub const HASH_LUCIA_HIGHLIGHTED_CS: u32 = 0x5b48_4dc8;
pub const HASH_LUCIA_HIGHLIGHTED_LO: u32 = 0x2c9f_27f4;
pub const HASH_JASON_STATE_CS: u32 = 0x07a1_dcf2;
pub const HASH_JASON_STATE_LO: u32 = 0xb0d5_618c;
pub const HASH_LUCIA_STATE_CS: u32 = 0x736b_a9b8;
pub const HASH_LUCIA_STATE_LO: u32 = 0x374b_2f0a;
pub const HASH_VISIBLE_SWITCH_CHARS_CS: u32 = 0x660d_8c9f;
pub const HASH_VISIBLE_SWITCH_CHARS_LO: u32 = 0xb78d_6f60;

pub const PATH_JASON_HIGHLIGHTED_CS: [u32; 3] = [
    HASH_UI_HUD_DATA_PROVIDER_CS,
    HASH_CHARACTER_SWITCH_DATA_CS,
    HASH_JASON_HIGHLIGHTED_CS,
];
pub const PATH_LUCIA_HIGHLIGHTED_CS: [u32; 3] = [
    HASH_UI_HUD_DATA_PROVIDER_CS,
    HASH_CHARACTER_SWITCH_DATA_CS,
    HASH_LUCIA_HIGHLIGHTED_CS,
];

/// Disjoint `_cellphoneAppId` for our native Phone `"Mod"` app tile.
pub const HASH_APP_MODS: u32 = 0x7F20_AA01;

// ============================================================================
// Native `UiScriptEvent24` Layout (verified at 0x01b96570 / 0x04035020 / 0x011cf120 / 0x04035030)
// ============================================================================

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UiScriptEvent24 {
    pub event_type: u32,  // +0x00: ITEM_FOCUSED (0x984750e7), ITEM_UNFOCUSED (0xda4d50f6), ITEM_SELECTED (0xb841988c)
    pub source_hash: u32, // +0x04: widget / screen hash
    pub hash_param: u32,  // +0x08: _cellphoneAppId or HashParameter (LaunchFocusedApp)
    pub pad_0c: u32,      // +0x0c
    pub int_param: u32,   // +0x10: optional list index / int payload
    pub pad_14: u32,      // +0x14
}

// ============================================================================
// Native `UiAppLaunchPayload` Layout (verified at 0x02309db0 / 0x023099c0 / 0x02350ee0)
// ============================================================================

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UiAppLaunchPayload {
    pub has_start_cat: u32,    // +0x00: non-zero triggers SettingsMenuApp::OnLaunch SetStartCategory
    pub start_cat_hash: u32,   // +0x04: category hash (`CAT_MODS_SETTING = 0x7F20_0000`)
    pub reserved_08: u32,      // +0x08
    pub start_sub_hash: u32,   // +0x0c: optional sub-setting hash (`0`)
    pub reserved_10: u64,      // +0x10
    pub entry_point_hash: u32, // +0x18: `"default"` (`0`)
    pub reserved_1c: u32,      // +0x1c: padding to 32B
}

impl UiAppLaunchPayload {
    pub const fn for_mods_settings() -> Self {
        Self {
            has_start_cat: 1,
            start_cat_hash: CAT_MODS_SETTING,
            reserved_08: 0,
            start_sub_hash: 0,
            reserved_10: 0,
            entry_point_hash: 0,
            reserved_1c: 0,
        }
    }
}

// ============================================================================
// Pure Event State Machine (Unit-Testable)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhoneEventDecision {
    Forward,
    ConsumeFocusMod,
    ConsumeUnfocusMod,
    ConsumeLaunchMods,
}

#[inline]
fn is_cellphone_channel(ch: u32) -> bool {
    ch == HASH_CELLPHONE_LO || ch == HASH_CELLPHONE_CS
}

#[inline]
fn is_launch_focused_app_ev(ev: &UiScriptEvent24) -> bool {
    ev.hash_param == HASH_LAUNCH_FOCUSED_APP_LO
        || ev.hash_param == HASH_LAUNCH_FOCUSED_APP_CS
        || ev.source_hash == HASH_LAUNCH_FOCUSED_APP_LO
        || ev.source_hash == HASH_LAUNCH_FOCUSED_APP_CS
}

/// Decides how `uiFocusedScriptEventBehavior::SendFocusEvent` (`0x0233a7bf -> 0x01b96760`)
/// handles a `CELLPHONE` `ITEM_FOCUSED` / `ITEM_UNFOCUSED` script event.
pub fn decide_focus_script_event(
    ch: u32,
    ev: &UiScriptEvent24,
    mod_tile_focused: &mut bool,
) -> PhoneEventDecision {
    if !is_cellphone_channel(ch) {
        return PhoneEventDecision::Forward;
    }
    if ev.event_type == HASH_EV_ITEM_FOCUSED {
        if ev.hash_param == HASH_APP_MODS {
            *mod_tile_focused = true;
            PhoneEventDecision::ConsumeFocusMod
        } else {
            *mod_tile_focused = false;
            PhoneEventDecision::Forward
        }
    } else if ev.event_type == HASH_EV_ITEM_UNFOCUSED && ev.hash_param == HASH_APP_MODS {
        *mod_tile_focused = false;
        PhoneEventDecision::ConsumeUnfocusMod
    } else {
        PhoneEventDecision::Forward
    }
}

/// Decides how `ScriptEventOp::Execute` (`0x022f8f90 -> 0x01b96760`) handles a
/// `CELLPHONE` `ITEM_SELECTED` (`LaunchFocusedApp`) script event.
pub fn decide_script_event_op(
    ch: u32,
    ev: &UiScriptEvent24,
    mod_tile_focused: &mut bool,
) -> PhoneEventDecision {
    if is_cellphone_channel(ch)
        && *mod_tile_focused
        && ev.event_type == HASH_EV_ITEM_SELECTED
        && is_launch_focused_app_ev(ev)
    {
        *mod_tile_focused = false;
        PhoneEventDecision::ConsumeLaunchMods
    } else {
        PhoneEventDecision::Forward
    }
}

// ============================================================================
// Runtime State & Fast Atomics
// ============================================================================

static PHONE_PROBE_ENABLED: AtomicBool = AtomicBool::new(false);
static PHONE_ACTIVE_WORK: AtomicBool = AtomicBool::new(false);
static EXE_BASE_CACHE: AtomicUsize = AtomicUsize::new(0);
static SCRIPT_VM_IDX: AtomicU32 = AtomicU32::new(4); // 4 == NO_VM until captured in BindScriptClassToUI

#[inline]
pub fn is_enabled() -> bool {
    PHONE_PROBE_ENABLED.load(Ordering::Relaxed)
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

pub fn init() {
    let enabled = std::env::var("GTA6_DIAG_PHONE_PROBE").is_ok_and(|v| v.trim() == "1");
    PHONE_PROBE_ENABLED.store(enabled, Ordering::Release);
    if enabled {
        crate::pc_mods::enable_frame_poll_for_diag();
        let _ = phone_state();
        pc_log!(
            "[PHONE_PROBE] ENABLED (GTA6_DIAG_PHONE_PROBE=1): dumping UiHomeScreenApp reflection fields & live _homeScreenDynamicAppList"
        );
    }
}

pub fn is_phone_interest_hash(h: u32) -> Option<&'static str> {
    match h {
        HASH_UI_HOMESCREEN_APP_CS | HASH_UI_HOMESCREEN_APP_LO => Some("UiHomeScreenApp"),
        HASH_DYN_APP_LIST_CS | HASH_DYN_APP_LIST_LO => Some("_homeScreenDynamicAppList"),
        HASH_FOCUSED_APP_LABEL_CS | HASH_FOCUSED_APP_LABEL_LO => {
            Some("_appHomeScreenFocusedAppLabel")
        }
        HASH_NARRATION_LABEL_CS => Some("_appNarrationLabel"),
        HASH_FOCUSED_INDEX_CS | HASH_FOCUSED_INDEX_LO => Some("_focusedIndex"),
        HASH_LAUNCH_FOCUSED_APP_CS | HASH_LAUNCH_FOCUSED_APP_LO => Some("LaunchFocusedApp"),
        HASH_CELLPHONE_CS | HASH_CELLPHONE_LO => Some("CELLPHONE"),
        HASH_APP_TILE_CS => Some("app_tile"),
        HASH_CELLPHONE_APP_ID_CS | HASH_CELLPHONE_APP_ID_LO => Some("_cellphoneAppId"),
        HASH_APP_TILED_TEX_ID_CS => Some("_appTiledTextureId"),
        HASH_IS_APP_ENABLED_CS => Some("_isAppEnabled"),
        HASH_NOTIF_VISIBLE_CS => Some("_notificationVisible"),
        HASH_SHOW_APP_NAME_CS | HASH_SHOW_APP_NAME_LO => Some("_showAppName"),
        HASH_UI_HUD_DATA_PROVIDER_CS | HASH_UI_HUD_DATA_PROVIDER_LO => Some("UiHudDataProvider"),
        HASH_CHARACTER_SWITCH_DATA_CS | HASH_CHARACTER_SWITCH_DATA_LO => {
            Some("_characterSwitchData")
        }
        HASH_JASON_HIGHLIGHTED_CS | HASH_JASON_HIGHLIGHTED_LO => Some("_jasonHighlighted"),
        HASH_LUCIA_HIGHLIGHTED_CS | HASH_LUCIA_HIGHLIGHTED_LO => Some("_luciaHighlighted"),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CharSwitchHighlightLeafOffsets {
    pub jason_hl_off: usize,
    pub lucia_hl_off: usize,
    pub jason_state_off: Option<usize>,
    pub lucia_state_off: Option<usize>,
    pub visible_chars_off: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CharSwitchLayout {
    sw_field_off: usize,
    is_ref_obj: bool,
    leaf: CharSwitchHighlightLeafOffsets,
}

/// Resolves `_jasonHighlighted` / `_luciaHighlighted` (and optional diagnostic state fields)
/// from a RAGE9 `ScriptReflectionMgr` field list. `base_hdr` is `8` for heap GC objects
/// (`[type_desc_ptr(8B), fields...]`) or `0` for inline value structs embedded in a parent object.
pub fn resolve_char_switch_leaf_offsets(
    fields: &[(u32, u32, u32, u32)],
    base_hdr: usize,
    max_size: usize,
) -> Option<CharSwitchHighlightLeafOffsets> {
    let mut jason_hl_off: Option<usize> = None;
    let mut lucia_hl_off: Option<usize> = None;
    let mut jason_state_off: Option<usize> = None;
    let mut lucia_state_off: Option<usize> = None;
    let mut visible_chars_off: Option<usize> = None;
    for &(fh, foff, _, _) in fields {
        let off = base_hdr.saturating_add(foff as usize);
        if off >= max_size {
            continue;
        }
        match fh {
            HASH_JASON_HIGHLIGHTED_CS | HASH_JASON_HIGHLIGHTED_LO => jason_hl_off = Some(off),
            HASH_LUCIA_HIGHLIGHTED_CS | HASH_LUCIA_HIGHLIGHTED_LO => lucia_hl_off = Some(off),
            HASH_JASON_STATE_CS | HASH_JASON_STATE_LO if off + 4 <= max_size => {
                jason_state_off = Some(off);
            }
            HASH_LUCIA_STATE_CS | HASH_LUCIA_STATE_LO if off + 4 <= max_size => {
                lucia_state_off = Some(off);
            }
            HASH_VISIBLE_SWITCH_CHARS_CS | HASH_VISIBLE_SWITCH_CHARS_LO
                if off + 4 <= max_size =>
            {
                visible_chars_off = Some(off);
            }
            _ => {}
        }
    }
    Some(CharSwitchHighlightLeafOffsets {
        jason_hl_off: jason_hl_off?,
        lucia_hl_off: lucia_hl_off?,
        jason_state_off,
        lucia_state_off,
        visible_chars_off,
    })
}

/// Maps a high-level `PortraitHighlightCmd` to the desired `(_jasonHighlighted, _luciaHighlighted)`
/// boolean bytes (`0`/`1`), or `None` when idle (`Inactive`).
#[inline]
pub fn desired_portrait_highlight_bytes(
    cmd: crate::pc_kbm::PortraitHighlightCmd,
) -> Option<(u8, u8)> {
    use crate::pc_kbm::PortraitHighlightCmd;
    match cmd {
        PortraitHighlightCmd::Inactive => None,
        PortraitHighlightCmd::HighlightJason => Some((1, 0)),
        PortraitHighlightCmd::HighlightLucia => Some((0, 1)),
        PortraitHighlightCmd::Clear => Some((0, 0)),
    }
}

/// Pure transition helper: updates `cur_jason` / `cur_lucia` only when they differ from desired
/// and returns `(dirty_jason, dirty_lucia)` to avoid redundant `g_fwuiDataBinding` notifications.
#[inline]
pub fn apply_portrait_highlight_bytes(
    cur_jason: &mut u8,
    cur_lucia: &mut u8,
    cmd: crate::pc_kbm::PortraitHighlightCmd,
) -> (bool, bool) {
    let Some((want_j, want_l)) = desired_portrait_highlight_bytes(cmd) else {
        return (false, false);
    };
    let dirty_j = *cur_jason != want_j;
    let dirty_l = *cur_lucia != want_l;
    if dirty_j {
        *cur_jason = want_j;
    }
    if dirty_l {
        *cur_lucia = want_l;
    }
    (dirty_j, dirty_l)
}

static HUD_HIGHLIGHT_PENDING_CLEAR: AtomicBool = AtomicBool::new(false);
static HUD_CHAR_SWITCH_BOUND: AtomicBool = AtomicBool::new(false);

/// Thread-safe request to clear `_jasonHighlighted` / `_luciaHighlighted` on the next
/// Main Update Thread tick (safe to call from WndProc focus-loss / `reset()` paths).
pub fn request_character_switch_highlight_clear() {
    HUD_HIGHLIGHT_PENDING_CLEAR.store(true, Ordering::Release);
}

/// Lock-free query: true once `UiHudDataProvider._characterSwitchData` has been dynamically
/// resolved on the active save so `PartnerMenuController` knows native highlight bytes directly
/// drive `story000#r366` `0x30fb27` on `42` release (avoiding redundant `41` inversion pulses).
#[inline]
pub fn is_character_switch_highlight_bound() -> bool {
    HUD_CHAR_SWITCH_BOUND.load(Ordering::Acquire)
}

/// Read-only fast probe called while the Partner Menu (`42`) is open so `CharSwitchLayout` is
/// resolved before the player even moves the mouse (zero writes to `_jasonHighlighted`/`_luciaHighlighted`).
pub fn ensure_character_switch_highlight_bound_on_game_thread(diag_on: bool) -> bool {
    if HUD_CHAR_SWITCH_BOUND.load(Ordering::Acquire) {
        return true;
    }
    let base = exe_base();
    if base == 0 {
        return false;
    }
    let Some(vm_idx) = active_script_vm_idx() else {
        return false;
    };
    let (cached_hud_sobj, mut layout_opt) = {
        let st = phone_state().lock();
        (st.last_hud_sobj, st.char_switch_layout)
    };
    let _scope = unsafe { ScriptVmGcScope::enter(base, vm_idx) };
    let hud_sobj = resolve_live_hud_provider_sobj(base, cached_hud_sobj);
    if hud_sobj == 0 {
        return false;
    }
    if layout_opt.is_none() {
        if let Some(resolved) = resolve_char_switch_layout_in_scope(base, hud_sobj, diag_on) {
            phone_state().lock().char_switch_layout = Some(resolved);
            layout_opt = Some(resolved);
        } else {
            return false;
        }
    }
    let layout = layout_opt.unwrap();
    let sw_base = if layout.is_ref_obj {
        if !is_readable_range(hud_sobj + layout.sw_field_off, 8) {
            return false;
        }
        let ptr = unsafe { *((hud_sobj + layout.sw_field_off) as *const usize) };
        if !is_heap_ptr(base, ptr) {
            return false;
        }
        ptr
    } else {
        hud_sobj + layout.sw_field_off
    };
    if is_readable_range(sw_base + layout.leaf.jason_hl_off, 1)
        && is_readable_range(sw_base + layout.leaf.lucia_hl_off, 1)
    {
        HUD_CHAR_SWITCH_BOUND.store(true, Ordering::Release);
        true
    } else {
        false
    }
}

#[derive(Clone, Copy, Debug)]
struct HomeScreenOffsets {
    dyn_list_off: usize,
    focused_label_off: usize,
    narration_label_off: usize,
    show_app_name_off: usize,
}

impl Default for HomeScreenOffsets {
    fn default() -> Self {
        // Verified live in RX 9070 p3_phone_probe_v5/v6 (`sobj + 8 + refl_off`)
        Self {
            dyn_list_off: 0x30,
            focused_label_off: 0x4c,
            narration_label_off: 0x50,
            show_app_name_off: 0x98,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct AppTileOffsets {
    app_id_off: usize,
    enabled_off: Option<usize>,
    notif_off: Option<usize>,
    tex_id_off: Option<usize>,
}

struct PhoneRuntimeState {
    // Production native Phone "Mod" App state
    was_phone_open_game: bool,
    inject_armed: bool,
    last_seen_list_size: u32,
    stable_ticks: u32,
    mod_tile_focused: bool,
    focus_assert_ticks: u32,
    pending_launch_settings: bool,
    pending_launch_elapsed_ticks: u32,
    last_homescreen_sobj: usize,
    hs_offsets: HomeScreenOffsets,
    hs_offsets_resolved: bool,
    // Native Character Switch HUD portrait highlight state (`UiHudDataProvider._characterSwitchData`)
    last_hud_sobj: usize,
    char_switch_layout: Option<CharSwitchLayout>,
    char_switch_diag_dumped: bool,
    // Default-OFF diagnostic probe state (`GTA6_DIAG_PHONE_PROBE=1`)
    t0: Instant,
    was_phone_open_diag: bool,
    phone_open_ms: u64,
    post_open_dumped: bool,
    bind_log_budget: u32,
    evq_log_budget: u32,
}

impl PhoneRuntimeState {
    fn new() -> Self {
        Self {
            was_phone_open_game: false,
            inject_armed: false,
            last_seen_list_size: 0,
            stable_ticks: 0,
            mod_tile_focused: false,
            focus_assert_ticks: 0,
            pending_launch_settings: false,
            pending_launch_elapsed_ticks: 0,
            last_homescreen_sobj: 0,
            hs_offsets: HomeScreenOffsets::default(),
            hs_offsets_resolved: false,
            last_hud_sobj: 0,
            char_switch_layout: None,
            char_switch_diag_dumped: false,
            t0: Instant::now(),
            was_phone_open_diag: false,
            phone_open_ms: 0,
            post_open_dumped: false,
            bind_log_budget: 64,
            evq_log_budget: 256,
        }
    }

    fn has_pending_work(&self) -> bool {
        self.inject_armed
            || self.focus_assert_ticks > 0
            || self.pending_launch_settings
            || self.was_phone_open_game
    }
}

static PHONE_STATE: OnceLock<Mutex<PhoneRuntimeState>> = OnceLock::new();

fn phone_state() -> &'static Mutex<PhoneRuntimeState> {
    PHONE_STATE.get_or_init(|| Mutex::new(PhoneRuntimeState::new()))
}

// ============================================================================
// Safe Memory & RAGE9 Reflection / SwissTable Helpers
// ============================================================================

fn is_readable_range(addr: usize, len: usize) -> bool {
    if addr < 0x10000 || len == 0 {
        return false;
    }
    let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let sz = unsafe {
        VirtualQuery(
            addr as *const c_void,
            &mut mbi,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if sz == 0 || mbi.State != MEM_COMMIT {
        return false;
    }
    if (mbi.Protect & (PAGE_NOACCESS | PAGE_GUARD)) != 0 {
        return false;
    }
    let region_end = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
    addr.saturating_add(len) <= region_end
}

fn hex_u32_words(addr: usize, num_dwords: usize) -> String {
    let bytes = num_dwords * 4;
    if !is_readable_range(addr, bytes) {
        return "<unreadable>".to_owned();
    }
    let mut s = String::with_capacity(num_dwords * 11);
    for i in 0..num_dwords {
        if i > 0 {
            s.push(' ');
        }
        let v = unsafe { *((addr + i * 4) as *const u32) };
        let _ = std::fmt::Write::write_fmt(&mut s, format_args!("{v:08x}"));
    }
    s
}

/// Pure read-only decoder for RAGE9 `0x190`-byte SwissTable groups (`0x09e24948` / `0x09e24da8`):
/// 16 control bytes + 16 × 24-byte slots `{ u32 root_hash, u32 pad, usize container_ptr, usize ctrl_block }`.
pub fn scan_swisstable_group_0x190(group_bytes: &[u8; 0x190], out: &mut Vec<(u32, usize, usize)>) {
    for slot in 0..16usize {
        if (group_bytes[slot] & 0x80) == 0 {
            let off = 0x10 + slot * 0x18;
            let key_hash = u32::from_le_bytes([
                group_bytes[off],
                group_bytes[off + 1],
                group_bytes[off + 2],
                group_bytes[off + 3],
            ]);
            let ptr = usize::from_le_bytes([
                group_bytes[off + 8],
                group_bytes[off + 9],
                group_bytes[off + 10],
                group_bytes[off + 11],
                group_bytes[off + 12],
                group_bytes[off + 13],
                group_bytes[off + 14],
                group_bytes[off + 15],
            ]);
            let ctrl_blk = usize::from_le_bytes([
                group_bytes[off + 16],
                group_bytes[off + 17],
                group_bytes[off + 18],
                group_bytes[off + 19],
                group_bytes[off + 20],
                group_bytes[off + 21],
                group_bytes[off + 22],
                group_bytes[off + 23],
            ]);
            if key_hash != 0 || ptr != 0 {
                out.push((key_hash, ptr, ctrl_blk));
            }
        }
    }
}

/// Pure read-only decoder for RAGE9 `0x210`-byte ScriptReflection field SwissTable groups:
/// 16 control bytes + 16 × 32-byte slots `{ u32 field_hash, u32 pad, usize owner, u32 field_off, u32 pad, u32 type_hash, u32 flags }`.
pub fn scan_refl_fields_0x210(
    group_bytes: &[u8; 0x210],
    out: &mut Vec<(u32, u32, u32, u32)>,
) {
    for slot in 0..16usize {
        if (group_bytes[slot] & 0x80) == 0 {
            let off = 0x10 + slot * 0x20;
            let field_hash = u32::from_le_bytes([
                group_bytes[off],
                group_bytes[off + 1],
                group_bytes[off + 2],
                group_bytes[off + 3],
            ]);
            let field_off = u32::from_le_bytes([
                group_bytes[off + 16],
                group_bytes[off + 17],
                group_bytes[off + 18],
                group_bytes[off + 19],
            ]);
            let type_hash = u32::from_le_bytes([
                group_bytes[off + 24],
                group_bytes[off + 25],
                group_bytes[off + 26],
                group_bytes[off + 27],
            ]);
            let flags = u32::from_le_bytes([
                group_bytes[off + 28],
                group_bytes[off + 29],
                group_bytes[off + 30],
                group_bytes[off + 31],
            ]);
            if field_hash != 0 {
                out.push((field_hash, field_off, type_hash, flags));
            }
        }
    }
}

fn read_swisstable_0x190(group_count: u32, table_ptr: usize) -> Vec<(u32, usize, usize)> {
    let mut all = Vec::new();
    if group_count == 0 || table_ptr < 0x10000 {
        return all;
    }
    let max_groups = (group_count as usize).min(2048);
    for g in 0..max_groups {
        let grp_addr = table_ptr.saturating_add(g.saturating_mul(0x190));
        if !is_readable_range(grp_addr, 0x190) {
            break;
        }
        let grp_ref = unsafe { &*(grp_addr as *const [u8; 0x190]) };
        scan_swisstable_group_0x190(grp_ref, &mut all);
    }
    all
}

fn is_heap_ptr(base: usize, p: usize) -> bool {
    if p < 0x0001_0000 || p >= 0x0000_7FFF_FFFF_0000 || (p & 7) != 0 {
        return false;
    }
    if p >= base && p < base.saturating_add(RVA_EXE_IMAGE_SIZE) {
        return false;
    }
    is_readable_range(p, 0x20)
}

fn query_script_refl_fields(base: usize, type_id: u32) -> Vec<(u32, u32, u32, u32)> {
    let mut fields = Vec::new();
    if type_id == 0 || !is_readable_range(base + RVA_SCRIPT_REFLECTION_MGR, 8) {
        return fields;
    }
    let mgr = unsafe { *((base + RVA_SCRIPT_REFLECTION_MGR) as *const usize) };
    if !is_readable_range(mgr, 8) {
        return fields;
    }
    let vt = unsafe { *(mgr as *const usize) };
    if !is_readable_range(vt, 0x28) {
        return fields;
    }
    let get_cls_fn = unsafe { *((vt + 0x18) as *const usize) };
    if get_cls_fn < base || get_cls_fn >= base + RVA_EXE_IMAGE_SIZE {
        return fields;
    }
    type FnGetCls = unsafe extern "C" fn(usize, u32) -> usize;
    let f: FnGetCls = unsafe { std::mem::transmute(get_cls_fn) };
    let refl = unsafe { f(mgr, type_id) };
    if !is_readable_range(refl, 0x20) {
        return fields;
    }
    let grp_cnt = unsafe { *(refl as *const u32) } as usize;
    let tbl_ptr = unsafe { *((refl + 0x10) as *const usize) };
    for g in 0..grp_cnt.min(16) {
        let addr = tbl_ptr.saturating_add(g * 0x210);
        if !is_readable_range(addr, 0x210) {
            break;
        }
        let grp = unsafe { &*(addr as *const [u8; 0x210]) };
        scan_refl_fields_0x210(grp, &mut fields);
    }
    fields.sort_by_key(|&(_, off, _, _)| off);
    fields
}

/// Resolves a RAGE9 Script GC strong handle (`*(u32*)(ctr + 0x4c0)`, bit 31 set) to its
/// current live heap object pointer while already inside `ScriptVmGcScope`.
/// Exact match to `0x0154100f..0x0154104c`.
unsafe fn resolve_gc_handle_in_scope(gc_handle: u32) -> usize {
    if (gc_handle as i32) >= 0 {
        return 0;
    }
    let tls_arr: usize;
    unsafe {
        std::arch::asm!(
            "mov {out}, gs:[0x58]",
            out = lateout(reg) tls_arr,
            options(nostack, readonly, preserves_flags),
        );
    }
    if tls_arr < 0x10000 {
        return 0;
    }
    let tls0 = unsafe { *(tls_arr as *const usize) };
    if tls0 < 0x10000 {
        return 0;
    }
    let gc_ctx = unsafe { *((tls0 + 0x1470) as *const usize) };
    if !is_readable_range(gc_ctx, 0x1a00) {
        return 0;
    }
    let bucket = (gc_handle & 0xf) as usize;
    let index = ((gc_handle >> 4) & 0xffff) as usize;
    let bucket_off = bucket * 0x40;
    let tbl_base = unsafe { *((gc_ctx + bucket_off + 0x1590) as *const usize) };
    let stride = unsafe { *((gc_ctx + bucket_off + 0x159c) as *const u32) } as usize;
    if tbl_base < 0x10000 || stride == 0 {
        return 0;
    }
    let slot_addr = tbl_base.saturating_add(index.saturating_mul(stride));
    if !is_readable_range(slot_addr, 8) {
        return 0;
    }
    let raw = unsafe { *(slot_addr as *const u64) };
    (raw & 0x00ff_ffff_ffff_ffff) as usize
}

fn find_live_homescreen_ctr_and_handle(base: usize) -> (usize, u32) {
    // Scan 0x09e24948 (0x190B SwissTable) for HASH_UI_HOMESCREEN_APP_CS (`0x5af9e133`).
    // Container pointer in table is `ctr` (`vt_rva = 0x61ab800`):
    // `[ctr + 0x4c0]` is the 32-bit Script GC strong handle (resolved by `0x01540fd0`),
    // and `[ctr + 0x4c8]` is non-zero while bound.
    if !is_readable_range(base + RVA_SCRIPT_DB_MAP_GROUPS, 16) {
        return (0, 0);
    }
    let grp_cnt = unsafe { *((base + RVA_SCRIPT_DB_MAP_GROUPS) as *const u32) };
    let tbl_ptr = unsafe { *((base + RVA_SCRIPT_DB_MAP_TABLE) as *const usize) };
    for (root_hash, ctr_ptr, _) in read_swisstable_0x190(grp_cnt, tbl_ptr) {
        if root_hash == HASH_UI_HOMESCREEN_APP_CS || root_hash == HASH_UI_HOMESCREEN_APP_LO {
            if is_readable_range(ctr_ptr + 0x4c0, 12) {
                let bound_flag = unsafe { *((ctr_ptr + 0x4c8) as *const u32) };
                let gc_handle = unsafe { *((ctr_ptr + 0x4c0) as *const u32) };
                if bound_flag != 0 && gc_handle != 0 {
                    return (ctr_ptr, gc_handle);
                }
            }
        }
    }
    (0, 0)
}

/// Resolves the current live `UiHomeScreenApp` GC object pointer while inside `ScriptVmGcScope`.
/// Always prefers the moving-GC-safe strong handle at `[ctr + 0x4c0]`.
fn resolve_live_homescreen_sobj(base: usize, cached: usize) -> usize {
    let (_, gc_handle) = find_live_homescreen_ctr_and_handle(base);
    if gc_handle != 0 {
        let live = unsafe { resolve_gc_handle_in_scope(gc_handle) };
        if is_heap_ptr(base, live) {
            return live;
        }
    }
    if is_heap_ptr(base, cached) {
        cached
    } else {
        0
    }
}

fn read_script_obj_meta(obj: usize) -> Option<(usize, u32, usize)> {
    if !is_readable_range(obj, 0x10) {
        return None;
    }
    let td = unsafe { *(obj as *const usize) };
    if !is_readable_range(td, 0x80) {
        return None;
    }
    let tid = unsafe { *((td + 0x18) as *const u32) };
    let struct_sz = unsafe { *((td + 0x70) as *const u16) } as usize;
    if struct_sz == 0 || struct_sz > 0x1000 {
        return None;
    }
    Some((td, tid, struct_sz))
}

/// RAGE9 generational GC card-marking write barrier (exact match to `0x0133bc6f..0x0133bd56`).
unsafe fn gc_write_ptr(base: usize, slot_addr: usize, val: usize) {
    unsafe { *(slot_addr as *mut usize) = val };
    if val == 0 {
        return;
    }
    let young_start = unsafe { *((base + RVA_GC_YOUNG_START) as *const usize) };
    if val >= young_start && val <= young_start.saturating_add(0x1f_ffff) {
        let heap_base = unsafe { *((base + RVA_GC_HEAP_BASE) as *const usize) };
        let diff = slot_addr.wrapping_sub(heap_base);
        if diff < 0x100_0000 {
            let card_tbl = unsafe { *((base + RVA_GC_CARD_TABLE) as *const usize) };
            if card_tbl >= 0x10000 {
                unsafe { *((card_tbl + (diff >> 9)) as *mut u8) = 1 };
            }
        }
    }
}

unsafe fn alloc_script_object(base: usize, type_desc: usize) -> usize {
    type FnAllocObj = unsafe extern "C" fn(usize, usize) -> usize;
    let f: FnAllocObj = unsafe { std::mem::transmute(base + RVA_ALLOC_SCRIPT_OBJECT) };
    unsafe { f(type_desc, 0) }
}

/// Notifies Rockstar's native `g_fwuiDataBinding` (`0x09e24da8`) that an arbitrary dotted path
/// `[root_hash, ..., leaf_hash]` changed (exact match to `0x003877d0` + `0x00787a70`,
/// thread-safe via `db_mgr + 0x1a48` off-thread queue; call outside `ScriptVmGcScope`).
unsafe fn notify_fwui_databinding_slice(base: usize, path: &[u32]) {
    if path.len() < 2 || !is_readable_range(base + RVA_FWUI_DATABINDING_MGR, 8) {
        return;
    }
    let db_mgr = unsafe { *((base + RVA_FWUI_DATABINDING_MGR) as *const usize) };
    if db_mgr < 0x10000 {
        return;
    }
    type FnBuildKey = unsafe extern "C" fn(*mut [u32; 2], *const u32, usize);
    type FnMarkDirty = unsafe extern "C" fn(usize, *const [u32; 2]);
    let build_key: FnBuildKey = unsafe { std::mem::transmute(base + RVA_DATABINDING_BUILD_KEY) };
    let mark_dirty: FnMarkDirty = unsafe { std::mem::transmute(base + RVA_DATABINDING_MARK_DIRTY) };
    let mut key = [0u32; 2];
    unsafe {
        build_key(&mut key, path.as_ptr(), path.len());
        mark_dirty(db_mgr, &key);
    }
}

/// Notifies Rockstar's native `g_fwuiDataBinding` (`0x09e24da8`) that `root_hash.field_hash`
/// changed (exact match to `0x003877d0` + `0x00787a70`, thread-safe; call outside `ScriptVmGcScope`).
unsafe fn notify_fwui_databinding_path(base: usize, root_hash: u32, field_hash: u32) {
    let path = [root_hash, field_hash];
    unsafe { notify_fwui_databinding_slice(base, &path) };
}

fn find_live_script_root_ctr_and_handle(
    base: usize,
    hash_cs: u32,
    hash_lo: u32,
) -> (usize, u32) {
    if !is_readable_range(base + RVA_SCRIPT_DB_MAP_GROUPS, 16) {
        return (0, 0);
    }
    let grp_cnt = unsafe { *((base + RVA_SCRIPT_DB_MAP_GROUPS) as *const u32) };
    let tbl_ptr = unsafe { *((base + RVA_SCRIPT_DB_MAP_TABLE) as *const usize) };
    for (root_hash, ctr_ptr, _) in read_swisstable_0x190(grp_cnt, tbl_ptr) {
        if root_hash == hash_cs || root_hash == hash_lo {
            if is_readable_range(ctr_ptr + 0x4c0, 12) {
                let bound_flag = unsafe { *((ctr_ptr + 0x4c8) as *const u32) };
                let gc_handle = unsafe { *((ctr_ptr + 0x4c0) as *const u32) };
                if bound_flag != 0 && gc_handle != 0 {
                    return (ctr_ptr, gc_handle);
                }
            }
        }
    }
    (0, 0)
}

fn resolve_live_hud_provider_sobj(base: usize, cached: usize) -> usize {
    let (_, gc_handle) = find_live_script_root_ctr_and_handle(
        base,
        HASH_UI_HUD_DATA_PROVIDER_CS,
        HASH_UI_HUD_DATA_PROVIDER_LO,
    );
    if gc_handle != 0 {
        let live = unsafe { resolve_gc_handle_in_scope(gc_handle) };
        if is_heap_ptr(base, live) {
            return live;
        }
    }
    if is_heap_ptr(base, cached) {
        cached
    } else {
        0
    }
}

fn resolve_char_switch_layout_in_scope(
    base: usize,
    hud_sobj: usize,
    diag_on: bool,
) -> Option<CharSwitchLayout> {
    let (hud_td, _, hud_sz) = read_script_obj_meta(hud_sobj)?;
    let hud_fields = query_script_refl_fields_with_parents(base, hud_td);
    let mut sw_field: Option<(usize, u32)> = None;
    for &(fh, foff, fty, _) in &hud_fields {
        if fh == HASH_CHARACTER_SWITCH_DATA_CS || fh == HASH_CHARACTER_SWITCH_DATA_LO {
            let off = 8 + foff as usize;
            if off < 8 + hud_sz {
                sw_field = Some((off, fty));
                break;
            }
        }
    }
    let (sw_field_off, sw_ty_hash) = sw_field?;
    let sw_addr = hud_sobj + sw_field_off;

    // Case A: `_characterSwitchData` is a GC heap object reference (`usize` pointer).
    if is_readable_range(sw_addr, 8) {
        let cand_ptr = unsafe { *(sw_addr as *const usize) };
        if is_heap_ptr(base, cand_ptr) {
            if let Some((sub_td, sub_tid, sub_sz)) = read_script_obj_meta(cand_ptr) {
                let sub_fields = query_script_refl_fields_with_parents(base, sub_td);
                if let Some(leaf) = resolve_char_switch_leaf_offsets(&sub_fields, 8, 8 + sub_sz) {
                    if diag_on {
                        pc_log!(
                            "[KBM_DIAG] hud_highlight resolved mode=ref hud_sobj={hud_sobj:#x} sw_off=0x{sw_field_off:x} sub_obj={cand_ptr:#x} sub_tid={sub_tid:#010x} jason_off=0x{:x} lucia_off=0x{:x} jstate={:?} lstate={:?} vis={:?}",
                            leaf.jason_hl_off,
                            leaf.lucia_hl_off,
                            leaf.jason_state_off,
                            leaf.lucia_state_off,
                            leaf.visible_chars_off,
                        );
                    }
                    return Some(CharSwitchLayout {
                        sw_field_off,
                        is_ref_obj: true,
                        leaf,
                    });
                }
            }
        }
    }

    // Case B: `_characterSwitchData` is an inline embedded value struct inside `UiHudDataProvider`.
    if sw_ty_hash != 0 {
        let sub_fields = query_script_refl_fields(base, sw_ty_hash);
        let max_rem = (8 + hud_sz).saturating_sub(sw_field_off);
        if let Some(leaf) = resolve_char_switch_leaf_offsets(&sub_fields, 0, max_rem) {
            if diag_on {
                pc_log!(
                    "[KBM_DIAG] hud_highlight resolved mode=inline hud_sobj={hud_sobj:#x} sw_off=0x{sw_field_off:x} sw_ty={sw_ty_hash:#010x} jason_off=0x{:x} lucia_off=0x{:x} jstate={:?} lstate={:?} vis={:?}",
                    leaf.jason_hl_off,
                    leaf.lucia_hl_off,
                    leaf.jason_state_off,
                    leaf.lucia_state_off,
                    leaf.visible_chars_off,
                );
            }
            return Some(CharSwitchLayout {
                sw_field_off,
                is_ref_obj: false,
                leaf,
            });
        }
    }

    None
}

/// Applies native RAGE9 `UiHudDataProvider._characterSwitchData._jasonHighlighted` /
/// `_luciaHighlighted` updates on the Main Update Thread (inside `ScriptVmGcScope`) and marks
/// changed 3-segment paths dirty in `g_fwuiDataBinding` (`0x09e24da8`) outside GC scope.
/// Fast path when `cmd == Inactive` and no pending clear returns immediately in 1 branch (~1 ns).
pub fn poll_character_switch_highlight_on_game_thread(
    cmd: crate::pc_kbm::PortraitHighlightCmd,
    diag_on: bool,
) {
    use crate::pc_kbm::PortraitHighlightCmd;
    let effective_cmd = if cmd != PortraitHighlightCmd::Inactive {
        HUD_HIGHLIGHT_PENDING_CLEAR.store(false, Ordering::Release);
        cmd
    } else if HUD_HIGHLIGHT_PENDING_CLEAR.swap(false, Ordering::AcqRel) {
        PortraitHighlightCmd::Clear
    } else {
        return;
    };

    let base = exe_base();
    if base == 0 {
        return;
    }
    let Some(vm_idx) = active_script_vm_idx() else {
        return;
    };

    let (cached_hud_sobj, mut layout_opt, diag_dumped) = {
        let st = phone_state().lock();
        (
            st.last_hud_sobj,
            st.char_switch_layout,
            st.char_switch_diag_dumped,
        )
    };

    let (dirty_j, dirty_l) = {
        let _scope = unsafe { ScriptVmGcScope::enter(base, vm_idx) };
        let hud_sobj = resolve_live_hud_provider_sobj(base, cached_hud_sobj);
        if hud_sobj == 0 {
            if diag_on && !diag_dumped {
                let mut roots = Vec::new();
                if is_readable_range(base + RVA_SCRIPT_DB_MAP_GROUPS, 16) {
                    let grp_cnt = unsafe { *((base + RVA_SCRIPT_DB_MAP_GROUPS) as *const u32) };
                    let tbl_ptr = unsafe { *((base + RVA_SCRIPT_DB_MAP_TABLE) as *const usize) };
                    for (rh, _, _) in read_swisstable_0x190(grp_cnt, tbl_ptr) {
                        roots.push(format!("{rh:#010x}"));
                    }
                }
                phone_state().lock().char_switch_diag_dumped = true;
                pc_log!(
                    "[KBM_DIAG] hud_highlight UiHudDataProvider not bound yet (vm_idx={vm_idx}, db_roots=[{}])",
                    roots.join(",")
                );
            }
            return;
        }

        if layout_opt.is_none() {
            if let Some(resolved) = resolve_char_switch_layout_in_scope(base, hud_sobj, diag_on) {
                phone_state().lock().char_switch_layout = Some(resolved);
                layout_opt = Some(resolved);
            } else {
                if diag_on && !diag_dumped {
                    phone_state().lock().char_switch_diag_dumped = true;
                    pc_log!(
                        "[KBM_DIAG] hud_highlight layout resolution failed for hud_sobj={hud_sobj:#x}"
                    );
                }
                return;
            }
        }

        let layout = layout_opt.unwrap();
        let sw_base = if layout.is_ref_obj {
            if !is_readable_range(hud_sobj + layout.sw_field_off, 8) {
                return;
            }
            let ptr = unsafe { *((hud_sobj + layout.sw_field_off) as *const usize) };
            if !is_heap_ptr(base, ptr) {
                return;
            }
            ptr
        } else {
            hud_sobj + layout.sw_field_off
        };

        let j_addr = sw_base + layout.leaf.jason_hl_off;
        let l_addr = sw_base + layout.leaf.lucia_hl_off;
        if !is_readable_range(j_addr, 1) || !is_readable_range(l_addr, 1) {
            return;
        }
        HUD_CHAR_SWITCH_BOUND.store(true, Ordering::Release);

        unsafe {
            let mut j_val = *(j_addr as *const u8);
            let mut l_val = *(l_addr as *const u8);
            let prev_j = j_val;
            let prev_l = l_val;
            let (dj, dl) = apply_portrait_highlight_bytes(&mut j_val, &mut l_val, effective_cmd);
            if dj {
                *(j_addr as *mut u8) = j_val;
            }
            if dl {
                *(l_addr as *mut u8) = l_val;
            }
            if diag_on && (dj || dl) {
                let j_st = layout
                    .leaf
                    .jason_state_off
                    .filter(|&o| is_readable_range(sw_base + o, 4))
                    .map(|o| *((sw_base + o) as *const i32));
                let l_st = layout
                    .leaf
                    .lucia_state_off
                    .filter(|&o| is_readable_range(sw_base + o, 4))
                    .map(|o| *((sw_base + o) as *const i32));
                let vis = layout
                    .leaf
                    .visible_chars_off
                    .filter(|&o| is_readable_range(sw_base + o, 4))
                    .map(|o| *((sw_base + o) as *const i32));
                let sw_allow = if layout.is_ref_obj && is_readable_range(sw_base + 0x94, 1) {
                    Some(*((sw_base + 0x94) as *const u8))
                } else {
                    None
                };
                pc_log!(
                    "[KBM_DIAG] hud_highlight cmd={effective_cmd:?} jason={prev_j}->{j_val} lucia={prev_l}->{l_val} jstate={j_st:?} lstate={l_st:?} vis={vis:?} allow={sw_allow:?} sw_base={sw_base:#x}"
                );
            }
            (dj, dl)
        }
    };

    // Notify `g_fwuiDataBinding` cleanly outside `ScriptVmGcScope`.
    unsafe {
        if dirty_j {
            notify_fwui_databinding_slice(base, &PATH_JASON_HIGHLIGHTED_CS);
        }
        if dirty_l {
            notify_fwui_databinding_slice(base, &PATH_LUCIA_HIGHLIGHTED_CS);
        }
    }
}

#[inline]
unsafe fn read_current_tls_vm_idx() -> u32 {
    let tls_arr: usize;
    unsafe {
        std::arch::asm!(
            "mov {out}, gs:[0x58]",
            out = lateout(reg) tls_arr,
            options(nostack, readonly, preserves_flags),
        );
    }
    if tls_arr < 0x10000 {
        return 4;
    }
    let tls0 = unsafe { *(tls_arr as *const usize) };
    if tls0 < 0x10000 {
        return 4;
    }
    unsafe { *((tls0 + 0x1458) as *const u32) }
}

/// RAII wrapper around Rockstar's native C++ -> ScriptVM + GC safepoint scope
/// (`0x00644b10` EnterVM -> `0x00644ef0` EnterGC ... `0x00645130` LeaveGC -> `0x00644920` LeaveVM).
struct ScriptVmGcScope {
    base: usize,
    guard: [u32; 2],
}

impl ScriptVmGcScope {
    unsafe fn enter(base: usize, vm_idx: u32) -> Self {
        let mut s = Self {
            base,
            guard: [4, u32::MAX],
        };
        type FnEnterVm = unsafe extern "C" fn(*mut [u32; 2], u32);
        type FnEnterGc = unsafe extern "C" fn();
        let enter_vm: FnEnterVm =
            unsafe { std::mem::transmute(base + RVA_SCRIPT_VM_SCOPE_ENTER) };
        let enter_gc: FnEnterGc =
            unsafe { std::mem::transmute(base + RVA_SCRIPT_GC_SAFEPOINT_ENTER) };
        unsafe {
            enter_vm(&mut s.guard, vm_idx);
            enter_gc();
        }
        s
    }
}

impl Drop for ScriptVmGcScope {
    fn drop(&mut self) {
        type FnLeaveGc = unsafe extern "C" fn();
        type FnLeaveVm = unsafe extern "C" fn(*mut [u32; 2]);
        let leave_gc: FnLeaveGc =
            unsafe { std::mem::transmute(self.base + RVA_SCRIPT_GC_SAFEPOINT_LEAVE) };
        let leave_vm: FnLeaveVm =
            unsafe { std::mem::transmute(self.base + RVA_SCRIPT_VM_SCOPE_LEAVE) };
        unsafe {
            leave_gc();
            leave_vm(&mut self.guard);
        }
    }
}

fn query_script_refl_fields_with_parents(base: usize, start_td: usize) -> Vec<(u32, u32, u32, u32)> {
    let mut out = Vec::new();
    let mut cur_td = start_td;
    for _ in 0..8 {
        if !is_readable_range(cur_td, 0x80) {
            break;
        }
        let tid = unsafe { *((cur_td + 0x18) as *const u32) };
        if tid != 0 {
            out.extend(query_script_refl_fields(base, tid));
        }
        let parent_td = unsafe { *((cur_td + 0x20) as *const usize) };
        if parent_td < 0x10000 || parent_td == cur_td {
            break;
        }
        cur_td = parent_td;
    }
    out.sort_by_key(|&(_, off, _, _)| off);
    out
}

fn active_script_vm_idx() -> Option<u32> {
    let v = SCRIPT_VM_IDX.load(Ordering::Acquire);
    if v < 4 { Some(v) } else { None }
}

// ============================================================================
// Native Phone `"Mod"` Tile Injection, Focus Label & Settings Deep-Link Launch
// ============================================================================

fn resolve_app_tile_offsets(base: usize, inner_td: usize, inner_sz: usize) -> Option<AppTileOffsets> {
    let fields = query_script_refl_fields_with_parents(base, inner_td);
    let mut app_id_off: Option<usize> = None;
    let mut enabled_off: Option<usize> = None;
    let mut notif_off: Option<usize> = None;
    let mut tex_id_off: Option<usize> = None;
    for &(fh, foff, _, _) in &fields {
        let off = 8 + foff as usize;
        if off >= 8 + inner_sz {
            continue;
        }
        match fh {
            HASH_CELLPHONE_APP_ID_CS | HASH_CELLPHONE_APP_ID_LO => app_id_off = Some(off),
            HASH_IS_APP_ENABLED_CS => enabled_off = Some(off),
            HASH_NOTIF_VISIBLE_CS => notif_off = Some(off),
            HASH_APP_TILED_TEX_ID_CS => tex_id_off = Some(off),
            _ => {}
        }
    }
    Some(AppTileOffsets {
        app_id_off: app_id_off?,
        enabled_off,
        notif_off,
        tex_id_off,
    })
}

fn resolve_wrap_inner_offset(base: usize, wrap_td: usize, wrap_sz: usize) -> usize {
    let fields = query_script_refl_fields_with_parents(base, wrap_td);
    for &(fh, foff, _, _) in &fields {
        let off = 8 + foff as usize;
        if fh == HASH_LIST_ITEM_DATA_FIELD && off + 8 <= 8 + wrap_sz {
            return off;
        }
    }
    0x08
}

fn apply_mod_focus_labels(base: usize) {
    let Some(vm_idx) = active_script_vm_idx() else {
        return;
    };
    let (cached_sobj, hs_off) = {
        let st = phone_state().lock();
        (st.last_homescreen_sobj, st.hs_offsets)
    };
    let (dirty_lbl, dirty_narr, dirty_show) = {
        let _scope = unsafe { ScriptVmGcScope::enter(base, vm_idx) };
        let sobj = resolve_live_homescreen_sobj(base, cached_sobj);
        if sobj == 0
            || !is_readable_range(sobj + hs_off.focused_label_off, 4)
            || !is_readable_range(sobj + hs_off.narration_label_off, 4)
            || !is_readable_range(sobj + hs_off.show_app_name_off, 1)
        {
            return;
        }
        unsafe {
            let cur_lbl = *((sobj + hs_off.focused_label_off) as *const u32);
            let cur_narr = *((sobj + hs_off.narration_label_off) as *const u32);
            let cur_show = *((sobj + hs_off.show_app_name_off) as *const u8);
            let mut d_lbl = false;
            let mut d_narr = false;
            let mut d_show = false;
            if cur_lbl != H_PHONE_MOD_APP_LABEL {
                *((sobj + hs_off.focused_label_off) as *mut u32) = H_PHONE_MOD_APP_LABEL;
                d_lbl = true;
            }
            if cur_narr != H_PHONE_MOD_APP_LABEL {
                *((sobj + hs_off.narration_label_off) as *mut u32) = H_PHONE_MOD_APP_LABEL;
                d_narr = true;
            }
            if cur_show != 1 {
                *((sobj + hs_off.show_app_name_off) as *mut u8) = 1;
                d_show = true;
            }
            if d_lbl || d_narr || d_show {
                pc_log!(
                    "[PHONE_MOD] applied 'Mod' focus label on live UiHomeScreenApp (sobj={sobj:#x} lbl={cur_lbl:#010x}->{H_PHONE_MOD_APP_LABEL:#010x} show={cur_show}->1)"
                );
            }
            (d_lbl, d_narr, d_show)
        }
    };
    // Notify `g_fwuiDataBinding` cleanly outside `ScriptVmGcScope`.
    unsafe {
        if dirty_lbl {
            notify_fwui_databinding_path(base, HASH_UI_HOMESCREEN_APP_CS, HASH_FOCUSED_APP_LABEL_CS);
        }
        if dirty_narr {
            notify_fwui_databinding_path(base, HASH_UI_HOMESCREEN_APP_CS, HASH_NARRATION_LABEL_CS);
        }
        if dirty_show {
            notify_fwui_databinding_path(base, HASH_UI_HOMESCREEN_APP_CS, HASH_SHOW_APP_NAME_CS);
        }
    }
}

fn launch_settings_to_mods_tab(base: usize) {
    type FnGetMgr = unsafe extern "C" fn() -> usize;
    let get_mgr: FnGetMgr = unsafe { std::mem::transmute(base + RVA_GET_UIAPP_MGR) };
    let mgr = unsafe { get_mgr() };
    if mgr == 0 {
        pc_log!("[PHONE_MOD] LaunchUiAppByHash skipped: UiAppManager is null");
        return;
    }
    type FnInitPayload =
        unsafe extern "C" fn(*mut UiAppLaunchPayload, u32) -> *mut UiAppLaunchPayload;
    let init_payload: FnInitPayload =
        unsafe { std::mem::transmute(base + RVA_INIT_LAUNCH_PAYLOAD) };
    let mut payload = UiAppLaunchPayload::default();
    unsafe { init_payload(&mut payload, 0) };
    payload = UiAppLaunchPayload::for_mods_settings();
    let _ = payload.start_sub_hash;

    type FnLaunch = unsafe extern "C" fn(usize, u32, u32, *const UiAppLaunchPayload, u8) -> u32;
    let launch: FnLaunch = unsafe { std::mem::transmute(base + RVA_LAUNCH_UIAPP_BY_HASH) };
    let rc = unsafe { launch(mgr, HASH_SETTINGS_MENU_APP, 0, &payload, 0) };
    pc_log!(
        "[PHONE_MOD] LaunchUiAppByHash(settings_menu={HASH_SETTINGS_MENU_APP:#010x}, start_cat={CAT_MODS_SETTING:#010x}) -> rc={rc}"
    );
}

/// Attempts to inject (or idempotently update) the native `"Mod"` tile into
/// `UiHomeScreenApp._homeScreenDynamicAppList` inside Rockstar's native `ScriptVmGcScope`.
/// Returns `true` when finished (either injected or already present) and ready to disarm.
fn try_inject_mod_tile_on_game_thread(base: usize) -> bool {
    let Some(vm_idx) = active_script_vm_idx() else {
        return false;
    };
    let (cached_sobj, mut hs_off, hs_resolved) = {
        let st = phone_state().lock();
        (st.last_homescreen_sobj, st.hs_offsets, st.hs_offsets_resolved)
    };
    let _scope = unsafe { ScriptVmGcScope::enter(base, vm_idx) };
    let sobj = resolve_live_homescreen_sobj(base, cached_sobj);
    if sobj == 0 {
        return false;
    }

    // Dynamically resolve `UiHomeScreenApp` field offsets once via native ScriptReflectionMgr.
    if !hs_resolved {
        if let Some((hs_td, _, hs_sz)) = read_script_obj_meta(sobj) {
            let fields = query_script_refl_fields_with_parents(base, hs_td);
            for &(fh, foff, _, _) in &fields {
                let off = 8 + foff as usize;
                if off + 4 > 8 + hs_sz {
                    continue;
                }
                match fh {
                    HASH_DYN_APP_LIST_CS | HASH_DYN_APP_LIST_LO => hs_off.dyn_list_off = off,
                    HASH_FOCUSED_APP_LABEL_CS | HASH_FOCUSED_APP_LABEL_LO => {
                        hs_off.focused_label_off = off;
                    }
                    HASH_NARRATION_LABEL_CS => hs_off.narration_label_off = off,
                    HASH_SHOW_APP_NAME_CS | HASH_SHOW_APP_NAME_LO => hs_off.show_app_name_off = off,
                    _ => {}
                }
            }
            let mut st = phone_state().lock();
            st.hs_offsets = hs_off;
            st.hs_offsets_resolved = true;
        }
    }

    if !is_readable_range(sobj + hs_off.dyn_list_off, 8) {
        return false;
    }
    let list_ptr = unsafe { *((sobj + hs_off.dyn_list_off) as *const usize) };
    if !is_heap_ptr(base, list_ptr) || !is_readable_range(list_ptr, 0x18) {
        return false;
    }
    let arr_ptr = unsafe { *((list_ptr + 0x08) as *const usize) };
    let size = unsafe { *((list_ptr + 0x10) as *const u32) };
    if !is_heap_ptr(base, arr_ptr) || !is_readable_range(arr_ptr, 0x30) {
        return false;
    }
    let cap = unsafe { *((arr_ptr + 0x08) as *const u32) };
    if size == 0 || cap == 0 || cap > 64 {
        return false;
    }

    // Wait 1 tick for `_size` to stabilize so we never inject mid-script initialization loop.
    let stabilized = {
        let mut st = phone_state().lock();
        if st.last_seen_list_size == size {
            st.stable_ticks = st.stable_ticks.saturating_add(1);
        } else {
            st.last_seen_list_size = size;
            st.stable_ticks = 0;
        }
        st.stable_ticks >= 1
    };
    if !stabilized {
        return false;
    }

    let size_usize = size as usize;
    let elems_base = arr_ptr + 0x28;
    if !is_readable_range(elems_base, (cap as usize) * 8) {
        return false;
    }

    // Inspect template tile (`size - 1`, vanilla Settings tile on full saves) & resolve metadata.
    let template_wrap = unsafe { *((elems_base + (size_usize - 1) * 8) as *const usize) };
    if !is_heap_ptr(base, template_wrap) {
        pc_log!("[PHONE_MOD] skip inject: template_wrap={template_wrap:#x} non-heap");
        return true;
    }
    let Some((wrap_td, _wrap_tid, wrap_sz)) = read_script_obj_meta(template_wrap) else {
        pc_log!("[PHONE_MOD] skip inject: read_script_obj_meta(wrap={template_wrap:#x}) failed");
        return true;
    };
    let wrap_inner_off = resolve_wrap_inner_offset(base, wrap_td, wrap_sz);
    let template_inner = unsafe { *((template_wrap + wrap_inner_off) as *const usize) };
    if !is_heap_ptr(base, template_inner) {
        pc_log!("[PHONE_MOD] skip inject: template_inner={template_inner:#x} non-heap");
        return true;
    }
    let Some((inner_td, inner_tid, inner_sz)) = read_script_obj_meta(template_inner) else {
        pc_log!("[PHONE_MOD] skip inject: read_script_obj_meta(inner={template_inner:#x}) failed");
        return true;
    };
    let Some(tile_offs) = resolve_app_tile_offsets(base, inner_td, inner_sz) else {
        let parent_td = unsafe { *((inner_td + 0x20) as *const usize) };
        pc_log!(
            "[PHONE_MOD] skip inject: could not resolve _cellphoneAppId on inner_td={inner_td:#x} tid={inner_tid:#010x} sz={inner_sz:#x} parent_td={parent_td:#x} dwords=[{}]",
            hex_u32_words(template_inner, ((inner_sz + 8) / 4).clamp(4, 16))
        );
        return true;
    };

    let has_notif = u8::from(crate::pc_mods::has_error_or_quarantined_for_ui());

    // Idempotency scan: if HASH_APP_MODS already exists, update its notification badge in-place.
    for i in 0..size_usize {
        let w = unsafe { *((elems_base + i * 8) as *const usize) };
        if !is_heap_ptr(base, w) || !is_readable_range(w + wrap_inner_off, 8) {
            continue;
        }
        let inner = unsafe { *((w + wrap_inner_off) as *const usize) };
        if !is_heap_ptr(base, inner) || !is_readable_range(inner + tile_offs.app_id_off, 4) {
            continue;
        }
        let app_id = unsafe { *((inner + tile_offs.app_id_off) as *const u32) };
        if app_id == HASH_APP_MODS {
            if let Some(noff) = tile_offs.notif_off {
                unsafe { *((inner + noff) as *mut u8) = has_notif };
            }
            return true;
        }
    }

    if size >= cap {
        pc_log!("[PHONE_MOD] skip inject: _items full (size={size} cap={cap})");
        return true;
    }

    // Moving-GC-safe two-step allocation via native ScriptVM::AllocObject (0x05369240):
    // Step 1: Allocate `new_wrap` (UiListItem) and root it into `_items[size]` immediately.
    let new_wrap = unsafe { alloc_script_object(base, wrap_td) };
    if !is_heap_ptr(base, new_wrap) {
        pc_log!("[PHONE_MOD] AllocScriptObject(wrap_td={wrap_td:#x}) returned null");
        return true;
    }
    // Re-read live GC pointers after Step 1 allocation in case minor/compacting GC ran.
    let sobj1 = resolve_live_homescreen_sobj(base, cached_sobj);
    if sobj1 == 0 {
        return true;
    }
    let list1 = unsafe { *((sobj1 + hs_off.dyn_list_off) as *const usize) };
    let arr1 = unsafe { *((list1 + 0x08) as *const usize) };
    let cur_sz1 = unsafe { *((list1 + 0x10) as *const u32) } as usize;
    let cur_cap1 = unsafe { *((arr1 + 0x08) as *const u32) } as usize;
    if cur_sz1 == 0 || cur_sz1 >= cur_cap1 {
        return true;
    }
    let tpl_wrap1 = unsafe { *((arr1 + 0x28 + (cur_sz1 - 1) * 8) as *const usize) };
    unsafe {
        std::ptr::copy_nonoverlapping(
            (tpl_wrap1 + 8) as *const u8,
            (new_wrap + 8) as *mut u8,
            wrap_sz,
        );
        *((new_wrap + wrap_inner_off) as *mut usize) = 0;
        gc_write_ptr(base, arr1 + 0x28 + cur_sz1 * 8, new_wrap);
    }

    // Step 2: Allocate `new_inner` (AppTile); `new_wrap` is now GC-rooted in `_items[cur_sz1]`.
    let new_inner = unsafe { alloc_script_object(base, inner_td) };
    if !is_heap_ptr(base, new_inner) {
        // Roll back the temporary slot cleanly.
        let sobj_rb = resolve_live_homescreen_sobj(base, cached_sobj);
        if sobj_rb != 0 {
            let list_rb = unsafe { *((sobj_rb + hs_off.dyn_list_off) as *const usize) };
            let arr_rb = unsafe { *((list_rb + 0x08) as *const usize) };
            unsafe { *((arr_rb + 0x28 + cur_sz1 * 8) as *mut usize) = 0 };
        }
        pc_log!("[PHONE_MOD] AllocScriptObject(inner_td={inner_td:#x}) returned null");
        return true;
    }

    // Re-read all live GC pointers after Step 2 allocation.
    let sobj2 = resolve_live_homescreen_sobj(base, cached_sobj);
    if sobj2 == 0 {
        return true;
    }
    let list2 = unsafe { *((sobj2 + hs_off.dyn_list_off) as *const usize) };
    let arr2 = unsafe { *((list2 + 0x08) as *const usize) };
    let cur_sz2 = unsafe { *((list2 + 0x10) as *const u32) } as usize;
    let cur_cap2 = unsafe { *((arr2 + 0x08) as *const u32) } as usize;
    if cur_sz2 == 0 || cur_sz2 >= cur_cap2 {
        return true;
    }
    let tpl_wrap2 = unsafe { *((arr2 + 0x28 + (cur_sz2 - 1) * 8) as *const usize) };
    let tpl_inner2 = unsafe { *((tpl_wrap2 + wrap_inner_off) as *const usize) };
    let live_new_wrap = unsafe { *((arr2 + 0x28 + cur_sz2 * 8) as *const usize) };
    if !is_heap_ptr(base, tpl_inner2) || !is_heap_ptr(base, live_new_wrap) {
        return true;
    }

    let cloned_tex_id: u64 = unsafe {
        std::ptr::copy_nonoverlapping(
            (tpl_inner2 + 8) as *const u8,
            (new_inner + 8) as *mut u8,
            inner_sz,
        );
        *((new_inner + tile_offs.app_id_off) as *mut u32) = HASH_APP_MODS;
        if let Some(eoff) = tile_offs.enabled_off {
            *((new_inner + eoff) as *mut u8) = 1;
        }
        if let Some(noff) = tile_offs.notif_off {
            *((new_inner + noff) as *mut u8) = has_notif;
        }
        let tex_id = tile_offs
            .tex_id_off
            .map_or(0, |toff| *((new_inner + toff) as *const u64));

        // Link `new_inner` into `live_new_wrap` with GC write barrier, then publish `_size` & `_version`.
        gc_write_ptr(base, live_new_wrap + wrap_inner_off, new_inner);
        *((list2 + 0x10) as *mut u32) = (cur_sz2 + 1) as u32;
        let ver = *((list2 + 0x14) as *const u32);
        *((list2 + 0x14) as *mut u32) = ver.wrapping_add(1);
        tex_id
    };
    drop(_scope);
    // Notify `g_fwuiDataBinding` cleanly outside `ScriptVmGcScope` so `WPAN_AppList` refreshes.
    unsafe {
        notify_fwui_databinding_path(base, HASH_UI_HOMESCREEN_APP_CS, HASH_DYN_APP_LIST_CS);
    }

    pc_log!(
        "[PHONE_MOD] injected native 'Mod' tile into UiHomeScreenApp._homeScreenDynamicAppList (count={}->{} cap={cur_cap2} app_id={HASH_APP_MODS:#010x} tex={cloned_tex_id:#018x} notif={has_notif} inner_tid={inner_tid:#010x} app_id_off=+{:#x})",
        cur_sz2,
        cur_sz2 + 1,
        tile_offs.app_id_off
    );
    true
}

/// Called once per game tick from `pc_kbm::gta6_pc_kbm_eval_and_commit` (Main Update / Script Thread).
/// Fast path returns immediately on a single branch + relaxed atomic load when phone is closed.
pub fn poll_on_game_thread(phone_open: bool) {
    if !phone_open && !PHONE_ACTIVE_WORK.load(Ordering::Relaxed) {
        return;
    }
    let base = exe_base();
    if base == 0 {
        return;
    }

    let (need_inject, need_focus_label, need_launch_now) = {
        let mut st = phone_state().lock();
        if phone_open && !st.was_phone_open_game {
            // Phone just opened (also handles case where UiHomeScreenApp was cached without re-binding).
            st.was_phone_open_game = true;
            st.inject_armed = true;
            st.last_seen_list_size = 0;
            st.stable_ticks = 0;
            st.mod_tile_focused = false;
            st.focus_assert_ticks = 0;
        } else if !phone_open && st.was_phone_open_game {
            st.was_phone_open_game = false;
            st.inject_armed = false;
            st.mod_tile_focused = false;
            st.focus_assert_ticks = 0;
        }

        let need_inject = phone_open && st.inject_armed;
        let need_focus_label = phone_open && st.mod_tile_focused && st.focus_assert_ticks > 0;
        if need_focus_label {
            st.focus_assert_ticks -= 1;
        }

        let mut need_launch_now = false;
        if st.pending_launch_settings {
            st.pending_launch_elapsed_ticks = st.pending_launch_elapsed_ticks.saturating_add(1);
            // Wait for Rockstar's phone script (`TEMP_EXIT_SCREEN`) to stow the 3D phone prop
            // and deactivate `CELLPHONE` cleanly (min 4 ticks, max 120 ticks safety cap).
            if st.pending_launch_elapsed_ticks >= 4
                && (!phone_open || st.pending_launch_elapsed_ticks >= 120)
            {
                st.pending_launch_settings = false;
                st.pending_launch_elapsed_ticks = 0;
                need_launch_now = true;
            }
        }

        PHONE_ACTIVE_WORK.store(st.has_pending_work(), Ordering::Release);
        (need_inject, need_focus_label, need_launch_now)
    };

    if need_inject {
        let done = try_inject_mod_tile_on_game_thread(base);
        if done {
            let mut st = phone_state().lock();
            st.inject_armed = false;
            PHONE_ACTIVE_WORK.store(st.has_pending_work(), Ordering::Release);
        }
    }

    if need_focus_label {
        apply_mod_focus_labels(base);
    }

    if need_launch_now {
        launch_settings_to_mods_tab(base);
    }
}

// ============================================================================
// Default-OFF Diagnostic Probe (`GTA6_DIAG_PHONE_PROBE=1`)
// ============================================================================

fn dump_homescreen_populated(now_ms: u64, stage: &str, sobj: usize) {
    let base = exe_base();
    if !is_readable_range(sobj, 0xa8) {
        pc_log!("[PHONE_PROBE][HS] t={now_ms}ms stage={stage} sobj={sobj:#x} <unreadable>");
        return;
    }
    let type_desc = unsafe { *(sobj as *const usize) };
    let type_id = if is_readable_range(type_desc, 0x80) {
        unsafe { *((type_desc + 0x18) as *const u32) }
    } else {
        0
    };
    let struct_sz = if is_readable_range(type_desc, 0x80) {
        unsafe { *((type_desc + 0x70) as *const u16) }
    } else {
        0
    };
    pc_log!(
        "[PHONE_PROBE][HS] t={now_ms}ms stage={stage} sobj={sobj:#x} type_desc={type_desc:#x} type_id={type_id:#010x} struct_sz={struct_sz:#x}"
    );
    for off in (0..0xb0usize).step_by(0x40) {
        let len = (0xb0 - off).min(0x40);
        pc_log!(
            "[PHONE_PROBE][HS_MEM] +0x{off:02x}: [{}]",
            hex_u32_words(sobj + off, len / 4)
        );
    }

    let fields = query_script_refl_fields(base, type_id);
    pc_log!(
        "[PHONE_PROBE][HS_REFL] type_id={type_id:#010x} fields={}",
        fields.len()
    );
    let mut dyn_list_ptr: usize = 0;
    for &(fh, foff, fty, fflags) in &fields {
        let tag = is_phone_interest_hash(fh).unwrap_or("");
        let addr_p8 = sobj + 8 + foff as usize;
        let val64 = if is_readable_range(addr_p8, 8) {
            unsafe { *(addr_p8 as *const u64) }
        } else {
            0
        };
        let val32 = (val64 & 0xffff_ffff) as u32;
        pc_log!(
            "[PHONE_PROBE][HS_FIELD] off=0x{foff:02x}(obj+0x{:02x}) hash={fh:#010x}({tag}) type={fty:#010x} flags={fflags:#010x} u32={val32:#010x} u64={val64:#018x}",
            8 + foff as usize
        );
        if fh == HASH_DYN_APP_LIST_CS || fh == HASH_DYN_APP_LIST_LO {
            dyn_list_ptr = val64 as usize;
        }
    }

    if is_heap_ptr(base, dyn_list_ptr) && is_readable_range(dyn_list_ptr, 0x28) {
        let l_tdesc = unsafe { *(dyn_list_ptr as *const usize) };
        let items_arr = unsafe { *((dyn_list_ptr + 0x08) as *const usize) };
        let l_size = unsafe { *((dyn_list_ptr + 0x10) as *const u32) };
        let l_ver = unsafe { *((dyn_list_ptr + 0x14) as *const u32) };
        pc_log!(
            "[PHONE_PROBE][DYN_LIST] list={dyn_list_ptr:#x} td={l_tdesc:#x} _items={items_arr:#x} _size={l_size} _ver={l_ver}"
        );
        if is_heap_ptr(base, items_arr) && is_readable_range(items_arr, 0x80) {
            let base_elems = items_arr + 0x28;
            let n_show = (l_size as usize).clamp(1, 16);
            for i in 0..n_show {
                let tile_ptr = unsafe { *((base_elems + i * 8) as *const usize) };
                if is_heap_ptr(base, tile_ptr) && is_readable_range(tile_ptr, 0x20) {
                    let inner_ptr = unsafe { *((tile_ptr + 0x08) as *const usize) };
                    pc_log!(
                        "[PHONE_PROBE][TILE_OBJ] #{i} wrap={tile_ptr:#x} inner={inner_ptr:#x} inner_dwords=[{}]",
                        hex_u32_words(inner_ptr, 8)
                    );
                }
            }
        }
    }
}

/// Called once per frame from `gta6_pc_mods_on_frame_tick` ONLY when `GTA6_DIAG_PHONE_PROBE=1`.
pub fn on_frame_tick() {
    if !is_enabled() {
        return;
    }
    let phone_open = crate::pc_kbm::is_phone_ui_active_for_diag();
    let mut st = phone_state().lock();
    let now_ms = st.t0.elapsed().as_millis() as u64;
    if phone_open
        && st.was_phone_open_diag
        && !st.post_open_dumped
        && now_ms >= st.phone_open_ms.saturating_add(1500)
    {
        st.post_open_dumped = true;
        let last_sobj = st.last_homescreen_sobj;
        drop(st);
        let base = exe_base();
        let (ctr, gc_handle) = find_live_homescreen_ctr_and_handle(base);
        let live_sobj = if let Some(vm_idx) = active_script_vm_idx() {
            let _scope = unsafe { ScriptVmGcScope::enter(base, vm_idx) };
            resolve_live_homescreen_sobj(base, last_sobj)
        } else {
            last_sobj
        };
        pc_log!(
            "[PHONE_PROBE][POST_OPEN] t={now_ms}ms ctr={ctr:#x} gc_handle={gc_handle:#010x} live_sobj={live_sobj:#x} last_bind_sobj={last_sobj:#x}"
        );
        if live_sobj >= 0x10000 {
            dump_homescreen_populated(now_ms, "post_open_1500ms", live_sobj);
        }
        return;
    }
    if phone_open == st.was_phone_open_diag {
        return;
    }
    st.was_phone_open_diag = phone_open;
    if phone_open {
        st.phone_open_ms = now_ms;
        st.post_open_dumped = false;
        pc_log!("[PHONE_PROBE][STATE] t={now_ms}ms phone_open=0->1");
    } else {
        pc_log!("[PHONE_PROBE][STATE] t={now_ms}ms phone_open=1->0");
    }
}

// ============================================================================
// Build-Time Exported Native Hook Entry Points (`gta6_platform.def`)
// ============================================================================

/// Build-time hook for `0x044ccf63` (sole caller of `BindScriptClassToUI 0x059d4340`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_phone_bind_script_class(
    root_hash: u32,
    script_obj_pp: *const usize,
) {
    let base = exe_base();
    if base == 0 {
        return;
    }
    type FnOrig = unsafe extern "C" fn(u32, *const usize);
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_BIND_SCRIPT_CLASS_ORIG) };
    unsafe { orig(root_hash, script_obj_pp) };

    // Capture the active Script VM index (`[tls + 0x1458]`) for native ScriptVmGcScope entry.
    let vm_idx = unsafe { read_current_tls_vm_idx() };
    if vm_idx < 4 {
        SCRIPT_VM_IDX.store(vm_idx, Ordering::Release);
    }

    let is_hud_provider =
        root_hash == HASH_UI_HUD_DATA_PROVIDER_CS || root_hash == HASH_UI_HUD_DATA_PROVIDER_LO;
    if is_hud_provider {
        let sobj = if !script_obj_pp.is_null() && is_readable_range(script_obj_pp as usize, 8) {
            unsafe { *script_obj_pp }
        } else {
            0
        };
        let mut st = phone_state().lock();
        st.last_hud_sobj = sobj;
        st.char_switch_layout = None;
        st.char_switch_diag_dumped = false;
        HUD_CHAR_SWITCH_BOUND.store(false, Ordering::Release);
    }

    let is_homescreen =
        root_hash == HASH_UI_HOMESCREEN_APP_CS || root_hash == HASH_UI_HOMESCREEN_APP_LO;
    if is_homescreen {
        let sobj = if !script_obj_pp.is_null() && is_readable_range(script_obj_pp as usize, 8) {
            unsafe { *script_obj_pp }
        } else {
            0
        };
        let mut st = phone_state().lock();
        st.last_homescreen_sobj = sobj;
        st.inject_armed = true;
        st.last_seen_list_size = 0;
        st.stable_ticks = 0;
        st.mod_tile_focused = false;
        PHONE_ACTIVE_WORK.store(true, Ordering::Release);
    }

    if PHONE_PROBE_ENABLED.load(Ordering::Relaxed) {
        let sobj = if !script_obj_pp.is_null() && is_readable_range(script_obj_pp as usize, 8) {
            unsafe { *script_obj_pp }
        } else {
            0
        };
        let mut st = phone_state().lock();
        if st.bind_log_budget > 0 {
            st.bind_log_budget -= 1;
            let now_ms = st.t0.elapsed().as_millis() as u64;
            drop(st);
            let tag = is_phone_interest_hash(root_hash).unwrap_or("other");
            pc_log!(
                "[PHONE_PROBE][BIND_SCRIPT] t={now_ms}ms root={root_hash:#010x}({tag}) pp={:#x} sobj={sobj:#x}",
                script_obj_pp as usize
            );
        }
    }
}

/// Build-time hook for `0x0233a7bf` (`uiFocusedScriptEventBehavior::SendFocusEvent` -> `fwuiScriptEventQueue::PushEvent 0x01b96760`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_phone_evq_push_event(
    evq_this: usize,
    channel: u32,
    ev_ptr: *const UiScriptEvent24,
) -> u32 {
    let base = exe_base();
    if base == 0 {
        return 0;
    }
    let ev = if !ev_ptr.is_null() {
        unsafe { *ev_ptr }
    } else {
        UiScriptEvent24::default()
    };

    if PHONE_PROBE_ENABLED.load(Ordering::Relaxed) && is_cellphone_channel(channel) {
        let mut st = phone_state().lock();
        if st.evq_log_budget > 0 {
            st.evq_log_budget -= 1;
            let now_ms = st.t0.elapsed().as_millis() as u64;
            drop(st);
            pc_log!(
                "[PHONE_PROBE][FOCUS_EV] t={now_ms}ms ch={channel:#010x} type={:#010x} src={:#010x} hp={:#010x} int={:#x}",
                ev.event_type,
                ev.source_hash,
                ev.hash_param,
                ev.int_param
            );
        }
    }

    if is_cellphone_channel(channel) {
        let decision = {
            let mut st = phone_state().lock();
            let dec = decide_focus_script_event(channel, &ev, &mut st.mod_tile_focused);
            match dec {
                PhoneEventDecision::ConsumeFocusMod => {
                    // Re-assert over 12 ticks (~200ms) to win any Script Worker Thread race against
                    // the preceding tile's ITEM_UNFOCUSED clearing `_showAppName`.
                    st.focus_assert_ticks = 12;
                    PHONE_ACTIVE_WORK.store(true, Ordering::Release);
                }
                PhoneEventDecision::ConsumeUnfocusMod => {
                    st.focus_assert_ticks = 0;
                }
                PhoneEventDecision::Forward => {
                    if !st.mod_tile_focused {
                        st.focus_assert_ticks = 0;
                    }
                }
                PhoneEventDecision::ConsumeLaunchMods => {}
            }
            dec
        };
        match decision {
            PhoneEventDecision::ConsumeFocusMod => {
                pc_log!(
                    "[PHONE_MOD] focused native 'Mod' tile (ch={channel:#010x} hp={:#010x} idx={})",
                    ev.hash_param,
                    ev.int_param
                );
                return 1;
            }
            PhoneEventDecision::ConsumeUnfocusMod => {
                return 1;
            }
            PhoneEventDecision::Forward | PhoneEventDecision::ConsumeLaunchMods => {}
        }
    }

    type FnOrig = unsafe extern "C" fn(usize, u32, *const UiScriptEvent24) -> u32;
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_SCRIPT_EVQ_PUSH_ORIG) };
    unsafe { orig(evq_this, channel, ev_ptr) }
}

/// Build-time hook for `0x022f8f90` (`ScriptEventOp::Execute` -> `fwuiScriptEventQueue::PushEvent 0x01b96760`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_phone_evq_push_script_event(
    evq_this: usize,
    channel: u32,
    ev_ptr: *const UiScriptEvent24,
) -> u32 {
    let base = exe_base();
    if base == 0 {
        return 0;
    }
    let ev = if !ev_ptr.is_null() {
        unsafe { *ev_ptr }
    } else {
        UiScriptEvent24::default()
    };

    if PHONE_PROBE_ENABLED.load(Ordering::Relaxed) && is_cellphone_channel(channel) {
        let mut st = phone_state().lock();
        if st.evq_log_budget > 0 {
            st.evq_log_budget -= 1;
            let now_ms = st.t0.elapsed().as_millis() as u64;
            drop(st);
            pc_log!(
                "[PHONE_PROBE][SCRIPT_OP_EV] t={now_ms}ms ch={channel:#010x} type={:#010x} src={:#010x} hp={:#010x} int={:#x}",
                ev.event_type,
                ev.source_hash,
                ev.hash_param,
                ev.int_param
            );
        }
    }

    type FnOrig = unsafe extern "C" fn(usize, u32, *const UiScriptEvent24) -> u32;
    let orig: FnOrig = unsafe { std::mem::transmute(base + RVA_SCRIPT_EVQ_PUSH_ORIG) };

    if is_cellphone_channel(channel) {
        let decision = {
            let mut st = phone_state().lock();
            let dec = decide_script_event_op(channel, &ev, &mut st.mod_tile_focused);
            if dec == PhoneEventDecision::ConsumeLaunchMods {
                st.focus_assert_ticks = 0;
                st.pending_launch_settings = true;
                st.pending_launch_elapsed_ticks = 0;
                PHONE_ACTIVE_WORK.store(true, Ordering::Release);
            }
            dec
        };
        if decision == PhoneEventDecision::ConsumeLaunchMods {
            pc_log!(
                "[PHONE_MOD] confirm pressed on Phone 'Mod' tile (ch={channel:#010x} type={:#010x} hp={:#010x}) -> sending native TEMP_EXIT_SCREEN & queuing 'Mod 管理'",
                ev.event_type,
                ev.hash_param
            );
            // Send Rockstar's own `TEMP_EXIT_SCREEN` script event so the cellphone script cleanly
            // stows the 3D phone prop, resets its state machine, and closes `CELLPHONE`.
            let exit_ev = UiScriptEvent24 {
                hash_param: HASH_TEMP_EXIT_SCREEN_LO,
                ..ev
            };
            return unsafe { orig(evq_this, channel, &exit_ev) };
        }
    }

    unsafe { orig(evq_this, channel, ev_ptr) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_phone_probe_default_off_and_hashes_and_swisstables() {
        assert!(!is_enabled());
        assert_eq!(
            is_phone_interest_hash(HASH_DYN_APP_LIST_CS),
            Some("_homeScreenDynamicAppList")
        );
        assert_eq!(
            is_phone_interest_hash(HASH_UI_HOMESCREEN_APP_CS),
            Some("UiHomeScreenApp")
        );
        assert_eq!(is_phone_interest_hash(0x1234_5678), None);

        // Verify read-only 0x190B SwissTable group decoder (24-byte slots)
        let mut grp = [0x80u8; 0x190];
        grp[2] = 0x35;
        let off2 = 0x10 + 2 * 0x18;
        grp[off2..off2 + 4].copy_from_slice(&HASH_UI_HOMESCREEN_APP_CS.to_le_bytes());
        grp[off2 + 8..off2 + 16].copy_from_slice(&0x0000_0001_2345_6780usize.to_le_bytes());
        grp[off2 + 16..off2 + 24].copy_from_slice(&0x0000_0001_2345_9990usize.to_le_bytes());
        grp[15] = 0xFE;
        let mut out = Vec::new();
        scan_swisstable_group_0x190(&grp, &mut out);
        assert_eq!(
            out,
            vec![(
                HASH_UI_HOMESCREEN_APP_CS,
                0x0000_0001_2345_6780,
                0x0000_0001_2345_9990
            )]
        );

        // Verify read-only 0x210B reflection field SwissTable decoder (32-byte slots)
        let mut rgrp = [0x80u8; 0x210];
        rgrp[1] = 0x26;
        let roff1 = 0x10 + 1 * 0x20;
        rgrp[roff1..roff1 + 4].copy_from_slice(&HASH_FOCUSED_APP_LABEL_CS.to_le_bytes());
        rgrp[roff1 + 16..roff1 + 20].copy_from_slice(&0x44u32.to_le_bytes());
        rgrp[roff1 + 24..roff1 + 28].copy_from_slice(&0xe528_bf11u32.to_le_bytes());
        rgrp[roff1 + 28..roff1 + 32].copy_from_slice(&0x0405_ff83u32.to_le_bytes());
        let mut rout = Vec::new();
        scan_refl_fields_0x210(&rgrp, &mut rout);
        assert_eq!(
            rout,
            vec![(HASH_FOCUSED_APP_LABEL_CS, 0x44, 0xe528_bf11, 0x0405_ff83)]
        );
    }

    #[test]
    fn test_phone_mod_focus_and_launch_state_machine() {
        let mut focused = false;
        let ev_mod_focus = UiScriptEvent24 {
            event_type: HASH_EV_ITEM_FOCUSED,
            source_hash: 0x1111_1111,
            hash_param: HASH_APP_MODS,
            pad_0c: 0,
            int_param: 10,
            pad_14: 0,
        };
        let ev_mod_unfocus = UiScriptEvent24 {
            event_type: HASH_EV_ITEM_UNFOCUSED,
            source_hash: 0x1111_1111,
            hash_param: HASH_APP_MODS,
            pad_0c: 0,
            int_param: 10,
            pad_14: 0,
        };
        let ev_vanilla_focus = UiScriptEvent24 {
            event_type: HASH_EV_ITEM_FOCUSED,
            source_hash: 0x1111_1111,
            hash_param: 0x26ae_b1e5,
            pad_0c: 0,
            int_param: 9,
            pad_14: 0,
        };
        let ev_launch_lo = UiScriptEvent24 {
            event_type: HASH_EV_ITEM_SELECTED,
            source_hash: 0x868f_11dd,
            hash_param: HASH_LAUNCH_FOCUSED_APP_LO,
            pad_0c: 0,
            int_param: 0,
            pad_14: 0,
        };
        let ev_launch_cs = UiScriptEvent24 {
            event_type: HASH_EV_ITEM_SELECTED,
            source_hash: 0x868f_11dd,
            hash_param: HASH_LAUNCH_FOCUSED_APP_CS,
            pad_0c: 0,
            int_param: 0,
            pad_14: 0,
        };
        let ev_back = UiScriptEvent24 {
            event_type: HASH_EV_ITEM_SELECTED,
            source_hash: 0x868f_11dd,
            hash_param: 0x1234_5678,
            pad_0c: 0,
            int_param: 0,
            pad_14: 0,
        };

        // Unrelated channels always forward untouched
        assert_eq!(
            decide_focus_script_event(0x1111_2222, &ev_mod_focus, &mut focused),
            PhoneEventDecision::Forward
        );
        assert!(!focused);

        // Vanilla tile focus forwards untouched
        assert_eq!(
            decide_focus_script_event(HASH_CELLPHONE_LO, &ev_vanilla_focus, &mut focused),
            PhoneEventDecision::Forward
        );
        assert!(!focused);

        // Launching while a vanilla tile is focused forwards untouched
        assert_eq!(
            decide_script_event_op(HASH_CELLPHONE_LO, &ev_launch_lo, &mut focused),
            PhoneEventDecision::Forward
        );
        assert!(!focused);

        // Focusing our native "Mod" tile sets focused=true and consumes event
        assert_eq!(
            decide_focus_script_event(HASH_CELLPHONE_LO, &ev_mod_focus, &mut focused),
            PhoneEventDecision::ConsumeFocusMod
        );
        assert!(focused);

        // Non-LaunchFocusedApp hotkey (e.g. BACKSPACE) forwards untouched even while Mod focused
        assert_eq!(
            decide_script_event_op(HASH_CELLPHONE_LO, &ev_back, &mut focused),
            PhoneEventDecision::Forward
        );
        assert!(focused);

        // Confirming (LaunchFocusedApp) while "Mod" tile is focused consumes event & clears focused
        assert_eq!(
            decide_script_event_op(HASH_CELLPHONE_LO, &ev_launch_lo, &mut focused),
            PhoneEventDecision::ConsumeLaunchMods
        );
        assert!(!focused);

        // Also supports case-sensitive CELLPHONE / LaunchFocusedApp hashes
        assert_eq!(
            decide_focus_script_event(HASH_CELLPHONE_CS, &ev_mod_focus, &mut focused),
            PhoneEventDecision::ConsumeFocusMod
        );
        assert!(focused);
        assert_eq!(
            decide_script_event_op(HASH_CELLPHONE_CS, &ev_launch_cs, &mut focused),
            PhoneEventDecision::ConsumeLaunchMods
        );
        assert!(!focused);

        // Unfocusing Mod tile consumes unfocus and clears focused
        assert_eq!(
            decide_focus_script_event(HASH_CELLPHONE_LO, &ev_mod_focus, &mut focused),
            PhoneEventDecision::ConsumeFocusMod
        );
        assert_eq!(
            decide_focus_script_event(HASH_CELLPHONE_LO, &ev_mod_unfocus, &mut focused),
            PhoneEventDecision::ConsumeUnfocusMod
        );
        assert!(!focused);

        // Focusing Mod then focusing another tile clears focused and forwards vanilla focus
        assert_eq!(
            decide_focus_script_event(HASH_CELLPHONE_LO, &ev_mod_focus, &mut focused),
            PhoneEventDecision::ConsumeFocusMod
        );
        assert_eq!(
            decide_focus_script_event(HASH_CELLPHONE_LO, &ev_vanilla_focus, &mut focused),
            PhoneEventDecision::Forward
        );
        assert!(!focused);
    }

    #[test]
    fn test_ui_script_event_24_and_launch_payload_layouts() {
        use std::mem::{offset_of, size_of};
        assert_eq!(size_of::<UiScriptEvent24>(), 0x18);
        assert_eq!(offset_of!(UiScriptEvent24, event_type), 0x00);
        assert_eq!(offset_of!(UiScriptEvent24, source_hash), 0x04);
        assert_eq!(offset_of!(UiScriptEvent24, hash_param), 0x08);
        assert_eq!(offset_of!(UiScriptEvent24, int_param), 0x10);

        assert_eq!(size_of::<UiAppLaunchPayload>(), 0x20);
        assert_eq!(offset_of!(UiAppLaunchPayload, has_start_cat), 0x00);
        assert_eq!(offset_of!(UiAppLaunchPayload, start_cat_hash), 0x04);
        assert_eq!(offset_of!(UiAppLaunchPayload, start_sub_hash), 0x0c);
        assert_eq!(offset_of!(UiAppLaunchPayload, entry_point_hash), 0x18);
        let p = UiAppLaunchPayload::for_mods_settings();
        assert_eq!(p.has_start_cat, 1);
        assert_eq!(p.start_cat_hash, CAT_MODS_SETTING);
        assert_eq!(p.entry_point_hash, 0);
    }

    #[test]
    fn test_char_switch_highlight_binding_layout_and_paths() {
        use crate::pc_kbm::PortraitHighlightCmd;
        // Verify exact JOAAT-32 hashes for `data.rpf:602#824` binding path:
        // `UiHudDataProvider._characterSwitchData._jasonHighlighted` / `_luciaHighlighted`.
        fn joaat_cs(s: &str) -> u32 {
            let mut h: u32 = 0;
            for &b in s.as_bytes() {
                h = h.wrapping_add(b as u32);
                h = h.wrapping_add(h << 10);
                h ^= h >> 6;
            }
            h = h.wrapping_add(h << 3);
            h ^= h >> 11;
            h.wrapping_add(h << 15)
        }
        assert_eq!(joaat_cs("UiHudDataProvider"), HASH_UI_HUD_DATA_PROVIDER_CS);
        assert_eq!(joaat_cs("_characterSwitchData"), HASH_CHARACTER_SWITCH_DATA_CS);
        assert_eq!(joaat_cs("_jasonHighlighted"), HASH_JASON_HIGHLIGHTED_CS);
        assert_eq!(joaat_cs("_luciaHighlighted"), HASH_LUCIA_HIGHLIGHTED_CS);
        assert_eq!(
            PATH_JASON_HIGHLIGHTED_CS,
            [
                HASH_UI_HUD_DATA_PROVIDER_CS,
                HASH_CHARACTER_SWITCH_DATA_CS,
                HASH_JASON_HIGHLIGHTED_CS
            ]
        );
        assert_eq!(
            PATH_LUCIA_HIGHLIGHTED_CS,
            [
                HASH_UI_HUD_DATA_PROVIDER_CS,
                HASH_CHARACTER_SWITCH_DATA_CS,
                HASH_LUCIA_HIGHLIGHTED_CS
            ]
        );

        // Reflection offset resolution: both GC ref object (`base_hdr=8`) & inline struct (`base_hdr=0`).
        let fields = [
            (HASH_JASON_STATE_CS, 0x10u32, 0u32, 0u32),
            (HASH_JASON_HIGHLIGHTED_CS, 0x18u32, 0u32, 0u32),
            (HASH_LUCIA_STATE_CS, 0x1cu32, 0u32, 0u32),
            (HASH_LUCIA_HIGHLIGHTED_CS, 0x24u32, 0u32, 0u32),
            (HASH_VISIBLE_SWITCH_CHARS_CS, 0x28u32, 0u32, 0u32),
        ];
        let ref_leaf = resolve_char_switch_leaf_offsets(&fields, 8, 0x40).unwrap();
        assert_eq!(ref_leaf.jason_hl_off, 0x20);
        assert_eq!(ref_leaf.lucia_hl_off, 0x2c);
        assert_eq!(ref_leaf.jason_state_off, Some(0x18));
        assert_eq!(ref_leaf.lucia_state_off, Some(0x24));
        assert_eq!(ref_leaf.visible_chars_off, Some(0x30));

        let inline_leaf = resolve_char_switch_leaf_offsets(&fields, 0, 0x30).unwrap();
        assert_eq!(inline_leaf.jason_hl_off, 0x18);
        assert_eq!(inline_leaf.lucia_hl_off, 0x24);

        // Pure byte write & dirty-notification transitions (no redundant dirty on steady frame).
        let (mut j, mut l) = (0u8, 0u8);
        assert_eq!(apply_portrait_highlight_bytes(&mut j, &mut l, PortraitHighlightCmd::Inactive), (false, false));
        assert_eq!((j, l), (0, 0));
        assert_eq!(apply_portrait_highlight_bytes(&mut j, &mut l, PortraitHighlightCmd::HighlightJason), (true, false));
        assert_eq!((j, l), (1, 0));
        assert_eq!(apply_portrait_highlight_bytes(&mut j, &mut l, PortraitHighlightCmd::HighlightJason), (false, false));
        assert_eq!(apply_portrait_highlight_bytes(&mut j, &mut l, PortraitHighlightCmd::HighlightLucia), (true, true));
        assert_eq!((j, l), (0, 1));
        assert_eq!(apply_portrait_highlight_bytes(&mut j, &mut l, PortraitHighlightCmd::Clear), (false, true));
        assert_eq!((j, l), (0, 0));
        assert_eq!(apply_portrait_highlight_bytes(&mut j, &mut l, PortraitHighlightCmd::Clear), (false, false));
    }
}
