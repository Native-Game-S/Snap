//! Native GTA VI Display & Per-Item Graphics Settings Page (`DisplaySetting 0x8cb118f1`).
//!
//! Zero self-drawn overlay UI, zero `data.rpf` repack, zero new top-level Tabs, zero runtime
//! Xbox translation/emulation:
//! - Reuses RAGE's native `SettingsMenuDataProvider` and `DisplaySetting (0x8cb118f1)` (also
//!   handles `GraphicsSetting 0x7a62ca2d` directly if navigated).
//! - Group 0 provides a native `RadioToggle` switcher (`显示设置` vs `画质设置`) — identical to
//!   `ControlsSetting`'s proven `手柄 / 键盘鼠标` switcher, avoiding any 9th top-level Tab
//!   conflict with other feature branches.
//! - Uses 4 reflection-verified native RAGE control classes (all asserted with `offset_of!`):
//!   * `NativeLabelStepperItem` (`cls_Special`, `0x0687ddf8`, template `0xcfc54ad4`, size `0x80`)
//!   * `NativeIntStepperItem`   (`cls_Int`,     `0x0687e480`, template `0xe87016bd`, size `0x80`)
//!   * `NativeFloatSliderItem`  (`cls_Float`,   `0x0687ea80`, template `0x80f3187a`, size `0x80`)
//!   * `NativeToggleItem`       (`cls_Toggle`,  `0x0687ec00`, template `0x21fd55a2`, size `0x70`)
//!   * `NativeRadioItem`        (`cls_Radio`,   `0x0687e030`, template `0x99337444`, size `0x58`)
//! - Preserves native `DisplaySetting` calibration items (Brightness / Safezone) verbatim on the
//!   Display sub-page.
//! - Uses disjoint `CText::Get` hash range `0x7F0A_0000..=0x7F0F_FFFF` (KBM uses `0x7F01..0x7F08`).
//! - Strictly avoids `「` and `」` (missing in GTA VI Simplified Chinese font).

use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::{CString, c_char};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};

use crate::pc_kbm::{qpc_freq_hz, query_qpc};
use crate::pc_log;

// ============================================================================
// Verified RVAs in game_scarlett_master.exe v1.0.2.1
// ============================================================================

pub const CAT_DISPLAY_SETTING: u32 = 0x8cb1_18f1;
pub const CAT_GRAPHICS_SETTING: u32 = 0x7a62_ca2d;

pub const RADIO_GRP_GFX_SUBPAGE: u32 = 10;
pub const RADIO_GRP_GFX_ACTION: u32 = 11;

pub const GFX_HASH_NS_MIN: u32 = 0x7F0A_0000;
pub const GFX_HASH_NS_MAX: u32 = 0x7F0F_FFFF;

const LAYOUT_STANDARD_LIST: u32 = 0xe4df_46d5;

const TEMPLATE_RADIO: u32 = 0x9933_7444;
const TEMPLATE_SLIDER: u32 = 0x80f3_187a;
const TEMPLATE_TOGGLE: u32 = 0x21fd_55a2;
const TEMPLATE_INT_STEPPER: u32 = 0xe870_16bd;
const TEMPLATE_LABEL_STEPPER: u32 = 0xcfc5_4ad4;

const CONVERTER_FLOAT_DEFAULT: u32 = 0x0d2a_5170;
const CONVERTER_TOGGLE_ONOFF: u32 = 0x471b_54f1;

const PROP_ENABLED: u32 = 0x769b_5cd3;
const PROP_CAN_RESTORE: u32 = 0x654f_7df1;
const PROP_VALUE: u32 = 0xf4e5_3011;
const PROP_INDEX: u32 = 0x3dbc_f2f4;
const PROP_RANGE_SIZE: u32 = 0x3790_f4f2;
const PROP_LABEL_HASH: u32 = 0x8add_e3cc;

const RVA_DP_ON_FOCUSED: usize = 0x0239_b480;
const RVA_DP_REFRESH: usize = 0x0239_ac30;
const RVA_DP_SET_LAYOUT_STYLE: usize = 0x0239_d460;
const RVA_DP_UPDATE_INFOPANEL_VIS: usize = 0x0239_b7e0;

const RVA_ITEM_SRC_CREATE_GROUP: usize = 0x0239_e120;
const RVA_ITEM_SRC_FINALIZE_GROUP: usize = 0x0239_c710;
const RVA_ITEM_SRC_SORT_AND_COUNT: usize = 0x0239_e0a0;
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

// Native RAGE SettingsItem method RVAs
const RVA_QI_BASE: usize = 0x0239_ef20;
const RVA_QI_OBSERVED: usize = 0x023a_34a0;
const RVA_GET_CLASS_RADIO: usize = 0x0238_1e00;
const RVA_GET_CLASS_FLOAT: usize = 0x0238_18e0;
const RVA_GET_CLASS_TOGGLE: usize = 0x0238_1810;
const RVA_GET_CLASS_LABEL_STEPPER: usize = 0x0238_1ea0;
const RVA_GET_CLASS_INT_STEPPER: usize = 0x0238_1c20;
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

const MAGIC_GFX_RADIO: u32 = 0x4746_5852; // "GFXR"
const MAGIC_GFX_STEPPER: u32 = 0x4746_5853; // "GFXS"
const MAGIC_GFX_INT: u32 = 0x4746_5849; // "GFXI"
const MAGIC_GFX_FLOAT: u32 = 0x4746_5846; // "GFXF"
const MAGIC_GFX_TOGGLE: u32 = 0x4746_5854; // "GFXT"

// Hash sub-ranges inside 0x7F0A_0000..=0x7F0F_FFFF
const H_SUBHDR_BASE: u32 = 0x7F0A_0000;
const H_NAME_BASE: u32 = 0x7F0A_1000;
const H_STEP_LBL_P0: u32 = 0x7F0B_0000;
const H_STEP_LBL_P1: u32 = 0x7F0C_0000;
const H_DESC_P0: u32 = 0x7F0D_0000;
const H_DESC_P1: u32 = 0x7F0E_0000;
const H_ACT_NAME_P0: u32 = 0x7F0F_0000;
const H_ACT_NAME_P1: u32 = 0x7F0F_1000;

// ============================================================================
// Cross-DLL C-ABI Mirror (exact match with runtime/native/src/pc_settings.rs)
// ============================================================================

pub const PC_SETTINGS_CABI_VER: u32 = 2;
const APPLY_FLAG_SAVE_DISK: u32 = 1 << 0;
const APPLY_FLAG_DISPLAY: u32 = 1 << 1;
const APPLY_FLAG_GRAPHICS: u32 = 1 << 2;

const APPLY_RES_SAVED: u32 = 1 << 1;
const APPLY_RES_FRAME_RESET: u32 = 1 << 2;
const APPLY_RES_RESTART_REQ: u32 = 1 << 3;
const APPLY_RES_ROLLBACK_STARTED: u32 = 1 << 4;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PcSettingsFlatC {
    pub abi_version: u32,
    pub struct_size: u32,
    pub output_index: u32,
    pub window_mode: u32,
    pub width: u32,
    pub height: u32,
    pub fps_cap: u32,
    pub vsync: u32,
    pub osd_enabled: u8,
    pub osd_mode: u8,
    pub _pad_disp: [u8; 2],
    pub upscale_mode: u32,
    pub upscale_quality: u32,
    pub render_scale_pct: u32,
    pub fsr_sharpness_pct: u32,
    pub frame_gen_mode: u32,
    pub preset_id: u32,
    pub taa_quality: i32,
    pub sharpen_enabled: u8,
    pub _pad_aa: [u8; 3],
    pub taa_sharpen_intensity: f32,
    pub global_illumination_quality: i32,
    pub ambient_lighting_quality: i32,
    pub lighting_quality: i32,
    pub timecycle_quality: i32,
    pub csm_quality: i32,
    pub loc_shad_quality: i32,
    pub soft_shad: i32,
    pub ss_shad_quality: f32,
    pub world_height_shad_quality: f32,
    pub grass_shad: i32,
    pub alpha_shad_quality: i32,
    pub alpha_tinted_shad: u8,
    pub ptfx_shad: u8,
    pub rt_dyn_shad: u8,
    pub _pad_sh: u8,
    pub rt_dir_shad: i32,
    pub rt_loc_shad: i32,
    pub bvh_quality: i32,
    pub reflection_quality: i32,
    pub mirror_quality: i32,
    pub water_lighting_quality: i32,
    pub water_reflection_res_x: i32,
    pub water_reflection_res_y: i32,
    pub water_simulation_quality: i32,
    pub water_surface_wave_sim_quality: i32,
    pub water_tessellation_quality: i32,
    pub volumetrics_lighting_quality: i32,
    pub volumetrics_raymarch_quality: i32,
    pub volumetrics_raymarch_res_unclamped: u8,
    pub _pad_vol: [u8; 3],
    pub particle_quality: i32,
    pub particle_lighting_quality: i32,
    pub texture_streaming_quality: i32,
    pub anisotropic_filtering: u32,
    pub ped_prop_max_texture_quality: i32,
    pub vehicle_max_texture_quality: i32,
    pub vehicle_hd_count: i32,
    pub weapon_max_texture_quality: i32,
    pub manual_mip_bias: f32,
    pub tex_lod_scale_global: f32,
    pub lod_scale: f32,
    pub vehicle_lod_bias: f32,
    pub tessellation: i32,
    pub terrain_quality: i32,
    pub deepsurface_quality: i32,
    pub tree_quality: i32,
    pub tree_tessellation_enabled: u8,
    pub _pad_geo1: [u8; 3],
    pub imposter_quality: i32,
    pub alpha_transmission: i32,
    pub decoration_resolution_shift: i32,
    pub decal_quality: i32,
    pub damage_models_enabled: u8,
    pub _pad_geo2: [u8; 3],
    pub hair_quality: i32,
    pub hair_gpu_memory_budget: i32,
    pub hair_simulation_quality: i32,
    pub fur_display_quality: i32,
    pub subsurface_scatter_quality: i32,
    pub dof_quality: i32,
    pub motion_blur: u8,
    pub _pad_pf: [u8; 3],
    pub motion_blur_scale: f32,
    pub motion_blur_limit: f32,
    pub lens_flares_res_div_exp: i32,
    pub exp_mat_high: f32,
    pub exp_mat_med: f32,
    pub exp_mat_low: f32,
    pub exp_buildings: f32,
    pub exp_objects: f32,
    pub exp_hd: f32,
    pub exp_orphan_hd: f32,
    pub exp_lod: f32,
    pub exp_slod1: f32,
    pub exp_slod2: f32,
    pub exp_slod3: f32,
    pub exp_slod4: f32,
    pub exp_small_cull: f32,
    pub exp_max_upgrades: i32,
}

