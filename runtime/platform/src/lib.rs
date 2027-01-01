//! `gta6_platform.dll`: Pure Windows API Platform Services for GTA VI (WASAPI/XAudio2 audio,
//! XInput/Win32 input, NVMe+zlib DirectStorage, WMF H.264 Bink2, local XGameRuntime saves/profile,
//! Win32 VirtualAlloc RAM, offline HTTP). Zero D3D12/DXGI/graphics code (`gta6_native.dll` owns
//! 100% of graphics).

mod bench_director;
mod diag_f9_replay;
mod diag_f9_repro;
mod diag_input_rec;
mod diag_teleport;
mod diag_test_harness;
mod pc_addon_packs;
mod pc_audio;
mod pc_bink;
mod pc_bink_audio;
mod pc_i18n;
mod pc_input;
mod pc_kbm;
mod pc_kbm_config;
mod pc_kbm_icons;
mod pc_keybind_hud;
mod pc_gfx_settings_ui;
mod pc_mod_ttpf;
mod pc_mods;
mod pc_phone_probe;
mod pc_settings_ui;
#[path = "../../../tools/rpf9_cooker/src/pc_input_icons_def.rs"]
#[allow(dead_code)]
pub(crate) mod pc_input_icons_def;
#[path = "../../../tools/rpf9_cooker/src/pc_ovl_format.rs"]
#[allow(dead_code)]
pub(crate) mod pc_ovl_format;
mod pc_platform;
mod pc_ro_reuse;
#[path = "../../../tools/rpf9_cooker/src/sha256.rs"]
#[allow(dead_code)]
pub(crate) mod pc_sha256;
mod pc_storage;
mod pc_xma2;
#[path = "../../../tools/rpf9_cooker/src/pc_v2_layout.rs"]
#[allow(dead_code)]
pub(crate) mod pc_v2_layout;
mod pc_xgameruntime;