impl PcSettingsFlatC {
    pub fn fallback_series_x_defaults() -> Self {
        Self {
            abi_version: PC_SETTINGS_CABI_VER,
            struct_size: std::mem::size_of::<Self>() as u32,
            output_index: 0,
            window_mode: 0,
            width: 2560,
            height: 1440,
            fps_cap: 0,
            vsync: 0,
            osd_enabled: 0,
            osd_mode: 1,
            _pad_disp: [0; 2],
            upscale_mode: 0,
            upscale_quality: 0,
            render_scale_pct: 100,
            fsr_sharpness_pct: 0,
            frame_gen_mode: 0,
            preset_id: 3,
            taa_quality: 2,
            sharpen_enabled: 1,
            _pad_aa: [0; 3],
            taa_sharpen_intensity: 1.0,
            global_illumination_quality: 1,
            ambient_lighting_quality: 2,
            lighting_quality: 2,
            timecycle_quality: 2,
            csm_quality: 2,
            loc_shad_quality: 2,
            soft_shad: 2,
            ss_shad_quality: 0.5,
            world_height_shad_quality: 0.5,
            grass_shad: 1,
            alpha_shad_quality: 1,
            alpha_tinted_shad: 1,
            ptfx_shad: 1,
            rt_dyn_shad: 1,
            _pad_sh: 0,
            rt_dir_shad: 0,
            rt_loc_shad: 0,
            bvh_quality: 2,
            reflection_quality: 2,
            mirror_quality: 2,
            water_lighting_quality: 2,
            water_reflection_res_x: 512,
            water_reflection_res_y: 256,
            water_simulation_quality: 2,
            water_surface_wave_sim_quality: 2,
            water_tessellation_quality: 0,
            volumetrics_lighting_quality: 1,
            volumetrics_raymarch_quality: 1,
            volumetrics_raymarch_res_unclamped: 0,
            _pad_vol: [0; 3],
            particle_quality: 2,
            particle_lighting_quality: 2,
            texture_streaming_quality: 1,
            anisotropic_filtering: 0,
            ped_prop_max_texture_quality: 2,
            vehicle_max_texture_quality: 3,
            vehicle_hd_count: 2,
            weapon_max_texture_quality: 2,
            manual_mip_bias: 0.0,
            tex_lod_scale_global: 1.0,
            lod_scale: 1.0,
            vehicle_lod_bias: 0.0,
            tessellation: 2,
            terrain_quality: 1,
            deepsurface_quality: 2,
            tree_quality: 1,
            tree_tessellation_enabled: 0,
            _pad_geo1: [0; 3],
            imposter_quality: 1,
            alpha_transmission: 2,
            decoration_resolution_shift: 0,
            decal_quality: 2,
            damage_models_enabled: 1,
            _pad_geo2: [0; 3],
            hair_quality: 2,
            hair_gpu_memory_budget: 2,
            hair_simulation_quality: 2,
            fur_display_quality: 1,
            subsurface_scatter_quality: 1,
            dof_quality: 2,
            motion_blur: 1,
            _pad_pf: [0; 3],
            motion_blur_scale: 1.0,
            motion_blur_limit: 16.0,
            lens_flares_res_div_exp: 2,
            exp_mat_high: 1.0,
            exp_mat_med: 1.0,
            exp_mat_low: 1.0,
            exp_buildings: 1.0,
            exp_objects: 1.0,
            exp_hd: 1.0,
            exp_orphan_hd: 1.0,
            exp_lod: 1.0,
            exp_slod1: 1.0,
            exp_slod2: 1.0,
            exp_slod3: 1.0,
            exp_slod4: 1.0,
            exp_small_cull: 1.0,
            exp_max_upgrades: 5,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct PcSettingsRuntimeStatusC {
    pub abi_version: u32,
    pub struct_size: u32,
    pub fsr_available: u8,
    pub restart_required: u8,
    pub rollback_active: u8,
    pub osd_visible_live: u8,
    pub osd_mode_live: u8,
    pub window_borderless_live: u8,
    pub fg_available: u8,
    pub fg_unavail_reason: u8,
    pub rollback_remaining_sec: u32,
    pub refresh_hz: u32,
    pub vram_used_mb: u32,
    pub vram_budget_mb: u32,
    pub vram_est_delta_mb: i32,
    pub live_width: u32,
    pub live_height: u32,
    pub rollback_reverted_seq: u32,
}

type FnGetFlat = unsafe extern "C" fn(*mut PcSettingsFlatC, *mut PcSettingsFlatC, *mut PcSettingsFlatC) -> u32;
type FnApplyFlat = unsafe extern "C" fn(*const PcSettingsFlatC, u32) -> u32;
type FnRollbackCmd = unsafe extern "C" fn(u32) -> u32;
type FnQueryStatus = unsafe extern "C" fn(*const PcSettingsFlatC, *mut PcSettingsRuntimeStatusC) -> u32;
type FnGetDisplays = unsafe extern "C" fn(*mut u8, usize) -> usize;

struct NativeSettingsApi {
    get_flat: FnGetFlat,
    apply_flat: FnApplyFlat,
    rollback_cmd: FnRollbackCmd,
    query_status: FnQueryStatus,
    get_displays: FnGetDisplays,
}

static NATIVE_API: OnceLock<Option<NativeSettingsApi>> = OnceLock::new();

fn native_api() -> Option<&'static NativeSettingsApi> {
    NATIVE_API
        .get_or_init(|| unsafe {
            let h = GetModuleHandleA(b"doomsday_native.dll\0".as_ptr());
            if h.is_null() {
                return None;
            }
            let p_get = GetProcAddress(h, b"gta6_native_settings_get_flat\0".as_ptr())?;
            let p_app = GetProcAddress(h, b"gta6_native_settings_apply_flat\0".as_ptr())?;
            let p_rb = GetProcAddress(h, b"gta6_native_settings_display_rollback_cmd\0".as_ptr())?;
            let p_st = GetProcAddress(h, b"gta6_native_settings_query_status\0".as_ptr())?;
            let p_disp = GetProcAddress(h, b"gta6_native_settings_get_displays_text\0".as_ptr())?;
            Some(NativeSettingsApi {
                get_flat: std::mem::transmute(p_get),
                apply_flat: std::mem::transmute(p_app),
                rollback_cmd: std::mem::transmute(p_rb),
                query_status: std::mem::transmute(p_st),
                get_displays: std::mem::transmute(p_disp),
            })
        })
        .as_ref()
}

// ============================================================================
// Reflection-Verified Native RAGE Control Layouts (offset_of! asserted below)
// ============================================================================

#[repr(C)]
struct NativeRadioItem {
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
    template_hash: u32,           // +0x34
    vis_state: u8,                // +0x38
    enabled: u8,                  // +0x39
    can_restore_default: u8,      // +0x3a
    pad_3b: [u8; 5],              // +0x3b..0x40
    flags_40: [u8; 8],            // +0x40..0x48
    group_type: u32,              // +0x48
    item_id: u32,                 // +0x4c
    value: u8,                    // +0x50
    pad_51: [u8; 7],              // +0x51..0x58
    magic: u32,                   // +0x58
    field_id: u32,                // +0x5c
}

/// Native RAGE `SpecialSettingItem` (`cls_Special`, `0x0687ddf8`, template `0xcfc54ad4`, `0x80`B).
/// Renders a single-row `< label >` stepper where `label_hash (+0x68, PROP_LABEL_HASH)` resolves
/// any dynamic UTF-8 `CText` string while `value (+0x6c)` steps `minimum..=maximum` by `step`.
#[repr(C)]
pub struct NativeLabelStepperItem {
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
    template_hash: u32,           // +0x34 (= 0xcfc54ad4)
    vis_state: u8,                // +0x38
    enabled: u8,                  // +0x39
    can_restore_default: u8,      // +0x3a
    pad_3b: [u8; 5],              // +0x3b..0x40
    setting_hdr: [u64; 3],        // +0x40..0x58
    converter: u32,               // +0x58
    pad_5c: u32,                  // +0x5c
    obs_tbl: *const usize,        // +0x60
    label_hash: u32,              // +0x68 (PROP_LABEL_HASH = 0x8adde3cc)
    value: u32,                   // +0x6c (PROP_VALUE = 0xf4e53011)
    minimum: u32,                 // +0x70
    maximum: u32,                 // +0x74
    step: u32,                    // +0x78
    pad_7c: u32,                  // +0x7c
    // Private metadata beyond Rockstar's 0x80 size:
    magic: u32,                   // +0x80
    field_id: u32,                // +0x84
}

/// Native RAGE `SettingsIntItem` (`cls_Int`, `0x0687e480`, template `0xe87016bd`, `0x80`B).
#[repr(C)]
pub struct NativeIntStepperItem {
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
    field_id: u32,                // +0x84
}

#[repr(C)]
pub struct NativeFloatSliderItem {
    dispatch_tbl: *const usize,
    info_panel_tbl: *const usize,
    data_obj_tbl: *const usize,
    pad_18: u32,
    name_hash: u32,
    desc_hash: u32,
    custom_info_box: u32,
    tip_hash: u32,
    extra_2c: u32,
    extra_30: u32,
    template_hash: u32,
    vis_state: u8,
    enabled: u8,
    can_restore_default: u8,
    pad_3b: [u8; 5],
    setting_hdr: [u64; 3],
    converter: u32,
    pad_5c: u32,
    obs_tbl: *const usize,
    value: f32,
    minimum: f32,
    maximum: f32,
    step: f32,
    index: f32,
    range_size: f32,
    magic: u32,
    field_id: u32,
}

#[repr(C)]
pub struct NativeToggleItem {
    dispatch_tbl: *const usize,
    info_panel_tbl: *const usize,
    data_obj_tbl: *const usize,
    pad_18: u32,
    name_hash: u32,
    desc_hash: u32,
    custom_info_box: u32,
    tip_hash: u32,
    extra_2c: u32,
    extra_30: u32,
    template_hash: u32,
    vis_state: u8,
    enabled: u8,
    can_restore_default: u8,
    pad_3b: [u8; 5],
    setting_hdr: [u64; 3],
    converter: u32,
    pad_5c: u32,
    obs_tbl: *const usize,
    value: u8,
    minimum: u8,
    maximum: u8,
    step: u8,
    index: u8,
    range_size: u8,
    pad_6e: [u8; 2],
    magic: u32,
    field_id: u32,
}

enum OwnedGfxItem {
    Radio(Box<NativeRadioItem>),
    LabelStepper(Box<NativeLabelStepperItem>),
    IntStepper(Box<NativeIntStepperItem>),
    FloatSlider(Box<NativeFloatSliderItem>),
    Toggle(Box<NativeToggleItem>),
}
unsafe impl Send for OwnedGfxItem {}

impl OwnedGfxItem {
    fn as_ptr(&mut self) -> *mut u8 {
        match self {
            Self::Radio(b) => (&mut **b as *mut NativeRadioItem).cast(),
            Self::LabelStepper(b) => (&mut **b as *mut NativeLabelStepperItem).cast(),
            Self::IntStepper(b) => (&mut **b as *mut NativeIntStepperItem).cast(),
            Self::FloatSlider(b) => (&mut **b as *mut NativeFloatSliderItem).cast(),
            Self::Toggle(b) => (&mut **b as *mut NativeToggleItem).cast(),
        }
    }
}

struct GfxDispatchTables {
    info_panel: [usize; 6],
    data_obj: [usize; 10],
    radio: [usize; 10],
    label_stepper: [usize; 10],
    label_stepper_obs: [usize; 3],
    int_stepper: [usize; 10],
    int_stepper_obs: [usize; 2],
    float_slider: [usize; 10],
    float_obs: [usize; 2],
    toggle: [usize; 10],
    toggle_obs: [usize; 2],
}

static GFX_TABLES: OnceLock<GfxDispatchTables> = OnceLock::new();

fn gfx_tables(base: usize) -> &'static GfxDispatchTables {
    GFX_TABLES.get_or_init(|| GfxDispatchTables {
        info_panel: [
            gfx_item_dtor as *const () as usize,
            base + RVA_INFOPANEL_GET_HDR,
            base + RVA_INFOPANEL_M2,
            base + RVA_INFOPANEL_M3,
            base + RVA_INFOPANEL_M4,
            0,
        ],
        data_obj: [
            gfx_item_dtor as *const () as usize,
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
            gfx_item_dtor as *const () as usize,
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
        label_stepper: [
            gfx_item_dtor as *const () as usize,
            base + RVA_QI_OBSERVED,
            base + RVA_GET_CLASS_LABEL_STEPPER,
            base + RVA_ISA_OBSERVED,
            base + RVA_M4_OBSERVED,
            base + RVA_M5_OBSERVED,
            base + RVA_M6_OBSERVED,
            gfx_item_init as *const () as usize,
            gfx_item_update_vis as *const () as usize,
            gfx_label_stepper_refresh as *const () as usize,
        ],
        label_stepper_obs: [
            gfx_item_dtor as *const () as usize,
            gfx_label_stepper_on_changed as *const () as usize,
            base + RVA_RET_ZERO,
        ],
        int_stepper: [
            gfx_item_dtor as *const () as usize,
            base + RVA_QI_OBSERVED,
            base + RVA_GET_CLASS_INT_STEPPER,
            base + RVA_ISA_OBSERVED,
            base + RVA_M4_OBSERVED,
            base + RVA_M5_OBSERVED,
            base + RVA_M6_OBSERVED,
            gfx_item_init as *const () as usize,
            gfx_item_update_vis as *const () as usize,
            gfx_int_stepper_refresh as *const () as usize,
        ],
        int_stepper_obs: [
            gfx_item_dtor as *const () as usize,
            gfx_int_stepper_on_changed as *const () as usize,
        ],
        float_slider: [
            gfx_item_dtor as *const () as usize,
            base + RVA_QI_OBSERVED,
            base + RVA_GET_CLASS_FLOAT,
            base + RVA_ISA_OBSERVED,
            base + RVA_M4_OBSERVED,
            base + RVA_M5_OBSERVED,
            base + RVA_M6_OBSERVED,
            gfx_item_init as *const () as usize,
            gfx_item_update_vis as *const () as usize,
            gfx_float_refresh as *const () as usize,
        ],
        float_obs: [
            gfx_item_dtor as *const () as usize,
            gfx_float_on_changed as *const () as usize,
        ],
        toggle: [
            gfx_item_dtor as *const () as usize,
            base + RVA_QI_OBSERVED,
            base + RVA_GET_CLASS_TOGGLE,
            base + RVA_ISA_OBSERVED,
            base + RVA_M4_OBSERVED,
            base + RVA_M5_OBSERVED,
            base + RVA_M6_OBSERVED,
            gfx_item_init as *const () as usize,
            gfx_item_update_vis as *const () as usize,
            gfx_toggle_refresh as *const () as usize,
        ],
        toggle_obs: [
            gfx_item_dtor as *const () as usize,
            gfx_toggle_on_changed as *const () as usize,
        ],
    })
}

unsafe fn ensure_gfx_reflection_classes(base: usize) {
    type FnInit = unsafe extern "C" fn();
    let pairs = [
        (RVA_CLASS_RADIO_PTR, RVA_CLASS_RADIO_INIT),
        (RVA_CLASS_FLOAT_PTR, RVA_CLASS_FLOAT_INIT),
        (RVA_CLASS_TOGGLE_PTR, RVA_CLASS_TOGGLE_INIT),
        (RVA_CLASS_LABEL_STEPPER_PTR, RVA_CLASS_LABEL_STEPPER_INIT),
        (RVA_CLASS_INT_STEPPER_PTR, RVA_CLASS_INT_STEPPER_INIT),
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
// Complete Catalog of Display & Per-Item Graphics Fields
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyClass {
    Immediate,
    FrameReset,
    Restart,
    ReadOnly,
}

impl ApplyClass {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Immediate => "即时生效",
            Self::FrameReset => "帧边界重建",
            Self::Restart => "需重启游戏",
            Self::ReadOnly => "只读/安全锁定",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum GfxField {
    // Sub-page radios (0..=1)
    SubpageDisplay = 1,
    SubpageGraphics = 2,
    // Display items (10..=19)
    OutputMonitor = 10,
    WindowMode = 11,
    Resolution = 12,
    RefreshRate = 13,
    FpsCap = 14,
    Vsync = 15,
    HdrStatus = 16,
    OsdEnabled = 17,
    OsdMode = 18,
    // Frame Generation (19; explicit dispatch, default OFF, never modified by QuickPreset)
    FrameGenMode = 19,
    // Optional Quick Preset (20)
    QuickPreset = 20,
    // Upscaling (21..=24)
    UpscaleMode = 21,
    UpscaleQuality = 22,
    RenderScalePct = 23,
    FsrSharpnessPct = 24,
    // Antialiasing & Sharpen (25..=27)
    TaaQuality = 25,
    SharpenEnabled = 26,
    TaaSharpenIntensity = 27,
    // Lighting & GI (28..=31)
    GlobalIllumination = 28,
    AmbientLighting = 29,
    LightingQuality = 30,
    TimecycleQuality = 31,
    // Direct/Local/RT lighting-occlusion maps (32..=43)
    CsmQuality = 32,
    LocShadQuality = 33,
    SoftShad = 34,
    SsShadQuality = 35,
    WorldHeightShadQuality = 36,
    GrassShad = 37,
    AlphaShadQuality = 38,
    AlphaTintedShad = 39,
    PtfxShad = 40,
    RtDynShad = 41,
    RtDirShad = 42,
    RtLocShad = 43,
    // RT Geometry, Reflections & Water (44..=52)
    BvhQuality = 44,
    ReflectionQuality = 45,
    MirrorQuality = 46,
    WaterLighting = 47,
    WaterReflResX = 48,
    WaterReflResY = 49,
    WaterSimQuality = 50,
    WaterWaveSimLocked = 51,
    WaterTessellation = 52,
    // Volumetrics & Particles (53..=57)
    VolLighting = 53,
    VolRaymarch = 54,
    VolUnclamped = 55,
    ParticleQuality = 56,
    ParticleLighting = 57,
    // Textures, Streaming & Filtering (58..=65)
    TexStreamingQuality = 58,
    AnisotropicFiltering = 59,
    PedPropMaxTex = 60,
    VehicleMaxTex = 61,
    VehicleHdCount = 62,
    WeaponMaxTex = 63,
    ManualMipBias = 64,
    TexLodScaleGlobal = 65,
    // Geometry, Terrain, Vegetation & Hair (66..=81)
    LodScale = 66,
    VehicleLodBias = 67,
    Tessellation = 68,
    TerrainQuality = 69,
    DeepsurfaceQuality = 70,
    TreeQuality = 71,
    TreeTessellation = 72,
    ImposterQuality = 73,
    AlphaTransmission = 74,
    DecorResShift = 75,
    DecalQuality = 76,
    DamageModels = 77,
    HairQuality = 78,
    HairGpuMemBudget = 79,
    HairSimQuality = 80,
    FurDisplayQuality = 81,
    // Character & Post-FX (82..=87)
    SssQuality = 82,
    DofQuality = 83,
    MotionBlur = 84,
    MotionBlurScale = 85,
    MotionBlurLimit = 86,
    LensFlaresDivExp = 87,
    // Expert Texture Streaming Toggle & 14 Controls (88..=102)
    ShowExpertTexToggle = 88,
    ExpMatHigh = 89,
    ExpMatMed = 90,
    ExpMatLow = 91,
    ExpBuildings = 92,
    ExpObjects = 93,
    ExpHd = 94,
    ExpOrphanHd = 95,
    ExpLod = 96,
    ExpSlod1 = 97,
    ExpSlod2 = 98,
    ExpSlod3 = 99,
    ExpSlod4 = 100,
    ExpSmallCull = 101,
    ExpMaxUpgrades = 102,
    // Action rows (110..=113)
    ActionApply = 110,
    ActionResetPage = 111,
    ActionConfirmDisplay = 112,
    ActionRevertDisplay = 113,
}

const ALL_FIELDS: &[GfxField] = &[
    GfxField::SubpageDisplay,
    GfxField::SubpageGraphics,
    GfxField::OutputMonitor,
    GfxField::WindowMode,
    GfxField::Resolution,
    GfxField::RefreshRate,
    GfxField::FpsCap,
    GfxField::Vsync,
    GfxField::HdrStatus,
    GfxField::OsdEnabled,
    GfxField::OsdMode,
    GfxField::QuickPreset,
    GfxField::UpscaleMode,
    GfxField::UpscaleQuality,
    GfxField::RenderScalePct,
    GfxField::FsrSharpnessPct,
    GfxField::FrameGenMode,
    GfxField::TaaQuality,
    GfxField::SharpenEnabled,
    GfxField::TaaSharpenIntensity,
    GfxField::GlobalIllumination,
    GfxField::AmbientLighting,
    GfxField::LightingQuality,
    GfxField::TimecycleQuality,
    GfxField::CsmQuality,
    GfxField::LocShadQuality,
    GfxField::SoftShad,
    GfxField::SsShadQuality,
    GfxField::WorldHeightShadQuality,
    GfxField::GrassShad,
    GfxField::AlphaShadQuality,
    GfxField::AlphaTintedShad,
    GfxField::PtfxShad,
    GfxField::RtDynShad,
    GfxField::RtDirShad,
    GfxField::RtLocShad,
    GfxField::BvhQuality,
    GfxField::ReflectionQuality,
    GfxField::MirrorQuality,
    GfxField::WaterLighting,
    GfxField::WaterReflResX,
    GfxField::WaterReflResY,
    GfxField::WaterSimQuality,
    GfxField::WaterWaveSimLocked,
    GfxField::WaterTessellation,
    GfxField::VolLighting,
    GfxField::VolRaymarch,
    GfxField::VolUnclamped,
    GfxField::ParticleQuality,
    GfxField::ParticleLighting,
    GfxField::TexStreamingQuality,
    GfxField::AnisotropicFiltering,
    GfxField::PedPropMaxTex,
    GfxField::VehicleMaxTex,
    GfxField::VehicleHdCount,
    GfxField::WeaponMaxTex,
    GfxField::ManualMipBias,
    GfxField::TexLodScaleGlobal,
    GfxField::LodScale,
    GfxField::VehicleLodBias,
    GfxField::Tessellation,
    GfxField::TerrainQuality,
    GfxField::DeepsurfaceQuality,
    GfxField::TreeQuality,
    GfxField::TreeTessellation,
    GfxField::ImposterQuality,
    GfxField::AlphaTransmission,
    GfxField::DecorResShift,
    GfxField::DecalQuality,
    GfxField::DamageModels,
    GfxField::HairQuality,
    GfxField::HairGpuMemBudget,
    GfxField::HairSimQuality,
    GfxField::FurDisplayQuality,
    GfxField::SssQuality,
    GfxField::DofQuality,
    GfxField::MotionBlur,
    GfxField::MotionBlurScale,
    GfxField::MotionBlurLimit,
    GfxField::LensFlaresDivExp,
    GfxField::ShowExpertTexToggle,
    GfxField::ExpMatHigh,
    GfxField::ExpMatMed,
    GfxField::ExpMatLow,
    GfxField::ExpBuildings,
    GfxField::ExpObjects,
    GfxField::ExpHd,
    GfxField::ExpOrphanHd,
    GfxField::ExpLod,
    GfxField::ExpSlod1,
    GfxField::ExpSlod2,
    GfxField::ExpSlod3,
    GfxField::ExpSlod4,
    GfxField::ExpSmallCull,
    GfxField::ExpMaxUpgrades,
    GfxField::ActionApply,
    GfxField::ActionResetPage,
    GfxField::ActionConfirmDisplay,
    GfxField::ActionRevertDisplay,
];

impl GfxField {
    fn from_u32(v: u32) -> Option<Self> {
        ALL_FIELDS.iter().copied().find(|&f| f as u32 == v)
    }

    fn is_graphics_item(self) -> bool {
        let id = self as u32;
        (21..=87).contains(&id) || (89..=102).contains(&id)
    }

    pub fn zh_name(self) -> &'static str {
        match self {
            Self::SubpageDisplay => "显示设置",
            Self::SubpageGraphics => "画质设置（逐项可调）",
            Self::OutputMonitor => "输出显示器",
            Self::WindowMode => "显示模式",
            Self::Resolution => "分辨率",
            Self::RefreshRate => "刷新率",
            Self::FpsCap => "帧率上限",
            Self::Vsync => "垂直同步 (VSync)",
            Self::HdrStatus => "HDR 高动态范围输出",
            Self::OsdEnabled => "性能监视器 (OSD)",
            Self::OsdMode => "监视器显示模式",
            Self::QuickPreset => "画质预设（一键套用）",
            Self::UpscaleMode => "超分辨率方式",
            Self::UpscaleQuality => "超分质量档位",
            Self::RenderScalePct => "渲染分辨率缩放 (%)",
            Self::FsrSharpnessPct => "FSR 锐化强度 (%)",
            Self::FrameGenMode => "AMD FSR 帧生成",
            Self::TaaQuality => "TAA 抗锯齿质量",
            Self::SharpenEnabled => "画面锐化开关",
            Self::TaaSharpenIntensity => "TAA 锐化强度",
            Self::GlobalIllumination => "全局光照 (RTGI)",
            Self::AmbientLighting => "环境光照质量",
            Self::LightingQuality => "综合光照质量",
            Self::TimecycleQuality => "天气与时间周期光照",
            Self::CsmQuality => "太阳方向光阴影 (CSM)",
            Self::LocShadQuality => "局部光源阴影",
            Self::SoftShad => "软阴影质量",
            Self::SsShadQuality => "屏幕空间接触阴影",
            Self::WorldHeightShadQuality => "远景高度图阴影",
            Self::GrassShad => "草地阴影",
            Self::AlphaShadQuality => "半透明物体阴影",
            Self::AlphaTintedShad => "半透明着色阴影",
            Self::PtfxShad => "粒子阴影",
            Self::RtDynShad => "光追动态物体阴影",
            Self::RtDirShad => "光追方向光阴影",
            Self::RtLocShad => "光追局部光阴影",
            Self::BvhQuality => "光追 BVH 几何细节",
            Self::ReflectionQuality => "光线追踪反射质量",
            Self::MirrorQuality => "镜面反射质量",
            Self::WaterLighting => "水面光照质量",
            Self::WaterReflResX => "水面反射水平分辨率",
            Self::WaterReflResY => "水面反射垂直分辨率",
            Self::WaterSimQuality => "水面物理模拟质量",
            Self::WaterWaveSimLocked => "水面波浪模拟质量",
            Self::WaterTessellation => "水面网格细分",
            Self::VolLighting => "体积雾光照质量",
            Self::VolRaymarch => "体积雾光线步进质量",
            Self::VolUnclamped => "解除体积雾分辨率上限",
            Self::ParticleQuality => "粒子特效质量",
            Self::ParticleLighting => "粒子光照质量",
            Self::TexStreamingQuality => "贴图流送质量",
            Self::AnisotropicFiltering => "各向异性过滤 (AF)",
            Self::PedPropMaxTex => "行人配件最大贴图",
            Self::VehicleMaxTex => "载具最大贴图",
            Self::VehicleHdCount => "高清载具同时加载上限",
            Self::WeaponMaxTex => "武器最大贴图",
            Self::ManualMipBias => "手动 Mipmap 细节偏移",
            Self::TexLodScaleGlobal => "全局贴图 LOD 缩放 (%)",
            Self::LodScale => "世界几何 LOD 缩放 (%)",
            Self::VehicleLodBias => "载具 LOD 偏移 (%)",
            Self::Tessellation => "曲面细分质量",
            Self::TerrainQuality => "地形网格质量",
            Self::DeepsurfaceQuality => "深层表面位移质量",
            Self::TreeQuality => "树木模型质量",
            Self::TreeTessellation => "树木曲面细分",
            Self::ImposterQuality => "远景树木代理质量",
            Self::AlphaTransmission => "植被半透明透射质量",
            Self::DecorResShift => "场景装饰物分辨率降档",
            Self::DecalQuality => "贴花质量",
            Self::DamageModels => "载具与场景损伤模型",
            Self::HairQuality => "毛发渲染质量",
            Self::HairGpuMemBudget => "毛发显存预算",
            Self::HairSimQuality => "毛发物理模拟质量",
            Self::FurDisplayQuality => "皮毛显示质量",
            Self::SssQuality => "次表面散射 (SSS)",
            Self::DofQuality => "景深效果 (DoF)",
            Self::MotionBlur => "动态模糊开关",
            Self::MotionBlurScale => "动态模糊强度 (%)",
            Self::MotionBlurLimit => "动态模糊采样上限",
            Self::LensFlaresDivExp => "镜头光晕分辨率降档",
            Self::ShowExpertTexToggle => "显示高级贴图流送微调（14 项）",
            Self::ExpMatHigh => "高优先级材质贴图倍率",
            Self::ExpMatMed => "中优先级材质贴图倍率",
            Self::ExpMatLow => "低优先级材质贴图倍率",
            Self::ExpBuildings => "建筑贴图流送倍率",
            Self::ExpObjects => "物件贴图流送倍率",
            Self::ExpHd => "高清模型贴图倍率",
            Self::ExpOrphanHd => "独立高清贴图倍率",
            Self::ExpLod => "常规 LOD 贴图倍率",
            Self::ExpSlod1 => "远景 SLOD1 贴图倍率",
            Self::ExpSlod2 => "远景 SLOD2 贴图倍率",
            Self::ExpSlod3 => "远景 SLOD3 贴图倍率",
            Self::ExpSlod4 => "远景 SLOD4 贴图倍率",
            Self::ExpSmallCull => "小物体贴图剔除阈值",
            Self::ExpMaxUpgrades => "每帧最大贴图升阶数",
            Self::ActionApply => "应用并保存设置",
            Self::ActionResetPage => "恢复默认设置",
            Self::ActionConfirmDisplay => "确认保留当前显示设置",
            Self::ActionRevertDisplay => "立即恢复原分辨率",
        }
    }

    pub fn apply_class(self) -> ApplyClass {
        match self {
            Self::RefreshRate | Self::HdrStatus | Self::WaterWaveSimLocked => ApplyClass::ReadOnly,
            // 25 Restart-Only fields (1:1 match with pc_settings::compute_restart_required)
            Self::BvhQuality
            | Self::PedPropMaxTex
            | Self::VehicleMaxTex
            | Self::VehicleHdCount
            | Self::WeaponMaxTex
            | Self::RtDirShad
            | Self::RtLocShad
            | Self::HairGpuMemBudget
            | Self::WaterTessellation
            | Self::TreeTessellation
            | Self::TaaQuality
            | Self::AmbientLighting
            | Self::LocShadQuality
            | Self::ReflectionQuality
            | Self::MirrorQuality
            | Self::WaterLighting
            | Self::WaterSimQuality
            | Self::VolRaymarch
            | Self::VolUnclamped
            | Self::ParticleLighting
            | Self::TerrainQuality
            | Self::DeepsurfaceQuality
            | Self::DecorResShift
            | Self::HairQuality
            | Self::SssQuality => ApplyClass::Restart,
            // Display/Upscaling + 5 Phase-2 verified live Frame-Reset fields
            Self::OutputMonitor
            | Self::WindowMode
            | Self::Resolution
            | Self::UpscaleMode
            | Self::UpscaleQuality
            | Self::RenderScalePct
            | Self::FsrSharpnessPct
            | Self::GlobalIllumination
            | Self::CsmQuality
            | Self::SoftShad
            | Self::VolLighting
            | Self::MotionBlur => ApplyClass::FrameReset,
            _ => ApplyClass::Immediate,
        }
    }

    pub fn zh_summary(self) -> &'static str {
        match self {
            Self::SubpageDisplay => "配置输出显示器、窗口模式、分辨率、帧率上限、垂直同步、性能监视器 (OSD) 及原版亮度/安全区校准。",
            Self::SubpageGraphics => "逐项独立微调超分辨率与全部 66 项已核实活跃画质项，并可按需展开尾部 14 项专家贴图流送微调；默认与 Series X 原厂画质 1:1 等价。",
            Self::OutputMonitor => "选择游戏窗口所在的物理显示器（来自 Windows/DXGI 真实枚举）。切换后将触发 15 秒自动回退保护。",
            Self::WindowMode => "在无边框全屏（推荐，支持低延迟 Flip-Model）与可拖动窗口化之间切换。切换后将触发 15 秒自动回退保护。",
            Self::Resolution => "调整游戏主输出分辨率。无边框全屏下自动铺满屏幕，窗口化下同步缩放窗口大小，切换后 15 秒未确认自动恢复。",
            Self::RefreshRate => "当前 Windows 桌面刷新率（只读）。PC 版无边框/窗口模式下自动同步桌面刷新率，开启垂直同步时按此频率对齐。",
            Self::FpsCap => "使用原生高分辨率 WaitableTimer 精确限制帧率上限，可降低满载功耗或稳定帧时间。",
            Self::Vsync => "控制垂直同步间隔：关闭（允许撕裂以获得最低延迟）、开启（对齐刷新率）或半速刷新（1/2 刷新率）。",
            Self::HdrStatus => "当前 PC 交换链为纯 SDR (RGBA8_UNORM)，尚未启用 10-bit/FP16 HDR 输出，因此诚实保持只读禁用。",
            Self::OsdEnabled => "开启或关闭右上角原生 D3D12 性能监视器，与键盘 F10 快捷键实时双向同步；默认关闭且零性能开销。",
            Self::OsdMode => "切换性能监视器视图：精简模式仅显示 FPS、帧时间与 1% low；详细模式额外显示 GPU/VRAM/CPU 与当前超分及分辨率信息。",
            Self::QuickPreset => "一键填充下方全部独立画质项的快捷入口；修改任意单项后将自动切回“自定义”。极高*档位仅在明确验证安全的范围内提升，绝不启用不安全档位。",
            Self::UpscaleMode => "选择原生时间抗锯齿 (TAA2) 或官方 PC 版 AMD FidelityFX FSR 3.1+ 超分辨率；缺少官方 DLL 时诚实回退原生 TAA2。",
            Self::UpscaleQuality => "选择常用超分渲染比例档位（100% 原生抗锯齿 / 75% 超高质量 / 67% 质量 / 59% 平衡 / 50% 性能），或拖动下方滑块自定义。",
            Self::RenderScalePct => "精确调整内部 3D 渲染分辨率比例（50% 至 100%）。UI 始终以原生高清画布合成不被模糊；首版禁用超过 100% 的超采样。",
            Self::FsrSharpnessPct => "调整 FSR 3.1+ 内置 RCAS 锐化强度（0% 关闭至 100% 最强），仅在超分辨率方式设为 AMD FSR 3.1+ 时生效。",
            Self::FrameGenMode => "使用官方 PC 版 AMD FidelityFX 显式帧生成（零代理交换链，默认关闭）。插帧仅提升显示流畅度，绝不计入原生帧率统计；开启后性能监视器将同时显示原生帧率与显示帧率。镜头切换与暂停菜单期间自动重置，绝不输出伪造重复帧。",
            Self::TaaQuality => "调整原生 TAA 抗锯齿采样质量。为保护时间全局光照与反射稳定性，最低限定为标准 (1)，禁止完全关闭。",
            Self::SharpenEnabled => "开关原生 TAA 后期锐化通道（CSettings +0x5b0）。关闭时下方 TAA 锐化强度滑块将置灰。",
            Self::TaaSharpenIntensity => "调整原生 TAA 后期锐化强度（CSettings +0x2c8，默认 1.00，最高 4.00）。",
            Self::GlobalIllumination => "调整光线追踪全局光照 (RTGI) 质量（0 低 / 1 中[默认] / 2 高）。因实测极高 (3) 存在反射色彩异常，已在安全门禁中封顶为高 (2)。",
            Self::AmbientLighting => "调整环境光照与间接环境遮蔽质量，降低档位可释放部分 GPU 像素开销。",
            Self::LightingQuality => "调整场景主光源与局部光照计算质量，低档在复杂城市场景可显著节省 GPU 耗时。",
            Self::TimecycleQuality => "调整天气系统与昼夜时间周期光照采样精度。",
            Self::CsmQuality => "调整太阳级联阴影贴图 (CSM) 分辨率（0:1536 / 1:1280 省电 / 2:2048 默认 / 3:4096 锐利）。",
            Self::LocShadQuality => "调整路灯、车灯等局部光源的阴影贴图质量与显存池开销（调低可显著减少显存占用）。",
            Self::SoftShad => "调整阴影边缘柔化滤波抽头数（低档更快，高/极高档阴影边缘更平滑）。",
            Self::SsShadQuality => "调整屏幕空间接触阴影精度（0% 关闭至 100% 最高），增强细小物件与地面的贴合感。",
            Self::WorldHeightShadQuality => "调整大范围远景地形高度图阴影精度（0% 关闭至 100% 最高）。",
            Self::GrassShad => "控制草地与低矮植被是否接收及投射阴影。",
            Self::AlphaShadQuality => "控制树叶、栅栏等半透明贴图投射阴影的采样质量。",
            Self::AlphaTintedShad => "开启后允许彩色半透明材质（如彩绘玻璃）投射带色彩倾向的阴影。",
            Self::PtfxShad => "开启后允许烟雾、尘土等粒子特效参与阴影接收与投射。",
            Self::RtDynShad => "控制动态移动物体是否加入光追阴影加速结构。",
            Self::RtDirShad => "启用 RAGE 原生光线追踪太阳方向光阴影（含接触硬化与时序降噪，中/高档显著提升阴影锐度，但增加光追开销）。",
            Self::RtLocShad => "启用 RAGE 原生光线追踪局部光源阴影（大幅提升室内与夜间多光源阴影精度，会增加 RTAS 与光追耗时）。",
            Self::BvhQuality => "控制光线追踪 BVH 加速结构池大小与几何细节（低档可节省约 150 MB 显存并降低 RTAS 构建耗时；需重启生效）。",
            Self::ReflectionQuality => "调整水面、车身与玻璃的光线追踪反射采样质量与距离。",
            Self::MirrorQuality => "调整室内镜子与高光反射面的分辨率与更新精度（调低可节省约 150-240 MB 显存）。",
            Self::WaterLighting => "调整海洋与水体表面光照、散射与焦散计算质量。",
            Self::WaterReflResX => "独立调整水体平面反射贴图的水平像素宽度（128 至 2048）。",
            Self::WaterReflResY => "独立调整水体平面反射贴图的垂直像素高度（64 至 1024）。",
            Self::WaterSimQuality => "调整水体交互波纹与流体模拟更新质量。",
            Self::WaterWaveSimLocked => "实测降档至 1 会在进入 3D 时稳定触发引擎空指针崩溃，已由 PC 安全门禁永久锁定为 Series X 原厂高档 (2)。",
            Self::WaterTessellation => "调整海面网格细分密度（标准 512 / 中 768 / 高 1024 网格）。",
            Self::VolLighting => "调整体积雾、云层与丁达尔光束的光照散射质量。",
            Self::VolRaymarch => "调整体积雾光线步进采样密度（调低可减少约 120-250 MB 显存与像素着色耗时）。",
            Self::VolUnclamped => "解除体积雾内部步进分辨率限制，提升高分辨率下的体积光锐度，但会增加显存与 GPU 负载。",
            Self::ParticleQuality => "调整爆炸、火花、水花与烟雾等粒子特效的分辨率与发射密度。",
            Self::ParticleLighting => "调整粒子特效接收环境光与局部光源照亮的精度。",
            Self::TexStreamingQuality => "调整贴图流送清晰度预算（提高增强材质锐度，调低有助于 8-12 GB 显卡减少显存占用）。",
            Self::AnisotropicFiltering => "PC 原生各向异性过滤（直接重建原生 D3D12 采样器，绝不影响点采样与阴影 PCF；推荐 16x 显著提升斜角路面清晰度）。",
            Self::PedPropMaxTex => "设置行人配饰贴图最高分辨率档位（启动期池配置，需重启生效）。",
            Self::VehicleMaxTex => "设置载具车身与内饰贴图最高分辨率档位（启动期池配置，需重启生效）。",
            Self::VehicleHdCount => "设置附近同时保持高清贴图流送的载具数量上限（0 至 10，需重启生效）。",
            Self::WeaponMaxTex => "设置武器模型贴图最高分辨率档位（启动期池配置，需重启生效）。",
            Self::ManualMipBias => "手动调整全局采样器 Mipmap 偏移（负值更锐利但可能增加闪烁，正值更柔和；0.00 为原厂默认）。",
            Self::TexLodScaleGlobal => "全局缩放贴图流送距离倍率（10% 至 100%，降低可减少远景高清贴图压力）。",
            Self::LodScale => "调整世界建筑、道路与物件的几何细节切换距离（50% 至 100%）。",
            Self::VehicleLodBias => "调整远景载具几何细节切换偏移（值越大越早切换至简化模型，可节省网格着色开销）。",
            Self::Tessellation => "调整通用几何曲面细分质量。",
            Self::TerrainQuality => "调整地面与海滩地形网格细分及高度图细节（调低可减少约 100-200 MB 显存）。",
            Self::DeepsurfaceQuality => "调整泥地、沙地等深层可变形地表的位移细节。",
            Self::TreeQuality => "调整树木枝干与树冠的几何细节与切换距离。",
            Self::TreeTessellation => "开启或关闭近景树木树干的曲面细分细节。",
            Self::ImposterQuality => "调整远景树木代理广告牌的贴图与切换质量（调低可节省约 175-350 MB 显存）。",
            Self::AlphaTransmission => "调整树叶与半透明植被的透光散射质量，丛林场景降档可提升帧率。",
            Self::DecorResShift => "对草丛、碎石等装饰物缓冲执行降分辨率偏移（0 全分辨率，数值越大分辨率越低）。",
            Self::DecalQuality => "调整弹孔、轮胎印与墙面涂鸦等贴花显示距离与数量。",
            Self::DamageModels => "开关载具碰撞形变与场景破坏模型（关闭可节省可观的 Mesh Shader 几何开销）。",
            Self::HairQuality => "调整角色发丝着色与渲染细节档位。",
            Self::HairGpuMemBudget => "调整发丝渲染专用显存预算（45 / 64 / 90 / 128 MB）。",
            Self::HairSimQuality => "调整实时发丝物理模拟的人数与精度上限。",
            Self::FurDisplayQuality => "调整动物与服装皮毛渲染细节档位。",
            Self::SssQuality => "调整角色皮肤次表面散射 (SSS) 光照质量。",
            Self::DofQuality => "PC 原生景深控制（直接写入 DoFManager，可完全关闭过场与瞄准景深模糊）。",
            Self::MotionBlur => "开关全局镜头与物体动态模糊。",
            Self::MotionBlurScale => "调整动态模糊拖影强度（0% 至 400%）。",
            Self::MotionBlurLimit => "调整动态模糊最大采样步数上限（8 至 32）。",
            Self::LensFlaresDivExp => "调整太阳与车灯镜头光晕缓冲的降采样指数（0 为全分辨率，2 为 1/4 默认）。",
            Self::ShowExpertTexToggle => "展开或收起尾部 14 项专家级分类贴图流送微调（0x52c..0x560）；收起时不重置已修改的草稿值。",
            Self::ExpMatHigh => "专家微调：高优先级材质贴图流送距离倍率（默认 1.00）。",
            Self::ExpMatMed => "专家微调：中优先级材质贴图流送距离倍率（默认 1.00）。",
            Self::ExpMatLow => "专家微调：低优先级材质贴图流送距离倍率（默认 1.00）。",
            Self::ExpBuildings => "专家微调：建筑群贴图流送距离倍率（默认 1.00）。",
            Self::ExpObjects => "专家微调：场景物件贴图流送距离倍率（默认 1.00）。",
            Self::ExpHd => "专家微调：近景高清资产贴图流送倍率（默认 1.00）。",
            Self::ExpOrphanHd => "专家微调：独立高清资产贴图流送倍率（默认 1.00）。",
            Self::ExpLod => "专家微调：常规 LOD 模型贴图流送倍率（默认 1.00）。",
            Self::ExpSlod1 => "专家微调：中远景 SLOD1 贴图流送倍率（默认 1.00）。",
            Self::ExpSlod2 => "专家微调：远景 SLOD2 贴图流送倍率（默认 1.00）。",
            Self::ExpSlod3 => "专家微调：超远景 SLOD3 贴图流送倍率（默认 1.00）。",
            Self::ExpSlod4 => "专家微调：极远景 SLOD4 贴图流送倍率（默认 1.00）。",
            Self::ExpSmallCull => "专家微调：小尺寸物件贴图剔除阈值（默认 1.00）。",
            Self::ExpMaxUpgrades => "专家微调：每帧允许升级至高清 Mipmap 的最大贴图数量（5 至 10，默认 5）。",
            Self::ActionApply => "应用全部已修改的显示与画质设置并原子保存至 %LocalAppData%\\doomsday\\settings.json（即时项立即生效，帧边界项安全重建，需重启项自动提示）。",
            Self::ActionResetPage => "将当前子页的全部设置恢复为 Series X 原厂默认基准（点击“应用并保存设置”或退出确认后生效并落盘）。",
            Self::ActionConfirmDisplay => "确认保留刚刚应用的新分辨率与窗口模式，立即停止 15 秒自动回退倒计时。",
            Self::ActionRevertDisplay => "立即取消新分辨率并回退至修改前的显示器、窗口模式与分辨率。",
        }
    }
}

// ============================================================================
// Discrete Option Tables
// ============================================================================

const FPS_CAPS: &[u32] = &[0, 30, 45, 60, 90, 120, 144, 165, 240];
const WATER_RES_X: &[i32] = &[128, 256, 384, 512, 768, 1024, 1536, 2048];
const WATER_RES_Y: &[i32] = &[64, 128, 192, 256, 384, 512, 768, 1024];
const MIP_BIASES: &[f32] = &[
    -2.0, -1.75, -1.5, -1.25, -1.0, -0.75, -0.5, -0.25, 0.0, 0.25, 0.5, 0.75, 1.0, 1.25, 1.5,
    1.75, 2.0,
];

fn nearest_idx_u32(slice: &[u32], val: u32) -> u32 {
    slice
        .iter()
        .enumerate()
        .min_by_key(|&(_, &x)| x.abs_diff(val))
        .map_or(0, |(i, _)| i as u32)
}

fn nearest_idx_i32(slice: &[i32], val: i32) -> u32 {
    slice
        .iter()
        .enumerate()
        .min_by_key(|&(_, &x)| (x - val).abs())
        .map_or(0, |(i, _)| i as u32)
}

fn nearest_idx_f32(slice: &[f32], val: f32) -> u32 {
    slice
        .iter()
        .enumerate()
        .min_by(|&(_, a), &(_, b)| (a - val).abs().total_cmp(&(b - val).abs()))
        .map_or(0, |(i, _)| i as u32)
}

const SUBHDR_NAMES: &[&str] = &[
    "显示与画质分类",           // 0
    "显示输出与窗口",           // 1
    "性能监视器 (OSD)",         // 2
    "显示配置操作",             // 3
    "画质预设（一键套用）",     // 4
    "超分辨率、渲染缩放与帧生成", // 5
    "抗锯齿与锐化",             // 6
    "光照与全局光照",           // 7
    "阴影与光追阴影",           // 8
    "光追几何、反射与水面",     // 9
    "体积雾与粒子",             // 10
    "贴图、流送与过滤",         // 11
    "几何、地形、植被与毛发",   // 12
    "角色与后期效果",           // 13
    "高级贴图流送微调（专家）", // 14
    "画质配置操作",             // 15
    "分辨率更改确认（15 秒倒计时）", // 16
];

// ============================================================================
// Quick-Apply Presets (Draft-fill shortcut ONLY; never overrides individual edits)
// ============================================================================

/// Applies a quick preset (`1=Low, 2=Med, 3=HighSeriesX, 4=Ultra`) onto `dst` while respecting
/// all safety gates (`gi <= 2`, `water_surface_wave_sim_quality == 2`, `render_scale_pct <= 100`).
pub fn apply_quick_preset(dst: &mut PcSettingsFlatC, defs: &PcSettingsFlatC, preset_id: u32) {
    // Preserve Display & OSD & Upscaling fields when applying a Graphics quick preset.
    let saved_out = dst.output_index;
    let saved_wm = dst.window_mode;
    let saved_w = dst.width;
    let saved_h = dst.height;
    let saved_fps = dst.fps_cap;
    let saved_vs = dst.vsync;
    let saved_osd_en = dst.osd_enabled;
    let saved_osd_m = dst.osd_mode;
    let saved_up_m = dst.upscale_mode;
    let saved_up_q = dst.upscale_quality;
    let saved_rs = dst.render_scale_pct;
    let saved_sh = dst.fsr_sharpness_pct;
    let saved_fg = dst.frame_gen_mode;

    *dst = *defs;
    dst.output_index = saved_out;
    dst.window_mode = saved_wm;
    dst.width = saved_w;
    dst.height = saved_h;
    dst.fps_cap = saved_fps;
    dst.vsync = saved_vs;
    dst.osd_enabled = saved_osd_en;
    dst.osd_mode = saved_osd_m;
    dst.upscale_mode = saved_up_m;
    dst.upscale_quality = saved_up_q;
    dst.render_scale_pct = saved_rs;
    dst.fsr_sharpness_pct = saved_sh;
    dst.frame_gen_mode = saved_fg;

    match preset_id {
        1 => {
            // Low: high GPU/VRAM relief for 8 GB cards
            dst.preset_id = 1;
            dst.global_illumination_quality = 0;
            dst.ambient_lighting_quality = 0;
            dst.lighting_quality = 0;
            dst.timecycle_quality = 1;
            dst.csm_quality = 1;
            dst.loc_shad_quality = 0;
            dst.soft_shad = 0;
            dst.ss_shad_quality = 0.0;
            dst.world_height_shad_quality = 0.0;
            dst.grass_shad = 0;
            dst.alpha_shad_quality = 0;
            dst.alpha_tinted_shad = 0;
            dst.ptfx_shad = 0;
            dst.rt_dyn_shad = 0;
            dst.rt_dir_shad = 0;
            dst.rt_loc_shad = 0;
            dst.bvh_quality = 0;
            dst.reflection_quality = 0;
            dst.mirror_quality = 0;
            dst.water_lighting_quality = 0;
            dst.water_reflection_res_x = 256;
            dst.water_reflection_res_y = 128;
            dst.water_simulation_quality = 0;
            dst.water_tessellation_quality = 0;
            dst.volumetrics_lighting_quality = 0;
            dst.volumetrics_raymarch_quality = 0;
            dst.volumetrics_raymarch_res_unclamped = 0;
            dst.particle_quality = 0;
            dst.particle_lighting_quality = 0;
            dst.texture_streaming_quality = 0;
            dst.anisotropic_filtering = 3; // 4x
            dst.ped_prop_max_texture_quality = 1;
            dst.vehicle_max_texture_quality = 1;
            dst.vehicle_hd_count = 1;
            dst.weapon_max_texture_quality = 1;
            dst.lod_scale = 0.70;
            dst.vehicle_lod_bias = 0.50;
            dst.tessellation = 0;
            dst.terrain_quality = 0;
            dst.deepsurface_quality = 0;
            dst.tree_quality = 0;
            dst.tree_tessellation_enabled = 0;
            dst.imposter_quality = 0;
            dst.alpha_transmission = 0;
            dst.decoration_resolution_shift = 2;
            dst.decal_quality = 0;
            dst.damage_models_enabled = 0;
            dst.hair_quality = 0;
            dst.hair_gpu_memory_budget = 0;
            dst.hair_simulation_quality = 0;
            dst.fur_display_quality = 1;
            dst.subsurface_scatter_quality = 0;
            dst.dof_quality = 0;
        }
        2 => {
            // Medium: balanced 1440p 60+ fps profile
            dst.preset_id = 2;
            dst.global_illumination_quality = 1;
            dst.ambient_lighting_quality = 1;
            dst.lighting_quality = 1;
            dst.csm_quality = 1;
            dst.loc_shad_quality = 1;
            dst.soft_shad = 1;
            dst.grass_shad = 1;
            dst.alpha_shad_quality = 1;
            dst.rt_dir_shad = 0;
            dst.rt_loc_shad = 0;
            dst.bvh_quality = 1;
            dst.reflection_quality = 1;
            dst.mirror_quality = 1;
            dst.water_lighting_quality = 1;
            dst.water_reflection_res_x = 384;
            dst.water_reflection_res_y = 192;
            dst.water_simulation_quality = 1;
            dst.volumetrics_lighting_quality = 1;
            dst.volumetrics_raymarch_quality = 0;
            dst.particle_quality = 1;
            dst.particle_lighting_quality = 1;
            dst.texture_streaming_quality = 1;
            dst.anisotropic_filtering = 4; // 8x
            dst.lod_scale = 0.85;
            dst.vehicle_lod_bias = 0.25;
            dst.tessellation = 1;
            dst.terrain_quality = 1;
            dst.deepsurface_quality = 1;
            dst.tree_quality = 1;
            dst.imposter_quality = 1;
            dst.alpha_transmission = 1;
            dst.decoration_resolution_shift = 1;
            dst.decal_quality = 1;
            dst.hair_quality = 1;
            dst.hair_gpu_memory_budget = 1;
            dst.hair_simulation_quality = 1;
            dst.subsurface_scatter_quality = 1;
            dst.dof_quality = 1;
        }
        3 => {
            // High (Series X exact original)
            dst.preset_id = 3;
        }
        4 => {
            // Ultra*: verified safe upgrades ONLY (GI clamped to 2, wat_wave locked to 2!)
            dst.preset_id = 4;
            dst.global_illumination_quality = 2; // GI=3 hard-blocked!
            dst.ambient_lighting_quality = 3;
            dst.lighting_quality = 3;
            dst.timecycle_quality = 3;
            dst.csm_quality = 3;
            dst.loc_shad_quality = 3;
            dst.soft_shad = 3;
            dst.ss_shad_quality = 1.0;
            dst.world_height_shad_quality = 1.0;
            dst.grass_shad = 2;
            dst.alpha_shad_quality = 2;
            dst.alpha_tinted_shad = 1;
            dst.ptfx_shad = 1;
            dst.rt_dyn_shad = 1;
            dst.rt_dir_shad = 1;
            dst.rt_loc_shad = 1;
            dst.bvh_quality = 3;
            dst.reflection_quality = 3;
            dst.mirror_quality = 3;
            dst.water_lighting_quality = 3;
            dst.water_reflection_res_x = 1024;
            dst.water_reflection_res_y = 512;
            dst.water_simulation_quality = 3;
            dst.water_tessellation_quality = 2;
            dst.volumetrics_lighting_quality = 2;
            dst.volumetrics_raymarch_quality = 2;
            dst.volumetrics_raymarch_res_unclamped = 1;
            dst.particle_quality = 3;
            dst.particle_lighting_quality = 3;
            dst.texture_streaming_quality = 2;
            dst.anisotropic_filtering = 5; // 16x
            dst.ped_prop_max_texture_quality = 3;
            dst.vehicle_max_texture_quality = 3;
            dst.vehicle_hd_count = 4;
            dst.weapon_max_texture_quality = 3;
            dst.lod_scale = 1.0;
            dst.vehicle_lod_bias = 0.0;
            dst.tessellation = 3;
            dst.terrain_quality = 2;
            dst.deepsurface_quality = 3;
            dst.tree_quality = 2;
            dst.tree_tessellation_enabled = 1;
            dst.imposter_quality = 2;
            dst.alpha_transmission = 3;
            dst.decoration_resolution_shift = 0;
            dst.decal_quality = 3;
            dst.damage_models_enabled = 1;
            dst.hair_quality = 3;
            dst.hair_gpu_memory_budget = 3;
            dst.hair_simulation_quality = 3;
            dst.fur_display_quality = 2;
            dst.subsurface_scatter_quality = 2;
            dst.dof_quality = 2;
        }
        _ => {
            dst.preset_id = 0;
        }
    }
    dst.water_surface_wave_sim_quality = 2;
    dst.global_illumination_quality = dst.global_illumination_quality.clamp(0, 2);
}

// ============================================================================
// State & Display Enumeration Cache
// ============================================================================

#[derive(Clone, Debug)]
struct DisplayMonitorEntry {
    _index: u32,
    name: String,
    modes: Vec<(u32, u32)>,
}

#[derive(Clone, Copy, Debug)]
enum TrackedItemKind {
    LabelStepper,
    IntStepper,
    FloatSlider,
    Toggle,
    ActionRadio,
}

#[derive(Clone, Copy, Debug)]
struct TrackedItem {
    field: GfxField,
    kind: TrackedItemKind,
    ptr: usize,
}

struct GfxSettingsUiState {
    selected_subpage: u8, // 0 = Display, 1 = Graphics
    show_expert_tex: bool,
    session_open: bool,
    on_our_page: bool,
    current_dp: usize,
    text_phase: u8,
    status_note: String,
    snapshot: PcSettingsFlatC,
    staged: PcSettingsFlatC,
    defaults: PcSettingsFlatC,
    boot: PcSettingsFlatC,
    rt_status: PcSettingsRuntimeStatusC,
    last_rollback_seq: u32,
    last_poll_qpc: i64,
    displays: Vec<DisplayMonitorEntry>,
    owned_items: Vec<OwnedGfxItem>,
    tracked_items: Vec<TrackedItem>,
    text_cache: HashMap<u32, CString>,
}

static GFX_UI_OPEN_FAST: AtomicBool = AtomicBool::new(false);
static GFX_SUBPAGE_FAST: AtomicU8 = AtomicU8::new(0);
static GFX_PENDING_REPOPULATE: AtomicBool = AtomicBool::new(false);
static GFX_PENDING_REFRESH: AtomicBool = AtomicBool::new(false);
static GFX_ROLLBACK_ACTIVE_FAST: AtomicU32 = AtomicU32::new(0);

impl GfxSettingsUiState {
    fn new() -> Self {
        let defs = PcSettingsFlatC::fallback_series_x_defaults();
        Self {
            selected_subpage: 0,
            show_expert_tex: false,
            session_open: false,
            on_our_page: false,
            current_dp: 0,
            text_phase: 0,
            status_note: String::new(),
            snapshot: defs,
            staged: defs,
            defaults: defs,
            boot: defs,
            rt_status: PcSettingsRuntimeStatusC::default(),
            last_rollback_seq: 0,
            last_poll_qpc: 0,
            displays: vec![DisplayMonitorEntry {
                _index: 0,
                name: "主显示器 (2560x1440)".to_string(),
                modes: vec![
                    (1280, 720),
                    (1600, 900),
                    (1920, 1080),
                    (2560, 1440),
                    (3840, 2160),
                ],
            }],
            owned_items: Vec::new(),
            tracked_items: Vec::new(),
            text_cache: HashMap::with_capacity(512),
        }
    }

    fn sync_from_native(&mut self, reset_staged: bool) {
        if let Some(api) = native_api() {
            let mut act = self.defaults;
            let mut defs = self.defaults;
            let mut boot = self.defaults;
            let ok = unsafe { (api.get_flat)(&mut act, &mut defs, &mut boot) };
            if ok != 0 {
                self.defaults = defs;
                self.boot = boot;
                self.snapshot = act;
                if reset_staged {
                    self.staged = act;
                }
            }
            let mut buf = vec![0u8; 8192];
            let len = unsafe { (api.get_displays)(buf.as_mut_ptr(), buf.len()) };
            if len > 0 {
                let text = String::from_utf8_lossy(&buf[..len.min(buf.len())]);
                let parsed = parse_displays_text(&text);
                if !parsed.is_empty() {
                    self.displays = parsed;
                }
            }
            self.refresh_rt_status_from_native();
        }
    }

    fn refresh_rt_status_from_native(&mut self) {
        if let Some(api) = native_api() {
            let mut st = PcSettingsRuntimeStatusC::default();
            if unsafe { (api.query_status)(&self.staged, &mut st) } != 0 {
                self.rt_status = st;
                GFX_ROLLBACK_ACTIVE_FAST.store(
                    u32::from(st.rollback_active != 0),
                    Ordering::Release,
                );
            }
        }
    }

    fn has_unapplied(&self) -> bool {
        self.session_open && self.staged != self.snapshot
    }

    fn clear_owned_items(&mut self) {
        self.owned_items.clear();
        self.tracked_items.clear();
    }

    fn cur_monitor_modes(&self) -> &[(u32, u32)] {
        let idx = (self.staged.output_index as usize).min(self.displays.len().saturating_sub(1));
        self.displays
            .get(idx)
            .map(|d| d.modes.as_slice())
            .unwrap_or(&[(1920, 1080), (2560, 1440)])
    }

    fn step_lbl_hash(&self, field: GfxField) -> u32 {
        (if self.text_phase == 0 {
            H_STEP_LBL_P0
        } else {
            H_STEP_LBL_P1
        }) + (field as u32)
    }

    fn desc_hash(&self, field: GfxField) -> u32 {
        (if self.text_phase == 0 {
            H_DESC_P0
        } else {
            H_DESC_P1
        }) + (field as u32)
    }

    fn act_name_hash(&self, field: GfxField) -> u32 {
        (if self.text_phase == 0 {
            H_ACT_NAME_P0
        } else {
            H_ACT_NAME_P1
        }) + (field as u32)
    }

    fn is_field_enabled(&self, field: GfxField) -> bool {
        match field {
            GfxField::RefreshRate | GfxField::HdrStatus | GfxField::WaterWaveSimLocked => false,
            GfxField::OsdMode => self.staged.osd_enabled != 0,
            GfxField::UpscaleQuality => self.staged.upscale_mode == 1,
            GfxField::FsrSharpnessPct => self.staged.upscale_mode == 1,
            GfxField::FrameGenMode => self.rt_status.fg_available != 0,
            GfxField::TaaSharpenIntensity => self.staged.sharpen_enabled != 0,
            GfxField::MotionBlurScale | GfxField::MotionBlurLimit => self.staged.motion_blur != 0,
            _ => true,
        }
    }

    fn is_field_modified_from_default(&self, field: GfxField) -> bool {
        let s = &self.staged;
        let d = &self.defaults;
        match field {
            GfxField::OutputMonitor => s.output_index != d.output_index,
            GfxField::WindowMode => s.window_mode != d.window_mode,
            GfxField::Resolution => s.width != d.width || s.height != d.height,
            GfxField::FpsCap => s.fps_cap != d.fps_cap,
            GfxField::Vsync => s.vsync != d.vsync,
            GfxField::OsdEnabled => s.osd_enabled != d.osd_enabled,
            GfxField::OsdMode => s.osd_mode != d.osd_mode,
            GfxField::QuickPreset => s.preset_id != 3,
            GfxField::UpscaleMode => s.upscale_mode != d.upscale_mode,
            GfxField::UpscaleQuality => s.upscale_quality != d.upscale_quality,
            GfxField::RenderScalePct => s.render_scale_pct != d.render_scale_pct,
            GfxField::FsrSharpnessPct => s.fsr_sharpness_pct != d.fsr_sharpness_pct,
            GfxField::FrameGenMode => s.frame_gen_mode != d.frame_gen_mode,
            GfxField::TaaQuality => s.taa_quality != d.taa_quality,
            GfxField::SharpenEnabled => s.sharpen_enabled != d.sharpen_enabled,
            GfxField::TaaSharpenIntensity => (s.taa_sharpen_intensity - d.taa_sharpen_intensity).abs() > 1e-3,
            GfxField::GlobalIllumination => s.global_illumination_quality != d.global_illumination_quality,
            GfxField::AmbientLighting => s.ambient_lighting_quality != d.ambient_lighting_quality,
            GfxField::LightingQuality => s.lighting_quality != d.lighting_quality,
            GfxField::TimecycleQuality => s.timecycle_quality != d.timecycle_quality,
            GfxField::CsmQuality => s.csm_quality != d.csm_quality,
            GfxField::LocShadQuality => s.loc_shad_quality != d.loc_shad_quality,
            GfxField::SoftShad => s.soft_shad != d.soft_shad,
            GfxField::SsShadQuality => (s.ss_shad_quality - d.ss_shad_quality).abs() > 1e-3,
            GfxField::WorldHeightShadQuality => (s.world_height_shad_quality - d.world_height_shad_quality).abs() > 1e-3,
            GfxField::GrassShad => s.grass_shad != d.grass_shad,
            GfxField::AlphaShadQuality => s.alpha_shad_quality != d.alpha_shad_quality,
            GfxField::AlphaTintedShad => s.alpha_tinted_shad != d.alpha_tinted_shad,
            GfxField::PtfxShad => s.ptfx_shad != d.ptfx_shad,
            GfxField::RtDynShad => s.rt_dyn_shad != d.rt_dyn_shad,
            GfxField::RtDirShad => s.rt_dir_shad != d.rt_dir_shad,
            GfxField::RtLocShad => s.rt_loc_shad != d.rt_loc_shad,
            GfxField::BvhQuality => s.bvh_quality != d.bvh_quality,
            GfxField::ReflectionQuality => s.reflection_quality != d.reflection_quality,
            GfxField::MirrorQuality => s.mirror_quality != d.mirror_quality,
            GfxField::WaterLighting => s.water_lighting_quality != d.water_lighting_quality,
            GfxField::WaterReflResX => s.water_reflection_res_x != d.water_reflection_res_x,
            GfxField::WaterReflResY => s.water_reflection_res_y != d.water_reflection_res_y,
            GfxField::WaterSimQuality => s.water_simulation_quality != d.water_simulation_quality,
            GfxField::WaterTessellation => s.water_tessellation_quality != d.water_tessellation_quality,
            GfxField::VolLighting => s.volumetrics_lighting_quality != d.volumetrics_lighting_quality,
            GfxField::VolRaymarch => s.volumetrics_raymarch_quality != d.volumetrics_raymarch_quality,
            GfxField::VolUnclamped => s.volumetrics_raymarch_res_unclamped != d.volumetrics_raymarch_res_unclamped,
            GfxField::ParticleQuality => s.particle_quality != d.particle_quality,
            GfxField::ParticleLighting => s.particle_lighting_quality != d.particle_lighting_quality,
            GfxField::TexStreamingQuality => s.texture_streaming_quality != d.texture_streaming_quality,
            GfxField::AnisotropicFiltering => s.anisotropic_filtering != d.anisotropic_filtering,
            GfxField::PedPropMaxTex => s.ped_prop_max_texture_quality != d.ped_prop_max_texture_quality,
            GfxField::VehicleMaxTex => s.vehicle_max_texture_quality != d.vehicle_max_texture_quality,
            GfxField::VehicleHdCount => s.vehicle_hd_count != d.vehicle_hd_count,
            GfxField::WeaponMaxTex => s.weapon_max_texture_quality != d.weapon_max_texture_quality,
            GfxField::ManualMipBias => (s.manual_mip_bias - d.manual_mip_bias).abs() > 1e-3,
            GfxField::TexLodScaleGlobal => (s.tex_lod_scale_global - d.tex_lod_scale_global).abs() > 1e-3,
            GfxField::LodScale => (s.lod_scale - d.lod_scale).abs() > 1e-3,
            GfxField::VehicleLodBias => (s.vehicle_lod_bias - d.vehicle_lod_bias).abs() > 1e-3,
            GfxField::Tessellation => s.tessellation != d.tessellation,
            GfxField::TerrainQuality => s.terrain_quality != d.terrain_quality,
            GfxField::DeepsurfaceQuality => s.deepsurface_quality != d.deepsurface_quality,
            GfxField::TreeQuality => s.tree_quality != d.tree_quality,
            GfxField::TreeTessellation => s.tree_tessellation_enabled != d.tree_tessellation_enabled,
            GfxField::ImposterQuality => s.imposter_quality != d.imposter_quality,
            GfxField::AlphaTransmission => s.alpha_transmission != d.alpha_transmission,
            GfxField::DecorResShift => s.decoration_resolution_shift != d.decoration_resolution_shift,
            GfxField::DecalQuality => s.decal_quality != d.decal_quality,
            GfxField::DamageModels => s.damage_models_enabled != d.damage_models_enabled,
            GfxField::HairQuality => s.hair_quality != d.hair_quality,
            GfxField::HairGpuMemBudget => s.hair_gpu_memory_budget != d.hair_gpu_memory_budget,
            GfxField::HairSimQuality => s.hair_simulation_quality != d.hair_simulation_quality,
            GfxField::FurDisplayQuality => s.fur_display_quality != d.fur_display_quality,
            GfxField::SssQuality => s.subsurface_scatter_quality != d.subsurface_scatter_quality,
            GfxField::DofQuality => s.dof_quality != d.dof_quality,
            GfxField::MotionBlur => s.motion_blur != d.motion_blur,
            GfxField::MotionBlurScale => (s.motion_blur_scale - d.motion_blur_scale).abs() > 1e-3,
            GfxField::MotionBlurLimit => (s.motion_blur_limit - d.motion_blur_limit).abs() > 1e-2,
            GfxField::LensFlaresDivExp => s.lens_flares_res_div_exp != d.lens_flares_res_div_exp,
            GfxField::ExpMatHigh => (s.exp_mat_high - d.exp_mat_high).abs() > 1e-3,
            GfxField::ExpMatMed => (s.exp_mat_med - d.exp_mat_med).abs() > 1e-3,
            GfxField::ExpMatLow => (s.exp_mat_low - d.exp_mat_low).abs() > 1e-3,
            GfxField::ExpBuildings => (s.exp_buildings - d.exp_buildings).abs() > 1e-3,
            GfxField::ExpObjects => (s.exp_objects - d.exp_objects).abs() > 1e-3,
            GfxField::ExpHd => (s.exp_hd - d.exp_hd).abs() > 1e-3,
            GfxField::ExpOrphanHd => (s.exp_orphan_hd - d.exp_orphan_hd).abs() > 1e-3,
            GfxField::ExpLod => (s.exp_lod - d.exp_lod).abs() > 1e-3,
            GfxField::ExpSlod1 => (s.exp_slod1 - d.exp_slod1).abs() > 1e-3,
            GfxField::ExpSlod2 => (s.exp_slod2 - d.exp_slod2).abs() > 1e-3,
            GfxField::ExpSlod3 => (s.exp_slod3 - d.exp_slod3).abs() > 1e-3,
            GfxField::ExpSlod4 => (s.exp_slod4 - d.exp_slod4).abs() > 1e-3,
            GfxField::ExpSmallCull => (s.exp_small_cull - d.exp_small_cull).abs() > 1e-3,
            GfxField::ExpMaxUpgrades => s.exp_max_upgrades != d.exp_max_upgrades,
            _ => false,
        }
    }

    fn stepper_spec(&self, field: GfxField) -> (u32, u32) {
        let s = &self.staged;
        match field {
            GfxField::OutputMonitor => {
                let max = self.displays.len().saturating_sub(1) as u32;
                (s.output_index.min(max), max)
            }
            GfxField::WindowMode => (s.window_mode.min(1), 1),
            GfxField::Resolution => {
                let modes = self.cur_monitor_modes();
                let max = modes.len().saturating_sub(1) as u32;
                let cur = modes
                    .iter()
                    .position(|&(w, h)| w == s.width && h == s.height)
                    .unwrap_or(max as usize) as u32;
                (cur, max)
            }
            GfxField::RefreshRate | GfxField::HdrStatus | GfxField::WaterWaveSimLocked => (0, 0),
            GfxField::FpsCap => (nearest_idx_u32(FPS_CAPS, s.fps_cap), (FPS_CAPS.len() - 1) as u32),
            GfxField::Vsync => (s.vsync.min(2), 2),
            GfxField::OsdMode => (u32::from(s.osd_mode != 0), 1),
            GfxField::QuickPreset => (s.preset_id.min(4), 4),
            GfxField::UpscaleMode => {
                let max = if self.rt_status.fsr_available != 0 { 1 } else { 0 };
                (s.upscale_mode.min(max), max)
            }
            GfxField::UpscaleQuality => (s.upscale_quality.min(5), 5),
            GfxField::FrameGenMode => {
                let max = if self.rt_status.fg_available != 0 { 1 } else { 0 };
                (s.frame_gen_mode.min(max), max)
            }
            GfxField::TaaQuality => ((s.taa_quality.clamp(1, 2) - 1) as u32, 1),
            GfxField::GlobalIllumination => (s.global_illumination_quality.clamp(0, 2) as u32, 2),
            GfxField::AmbientLighting => (s.ambient_lighting_quality.clamp(0, 3) as u32, 3),
            GfxField::LightingQuality => (s.lighting_quality.clamp(0, 3) as u32, 3),
            GfxField::TimecycleQuality => (s.timecycle_quality.clamp(0, 3) as u32, 3),
            GfxField::CsmQuality => (s.csm_quality.clamp(0, 3) as u32, 3),
            GfxField::LocShadQuality => (s.loc_shad_quality.clamp(0, 3) as u32, 3),
            GfxField::SoftShad => (s.soft_shad.clamp(0, 3) as u32, 3),
            GfxField::GrassShad => (s.grass_shad.clamp(0, 2) as u32, 2),
            GfxField::AlphaShadQuality => (s.alpha_shad_quality.clamp(0, 2) as u32, 2),
            GfxField::RtDirShad => (s.rt_dir_shad.clamp(0, 3) as u32, 3),
            GfxField::RtLocShad => (s.rt_loc_shad.clamp(0, 3) as u32, 3),
            GfxField::BvhQuality => (s.bvh_quality.clamp(0, 3) as u32, 3),
            GfxField::ReflectionQuality => (s.reflection_quality.clamp(0, 3) as u32, 3),
            GfxField::MirrorQuality => (s.mirror_quality.clamp(0, 3) as u32, 3),
            GfxField::WaterLighting => (s.water_lighting_quality.clamp(0, 3) as u32, 3),
            GfxField::WaterReflResX => (
                nearest_idx_i32(WATER_RES_X, s.water_reflection_res_x),
                (WATER_RES_X.len() - 1) as u32,
            ),
            GfxField::WaterReflResY => (
                nearest_idx_i32(WATER_RES_Y, s.water_reflection_res_y),
                (WATER_RES_Y.len() - 1) as u32,
            ),
            GfxField::WaterSimQuality => (s.water_simulation_quality.clamp(0, 3) as u32, 3),
            GfxField::WaterTessellation => (s.water_tessellation_quality.clamp(0, 2) as u32, 2),
            GfxField::VolLighting => (s.volumetrics_lighting_quality.clamp(0, 3) as u32, 3),
            GfxField::VolRaymarch => (s.volumetrics_raymarch_quality.clamp(0, 3) as u32, 3),
            GfxField::ParticleQuality => (s.particle_quality.clamp(0, 3) as u32, 3),
            GfxField::ParticleLighting => (s.particle_lighting_quality.clamp(0, 3) as u32, 3),
            GfxField::TexStreamingQuality => (s.texture_streaming_quality.clamp(0, 3) as u32, 3),
            GfxField::AnisotropicFiltering => (s.anisotropic_filtering.min(5), 5),
            GfxField::PedPropMaxTex => (s.ped_prop_max_texture_quality.clamp(0, 3) as u32, 3),
            GfxField::VehicleMaxTex => (s.vehicle_max_texture_quality.clamp(0, 3) as u32, 3),
            GfxField::WeaponMaxTex => (s.weapon_max_texture_quality.clamp(0, 3) as u32, 3),
            GfxField::ManualMipBias => (
                nearest_idx_f32(MIP_BIASES, s.manual_mip_bias),
                (MIP_BIASES.len() - 1) as u32,
            ),
            GfxField::Tessellation => (s.tessellation.clamp(0, 3) as u32, 3),
            GfxField::TerrainQuality => (s.terrain_quality.clamp(0, 3) as u32, 3),
            GfxField::DeepsurfaceQuality => (s.deepsurface_quality.clamp(0, 3) as u32, 3),
            GfxField::TreeQuality => (s.tree_quality.clamp(0, 3) as u32, 3),
            GfxField::ImposterQuality => (s.imposter_quality.clamp(0, 3) as u32, 3),
            GfxField::AlphaTransmission => (s.alpha_transmission.clamp(0, 3) as u32, 3),
            GfxField::DecorResShift => (s.decoration_resolution_shift.clamp(0, 3) as u32, 3),
            GfxField::DecalQuality => (s.decal_quality.clamp(0, 3) as u32, 3),
            GfxField::HairQuality => (s.hair_quality.clamp(0, 3) as u32, 3),
            GfxField::HairGpuMemBudget => (s.hair_gpu_memory_budget.clamp(0, 3) as u32, 3),
            GfxField::HairSimQuality => (s.hair_simulation_quality.clamp(0, 3) as u32, 3),
            GfxField::FurDisplayQuality => ((s.fur_display_quality.clamp(1, 2) - 1) as u32, 1),
            GfxField::SssQuality => (s.subsurface_scatter_quality.clamp(0, 2) as u32, 2),
            GfxField::DofQuality => (s.dof_quality.clamp(0, 2) as u32, 2),
            GfxField::LensFlaresDivExp => (s.lens_flares_res_div_exp.clamp(0, 4) as u32, 4),
            _ => (0, 0),
        }
    }

    fn format_stepper_value(&self, field: GfxField) -> String {
        let s = &self.staged;
        let q4 = |v: i32| match v {
            0 => "低",
            1 => "中",
            2 => "高",
            _ => "极高",
        };
        let q3_off = |v: i32| match v {
            0 => "关闭",
            1 => "中",
            _ => "高",
        };
        match field {
            GfxField::OutputMonitor => {
                let idx = (s.output_index as usize).min(self.displays.len().saturating_sub(1));
                self.displays
                    .get(idx)
                    .map(|d| d.name.clone())
                    .unwrap_or_else(|| format!("显示器 {}", s.output_index + 1))
            }
            GfxField::WindowMode => {
                if s.window_mode == 1 {
                    "窗口化".into()
                } else {
                    "无边框全屏".into()
                }
            }
            GfxField::Resolution => format!("{} x {}", s.width, s.height),
            GfxField::RefreshRate => {
                let hz = if self.rt_status.refresh_hz > 0 {
                    self.rt_status.refresh_hz
                } else {
                    60
                };
                format!("{hz} Hz（桌面同步）")
            }
            GfxField::FpsCap => {
                if s.fps_cap == 0 {
                    "无限制".into()
                } else {
                    format!("{} FPS", s.fps_cap)
                }
            }
            GfxField::Vsync => match s.vsync {
                0 => "关闭".into(),
                1 => "开启".into(),
                _ => "半速刷新".into(),
            },
            GfxField::HdrStatus => "暂不支持（SDR 输出）".into(),
            GfxField::OsdMode => {
                if s.osd_mode == 0 {
                    "精简（FPS / 帧时间）".into()
                } else {
                    "详细（全指标 + 显存 + 超分）".into()
                }
            }
            GfxField::QuickPreset => match s.preset_id {
                1 => "低".into(),
                2 => "中".into(),
                3 => "高（XSX 原厂）".into(),
                4 => "极高*".into(),
                _ => "自定义".into(),
            },
            GfxField::UpscaleMode => {
                if s.upscale_mode == 1 && self.rt_status.fsr_available != 0 {
                    "AMD FSR 3.1+".into()
                } else if self.rt_status.fsr_available == 0 {
                    "原生 TAA2（未检测到 FSR DLL）".into()
                } else {
                    "原生 TAA2".into()
                }
            }
            GfxField::UpscaleQuality => match s.upscale_quality {
                0 => "原生抗锯齿 (100%)".into(),
                1 => "超高质量 (75%)".into(),
                2 => "质量 (67%)".into(),
                3 => "平衡 (59%)".into(),
                4 => "性能 (50%)".into(),
                _ => "自定义".into(),
            },
            GfxField::FrameGenMode => {
                if self.rt_status.fg_available == 0 {
                    match self.rt_status.fg_unavail_reason {
                        1 => "不可用（缺少官方组件）".into(),
                        2 => "不可用（WARP 软渲染）".into(),
                        3 => "不可用（4K 未分离 UI）".into(),
                        4 => "不可用（初始化失败）".into(),
                        _ => "不可用".into(),
                    }
                } else if s.frame_gen_mode == 1 {
                    "AMD FSR 帧生成".into()
                } else {
                    "关".into()
                }
            }
            GfxField::TaaQuality => {
                if s.taa_quality <= 1 {
                    "标准 (1)".into()
                } else {
                    "高 (2)".into()
                }
            }
            GfxField::GlobalIllumination => match s.global_illumination_quality {
                0 => "低 (0)".into(),
                1 => "中 (1)".into(),
                _ => "高 (2)".into(),
            },
            GfxField::AmbientLighting => q4(s.ambient_lighting_quality).into(),
            GfxField::LightingQuality => q4(s.lighting_quality).into(),
            GfxField::TimecycleQuality => q4(s.timecycle_quality).into(),
            GfxField::CsmQuality => match s.csm_quality {
                0 => "标准 (1536)".into(),
                1 => "低 (1280)".into(),
                2 => "高 (2048)".into(),
                _ => "极高 (4096)".into(),
            },
            GfxField::LocShadQuality => q4(s.loc_shad_quality).into(),
            GfxField::SoftShad => q4(s.soft_shad).into(),
            GfxField::GrassShad => q3_off(s.grass_shad).into(),
            GfxField::AlphaShadQuality => q3_off(s.alpha_shad_quality).into(),
            GfxField::RtDirShad => match s.rt_dir_shad {
                0 => "关闭".into(),
                1 => "低* (2 RPP)".into(),
                2 => "中* (4 RPP)".into(),
                _ => "高* (8 RPP)".into(),
            },
            GfxField::RtLocShad => match s.rt_loc_shad {
                0 => "关闭".into(),
                1 => "低*".into(),
                2 => "中*".into(),
                _ => "高*".into(),
            },
            GfxField::BvhQuality => q4(s.bvh_quality).into(),
            GfxField::ReflectionQuality => q4(s.reflection_quality).into(),
            GfxField::MirrorQuality => q4(s.mirror_quality).into(),
            GfxField::WaterLighting => q4(s.water_lighting_quality).into(),
            GfxField::WaterReflResX => format!("{} px", s.water_reflection_res_x),
            GfxField::WaterReflResY => format!("{} px", s.water_reflection_res_y),
            GfxField::WaterSimQuality => q4(s.water_simulation_quality).into(),
            GfxField::WaterWaveSimLocked => "高（安全锁定）".into(),
            GfxField::WaterTessellation => match s.water_tessellation_quality {
                0 => "标准 (512)".into(),
                1 => "中 (768)".into(),
                _ => "高 (1024)".into(),
            },
            GfxField::VolLighting => q4(s.volumetrics_lighting_quality).into(),
            GfxField::VolRaymarch => q4(s.volumetrics_raymarch_quality).into(),
            GfxField::ParticleQuality => q4(s.particle_quality).into(),
            GfxField::ParticleLighting => q4(s.particle_lighting_quality).into(),
            GfxField::TexStreamingQuality => q4(s.texture_streaming_quality).into(),
            GfxField::AnisotropicFiltering => match s.anisotropic_filtering {
                1 => "关闭 (1x)".into(),
                2 => "2x".into(),
                3 => "4x".into(),
                4 => "8x".into(),
                5 => "16x".into(),
                _ => "游戏默认".into(),
            },
            GfxField::PedPropMaxTex => q4(s.ped_prop_max_texture_quality).into(),
            GfxField::VehicleMaxTex => q4(s.vehicle_max_texture_quality).into(),
            GfxField::WeaponMaxTex => q4(s.weapon_max_texture_quality).into(),
            GfxField::ManualMipBias => {
                if s.manual_mip_bias.abs() < 0.01 {
                    "0.00（默认）".into()
                } else {
                    format!("{:+.2}", s.manual_mip_bias)
                }
            }
            GfxField::Tessellation => q4(s.tessellation).into(),
            GfxField::TerrainQuality => q4(s.terrain_quality).into(),
            GfxField::DeepsurfaceQuality => q4(s.deepsurface_quality).into(),
            GfxField::TreeQuality => q4(s.tree_quality).into(),
            GfxField::ImposterQuality => q4(s.imposter_quality).into(),
            GfxField::AlphaTransmission => q4(s.alpha_transmission).into(),
            GfxField::DecorResShift => match s.decoration_resolution_shift {
                0 => "全分辨率 (0)".into(),
                1 => "1/2 (1)".into(),
                2 => "1/4 (2)".into(),
                _ => "1/8 (3)".into(),
            },
            GfxField::DecalQuality => q4(s.decal_quality).into(),
            GfxField::HairQuality => q4(s.hair_quality).into(),
            GfxField::HairGpuMemBudget => match s.hair_gpu_memory_budget {
                0 => "45 MB (低)".into(),
                1 => "64 MB (中)".into(),
                2 => "90 MB (高)".into(),
                _ => "128 MB (极高)".into(),
            },
            GfxField::HairSimQuality => q4(s.hair_simulation_quality).into(),
            GfxField::FurDisplayQuality => {
                if s.fur_display_quality <= 1 {
                    "标准 (1)".into()
                } else {
                    "高 (2)".into()
                }
            }
            GfxField::SssQuality => q3_off(s.subsurface_scatter_quality).into(),
            GfxField::DofQuality => match s.dof_quality {
                0 => "关闭".into(),
                1 => "标准".into(),
                _ => "高".into(),
            },
            GfxField::LensFlaresDivExp => match s.lens_flares_res_div_exp {
                0 => "全分辨率 (0)".into(),
                1 => "1/2 (1)".into(),
                2 => "1/4 (2)".into(),
                3 => "1/8 (3)".into(),
                _ => "1/16 (4)".into(),
            },
            GfxField::VehicleHdCount => format!("{}", s.vehicle_hd_count),
            GfxField::ExpMaxUpgrades => format!("{}", s.exp_max_upgrades),
            _ => String::new(),
        }
    }

    fn set_stepper_index(&mut self, field: GfxField, idx: u32) -> bool {
        let prev = self.staged;
        match field {
            GfxField::OutputMonitor => {
                let max = self.displays.len().saturating_sub(1) as u32;
                let ni = idx.min(max);
                self.staged.output_index = ni;
                // Keep resolution valid on newly selected output
                let modes = self.cur_monitor_modes().to_vec();
                if !modes.iter().any(|&(w, h)| w == self.staged.width && h == self.staged.height) {
                    if let Some(&(mw, mh)) = modes.last() {
                        self.staged.width = mw;
                        self.staged.height = mh;
                    }
                }
            }
            GfxField::WindowMode => self.staged.window_mode = idx.min(1),
            GfxField::Resolution => {
                let modes = self.cur_monitor_modes();
                if let Some(&(w, h)) = modes.get(idx as usize) {
                    self.staged.width = w;
                    self.staged.height = h;
                }
            }
            GfxField::FpsCap => {
                if let Some(&cap) = FPS_CAPS.get(idx as usize) {
                    self.staged.fps_cap = cap;
                }
            }
            GfxField::Vsync => self.staged.vsync = idx.min(2),
            GfxField::OsdMode => self.staged.osd_mode = u8::from(idx != 0),
            GfxField::QuickPreset => {
                let pid = idx.min(4);
                if pid == 0 {
                    self.staged.preset_id = 0;
                } else {
                    let defs = self.defaults;
                    apply_quick_preset(&mut self.staged, &defs, pid);
                    self.status_note = format!(
                        "已按“{}”填充画质草稿，您仍可继续逐项微调。",
                        self.format_stepper_value(GfxField::QuickPreset)
                    );
                }
            }
            GfxField::UpscaleMode => {
                let allowed = if self.rt_status.fsr_available != 0 {
                    idx.min(1)
                } else {
                    0
                };
                self.staged.upscale_mode = allowed;
            }
            GfxField::UpscaleQuality => {
                let q = idx.min(5);
                self.staged.upscale_quality = q;
                match q {
                    0 => self.staged.render_scale_pct = 100,
                    1 => self.staged.render_scale_pct = 75,
                    2 => self.staged.render_scale_pct = 67,
                    3 => self.staged.render_scale_pct = 59,
                    4 => self.staged.render_scale_pct = 50,
                    _ => {}
                }
            }
            GfxField::FrameGenMode => {
                self.staged.frame_gen_mode = if self.rt_status.fg_available != 0 {
                    idx.min(1)
                } else {
                    0
                };
            }
            GfxField::TaaQuality => self.staged.taa_quality = (idx.min(1) + 1) as i32,
            GfxField::GlobalIllumination => {
                self.staged.global_illumination_quality = idx.min(2) as i32;
            }
            GfxField::AmbientLighting => self.staged.ambient_lighting_quality = idx.min(3) as i32,
            GfxField::LightingQuality => self.staged.lighting_quality = idx.min(3) as i32,
            GfxField::TimecycleQuality => self.staged.timecycle_quality = idx.min(3) as i32,
            GfxField::CsmQuality => self.staged.csm_quality = idx.min(3) as i32,
            GfxField::LocShadQuality => self.staged.loc_shad_quality = idx.min(3) as i32,
            GfxField::SoftShad => self.staged.soft_shad = idx.min(3) as i32,
            GfxField::GrassShad => self.staged.grass_shad = idx.min(2) as i32,
            GfxField::AlphaShadQuality => self.staged.alpha_shad_quality = idx.min(2) as i32,
            GfxField::RtDirShad => self.staged.rt_dir_shad = idx.min(3) as i32,
            GfxField::RtLocShad => self.staged.rt_loc_shad = idx.min(3) as i32,
            GfxField::BvhQuality => self.staged.bvh_quality = idx.min(3) as i32,
            GfxField::ReflectionQuality => self.staged.reflection_quality = idx.min(3) as i32,
            GfxField::MirrorQuality => self.staged.mirror_quality = idx.min(3) as i32,
            GfxField::WaterLighting => self.staged.water_lighting_quality = idx.min(3) as i32,
            GfxField::WaterReflResX => {
                if let Some(&v) = WATER_RES_X.get(idx as usize) {
                    self.staged.water_reflection_res_x = v;
                }
            }
            GfxField::WaterReflResY => {
                if let Some(&v) = WATER_RES_Y.get(idx as usize) {
                    self.staged.water_reflection_res_y = v;
                }
            }
            GfxField::WaterSimQuality => self.staged.water_simulation_quality = idx.min(3) as i32,
            GfxField::WaterWaveSimLocked => {
                self.staged.water_surface_wave_sim_quality = 2;
            }
            GfxField::WaterTessellation => self.staged.water_tessellation_quality = idx.min(2) as i32,
            GfxField::VolLighting => self.staged.volumetrics_lighting_quality = idx.min(3) as i32,
            GfxField::VolRaymarch => self.staged.volumetrics_raymarch_quality = idx.min(3) as i32,
            GfxField::ParticleQuality => self.staged.particle_quality = idx.min(3) as i32,
            GfxField::ParticleLighting => self.staged.particle_lighting_quality = idx.min(3) as i32,
            GfxField::TexStreamingQuality => self.staged.texture_streaming_quality = idx.min(3) as i32,
            GfxField::AnisotropicFiltering => self.staged.anisotropic_filtering = idx.min(5),
            GfxField::PedPropMaxTex => self.staged.ped_prop_max_texture_quality = idx.min(3) as i32,
            GfxField::VehicleMaxTex => self.staged.vehicle_max_texture_quality = idx.min(3) as i32,
            GfxField::WeaponMaxTex => self.staged.weapon_max_texture_quality = idx.min(3) as i32,
            GfxField::ManualMipBias => {
                if let Some(&v) = MIP_BIASES.get(idx as usize) {
                    self.staged.manual_mip_bias = v;
                }
            }
            GfxField::Tessellation => self.staged.tessellation = idx.min(3) as i32,
            GfxField::TerrainQuality => self.staged.terrain_quality = idx.min(3) as i32,
            GfxField::DeepsurfaceQuality => self.staged.deepsurface_quality = idx.min(3) as i32,
            GfxField::TreeQuality => self.staged.tree_quality = idx.min(3) as i32,
            GfxField::ImposterQuality => self.staged.imposter_quality = idx.min(3) as i32,
            GfxField::AlphaTransmission => self.staged.alpha_transmission = idx.min(3) as i32,
            GfxField::DecorResShift => self.staged.decoration_resolution_shift = idx.min(3) as i32,
            GfxField::DecalQuality => self.staged.decal_quality = idx.min(3) as i32,
            GfxField::HairQuality => self.staged.hair_quality = idx.min(3) as i32,
            GfxField::HairGpuMemBudget => self.staged.hair_gpu_memory_budget = idx.min(3) as i32,
            GfxField::HairSimQuality => self.staged.hair_simulation_quality = idx.min(3) as i32,
            GfxField::FurDisplayQuality => self.staged.fur_display_quality = (idx.min(1) + 1) as i32,
            GfxField::SssQuality => self.staged.subsurface_scatter_quality = idx.min(2) as i32,
            GfxField::DofQuality => self.staged.dof_quality = idx.min(2) as i32,
            GfxField::LensFlaresDivExp => self.staged.lens_flares_res_div_exp = idx.min(4) as i32,
            _ => {}
        }
        let changed = self.staged != prev;
        if changed && field.is_graphics_item() {
            self.staged.preset_id = 0; // Any individual edit flips preset to Custom!
        }
        changed
    }

    fn int_spec(&self, field: GfxField) -> (i32, i32, i32) {
        match field {
            GfxField::VehicleHdCount => (self.staged.vehicle_hd_count.clamp(0, 10), 0, 10),
            GfxField::ExpMaxUpgrades => (self.staged.exp_max_upgrades.clamp(5, 10), 5, 10),
            _ => (0, 0, 1),
        }
    }

    fn set_int_val(&mut self, field: GfxField, v: i32) -> bool {
        let prev = self.staged;
        match field {
            GfxField::VehicleHdCount => self.staged.vehicle_hd_count = v.clamp(0, 10),
            GfxField::ExpMaxUpgrades => self.staged.exp_max_upgrades = v.clamp(5, 10),
            _ => {}
        }
        let changed = self.staged != prev;
        if changed && field.is_graphics_item() {
            self.staged.preset_id = 0;
        }
        changed
    }

    fn float_spec(&self, field: GfxField) -> (f32, f32, f32, f32) {
        let s = &self.staged;
        match field {
            GfxField::RenderScalePct => (s.render_scale_pct.clamp(50, 100) as f32, 50.0, 100.0, 1.0),
            GfxField::FsrSharpnessPct => (s.fsr_sharpness_pct.min(100) as f32, 0.0, 100.0, 5.0),
            GfxField::TaaSharpenIntensity => ((s.taa_sharpen_intensity * 100.0).round().clamp(0.0, 400.0), 0.0, 400.0, 5.0),
            GfxField::SsShadQuality => ((s.ss_shad_quality * 100.0).round().clamp(0.0, 100.0), 0.0, 100.0, 5.0),
            GfxField::WorldHeightShadQuality => ((s.world_height_shad_quality * 100.0).round().clamp(0.0, 100.0), 0.0, 100.0, 5.0),
            GfxField::TexLodScaleGlobal => ((s.tex_lod_scale_global * 100.0).round().clamp(10.0, 100.0), 10.0, 100.0, 5.0),
            GfxField::LodScale => ((s.lod_scale * 100.0).round().clamp(50.0, 100.0), 50.0, 100.0, 5.0),
            GfxField::VehicleLodBias => ((s.vehicle_lod_bias * 100.0).round().clamp(0.0, 100.0), 0.0, 100.0, 5.0),
            GfxField::MotionBlurScale => ((s.motion_blur_scale * 100.0).round().clamp(0.0, 400.0), 0.0, 400.0, 10.0),
            GfxField::MotionBlurLimit => (s.motion_blur_limit.round().clamp(8.0, 32.0), 8.0, 32.0, 1.0),
            GfxField::ExpMatHigh => ((s.exp_mat_high * 100.0).round().clamp(10.0, 200.0), 10.0, 200.0, 5.0),
            GfxField::ExpMatMed => ((s.exp_mat_med * 100.0).round().clamp(10.0, 200.0), 10.0, 200.0, 5.0),
            GfxField::ExpMatLow => ((s.exp_mat_low * 100.0).round().clamp(100.0, 400.0), 100.0, 400.0, 10.0),
            GfxField::ExpBuildings => ((s.exp_buildings * 100.0).round().clamp(100.0, 400.0), 100.0, 400.0, 10.0),
            GfxField::ExpObjects => ((s.exp_objects * 100.0).round().clamp(100.0, 400.0), 100.0, 400.0, 10.0),
            GfxField::ExpHd => ((s.exp_hd * 100.0).round().clamp(100.0, 400.0), 100.0, 400.0, 10.0),
            GfxField::ExpOrphanHd => ((s.exp_orphan_hd * 100.0).round().clamp(100.0, 400.0), 100.0, 400.0, 10.0),
            GfxField::ExpLod => ((s.exp_lod * 100.0).round().clamp(100.0, 400.0), 100.0, 400.0, 10.0),
            GfxField::ExpSlod1 => ((s.exp_slod1 * 100.0).round().clamp(100.0, 400.0), 100.0, 400.0, 10.0),
            GfxField::ExpSlod2 => ((s.exp_slod2 * 100.0).round().clamp(100.0, 400.0), 100.0, 400.0, 10.0),
            GfxField::ExpSlod3 => ((s.exp_slod3 * 100.0).round().clamp(100.0, 400.0), 100.0, 400.0, 10.0),
            GfxField::ExpSlod4 => ((s.exp_slod4 * 100.0).round().clamp(100.0, 400.0), 100.0, 400.0, 10.0),
            GfxField::ExpSmallCull => ((s.exp_small_cull * 100.0).round().clamp(100.0, 400.0), 100.0, 400.0, 10.0),
            _ => (0.0, 0.0, 100.0, 1.0),
        }
    }

    fn set_float_val(&mut self, field: GfxField, v: f32) -> bool {
        let prev = self.staged;
        match field {
            GfxField::RenderScalePct => {
                let pct = v.round().clamp(50.0, 100.0) as u32;
                self.staged.render_scale_pct = pct;
                self.staged.upscale_quality = match pct {
                    100 => 0,
                    75 => 1,
                    67 => 2,
                    59 => 3,
                    50 => 4,
                    _ => 5, // Custom
                };
            }
            GfxField::FsrSharpnessPct => self.staged.fsr_sharpness_pct = v.round().clamp(0.0, 100.0) as u32,
            GfxField::TaaSharpenIntensity => self.staged.taa_sharpen_intensity = (v / 100.0).clamp(0.0, 4.0),
            GfxField::SsShadQuality => self.staged.ss_shad_quality = (v / 100.0).clamp(0.0, 1.0),
            GfxField::WorldHeightShadQuality => self.staged.world_height_shad_quality = (v / 100.0).clamp(0.0, 1.0),
            GfxField::TexLodScaleGlobal => self.staged.tex_lod_scale_global = (v / 100.0).clamp(0.1, 1.0),
            GfxField::LodScale => self.staged.lod_scale = (v / 100.0).clamp(0.5, 1.0),
            GfxField::VehicleLodBias => self.staged.vehicle_lod_bias = (v / 100.0).clamp(0.0, 1.0),
            GfxField::MotionBlurScale => self.staged.motion_blur_scale = (v / 100.0).clamp(0.0, 4.0),
            GfxField::MotionBlurLimit => self.staged.motion_blur_limit = v.round().clamp(8.0, 32.0),
            GfxField::ExpMatHigh => self.staged.exp_mat_high = (v / 100.0).clamp(0.1, 2.0),
            GfxField::ExpMatMed => self.staged.exp_mat_med = (v / 100.0).clamp(0.1, 2.0),
            GfxField::ExpMatLow => self.staged.exp_mat_low = (v / 100.0).clamp(1.0, 4.0),
            GfxField::ExpBuildings => self.staged.exp_buildings = (v / 100.0).clamp(1.0, 4.0),
            GfxField::ExpObjects => self.staged.exp_objects = (v / 100.0).clamp(1.0, 4.0),
            GfxField::ExpHd => self.staged.exp_hd = (v / 100.0).clamp(1.0, 4.0),
            GfxField::ExpOrphanHd => self.staged.exp_orphan_hd = (v / 100.0).clamp(1.0, 4.0),
            GfxField::ExpLod => self.staged.exp_lod = (v / 100.0).clamp(1.0, 4.0),
            GfxField::ExpSlod1 => self.staged.exp_slod1 = (v / 100.0).clamp(1.0, 4.0),
            GfxField::ExpSlod2 => self.staged.exp_slod2 = (v / 100.0).clamp(1.0, 4.0),
            GfxField::ExpSlod3 => self.staged.exp_slod3 = (v / 100.0).clamp(1.0, 4.0),
            GfxField::ExpSlod4 => self.staged.exp_slod4 = (v / 100.0).clamp(1.0, 4.0),
            GfxField::ExpSmallCull => self.staged.exp_small_cull = (v / 100.0).clamp(1.0, 4.0),
            _ => {}
        }
        let changed = self.staged != prev;
        if changed && field.is_graphics_item() {
            self.staged.preset_id = 0;
        }
        changed
    }

    fn toggle_val(&self, field: GfxField) -> bool {
        match field {
            GfxField::OsdEnabled => self.staged.osd_enabled != 0,
            GfxField::SharpenEnabled => self.staged.sharpen_enabled != 0,
            GfxField::AlphaTintedShad => self.staged.alpha_tinted_shad != 0,
            GfxField::PtfxShad => self.staged.ptfx_shad != 0,
            GfxField::RtDynShad => self.staged.rt_dyn_shad != 0,
            GfxField::VolUnclamped => self.staged.volumetrics_raymarch_res_unclamped != 0,
            GfxField::TreeTessellation => self.staged.tree_tessellation_enabled != 0,
            GfxField::DamageModels => self.staged.damage_models_enabled != 0,
            GfxField::MotionBlur => self.staged.motion_blur != 0,
            GfxField::ShowExpertTexToggle => self.show_expert_tex,
            _ => false,
        }
    }

    fn set_toggle_val(&mut self, field: GfxField, v: bool) -> (bool, bool) {
        if field == GfxField::ShowExpertTexToggle {
            let changed = self.show_expert_tex != v;
            self.show_expert_tex = v;
            return (changed, true); // needs repopulate!
        }
        let prev = self.staged;
        let b = u8::from(v);
        match field {
            GfxField::OsdEnabled => self.staged.osd_enabled = b,
            GfxField::SharpenEnabled => self.staged.sharpen_enabled = b,
            GfxField::AlphaTintedShad => self.staged.alpha_tinted_shad = b,
            GfxField::PtfxShad => self.staged.ptfx_shad = b,
            GfxField::RtDynShad => self.staged.rt_dyn_shad = b,
            GfxField::VolUnclamped => self.staged.volumetrics_raymarch_res_unclamped = b,
            GfxField::TreeTessellation => self.staged.tree_tessellation_enabled = b,
            GfxField::DamageModels => self.staged.damage_models_enabled = b,
            GfxField::MotionBlur => self.staged.motion_blur = b,
            _ => {}
        }
        let changed = self.staged != prev;
        if changed && field.is_graphics_item() {
            self.staged.preset_id = 0;
        }
        (changed, false)
    }

    fn reset_single_field(&mut self, field: GfxField) -> bool {
        let d = self.defaults;
        let prev = self.staged;
        match field {
            GfxField::OutputMonitor => self.staged.output_index = d.output_index,
            GfxField::WindowMode => self.staged.window_mode = d.window_mode,
            GfxField::Resolution => {
                self.staged.width = d.width;
                self.staged.height = d.height;
            }
            GfxField::FpsCap => self.staged.fps_cap = d.fps_cap,
            GfxField::Vsync => self.staged.vsync = d.vsync,
            GfxField::OsdEnabled => self.staged.osd_enabled = d.osd_enabled,
            GfxField::OsdMode => self.staged.osd_mode = d.osd_mode,
            GfxField::QuickPreset => apply_quick_preset(&mut self.staged, &d, 3),
            GfxField::UpscaleMode => self.staged.upscale_mode = d.upscale_mode,
            GfxField::UpscaleQuality => self.staged.upscale_quality = d.upscale_quality,
            GfxField::RenderScalePct => self.staged.render_scale_pct = d.render_scale_pct,
            GfxField::FsrSharpnessPct => self.staged.fsr_sharpness_pct = d.fsr_sharpness_pct,
            GfxField::FrameGenMode => self.staged.frame_gen_mode = d.frame_gen_mode,
            GfxField::TaaQuality => self.staged.taa_quality = d.taa_quality,
            GfxField::SharpenEnabled => self.staged.sharpen_enabled = d.sharpen_enabled,
            GfxField::TaaSharpenIntensity => self.staged.taa_sharpen_intensity = d.taa_sharpen_intensity,
            GfxField::GlobalIllumination => self.staged.global_illumination_quality = d.global_illumination_quality,
            GfxField::AmbientLighting => self.staged.ambient_lighting_quality = d.ambient_lighting_quality,
            GfxField::LightingQuality => self.staged.lighting_quality = d.lighting_quality,
            GfxField::TimecycleQuality => self.staged.timecycle_quality = d.timecycle_quality,
            GfxField::CsmQuality => self.staged.csm_quality = d.csm_quality,
            GfxField::LocShadQuality => self.staged.loc_shad_quality = d.loc_shad_quality,
            GfxField::SoftShad => self.staged.soft_shad = d.soft_shad,
            GfxField::SsShadQuality => self.staged.ss_shad_quality = d.ss_shad_quality,
            GfxField::WorldHeightShadQuality => self.staged.world_height_shad_quality = d.world_height_shad_quality,
            GfxField::GrassShad => self.staged.grass_shad = d.grass_shad,
            GfxField::AlphaShadQuality => self.staged.alpha_shad_quality = d.alpha_shad_quality,
            GfxField::AlphaTintedShad => self.staged.alpha_tinted_shad = d.alpha_tinted_shad,
            GfxField::PtfxShad => self.staged.ptfx_shad = d.ptfx_shad,
            GfxField::RtDynShad => self.staged.rt_dyn_shad = d.rt_dyn_shad,
            GfxField::RtDirShad => self.staged.rt_dir_shad = d.rt_dir_shad,
            GfxField::RtLocShad => self.staged.rt_loc_shad = d.rt_loc_shad,
            GfxField::BvhQuality => self.staged.bvh_quality = d.bvh_quality,
            GfxField::ReflectionQuality => self.staged.reflection_quality = d.reflection_quality,
            GfxField::MirrorQuality => self.staged.mirror_quality = d.mirror_quality,
            GfxField::WaterLighting => self.staged.water_lighting_quality = d.water_lighting_quality,
            GfxField::WaterReflResX => self.staged.water_reflection_res_x = d.water_reflection_res_x,
            GfxField::WaterReflResY => self.staged.water_reflection_res_y = d.water_reflection_res_y,
            GfxField::WaterSimQuality => self.staged.water_simulation_quality = d.water_simulation_quality,
            GfxField::WaterTessellation => self.staged.water_tessellation_quality = d.water_tessellation_quality,
            GfxField::VolLighting => self.staged.volumetrics_lighting_quality = d.volumetrics_lighting_quality,
            GfxField::VolRaymarch => self.staged.volumetrics_raymarch_quality = d.volumetrics_raymarch_quality,
            GfxField::VolUnclamped => self.staged.volumetrics_raymarch_res_unclamped = d.volumetrics_raymarch_res_unclamped,
            GfxField::ParticleQuality => self.staged.particle_quality = d.particle_quality,
            GfxField::ParticleLighting => self.staged.particle_lighting_quality = d.particle_lighting_quality,
            GfxField::TexStreamingQuality => self.staged.texture_streaming_quality = d.texture_streaming_quality,
            GfxField::AnisotropicFiltering => self.staged.anisotropic_filtering = d.anisotropic_filtering,
            GfxField::PedPropMaxTex => self.staged.ped_prop_max_texture_quality = d.ped_prop_max_texture_quality,
            GfxField::VehicleMaxTex => self.staged.vehicle_max_texture_quality = d.vehicle_max_texture_quality,
            GfxField::VehicleHdCount => self.staged.vehicle_hd_count = d.vehicle_hd_count,
            GfxField::WeaponMaxTex => self.staged.weapon_max_texture_quality = d.weapon_max_texture_quality,
            GfxField::ManualMipBias => self.staged.manual_mip_bias = d.manual_mip_bias,
            GfxField::TexLodScaleGlobal => self.staged.tex_lod_scale_global = d.tex_lod_scale_global,
            GfxField::LodScale => self.staged.lod_scale = d.lod_scale,
            GfxField::VehicleLodBias => self.staged.vehicle_lod_bias = d.vehicle_lod_bias,
            GfxField::Tessellation => self.staged.tessellation = d.tessellation,
            GfxField::TerrainQuality => self.staged.terrain_quality = d.terrain_quality,
            GfxField::DeepsurfaceQuality => self.staged.deepsurface_quality = d.deepsurface_quality,
            GfxField::TreeQuality => self.staged.tree_quality = d.tree_quality,
            GfxField::TreeTessellation => self.staged.tree_tessellation_enabled = d.tree_tessellation_enabled,
            GfxField::ImposterQuality => self.staged.imposter_quality = d.imposter_quality,
            GfxField::AlphaTransmission => self.staged.alpha_transmission = d.alpha_transmission,
            GfxField::DecorResShift => self.staged.decoration_resolution_shift = d.decoration_resolution_shift,
            GfxField::DecalQuality => self.staged.decal_quality = d.decal_quality,
            GfxField::DamageModels => self.staged.damage_models_enabled = d.damage_models_enabled,
            GfxField::HairQuality => self.staged.hair_quality = d.hair_quality,
            GfxField::HairGpuMemBudget => self.staged.hair_gpu_memory_budget = d.hair_gpu_memory_budget,
            GfxField::HairSimQuality => self.staged.hair_simulation_quality = d.hair_simulation_quality,
            GfxField::FurDisplayQuality => self.staged.fur_display_quality = d.fur_display_quality,
            GfxField::SssQuality => self.staged.subsurface_scatter_quality = d.subsurface_scatter_quality,
            GfxField::DofQuality => self.staged.dof_quality = d.dof_quality,
            GfxField::MotionBlur => self.staged.motion_blur = d.motion_blur,
            GfxField::MotionBlurScale => self.staged.motion_blur_scale = d.motion_blur_scale,
            GfxField::MotionBlurLimit => self.staged.motion_blur_limit = d.motion_blur_limit,
            GfxField::LensFlaresDivExp => self.staged.lens_flares_res_div_exp = d.lens_flares_res_div_exp,
            GfxField::ExpMatHigh => self.staged.exp_mat_high = d.exp_mat_high,
            GfxField::ExpMatMed => self.staged.exp_mat_med = d.exp_mat_med,
            GfxField::ExpMatLow => self.staged.exp_mat_low = d.exp_mat_low,
            GfxField::ExpBuildings => self.staged.exp_buildings = d.exp_buildings,
            GfxField::ExpObjects => self.staged.exp_objects = d.exp_objects,
            GfxField::ExpHd => self.staged.exp_hd = d.exp_hd,
            GfxField::ExpOrphanHd => self.staged.exp_orphan_hd = d.exp_orphan_hd,
            GfxField::ExpLod => self.staged.exp_lod = d.exp_lod,
            GfxField::ExpSlod1 => self.staged.exp_slod1 = d.exp_slod1,
            GfxField::ExpSlod2 => self.staged.exp_slod2 = d.exp_slod2,
            GfxField::ExpSlod3 => self.staged.exp_slod3 = d.exp_slod3,
            GfxField::ExpSlod4 => self.staged.exp_slod4 = d.exp_slod4,
            GfxField::ExpSmallCull => self.staged.exp_small_cull = d.exp_small_cull,
            GfxField::ExpMaxUpgrades => self.staged.exp_max_upgrades = d.exp_max_upgrades,
            _ => return false,
        }
        let changed = self.staged != prev;
        if changed && field.is_graphics_item() {
            self.staged.preset_id = 0;
        }
        changed
    }

    fn reset_current_subpage(&mut self) {
        let d = self.defaults;
        if self.selected_subpage == 0 {
            self.staged.output_index = d.output_index;
            self.staged.window_mode = d.window_mode;
            self.staged.width = d.width;
            self.staged.height = d.height;
            self.staged.fps_cap = d.fps_cap;
            self.staged.vsync = d.vsync;
            self.staged.osd_enabled = d.osd_enabled;
            self.staged.osd_mode = d.osd_mode;
            self.status_note = "已将显示与 OSD 设置恢复为默认值（选择“应用并保存设置”后生效）。".into();
        } else {
            apply_quick_preset(&mut self.staged, &d, 3);
            self.staged.upscale_mode = d.upscale_mode;
            self.staged.upscale_quality = d.upscale_quality;
            self.staged.render_scale_pct = d.render_scale_pct;
            self.staged.fsr_sharpness_pct = d.fsr_sharpness_pct;
            self.staged.frame_gen_mode = d.frame_gen_mode;
            self.status_note = "已将全部超分、帧生成与画质设置恢复为 Series X 原厂默认（选择“应用并保存设置”后生效）。".into();
        }
        self.text_phase ^= 1;
    }

    fn format_vram_bar(&self) -> String {
        let used = self.rt_status.vram_used_mb;
        let budget = self.rt_status.vram_budget_mb;
        let delta = self.rt_status.vram_est_delta_mb;
        if budget == 0 {
            return format!(
                "显存预算：待显卡上报（预计相对启动变化 {:+} MB）",
                delta
            );
        }
        let est_mb = (used as i64 + delta as i64).max(0) as u64;
        let pct = ((est_mb * 100) / (budget as u64).max(1)).min(199);
        let filled = ((pct.min(100) + 5) / 10) as usize;
        let mut bar = String::with_capacity(12);
        for i in 0..10 {
            bar.push(if i < filled { '#' } else { '-' });
        }
        let est_gb = (est_mb as f64) / 1024.0;
        let bud_gb = (budget as f64) / 1024.0;
        let delta_str = if delta == 0 {
            "变化 0 MB".to_string()
        } else {
            format!("预计 {:+} MB", delta)
        };
        let warn = if pct > 95 {
            " [警告：接近或超出显卡可用显存预算！]"
        } else {
            ""
        };
        format!(
            "显存预估：{est_gb:.1} / {bud_gb:.1} GB [{bar}] {pct}%（{delta_str}）{warn}"
        )
    }

    fn format_text_for_hash(&self, hash: u32) -> Option<String> {
        if (H_SUBHDR_BASE..H_SUBHDR_BASE + 64).contains(&hash) {
            let idx = (hash - H_SUBHDR_BASE) as usize;
            return SUBHDR_NAMES.get(idx).map(|s| (*s).to_string());
        }
        if (H_NAME_BASE..H_NAME_BASE + 256).contains(&hash) {
            let fid = hash - H_NAME_BASE;
            return GfxField::from_u32(fid).map(|f| f.zh_name().to_string());
        }
        if (H_ACT_NAME_P0..H_ACT_NAME_P0 + 256).contains(&hash)
            || (H_ACT_NAME_P1..H_ACT_NAME_P1 + 256).contains(&hash)
        {
            let fid = hash & 0x00FF;
            let f = GfxField::from_u32(fid)?;
            return Some(match f {
                GfxField::ActionConfirmDisplay => {
                    if self.rt_status.rollback_active != 0 {
                        format!(
                            "确认保留当前分辨率（剩余 {} 秒）",
                            self.rt_status.rollback_remaining_sec
                        )
                    } else {
                        "当前分辨率已确认".into()
                    }
                }
                GfxField::ActionRevertDisplay => "立即恢复原分辨率".into(),
                GfxField::ActionApply => {
                    if self.has_unapplied() {
                        "应用并保存设置（有未保存修改）".into()
                    } else {
                        "应用并保存设置".into()
                    }
                }
                GfxField::ActionResetPage => {
                    if self.selected_subpage == 0 {
                        "恢复显示默认设置".into()
                    } else {
                        "恢复画质为 Series X 默认".into()
                    }
                }
                _ => f.zh_name().to_string(),
            });
        }
        if (H_STEP_LBL_P0..H_STEP_LBL_P0 + 256).contains(&hash)
            || (H_STEP_LBL_P1..H_STEP_LBL_P1 + 256).contains(&hash)
        {
            let fid = hash & 0x00FF;
            let f = GfxField::from_u32(fid)?;
            return Some(format!("{}：{}", f.zh_name(), self.format_stepper_value(f)));
        }
        if (H_DESC_P0..H_DESC_P0 + 256).contains(&hash)
            || (H_DESC_P1..H_DESC_P1 + 256).contains(&hash)
        {
            let fid = hash & 0x00FF;
            let f = GfxField::from_u32(fid)?;
            let mut out = String::with_capacity(320);
            out.push_str(f.zh_summary());
            out.push('\n');
            out.push_str(&format!("生效方式：{}", f.apply_class().badge()));
            if f == GfxField::RenderScalePct {
                let rw = (((self.staged.width as f32) * (self.staged.render_scale_pct as f32) / 100.0).round() as u32) & !1;
                let rh = (((self.staged.height as f32) * (self.staged.render_scale_pct as f32) / 100.0).round() as u32) & !1;
                out.push_str(&format!("  |  内部渲染：{rw}x{rh} -> 输出：{}x{}", self.staged.width, self.staged.height));
            }
            if f == GfxField::FrameGenMode && self.rt_status.fg_available == 0 {
                let why = match self.rt_status.fg_unavail_reason {
                    1 => "未检测到官方组件 amd_fidelityfx_framegeneration_dx12.dll 或 amd_fidelityfx_loader_dx12.dll，已保持关闭且不产生伪造帧。",
                    2 => "当前运行在 WARP 软件渲染器上，已诚实禁用帧生成。",
                    3 => "当前 4K 输出未启用独立 UI 分离通道，为避免界面与小地图重影已禁用帧生成。",
                    4 => "AMD FidelityFX 帧生成上下文初始化失败，已自动安全回退关闭。",
                    _ => "当前环境暂不可用，已保持关闭。",
                };
                out.push_str(&format!("\n不可用原因：{why}"));
            }
            if f.is_graphics_item()
                || matches!(
                    f,
                    GfxField::SubpageDisplay
                        | GfxField::SubpageGraphics
                        | GfxField::OutputMonitor
                        | GfxField::WindowMode
                        | GfxField::Resolution
                        | GfxField::FrameGenMode
                        | GfxField::QuickPreset
                        | GfxField::ActionApply
                        | GfxField::ActionResetPage
                        | GfxField::ActionConfirmDisplay
                        | GfxField::ActionRevertDisplay
                )
            {
                out.push('\n');
                out.push_str(&self.format_vram_bar());
            }
            if self.rt_status.rollback_active != 0 {
                out.push_str(&format!(
                    "\n分辨率确认倒计时：剩余 {} 秒，请在上方选择“确认保留当前分辨率”，超时将自动回退。",
                    self.rt_status.rollback_remaining_sec
                ));
            }
            if self.rt_status.restart_required != 0 {
                out.push_str("\n提示：已保存包含“需重启游戏”项的修改，重启游戏后完全生效。");
            }
            if !self.status_note.is_empty() {
                out.push('\n');
                out.push_str(&self.status_note);
            }
            return Some(out);
        }
        None
    }

    fn resolve_cstr_ptr(&mut self, hash: u32) -> *const c_char {
        let Some(text) = self.format_text_for_hash(hash) else {
            return std::ptr::null();
        };
        let clean = text.replace('\0', " ");
        let cstr = CString::new(clean).unwrap_or_else(|_| CString::new("").unwrap());
        let entry = self.text_cache.entry(hash).or_insert_with(|| cstr.clone());
        if entry.as_bytes() != cstr.as_bytes() {
            *entry = cstr;
        }
        entry.as_ptr()
    }
}

fn parse_displays_text(raw: &str) -> Vec<DisplayMonitorEntry> {
    let mut res = Vec::new();
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let mut parts = t.splitn(3, '|');
        let Some(idx_s) = parts.next() else { continue };
        let Some(name_s) = parts.next() else { continue };
        let Some(modes_s) = parts.next() else { continue };
        let Ok(index) = idx_s.parse::<u32>() else { continue };
        let mut modes = Vec::new();
        for tok in modes_s.split(',') {
            if let Some((ws, hs)) = tok.trim().split_once('x') {
                if let (Ok(w), Ok(h)) = (ws.parse::<u32>(), hs.parse::<u32>()) {
                    if w >= 640 && h >= 360 {
                        modes.push((w, h));
                    }
                }
            }
        }
        if !modes.is_empty() {
            res.push(DisplayMonitorEntry {
                _index: index,
                name: name_s.to_string(),
                modes,
            });
        }
    }
    res
}

static GFX_STATE: OnceLock<Mutex<GfxSettingsUiState>> = OnceLock::new();

fn gfx_state() -> &'static Mutex<GfxSettingsUiState> {
    GFX_STATE.get_or_init(|| Mutex::new(GfxSettingsUiState::new()))
}

// ============================================================================
// Low-Level RAGE fwui Helpers (UI thread only, ZERO Mutex held!)
// ============================================================================

#[inline]
unsafe fn set_bool_prop(base: usize, field: *mut u8, val: u8, flags: u32) {
    type FnSet = unsafe extern "C" fn(*mut u8, u8, u32);
    let f: FnSet = unsafe { std::mem::transmute(base + RVA_SET_BOOL_PROP) };
    unsafe { f(field, val, flags) };
}

#[inline]
unsafe fn set_bool_prop2(base: usize, field: *mut u8, val: u8, flags: u32) {
    type FnSet = unsafe extern "C" fn(*mut u8, u8, u32) -> u8;
    let f: FnSet = unsafe { std::mem::transmute(base + RVA_SET_BOOL_PROP2) };
    unsafe {
        let _ = f(field, val, flags);
    }
}

#[inline]
unsafe fn set_u32_prop(base: usize, field: *mut u32, val: u32, flags: u32) {
    type FnSet = unsafe extern "C" fn(*mut u32, u32, u32) -> u8;
    let f: FnSet = unsafe { std::mem::transmute(base + RVA_SET_U32_PROP) };
    unsafe {
        let _ = f(field, val, flags);
    }
}

#[inline]
unsafe fn call_dp_on_focused(base: usize, dp: *mut u8) {
    type FnF = unsafe extern "C" fn(*mut u8);
    let f: FnF = unsafe { std::mem::transmute(base + RVA_DP_ON_FOCUSED) };
    unsafe { f(dp) };
}

#[inline]
unsafe fn call_dp_refresh(base: usize, dp: *mut u8) {
    type FnR = unsafe extern "C" fn(*mut u8);
    let f: FnR = unsafe { std::mem::transmute(base + RVA_DP_REFRESH) };
    unsafe { f(dp) };
}

unsafe fn create_group(base: usize, item_source: *mut u8, subheader_hash: u32, order: u32) -> *mut u8 {
    #[repr(C)]
    struct GroupHdr {
        subheader_hash: u32,
        order: u32,
    }
    let hdr = GroupHdr { subheader_hash, order };
    type FnCreate = unsafe extern "C" fn(*mut u8, *const GroupHdr) -> *mut u8;
    let f: FnCreate = unsafe { std::mem::transmute(base + RVA_ITEM_SRC_CREATE_GROUP) };
    unsafe { f(item_source, &hdr) }
}

unsafe fn append_item_to_group(base: usize, group: *mut u8, item_ptr: *mut u8) {
    if group.is_null() || item_ptr.is_null() {
        return;
    }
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

unsafe fn sort_and_count_groups(base: usize, item_source: *mut u8) -> (u32, u32) {
    let mut setting_count: u32 = 0;
    type FnSort = unsafe extern "C" fn(*mut u8, *mut u32) -> u32;
    let f: FnSort = unsafe { std::mem::transmute(base + RVA_ITEM_SRC_SORT_AND_COUNT) };
    let total_rows = unsafe { f(item_source, &mut setting_count) };
    (total_rows, setting_count)
}

unsafe fn finalize_item_source_counts(
    base: usize,
    item_source: *mut u8,
    total_rows: u32,
    setting_count: u32,
) {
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

// ============================================================================
// Native SettingsItem Virtual Callbacks
// ============================================================================

unsafe extern "C" fn gfx_item_dtor(this: *mut u8, _free_flag: u32) -> *mut u8 {
    this
}

unsafe extern "C" fn gfx_item_init(_this: *mut u8) {}

unsafe extern "C" fn gfx_item_update_vis(this: *mut u8) -> u8 {
    if !this.is_null() {
        unsafe { *this.add(0x38) = 0 };
    }
    1
}

unsafe extern "C" fn gfx_label_stepper_refresh(this: *mut u8, notify_ctx: *mut u8) {
    if this.is_null() {
        return;
    }
    let base = crate::pc_settings_ui::exe_base_pub();
    if base == 0 {
        return;
    }
    let item = unsafe { &mut *(this as *mut NativeLabelStepperItem) };
    if item.magic != MAGIC_GFX_STEPPER {
        return;
    }
    let Some(field) = GfxField::from_u32(item.field_id) else {
        return;
    };
    let (val, max, lbl_h, enabled, can_reset) = {
        let st = gfx_state().lock();
        let (v, m) = st.stepper_spec(field);
        (
            v,
            m,
            st.step_lbl_hash(field),
            u8::from(st.is_field_enabled(field)),
            u8::from(st.is_field_modified_from_default(field)),
        )
    };
    item.minimum = 0;
    item.maximum = max;
    item.step = 1;
    type FnNotifyBool = unsafe extern "C" fn(*mut u8, u8, *mut u8, u32);
    type FnNotifyU32 = unsafe extern "C" fn(*mut u32, u32, *mut u8, u32);
    let notify_bool: FnNotifyBool = unsafe { std::mem::transmute(base + RVA_NOTIFY_BOOL_PROP) };
    let notify_u32: FnNotifyU32 = unsafe { std::mem::transmute(base + RVA_NOTIFY_I32_PROP) };
    unsafe {
        notify_bool(&mut item.can_restore_default, can_reset, notify_ctx, PROP_CAN_RESTORE);
        notify_bool(&mut item.enabled, enabled, notify_ctx, PROP_ENABLED);
        notify_u32(&mut item.label_hash, lbl_h, notify_ctx, PROP_LABEL_HASH);
        notify_u32(&mut item.value, val, notify_ctx, PROP_VALUE);
    }
}

unsafe extern "C" fn gfx_label_stepper_on_changed(obs_ptr: *mut u8) {
    if obs_ptr.is_null() {
        return;
    }
    let item = unsafe { &mut *(obs_ptr.sub(0x60) as *mut NativeLabelStepperItem) };
    if item.magic != MAGIC_GFX_STEPPER {
        return;
    }
    let Some(field) = GfxField::from_u32(item.field_id) else {
        return;
    };
    let raw_val = item.value.clamp(item.minimum, item.maximum);
    let changed = {
        let mut st = gfx_state().lock();
        if !st.is_field_enabled(field) {
            false
        } else {
            let ch = st.set_stepper_index(field, raw_val);
            if ch {
                if field != GfxField::QuickPreset {
                    st.status_note.clear();
                }
                st.text_phase ^= 1;
                st.refresh_rt_status_from_native();
                pc_log!(
                    "[GFX_SET] stepper {:?} -> idx={raw_val} ({})",
                    field,
                    st.format_stepper_value(field)
                );
            }
            ch
        }
    };
    if changed {
        let base = crate::pc_settings_ui::exe_base_pub();
        if base != 0 {
            unsafe { refresh_all_items_in_place(base) };
        }
    }
}

unsafe extern "C" fn gfx_int_stepper_refresh(this: *mut u8, notify_ctx: *mut u8) {
    if this.is_null() {
        return;
    }
    let base = crate::pc_settings_ui::exe_base_pub();
    if base == 0 {
        return;
    }
    let item = unsafe { &mut *(this as *mut NativeIntStepperItem) };
    if item.magic != MAGIC_GFX_INT {
        return;
    }
    let Some(field) = GfxField::from_u32(item.field_id) else {
        return;
    };
    let (val, min, max, enabled, can_reset) = {
        let st = gfx_state().lock();
        let (v, lo, hi) = st.int_spec(field);
        (
            v,
            lo,
            hi,
            u8::from(st.is_field_enabled(field)),
            u8::from(st.is_field_modified_from_default(field)),
        )
    };
    item.minimum = min;
    item.maximum = max;
    item.step = 1;
    type FnNotifyBool = unsafe extern "C" fn(*mut u8, u8, *mut u8, u32);
    type FnNotifyI32 = unsafe extern "C" fn(*mut i32, i32, *mut u8, u32);
    let notify_bool: FnNotifyBool = unsafe { std::mem::transmute(base + RVA_NOTIFY_BOOL_PROP) };
    let notify_i32: FnNotifyI32 = unsafe { std::mem::transmute(base + RVA_NOTIFY_I32_PROP) };
    unsafe {
        notify_bool(&mut item.can_restore_default, can_reset, notify_ctx, PROP_CAN_RESTORE);
        notify_bool(&mut item.enabled, enabled, notify_ctx, PROP_ENABLED);
        notify_i32(&mut item.value, val, notify_ctx, PROP_VALUE);
        notify_i32(&mut item.index, val - min, notify_ctx, PROP_INDEX);
        notify_i32(&mut item.range_size, max - min, notify_ctx, PROP_RANGE_SIZE);
    }
}

unsafe extern "C" fn gfx_int_stepper_on_changed(obs_ptr: *mut u8) {
    if obs_ptr.is_null() {
        return;
    }
    let item = unsafe { &mut *(obs_ptr.sub(0x60) as *mut NativeIntStepperItem) };
    if item.magic != MAGIC_GFX_INT {
        return;
    }
    let Some(field) = GfxField::from_u32(item.field_id) else {
        return;
    };
    let v = item.value.clamp(item.minimum, item.maximum);
    item.value = v;
    item.index = v - item.minimum;
    let changed = {
        let mut st = gfx_state().lock();
        let ch = st.set_int_val(field, v);
        if ch {
            st.status_note.clear();
            st.text_phase ^= 1;
            st.refresh_rt_status_from_native();
            pc_log!("[GFX_SET] int_stepper {:?} -> {v}", field);
        }
        ch
    };
    if changed {
        let base = crate::pc_settings_ui::exe_base_pub();
        if base != 0 {
            unsafe { refresh_all_items_in_place(base) };
        }
    }
}

unsafe extern "C" fn gfx_float_refresh(this: *mut u8, notify_ctx: *mut u8) {
    if this.is_null() {
        return;
    }
    let base = crate::pc_settings_ui::exe_base_pub();
    if base == 0 {
        return;
    }
    let item = unsafe { &mut *(this as *mut NativeFloatSliderItem) };
    if item.magic != MAGIC_GFX_FLOAT {
        return;
    }
    let Some(field) = GfxField::from_u32(item.field_id) else {
        return;
    };
    let (val, min, max, step, enabled, can_reset) = {
        let st = gfx_state().lock();
        let (v, lo, hi, sp) = st.float_spec(field);
        (
            v,
            lo,
            hi,
            sp,
            u8::from(st.is_field_enabled(field)),
            u8::from(st.is_field_modified_from_default(field)),
        )
    };
    item.minimum = min;
    item.maximum = max;
    item.step = step;
    type FnNotifyBool = unsafe extern "C" fn(*mut u8, u8, *mut u8, u32);
    type FnNotifyF32 = unsafe extern "C" fn(*mut f32, f32, *mut u8, u32);
    let notify_bool: FnNotifyBool = unsafe { std::mem::transmute(base + RVA_NOTIFY_BOOL_PROP) };
    let notify_f32: FnNotifyF32 = unsafe { std::mem::transmute(base + RVA_NOTIFY_F32_PROP) };
    unsafe {
        notify_bool(&mut item.can_restore_default, can_reset, notify_ctx, PROP_CAN_RESTORE);
        notify_bool(&mut item.enabled, enabled, notify_ctx, PROP_ENABLED);
        notify_f32(&mut item.value, val, notify_ctx, PROP_VALUE);
        notify_f32(&mut item.index, val - min, notify_ctx, PROP_INDEX);
        notify_f32(&mut item.range_size, max - min, notify_ctx, PROP_RANGE_SIZE);
    }
}

unsafe extern "C" fn gfx_float_on_changed(obs_ptr: *mut u8) {
    if obs_ptr.is_null() {
        return;
    }
    let item = unsafe { &mut *(obs_ptr.sub(0x60) as *mut NativeFloatSliderItem) };
    if item.magic != MAGIC_GFX_FLOAT {
        return;
    }
    let Some(field) = GfxField::from_u32(item.field_id) else {
        return;
    };
    let v = item.value.clamp(item.minimum, item.maximum);
    item.value = v;
    item.index = v - item.minimum;
    let changed = {
        let mut st = gfx_state().lock();
        if !st.is_field_enabled(field) {
            false
        } else {
            let ch = st.set_float_val(field, v);
            if ch {
                st.status_note.clear();
                st.text_phase ^= 1;
                st.refresh_rt_status_from_native();
                pc_log!("[GFX_SET] slider {:?} -> {v:.1}", field);
            }
            ch
        }
    };
    if changed {
        let base = crate::pc_settings_ui::exe_base_pub();
        if base != 0 {
            unsafe { refresh_all_items_in_place(base) };
        }
    }
}

unsafe extern "C" fn gfx_toggle_refresh(this: *mut u8, notify_ctx: *mut u8) {
    if this.is_null() {
        return;
    }
    let base = crate::pc_settings_ui::exe_base_pub();
    if base == 0 {
        return;
    }
    let item = unsafe { &mut *(this as *mut NativeToggleItem) };
    if item.magic != MAGIC_GFX_TOGGLE {
        return;
    }
    let Some(field) = GfxField::from_u32(item.field_id) else {
        return;
    };
    let (val, enabled, can_reset) = {
        let st = gfx_state().lock();
        (
            u8::from(st.toggle_val(field)),
            u8::from(st.is_field_enabled(field)),
            u8::from(st.is_field_modified_from_default(field)),
        )
    };
    type FnNotifyBool = unsafe extern "C" fn(*mut u8, u8, *mut u8, u32);
    let notify_bool: FnNotifyBool = unsafe { std::mem::transmute(base + RVA_NOTIFY_BOOL_PROP) };
    unsafe {
        notify_bool(&mut item.can_restore_default, can_reset, notify_ctx, PROP_CAN_RESTORE);
        notify_bool(&mut item.enabled, enabled, notify_ctx, PROP_ENABLED);
        notify_bool(&mut item.value, val, notify_ctx, PROP_VALUE);
        notify_bool(&mut item.index, val, notify_ctx, PROP_INDEX);
        notify_bool(&mut item.range_size, 1, notify_ctx, PROP_RANGE_SIZE);
    }
}

unsafe extern "C" fn gfx_toggle_on_changed(obs_ptr: *mut u8) {
    if obs_ptr.is_null() {
        return;
    }
    let item = unsafe { &mut *(obs_ptr.sub(0x60) as *mut NativeToggleItem) };
    if item.magic != MAGIC_GFX_TOGGLE {
        return;
    }
    let Some(field) = GfxField::from_u32(item.field_id) else {
        return;
    };
    let val = item.value != 0;
    item.index = u8::from(val);
    let (changed, needs_repop, dp) = {
        let mut st = gfx_state().lock();
        let (ch, repop) = st.set_toggle_val(field, val);
        if ch {
            st.status_note.clear();
            st.text_phase ^= 1;
            st.refresh_rt_status_from_native();
            pc_log!("[GFX_SET] toggle {:?} -> {} (repop={})", field, u8::from(val), u8::from(repop));
        }
        (ch, repop, st.current_dp)
    };
    if changed {
        let base = crate::pc_settings_ui::exe_base_pub();
        if base != 0 {
            if needs_repop && dp != 0 {
                // Defer repopulation to the next UI-thread tick (`poll_periodic_refresh`) so the
                // active Toggle widget completes its post-change handler (`0x2335fb0->0x2332bb0`)
                // while its data_ctx pointer is still bound (zero re-entrant NULL deref!).
                GFX_PENDING_REPOPULATE.store(true, Ordering::Release);
            } else {
                unsafe { refresh_all_items_in_place(base) };
            }
        }
    }
}

// ============================================================================
// Item Builders & In-Place Refresh (Zero Scroll Reset!)
// ============================================================================

fn make_radio(
    tbls: &GfxDispatchTables,
    name_hash: u32,
    desc_hash: u32,
    group_type: u32,
    item_id: u32,
    value: bool,
    field: GfxField,
) -> OwnedGfxItem {
    OwnedGfxItem::Radio(Box::new(NativeRadioItem {
        dispatch_tbl: tbls.radio.as_ptr(),
        info_panel_tbl: tbls.info_panel.as_ptr(),
        data_obj_tbl: tbls.data_obj.as_ptr(),
        pad_18: 0,
        name_hash,
        desc_hash,
        custom_info_box: 0,
        tip_hash: 0,
        extra_2c: 0,
        extra_30: 0,
        template_hash: TEMPLATE_RADIO,
        vis_state: 0,
        enabled: 1,
        can_restore_default: 0,
        pad_3b: [0; 5],
        flags_40: [0; 8],
        group_type,
        item_id,
        value: u8::from(value),
        pad_51: [0; 7],
        magic: MAGIC_GFX_RADIO,
        field_id: field as u32,
    }))
}

fn push_label_stepper(
    st: &mut GfxSettingsUiState,
    tbls: &GfxDispatchTables,
    out: &mut Vec<*mut u8>,
    field: GfxField,
) {
    let (val, max) = st.stepper_spec(field);
    let enabled = u8::from(st.is_field_enabled(field));
    let can_reset = u8::from(st.is_field_modified_from_default(field));
    let mut item = OwnedGfxItem::LabelStepper(Box::new(NativeLabelStepperItem {
        dispatch_tbl: tbls.label_stepper.as_ptr(),
        info_panel_tbl: tbls.info_panel.as_ptr(),
        data_obj_tbl: tbls.data_obj.as_ptr(),
        pad_18: 0,
        name_hash: st.step_lbl_hash(field),
        desc_hash: st.desc_hash(field),
        custom_info_box: 0,
        tip_hash: 0,
        extra_2c: 0,
        extra_30: 0,
        template_hash: TEMPLATE_LABEL_STEPPER,
        vis_state: 0,
        enabled,
        can_restore_default: can_reset,
        pad_3b: [0; 5],
        setting_hdr: [0; 3],
        converter: 0,
        pad_5c: 0,
        obs_tbl: tbls.label_stepper_obs.as_ptr(),
        label_hash: st.step_lbl_hash(field),
        value: val,
        minimum: 0,
        maximum: max,
        step: 1,
        pad_7c: 0,
        magic: MAGIC_GFX_STEPPER,
        field_id: field as u32,
    }));
    let ptr = item.as_ptr();
    st.tracked_items.push(TrackedItem {
        field,
        kind: TrackedItemKind::LabelStepper,
        ptr: ptr as usize,
    });
    st.owned_items.push(item);
    out.push(ptr);
}

fn push_int_stepper(
    st: &mut GfxSettingsUiState,
    tbls: &GfxDispatchTables,
    out: &mut Vec<*mut u8>,
    field: GfxField,
) {
    let (val, min, max) = st.int_spec(field);
    let enabled = u8::from(st.is_field_enabled(field));
    let can_reset = u8::from(st.is_field_modified_from_default(field));
    let mut item = OwnedGfxItem::IntStepper(Box::new(NativeIntStepperItem {
        dispatch_tbl: tbls.int_stepper.as_ptr(),
        info_panel_tbl: tbls.info_panel.as_ptr(),
        data_obj_tbl: tbls.data_obj.as_ptr(),
        pad_18: 0,
        name_hash: st.step_lbl_hash(field),
        desc_hash: st.desc_hash(field),
        custom_info_box: 0,
        tip_hash: 0,
        extra_2c: 0,
        extra_30: 0,
        template_hash: TEMPLATE_INT_STEPPER,
        vis_state: 0,
        enabled,
        can_restore_default: can_reset,
        pad_3b: [0; 5],
        setting_hdr: [0; 3],
        converter: 0,
        pad_5c: 0,
        obs_tbl: tbls.int_stepper_obs.as_ptr(),
        value: val,
        minimum: min,
        maximum: max,
        step: 1,
        index: val - min,
        range_size: max - min,
        magic: MAGIC_GFX_INT,
        field_id: field as u32,
    }));
    let ptr = item.as_ptr();
    st.tracked_items.push(TrackedItem {
        field,
        kind: TrackedItemKind::IntStepper,
        ptr: ptr as usize,
    });
    st.owned_items.push(item);
    out.push(ptr);
}

fn push_float_slider(
    st: &mut GfxSettingsUiState,
    tbls: &GfxDispatchTables,
    out: &mut Vec<*mut u8>,
    field: GfxField,
) {
    let (val, min, max, step) = st.float_spec(field);
    let enabled = u8::from(st.is_field_enabled(field));
    let can_reset = u8::from(st.is_field_modified_from_default(field));
    let mut item = OwnedGfxItem::FloatSlider(Box::new(NativeFloatSliderItem {
        dispatch_tbl: tbls.float_slider.as_ptr(),
        info_panel_tbl: tbls.info_panel.as_ptr(),
        data_obj_tbl: tbls.data_obj.as_ptr(),
        pad_18: 0,
        name_hash: H_NAME_BASE + (field as u32),
        desc_hash: st.desc_hash(field),
        custom_info_box: 0,
        tip_hash: 0,
        extra_2c: 0,
        extra_30: 0,
        template_hash: TEMPLATE_SLIDER,
        vis_state: 0,
        enabled,
        can_restore_default: can_reset,
        pad_3b: [0; 5],
        setting_hdr: [0; 3],
        converter: CONVERTER_FLOAT_DEFAULT,
        pad_5c: 0,
        obs_tbl: tbls.float_obs.as_ptr(),
        value: val,
        minimum: min,
        maximum: max,
        step,
        index: val - min,
        range_size: max - min,
        magic: MAGIC_GFX_FLOAT,
        field_id: field as u32,
    }));
    let ptr = item.as_ptr();
    st.tracked_items.push(TrackedItem {
        field,
        kind: TrackedItemKind::FloatSlider,
        ptr: ptr as usize,
    });
    st.owned_items.push(item);
    out.push(ptr);
}

fn push_toggle(
    st: &mut GfxSettingsUiState,
    tbls: &GfxDispatchTables,
    out: &mut Vec<*mut u8>,
    field: GfxField,
) {
    let v = u8::from(st.toggle_val(field));
    let enabled = u8::from(st.is_field_enabled(field));
    let can_reset = u8::from(st.is_field_modified_from_default(field));
    let mut item = OwnedGfxItem::Toggle(Box::new(NativeToggleItem {
        dispatch_tbl: tbls.toggle.as_ptr(),
        info_panel_tbl: tbls.info_panel.as_ptr(),
        data_obj_tbl: tbls.data_obj.as_ptr(),
        pad_18: 0,
        name_hash: H_NAME_BASE + (field as u32),
        desc_hash: st.desc_hash(field),
        custom_info_box: 0,
        tip_hash: 0,
        extra_2c: 0,
        extra_30: 0,
        template_hash: TEMPLATE_TOGGLE,
        vis_state: 0,
        enabled,
        can_restore_default: can_reset,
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
        magic: MAGIC_GFX_TOGGLE,
        field_id: field as u32,
    }));
    let ptr = item.as_ptr();
    st.tracked_items.push(TrackedItem {
        field,
        kind: TrackedItemKind::Toggle,
        ptr: ptr as usize,
    });
    st.owned_items.push(item);
    out.push(ptr);
}

fn push_action_radio(
    st: &mut GfxSettingsUiState,
    tbls: &GfxDispatchTables,
    out: &mut Vec<*mut u8>,
    field: GfxField,
    action_id: u32,
) {
    let mut item = make_radio(
        tbls,
        st.act_name_hash(field),
        st.desc_hash(field),
        RADIO_GRP_GFX_ACTION,
        action_id,
        false,
        field,
    );
    let ptr = item.as_ptr();
    st.tracked_items.push(TrackedItem {
        field,
        kind: TrackedItemKind::ActionRadio,
        ptr: ptr as usize,
    });
    st.owned_items.push(item);
    out.push(ptr);
}

unsafe fn refresh_all_items_in_place(base: usize) {
    let (dp, updates) = {
        let st = gfx_state().lock();
        if !st.session_open || !st.on_our_page || st.current_dp == 0 {
            return;
        }
        let mut ups = Vec::with_capacity(st.tracked_items.len());
        for t in &st.tracked_items {
            ups.push((
                t.kind,
                t.ptr,
                st.desc_hash(t.field),
                st.step_lbl_hash(t.field),
                st.act_name_hash(t.field),
            ));
        }
        (st.current_dp, ups)
    }; // <--- DROP MUTEX before ANY RAGE fwui call!

    unsafe {
        for (kind, ptr, desc_h, lbl_h, act_h) in updates {
            if ptr == 0 {
                continue;
            }
            match kind {
                TrackedItemKind::LabelStepper => {
                    let it = &mut *(ptr as *mut NativeLabelStepperItem);
                    if it.magic == MAGIC_GFX_STEPPER {
                        set_u32_prop(base, &mut it.name_hash, lbl_h, 2);
                        set_u32_prop(base, &mut it.label_hash, lbl_h, 2);
                        set_u32_prop(base, &mut it.desc_hash, desc_h, 2);
                    }
                }
                TrackedItemKind::IntStepper => {
                    let it = &mut *(ptr as *mut NativeIntStepperItem);
                    if it.magic == MAGIC_GFX_INT {
                        set_u32_prop(base, &mut it.name_hash, lbl_h, 2);
                        set_u32_prop(base, &mut it.desc_hash, desc_h, 2);
                    }
                }
                TrackedItemKind::FloatSlider => {
                    let it = &mut *(ptr as *mut NativeFloatSliderItem);
                    if it.magic == MAGIC_GFX_FLOAT {
                        set_u32_prop(base, &mut it.desc_hash, desc_h, 2);
                    }
                }
                TrackedItemKind::Toggle => {
                    let it = &mut *(ptr as *mut NativeToggleItem);
                    if it.magic == MAGIC_GFX_TOGGLE {
                        set_u32_prop(base, &mut it.desc_hash, desc_h, 2);
                    }
                }
                TrackedItemKind::ActionRadio => {
                    let it = &mut *(ptr as *mut NativeRadioItem);
                    if it.magic == MAGIC_GFX_RADIO {
                        set_bool_prop2(base, &mut it.value, 0, 2);
                        set_u32_prop(base, &mut it.name_hash, act_h, 2);
                        set_u32_prop(base, &mut it.desc_hash, desc_h, 2);
                    }
                }
            }
        }
        call_dp_refresh(base, dp as *mut u8);
        call_dp_on_focused(base, dp as *mut u8);
    }
}

fn commit_and_apply_staged(st: &mut GfxSettingsUiState, reason: &str) -> bool {
    let mut flags = APPLY_FLAG_SAVE_DISK | APPLY_FLAG_GRAPHICS;
    if st.staged.output_index != st.snapshot.output_index
        || st.staged.window_mode != st.snapshot.window_mode
        || st.staged.width != st.snapshot.width
        || st.staged.height != st.snapshot.height
        || st.staged.fps_cap != st.snapshot.fps_cap
        || st.staged.vsync != st.snapshot.vsync
        || st.staged.osd_enabled != st.snapshot.osd_enabled
        || st.staged.osd_mode != st.snapshot.osd_mode
    {
        flags |= APPLY_FLAG_DISPLAY;
    }
    let res = if let Some(api) = native_api() {
        unsafe { (api.apply_flat)(&st.staged, flags) }
    } else {
        0
    };
    st.snapshot = st.staged;
    st.refresh_rt_status_from_native();
    let mut parts = Vec::new();
    if (res & APPLY_RES_SAVED) != 0 {
        parts.push("已保存至 settings.json");
    }
    if (res & APPLY_RES_ROLLBACK_STARTED) != 0 {
        parts.push("新分辨率已应用，请在 15 秒内确认");
    } else if (res & APPLY_RES_FRAME_RESET) != 0 {
        parts.push("已触发安全帧边界重建");
    } else {
        parts.push("即时项已生效");
    }
    if (res & APPLY_RES_RESTART_REQ) != 0 {
        parts.push("含需重启游戏项");
    }
    st.status_note = parts.join("；");
    st.text_phase ^= 1;
    pc_log!(
        "[GFX_SET] commit_and_apply ({reason}) res={res:#x} preset={} up={} scale={}% res={}x{}",
        st.staged.preset_id,
        st.staged.upscale_mode,
        st.staged.render_scale_pct,
        st.staged.width,
        st.staged.height
    );
    (res & APPLY_RES_ROLLBACK_STARTED) != 0
}

// ============================================================================
// Public Delegation Hooks Called From pc_settings_ui.rs
// ============================================================================

pub fn resolve_ctext_ptr(label_hash: u32) -> *const c_char {
    let mut st = gfx_state().lock();
    st.resolve_cstr_ptr(label_hash)
}

pub fn has_unapplied() -> bool {
    gfx_state().lock().has_unapplied()
}

pub fn clear_owned_items() {
    let mut st = gfx_state().lock();
    st.on_our_page = false;
    st.clear_owned_items();
}

pub fn on_settings_closed() {
    GFX_UI_OPEN_FAST.store(false, Ordering::Release);
    let mut st = gfx_state().lock();
    st.session_open = false;
    st.on_our_page = false;
    st.current_dp = 0;
}

pub fn on_commit_general_or_apply(reason: &str) {
    let mut st = gfx_state().lock();
    if st.has_unapplied() {
        let _ = commit_and_apply_staged(&mut st, reason);
    }
}

pub fn on_discard_unapplied(base: usize) {
    let discarded = {
        let mut st = gfx_state().lock();
        if st.has_unapplied() {
            st.staged = st.snapshot;
            st.status_note = "已放弃未保存的显示/画质修改。".into();
            st.text_phase ^= 1;
            st.refresh_rt_status_from_native();
            pc_log!("[GFX_SET] discarded unapplied staged changes");
            st.on_our_page
        } else {
            false
        }
    };
    if discarded && base != 0 {
        unsafe { refresh_all_items_in_place(base) };
    }
}

pub unsafe fn on_dp_populate_cat(base: usize, dp: *mut u8, cur_cat: u32) {
    if cur_cat != CAT_DISPLAY_SETTING && cur_cat != CAT_GRAPHICS_SETTING {
        return;
    }
    {
        let mut st = gfx_state().lock();
        st.current_dp = dp as usize;
        st.on_our_page = true;
    }
    unsafe {
        set_bool_prop(base, dp.add(0x1b87), 0, 2);
        type FnSetLayout = unsafe extern "C" fn(*mut u8, u32) -> u8;
        let set_layout: FnSetLayout = std::mem::transmute(base + RVA_DP_SET_LAYOUT_STYLE);
        let _ = set_layout(dp.add(0x1b64), LAYOUT_STANDARD_LIST);
        call_dp_on_focused(base, dp);
        type FnUpdateVis = unsafe extern "C" fn(*mut u8);
        let upd_vis: FnUpdateVis = std::mem::transmute(base + RVA_DP_UPDATE_INFOPANEL_VIS);
        upd_vis(dp);
    }
}

pub unsafe fn populate_item_source(
    base: usize,
    item_source: *mut u8,
    cat: u32,
    orig: unsafe extern "C" fn(*mut u8, *const u32),
) {
    unsafe { ensure_gfx_reflection_classes(base) };
    let tbls = gfx_tables(base);

    let subpage = {
        let mut st = gfx_state().lock();
        if !st.session_open {
            st.sync_from_native(true);
            st.session_open = true;
            GFX_UI_OPEN_FAST.store(true, Ordering::Release);
            st.last_rollback_seq = st.rt_status.rollback_reverted_seq;
        } else {
            // Sync live F10 OSD state & rollback status without losing unsaved staged edits!
            st.refresh_rt_status_from_native();
            if st.staged.osd_enabled == st.snapshot.osd_enabled {
                st.staged.osd_enabled = st.rt_status.osd_visible_live;
                st.snapshot.osd_enabled = st.rt_status.osd_visible_live;
            }
        }
        if cat == CAT_GRAPHICS_SETTING {
            st.selected_subpage = 1;
            GFX_SUBPAGE_FAST.store(1, Ordering::Release);
        }
        st.on_our_page = true;
        st.selected_subpage
    };

    // 1. On Display sub-page (`subpage == 0`), preserve authentic native DisplaySetting calibration
    //    items (Brightness / Safezone) by calling `orig(item_source, &CAT_DISPLAY_SETTING)` first
    //    and shifting their group orders to 100+. On Graphics sub-page (`subpage == 1`), start clean.
    if subpage == 0 && cat == CAT_DISPLAY_SETTING {
        let disp_cat = CAT_DISPLAY_SETTING;
        unsafe {
            orig(item_source, &disp_cat);
            let grp_cnt = *(item_source.add(0x21c) as *const u32);
            let grp_ptr = *(item_source.add(0x220) as *const *mut u8);
            if !grp_ptr.is_null() {
                for i in 0..(grp_cnt as usize) {
                    let g = grp_ptr.add(i * 0x20);
                    let ord = *(g.add(0x14) as *const u32);
                    *(g.add(0x14) as *mut u32) = ord.saturating_add(100);
                }
            }
        }
    } else {
        let zero_cat: u32 = 0;
        unsafe {
            orig(item_source, &zero_cat);
            *(item_source.add(0x22c) as *mut u32) = cat;
        }
    }

    // 2. Build all Rust-owned native items & group plans under the lock, then DROP Mutex!
    struct GroupPlan {
        subheader_hash: u32,
        order: u32,
        items: Vec<*mut u8>,
    }
    let (plans, expanded): (Vec<GroupPlan>, bool) = {
        let mut st = gfx_state().lock();
        st.clear_owned_items();
        let mut plans: Vec<GroupPlan> = Vec::with_capacity(14);

        // NOTE: RAGE `sort_and_count_groups (0x0239e0a0 / comparator 0x023a0fb0)` sorts
        // groups DESCENDING by `order` (larger `order` renders first / at top of list!).
        // If 15s display rollback countdown is active, surface Confirm/Revert right at Row 0!
        if st.rt_status.rollback_active != 0 {
            let mut rb_items = Vec::with_capacity(2);
            push_action_radio(&mut st, tbls, &mut rb_items, GfxField::ActionConfirmDisplay, 2);
            push_action_radio(&mut st, tbls, &mut rb_items, GfxField::ActionRevertDisplay, 3);
            plans.push(GroupPlan {
                subheader_hash: H_SUBHDR_BASE + 16,
                order: 600,
                items: rb_items,
            });
        }

        // Group 0: Sub-page switcher (`显示设置` vs `画质设置`), ZERO new top-level Tabs!
        let mut r_disp = make_radio(
            tbls,
            H_NAME_BASE + (GfxField::SubpageDisplay as u32),
            st.desc_hash(GfxField::SubpageDisplay),
            RADIO_GRP_GFX_SUBPAGE,
            0,
            subpage == 0,
            GfxField::SubpageDisplay,
        );
        let p_disp = r_disp.as_ptr();
        st.owned_items.push(r_disp);

        let mut r_gfx = make_radio(
            tbls,
            H_NAME_BASE + (GfxField::SubpageGraphics as u32),
            st.desc_hash(GfxField::SubpageGraphics),
            RADIO_GRP_GFX_SUBPAGE,
            1,
            subpage == 1,
            GfxField::SubpageGraphics,
        );
        let p_gfx = r_gfx.as_ptr();
        st.owned_items.push(r_gfx);

        plans.push(GroupPlan {
            subheader_hash: H_SUBHDR_BASE + 0,
            order: 500,
            items: vec![p_disp, p_gfx],
        });

        if subpage == 0 {
            // --- Display Sub-Page ---
            let mut disp_items = Vec::with_capacity(7);
            for f in [
                GfxField::OutputMonitor,
                GfxField::WindowMode,
                GfxField::Resolution,
                GfxField::RefreshRate,
                GfxField::FpsCap,
                GfxField::Vsync,
                GfxField::HdrStatus,
            ] {
                push_label_stepper(&mut st, tbls, &mut disp_items, f);
            }
            plans.push(GroupPlan {
                subheader_hash: H_SUBHDR_BASE + 1,
                order: 400,
                items: disp_items,
            });

            let mut osd_items = Vec::with_capacity(2);
            push_toggle(&mut st, tbls, &mut osd_items, GfxField::OsdEnabled);
            push_label_stepper(&mut st, tbls, &mut osd_items, GfxField::OsdMode);
            plans.push(GroupPlan {
                subheader_hash: H_SUBHDR_BASE + 2,
                order: 300,
                items: osd_items,
            });

            // Preserved native DisplaySetting groups sit at order 100..199 (below OSD, above Actions).
            let mut act_items = Vec::with_capacity(2);
            push_action_radio(&mut st, tbls, &mut act_items, GfxField::ActionApply, 0);
            push_action_radio(&mut st, tbls, &mut act_items, GfxField::ActionResetPage, 1);
            plans.push(GroupPlan {
                subheader_hash: H_SUBHDR_BASE + 3,
                order: 10,
                items: act_items,
            });
        } else {
            // --- Graphics Sub-Page (10 sections + optional quick preset + collapsible 14 expert items) ---
            let mut g_preset = Vec::with_capacity(1);
            push_label_stepper(&mut st, tbls, &mut g_preset, GfxField::QuickPreset);
            plans.push(GroupPlan {
                subheader_hash: H_SUBHDR_BASE + 4,
                order: 490,
                items: g_preset,
            });

            let mut g_up = Vec::with_capacity(5);
            push_label_stepper(&mut st, tbls, &mut g_up, GfxField::UpscaleMode);
            push_label_stepper(&mut st, tbls, &mut g_up, GfxField::UpscaleQuality);
            push_float_slider(&mut st, tbls, &mut g_up, GfxField::RenderScalePct);
            push_float_slider(&mut st, tbls, &mut g_up, GfxField::FsrSharpnessPct);
            push_label_stepper(&mut st, tbls, &mut g_up, GfxField::FrameGenMode);
            plans.push(GroupPlan {
                subheader_hash: H_SUBHDR_BASE + 5,
                order: 480,
                items: g_up,
            });

            let mut g_aa = Vec::with_capacity(3);
            push_label_stepper(&mut st, tbls, &mut g_aa, GfxField::TaaQuality);
            push_toggle(&mut st, tbls, &mut g_aa, GfxField::SharpenEnabled);
            push_float_slider(&mut st, tbls, &mut g_aa, GfxField::TaaSharpenIntensity);
            plans.push(GroupPlan {
                subheader_hash: H_SUBHDR_BASE + 6,
                order: 470,
                items: g_aa,
            });

            let mut g_lit = Vec::with_capacity(4);
            for f in [
                GfxField::GlobalIllumination,
                GfxField::AmbientLighting,
                GfxField::LightingQuality,
                GfxField::TimecycleQuality,
            ] {
                push_label_stepper(&mut st, tbls, &mut g_lit, f);
            }
            plans.push(GroupPlan {
                subheader_hash: H_SUBHDR_BASE + 7,
                order: 460,
                items: g_lit,
            });

            let mut g_sh = Vec::with_capacity(12);
            push_label_stepper(&mut st, tbls, &mut g_sh, GfxField::CsmQuality);
            push_label_stepper(&mut st, tbls, &mut g_sh, GfxField::LocShadQuality);
            push_label_stepper(&mut st, tbls, &mut g_sh, GfxField::SoftShad);
            push_float_slider(&mut st, tbls, &mut g_sh, GfxField::SsShadQuality);
            push_float_slider(&mut st, tbls, &mut g_sh, GfxField::WorldHeightShadQuality);
            push_label_stepper(&mut st, tbls, &mut g_sh, GfxField::GrassShad);
            push_label_stepper(&mut st, tbls, &mut g_sh, GfxField::AlphaShadQuality);
            push_toggle(&mut st, tbls, &mut g_sh, GfxField::AlphaTintedShad);
            push_toggle(&mut st, tbls, &mut g_sh, GfxField::PtfxShad);
            push_toggle(&mut st, tbls, &mut g_sh, GfxField::RtDynShad);
            push_label_stepper(&mut st, tbls, &mut g_sh, GfxField::RtDirShad);
            push_label_stepper(&mut st, tbls, &mut g_sh, GfxField::RtLocShad);
            plans.push(GroupPlan {
                subheader_hash: H_SUBHDR_BASE + 8,
                order: 450,
                items: g_sh,
            });

            let mut g_rtw = Vec::with_capacity(9);
            for f in [
                GfxField::BvhQuality,
                GfxField::ReflectionQuality,
                GfxField::MirrorQuality,
                GfxField::WaterLighting,
                GfxField::WaterReflResX,
                GfxField::WaterReflResY,
                GfxField::WaterSimQuality,
                GfxField::WaterWaveSimLocked,
                GfxField::WaterTessellation,
            ] {
                push_label_stepper(&mut st, tbls, &mut g_rtw, f);
            }
            plans.push(GroupPlan {
                subheader_hash: H_SUBHDR_BASE + 9,
                order: 440,
                items: g_rtw,
            });

            let mut g_vol = Vec::with_capacity(5);
            push_label_stepper(&mut st, tbls, &mut g_vol, GfxField::VolLighting);
            push_label_stepper(&mut st, tbls, &mut g_vol, GfxField::VolRaymarch);
            push_toggle(&mut st, tbls, &mut g_vol, GfxField::VolUnclamped);
            push_label_stepper(&mut st, tbls, &mut g_vol, GfxField::ParticleQuality);
            push_label_stepper(&mut st, tbls, &mut g_vol, GfxField::ParticleLighting);
            plans.push(GroupPlan {
                subheader_hash: H_SUBHDR_BASE + 10,
                order: 430,
                items: g_vol,
            });

            let mut g_tex = Vec::with_capacity(8);
            push_label_stepper(&mut st, tbls, &mut g_tex, GfxField::TexStreamingQuality);
            push_label_stepper(&mut st, tbls, &mut g_tex, GfxField::AnisotropicFiltering);
            push_label_stepper(&mut st, tbls, &mut g_tex, GfxField::PedPropMaxTex);
            push_label_stepper(&mut st, tbls, &mut g_tex, GfxField::VehicleMaxTex);
            push_int_stepper(&mut st, tbls, &mut g_tex, GfxField::VehicleHdCount);
            push_label_stepper(&mut st, tbls, &mut g_tex, GfxField::WeaponMaxTex);
            push_label_stepper(&mut st, tbls, &mut g_tex, GfxField::ManualMipBias);
            push_float_slider(&mut st, tbls, &mut g_tex, GfxField::TexLodScaleGlobal);
            plans.push(GroupPlan {
                subheader_hash: H_SUBHDR_BASE + 11,
                order: 420,
                items: g_tex,
            });

            let mut g_geo = Vec::with_capacity(16);
            push_float_slider(&mut st, tbls, &mut g_geo, GfxField::LodScale);
            push_float_slider(&mut st, tbls, &mut g_geo, GfxField::VehicleLodBias);
            push_label_stepper(&mut st, tbls, &mut g_geo, GfxField::Tessellation);
            push_label_stepper(&mut st, tbls, &mut g_geo, GfxField::TerrainQuality);
            push_label_stepper(&mut st, tbls, &mut g_geo, GfxField::DeepsurfaceQuality);
            push_label_stepper(&mut st, tbls, &mut g_geo, GfxField::TreeQuality);
            push_toggle(&mut st, tbls, &mut g_geo, GfxField::TreeTessellation);
            push_label_stepper(&mut st, tbls, &mut g_geo, GfxField::ImposterQuality);
            push_label_stepper(&mut st, tbls, &mut g_geo, GfxField::AlphaTransmission);
            push_label_stepper(&mut st, tbls, &mut g_geo, GfxField::DecorResShift);
            push_label_stepper(&mut st, tbls, &mut g_geo, GfxField::DecalQuality);
            push_toggle(&mut st, tbls, &mut g_geo, GfxField::DamageModels);
            push_label_stepper(&mut st, tbls, &mut g_geo, GfxField::HairQuality);
            push_label_stepper(&mut st, tbls, &mut g_geo, GfxField::HairGpuMemBudget);
            push_label_stepper(&mut st, tbls, &mut g_geo, GfxField::HairSimQuality);
            push_label_stepper(&mut st, tbls, &mut g_geo, GfxField::FurDisplayQuality);
            plans.push(GroupPlan {
                subheader_hash: H_SUBHDR_BASE + 12,
                order: 410,
                items: g_geo,
            });

            let mut g_post = Vec::with_capacity(6);
            push_label_stepper(&mut st, tbls, &mut g_post, GfxField::SssQuality);
            push_label_stepper(&mut st, tbls, &mut g_post, GfxField::DofQuality);
            push_toggle(&mut st, tbls, &mut g_post, GfxField::MotionBlur);
            push_float_slider(&mut st, tbls, &mut g_post, GfxField::MotionBlurScale);
            push_float_slider(&mut st, tbls, &mut g_post, GfxField::MotionBlurLimit);
            push_label_stepper(&mut st, tbls, &mut g_post, GfxField::LensFlaresDivExp);
            plans.push(GroupPlan {
                subheader_hash: H_SUBHDR_BASE + 13,
                order: 400,
                items: g_post,
            });

            let mut g_exp = Vec::with_capacity(if st.show_expert_tex { 15 } else { 1 });
            push_toggle(&mut st, tbls, &mut g_exp, GfxField::ShowExpertTexToggle);
            if st.show_expert_tex {
                for f in [
                    GfxField::ExpMatHigh,
                    GfxField::ExpMatMed,
                    GfxField::ExpMatLow,
                    GfxField::ExpBuildings,
                    GfxField::ExpObjects,
                    GfxField::ExpHd,
                    GfxField::ExpOrphanHd,
                    GfxField::ExpLod,
                    GfxField::ExpSlod1,
                    GfxField::ExpSlod2,
                    GfxField::ExpSlod3,
                    GfxField::ExpSlod4,
                    GfxField::ExpSmallCull,
                ] {
                    push_float_slider(&mut st, tbls, &mut g_exp, f);
                }
                push_int_stepper(&mut st, tbls, &mut g_exp, GfxField::ExpMaxUpgrades);
            }
            plans.push(GroupPlan {
                subheader_hash: H_SUBHDR_BASE + 14,
                order: 390,
                items: g_exp,
            });

            let mut g_act = Vec::with_capacity(2);
            push_action_radio(&mut st, tbls, &mut g_act, GfxField::ActionApply, 0);
            push_action_radio(&mut st, tbls, &mut g_act, GfxField::ActionResetPage, 1);
            plans.push(GroupPlan {
                subheader_hash: H_SUBHDR_BASE + 15,
                order: 10,
                items: g_act,
            });
        }
        (plans, st.show_expert_tex)
    }; // <--- LOCK RELEASED before ANY RAGE fwui calls!

    // 3. Populate & finalize all groups (including preserved native DisplaySetting calibration!)
    for plan in &plans {
        let grp = unsafe { create_group(base, item_source, plan.subheader_hash, plan.order) };
        for &ptr in &plan.items {
            unsafe { append_item_to_group(base, grp, ptr) };
        }
        let _ = unsafe { finalize_group(base, grp) };
    }
    let (total_rows, setting_count) = unsafe { sort_and_count_groups(base, item_source) };
    unsafe { finalize_item_source_counts(base, item_source, total_rows, setting_count) };
    pc_log!(
        "[GFX_SET] populate cat={cat:#x} subpage={} expert_expanded={} groups={} rows={total_rows} settings={setting_count}",
        if subpage == 0 { "Display" } else { "Graphics" },
        u8::from(expanded),
        plans.len()
    );
}

pub unsafe fn on_radio_pressed(base: usize, dp: *mut u8, group_type: u32, item_id: u32) -> bool {
    if group_type == RADIO_GRP_GFX_SUBPAGE {
        let new_sp = if item_id == 1 { 1u8 } else { 0u8 };
        let changed = {
            let mut st = gfx_state().lock();
            st.current_dp = dp as usize;
            let prev = st.selected_subpage;
            st.selected_subpage = new_sp;
            GFX_SUBPAGE_FAST.store(new_sp, Ordering::Release);
            st.status_note.clear();
            prev != new_sp
        };
        pc_log!(
            "[GFX_SET] subpage_select -> {} (changed={})",
            if new_sp == 0 { "Display" } else { "Graphics" },
            u8::from(changed)
        );
        if changed {
            unsafe {
                crate::pc_settings_ui::gta6_pc_settings_dp_populate_cat(dp);
                call_dp_on_focused(base, dp);
            }
        }
        return true;
    }
    if group_type == RADIO_GRP_GFX_ACTION {
        let mut need_repop = false;
        {
            let mut st = gfx_state().lock();
            st.current_dp = dp as usize;
            match item_id {
                0 => {
                    need_repop = commit_and_apply_staged(&mut st, "explicit_apply_row");
                }
                1 => {
                    st.reset_current_subpage();
                    st.refresh_rt_status_from_native();
                }
                2 => {
                    if let Some(api) = native_api() {
                        let _ = unsafe { (api.rollback_cmd)(1) };
                    }
                    st.refresh_rt_status_from_native();
                    st.status_note = "已确认保留当前分辨率与显示设置。".into();
                    st.text_phase ^= 1;
                    need_repop = true;
                }
                3 => {
                    if let Some(api) = native_api() {
                        let _ = unsafe { (api.rollback_cmd)(2) };
                    }
                    st.sync_from_native(true);
                    st.status_note = "已立即恢复修改前的分辨率与窗口模式。".into();
                    st.text_phase ^= 1;
                    need_repop = true;
                }
                _ => {}
            }
        }
        if need_repop {
            GFX_PENDING_REPOPULATE.store(true, Ordering::Release);
        } else {
            unsafe { refresh_all_items_in_place(base) };
        }
        return true;
    }
    false
}

pub unsafe fn try_restore_single(base: usize, dp: *mut u8) -> bool {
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
    if found == 0 || out_item.is_null() {
        return false;
    }
    let ptr_u = out_item as usize;
    let handled = {
        let mut st = gfx_state().lock();
        if let Some(t) = st.tracked_items.iter().find(|t| t.ptr == ptr_u).copied() {
            if st.reset_single_field(t.field) {
                st.status_note = format!("已将“{}”恢复为 Series X 默认值。", t.field.zh_name());
                st.text_phase ^= 1;
                st.refresh_rt_status_from_native();
                pc_log!("[GFX_SET] restore_single {:?}", t.field);
            }
            true
        } else {
            false
        }
    };
    if handled {
        unsafe { refresh_all_items_in_place(base) };
    }
    handled
}

pub unsafe fn on_restore_all(base: usize, dp: *mut u8) {
    {
        let mut st = gfx_state().lock();
        st.current_dp = dp as usize;
        st.reset_current_subpage();
        st.refresh_rt_status_from_native();
    }
    pc_log!("[GFX_SET] restore_all_defaults");
    unsafe { refresh_all_items_in_place(base) };
}

/// Periodic UI-thread poll (~2 Hz while Display/Graphics page is open) to keep live 15s rollback
/// countdown, auto-revert sync, F10 OSD sync, and live DXGI VRAM usage fresh.
pub unsafe fn poll_periodic_refresh(base: usize) {
    if !GFX_UI_OPEN_FAST.load(Ordering::Acquire) {
        return;
    }
    let now = query_qpc();
    let immediate_repop = GFX_PENDING_REPOPULATE.swap(false, Ordering::AcqRel);
    let immediate_refr = GFX_PENDING_REFRESH.swap(false, Ordering::AcqRel);
    let (want_repop, want_refresh, dp) = {
        let mut st = gfx_state().lock();
        if !st.session_open || !st.on_our_page || st.current_dp == 0 {
            return;
        }
        if immediate_repop {
            st.last_poll_qpc = now;
            st.refresh_rt_status_from_native();
            (true, false, st.current_dp)
        } else {
            let elapsed_ms = if st.last_poll_qpc > 0 {
                ((now - st.last_poll_qpc) as f64) * 1000.0 / qpc_freq_hz()
            } else {
                1000.0
            };
            if !immediate_refr && elapsed_ms < 450.0 {
                return;
            }
            st.last_poll_qpc = now;
            let prev_rb = st.rt_status.rollback_active;
            let prev_rem = st.rt_status.rollback_remaining_sec;
            let prev_osd = st.rt_status.osd_visible_live;
            st.refresh_rt_status_from_native();

            let mut repop = false;
            let mut refr = immediate_refr;

            if st.rt_status.rollback_reverted_seq != st.last_rollback_seq {
                st.last_rollback_seq = st.rt_status.rollback_reverted_seq;
                st.sync_from_native(true);
                st.status_note = "15 秒未确认，已自动回退至原分辨率与窗口模式。".into();
                st.text_phase ^= 1;
                repop = true;
            } else if prev_rb != st.rt_status.rollback_active {
                st.text_phase ^= 1;
                repop = true;
            } else if st.rt_status.rollback_active != 0 && prev_rem != st.rt_status.rollback_remaining_sec {
                st.text_phase ^= 1;
                refr = true;
            }
            if prev_osd != st.rt_status.osd_visible_live {
                if st.staged.osd_enabled == st.snapshot.osd_enabled {
                    st.staged.osd_enabled = st.rt_status.osd_visible_live;
                    st.snapshot.osd_enabled = st.rt_status.osd_visible_live;
                    st.text_phase ^= 1;
                    refr = true;
                }
            }
            (repop, refr, st.current_dp)
        }
    };

    if want_repop && dp != 0 {
        unsafe { crate::pc_settings_ui::gta6_pc_settings_dp_populate_cat(dp as *mut u8) };
    } else if want_refresh {
        unsafe { refresh_all_items_in_place(base) };
    }
}

// ============================================================================
// Unit Tests (offset_of!, 66+14 control coverage, preset->custom, safety locks, 0 「」)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    #[test]
    fn test_native_stepper_and_control_offsets_match_rage_reflection() {
        // NativeLabelStepperItem (cls_Special, 0x0687ddf8, 0xcfc54ad4, 0x80 bytes)
        assert_eq!(offset_of!(NativeLabelStepperItem, dispatch_tbl), 0x00);
        assert_eq!(offset_of!(NativeLabelStepperItem, info_panel_tbl), 0x08);
        assert_eq!(offset_of!(NativeLabelStepperItem, data_obj_tbl), 0x10);
        assert_eq!(offset_of!(NativeLabelStepperItem, name_hash), 0x1c);
        assert_eq!(offset_of!(NativeLabelStepperItem, desc_hash), 0x20);
        assert_eq!(offset_of!(NativeLabelStepperItem, template_hash), 0x34);
        assert_eq!(offset_of!(NativeLabelStepperItem, vis_state), 0x38);
        assert_eq!(offset_of!(NativeLabelStepperItem, enabled), 0x39);
        assert_eq!(offset_of!(NativeLabelStepperItem, can_restore_default), 0x3a);
        assert_eq!(offset_of!(NativeLabelStepperItem, converter), 0x58);
        assert_eq!(offset_of!(NativeLabelStepperItem, obs_tbl), 0x60);
        assert_eq!(offset_of!(NativeLabelStepperItem, label_hash), 0x68);
        assert_eq!(offset_of!(NativeLabelStepperItem, value), 0x6c);
        assert_eq!(offset_of!(NativeLabelStepperItem, minimum), 0x70);
        assert_eq!(offset_of!(NativeLabelStepperItem, maximum), 0x74);
        assert_eq!(offset_of!(NativeLabelStepperItem, step), 0x78);
        assert_eq!(offset_of!(NativeLabelStepperItem, magic), 0x80);

        // NativeIntStepperItem (cls_Int, 0x0687e480, 0xe87016bd, 0x80 bytes)
        assert_eq!(offset_of!(NativeIntStepperItem, converter), 0x58);
        assert_eq!(offset_of!(NativeIntStepperItem, obs_tbl), 0x60);
        assert_eq!(offset_of!(NativeIntStepperItem, value), 0x68);
        assert_eq!(offset_of!(NativeIntStepperItem, minimum), 0x6c);
        assert_eq!(offset_of!(NativeIntStepperItem, maximum), 0x70);
        assert_eq!(offset_of!(NativeIntStepperItem, step), 0x74);
        assert_eq!(offset_of!(NativeIntStepperItem, index), 0x78);
        assert_eq!(offset_of!(NativeIntStepperItem, range_size), 0x7c);
        assert_eq!(offset_of!(NativeIntStepperItem, magic), 0x80);
    }

    #[test]
    fn test_preset_quick_fill_flips_to_custom_and_enforces_safety_gates() {
        let mut st = GfxSettingsUiState::new();
        st.session_open = true;
        st.rt_status.fsr_available = 1;
        assert!(!st.has_unapplied());

        // Apply Ultra* preset: GI must stay clamped to 2, water wave locked to 2
        assert!(st.set_stepper_index(GfxField::QuickPreset, 4));
        assert_eq!(st.staged.preset_id, 4);
        assert_eq!(st.staged.global_illumination_quality, 2);
        assert_eq!(st.staged.water_surface_wave_sim_quality, 2);
        assert!(st.has_unapplied());

        // Attempting GI=3 via stepper clamps to 2 (max=2)
        let (_cur, gi_max) = st.stepper_spec(GfxField::GlobalIllumination);
        assert_eq!(gi_max, 2);
        st.set_stepper_index(GfxField::GlobalIllumination, 99);
        assert_eq!(st.staged.global_illumination_quality, 2);

        // WaterWaveSimLocked is read-only (enabled=false, max=0, value locked=2)
        assert!(!st.is_field_enabled(GfxField::WaterWaveSimLocked));
        assert_eq!(st.stepper_spec(GfxField::WaterWaveSimLocked), (0, 0));
        st.set_stepper_index(GfxField::WaterWaveSimLocked, 0);
        assert_eq!(st.staged.water_surface_wave_sim_quality, 2);

        // Editing ANY single graphics control flips QuickPreset back to Custom (0)
        assert!(st.set_stepper_index(GfxField::CsmQuality, 1));
        assert_eq!(st.staged.csm_quality, 1);
        assert_eq!(st.staged.preset_id, 0);

        // Render scale slider strictly capped at 100% (no >100% SSAA)
        st.set_float_val(GfxField::RenderScalePct, 150.0);
        assert_eq!(st.staged.render_scale_pct, 100);

        // Single-item reset restores CSM without touching other fields
        assert!(st.reset_single_field(GfxField::CsmQuality));
        assert_eq!(st.staged.csm_quality, st.defaults.csm_quality);

        // Full subpage reset restores Series X defaults cleanly
        st.selected_subpage = 1;
        st.reset_current_subpage();
        assert_eq!(st.staged.preset_id, 3);
        assert_eq!(st.staged.global_illumination_quality, st.defaults.global_illumination_quality);
        assert_eq!(st.staged.bvh_quality, st.defaults.bvh_quality);
    }

    #[test]
    fn test_zero_missing_cjk_brackets_across_all_labels_options_and_descriptions() {
        let mut st = GfxSettingsUiState::new();
        st.session_open = true;
        st.rt_status.fsr_available = 1;
        st.rt_status.vram_used_mb = 9800;
        st.rt_status.vram_budget_mb = 16000;
        st.rt_status.rollback_active = 1;
        st.rt_status.rollback_remaining_sec = 12;
        st.rt_status.restart_required = 1;

        for (i, &hdr) in SUBHDR_NAMES.iter().enumerate() {
            assert!(!hdr.contains('「') && !hdr.contains('」'), "hdr[{i}] has forbidden brackets: {hdr}");
            assert!(st.format_text_for_hash(H_SUBHDR_BASE + i as u32).is_some());
        }
        for &f in ALL_FIELDS {
            let name = st.format_text_for_hash(H_NAME_BASE + f as u32).unwrap();
            assert!(!name.contains('「') && !name.contains('」'), "name {:?}: {name}", f);
            let desc = st.format_text_for_hash(st.desc_hash(f)).unwrap();
            assert!(!desc.contains('「') && !desc.contains('」'), "desc {:?}: {desc}", f);
            let lbl = st.format_stepper_value(f);
            assert!(!lbl.contains('「') && !lbl.contains('」'), "lbl {:?}: {lbl}", f);
        }
        // Verify exact count of independent Graphics controls (66 active + 1 locked + 14 expert = 81)
        let active_gfx_main = ALL_FIELDS
            .iter()
            .filter(|&&f| {
                let id = f as u32;
                (21..=87).contains(&id) && f != GfxField::WaterWaveSimLocked
            })
            .count();
        let expert_cnt = ALL_FIELDS
            .iter()
            .filter(|&&f| (89..=102).contains(&(f as u32)))
            .count();
        assert_eq!(active_gfx_main, 66);
        assert_eq!(expert_cnt, 14);
    }

    #[test]
    fn test_displays_text_parser_and_vram_bar_warning() {
        let parsed = parse_displays_text(
            "0|显示器 1 (2560x1440) DISPLAY1|1280x720,1920x1080,2560x1440\n1|显示器 2 (1920x1080) DISPLAY2|1920x1080\n",
        );
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].modes.len(), 3);
        assert_eq!(parsed[1].modes, vec![(1920, 1080)]);

        let mut st = GfxSettingsUiState::new();
        st.rt_status.vram_used_mb = 15500;
        st.rt_status.vram_budget_mb = 16000;
        st.rt_status.vram_est_delta_mb = 200;
        let bar = st.format_vram_bar();
        assert!(bar.contains("警告"), "expected >95% VRAM warning, got: {bar}");
    }

    #[test]
    fn test_phase4_frame_gen_default_off_honest_unavailable_and_preset_isolation() {
        let mut st = GfxSettingsUiState::new();
        st.session_open = true;
        // Default OFF
        assert_eq!(st.staged.frame_gen_mode, 0);
        // Unavailable -> greyed out, honest Chinese reason, zero 「」, cannot enable
        for reason in 1u8..=4u8 {
            st.rt_status.fg_available = 0;
            st.rt_status.fg_unavail_reason = reason;
            assert!(!st.is_field_enabled(GfxField::FrameGenMode));
            assert_eq!(st.stepper_spec(GfxField::FrameGenMode), (0, 0));
            let val_lbl = st.format_stepper_value(GfxField::FrameGenMode);
            assert!(val_lbl.contains("不可用"), "reason={reason} lbl={val_lbl}");
            assert!(!val_lbl.contains('「') && !val_lbl.contains('」'));
            let desc = st.format_text_for_hash(st.desc_hash(GfxField::FrameGenMode)).unwrap();
            assert!(desc.contains("不可用原因："), "reason={reason} desc={desc}");
            assert!(!desc.contains('「') && !desc.contains('」'));
            st.set_stepper_index(GfxField::FrameGenMode, 1);
            assert_eq!(st.staged.frame_gen_mode, 0);
        }
        // QuickPreset MUST NEVER silently turn FG on
        st.rt_status.fg_available = 1;
        st.rt_status.fg_unavail_reason = 0;
        assert!(st.is_field_enabled(GfxField::FrameGenMode));
        assert_eq!(st.format_stepper_value(GfxField::FrameGenMode), "关");
        for pid in 1u32..=4u32 {
            st.set_stepper_index(GfxField::QuickPreset, pid);
            assert_eq!(st.staged.frame_gen_mode, 0, "preset {pid} must not enable FG");
        }
        // Explicit toggle ON -> "AMD FSR 帧生成", and graphics reset restores default OFF
        assert!(st.set_stepper_index(GfxField::FrameGenMode, 1));
        assert_eq!(st.staged.frame_gen_mode, 1);
        assert_eq!(st.format_stepper_value(GfxField::FrameGenMode), "AMD FSR 帧生成");
        st.selected_subpage = 1;
        st.reset_current_subpage();
        assert_eq!(st.staged.frame_gen_mode, 0);
    }
}
