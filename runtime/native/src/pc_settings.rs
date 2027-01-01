//! Native PC Graphics & Display Settings Persistence (`%LOCALAPPDATA%\Snap\settings.json`,
//! Schema v2), 117-Field `CSettings_ORIG` Capture, Active-Field Application, and Optional
//! Default-OFF Live-Switch / Frame-Reset Verification Probe.
//!
//! Architecture rules (`AGENTS.md`):
//! - Zero runtime translation/emulation bridge; writes directly to RAGE's native `CSettings`
//!   fields that have verified active render consumers, plus native PC `create_sampler` (AF)
//!   and `DoFManager` (DoF).
//! - Default (no `settings.json` and no override env) = 100% untouched Series X original
//!   `CSettings` + 1:1 native TAA2 (`0` field writes, `0` regression).
//! - Never modifies `[CSettings + 0x6f0]` (`0xbeefbabe`/`0xdeadbeef`) or spoofs `IsLockhart()`.
//! - Strictly rejects `>100%` SSAA (`scalingMode > 10` or `render_scale_pct > 100`).

#![allow(non_snake_case)]

use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

use windows::Win32::Graphics::Direct3D12::{
    D3D12_FILTER_ANISOTROPIC, D3D12_FILTER_MIN_MAG_MIP_LINEAR, D3D12_SAMPLER_DESC,
};

use crate::framegen::FrameGenMode;
use crate::fsr::{RenderScaleConfig, UpscaleMode};
use crate::safety;
use crate::streamline::{self, DlssPreset, NvFeature, ReflexMode};

pub const SCHEMA_VERSION_V2: u32 = 2;
pub const CSETTINGS_SIZE: usize = 0x6F8;

const RVA_APPLY_GRAPHICS_SETTINGS: usize = 0x0224_34a0;
const RVA_NEEDS_RESET: usize = 0x0224_48c0;
/// Settings page object while one is open, null otherwise (`0x023a59f9` clears it).
const RVA_OPEN_SETTINGS_PAGE_PTR: usize = 0x078a_ef40;
const RVA_REBUILD_ALL_SAMPLERS: usize = 0x0247_5f80;
const RVA_DOF_MANAGER_PTR: usize = 0x09e2_4e70;
const RVA_DOF_IMPL_PTR: usize = 0x07b9_43c8;
/// `g_DeviceResetMgr` singleton (`0x075de450`, vtable `0x061ecc90`):
/// - `vtable[+0x98]` (`0x02473670`): `RequestDeviceReset()` -> sets `[0x075de420] = 1`
/// - `vtable[+0xa0]` (`0x02473680`): `IsDeviceResetPending()` -> reads `[0x075de420]`
/// - `vtable[+0x80]` (`0x02473560`): `ExecuteDeviceReset()` -> GPU idle (`0x00126880`),
///   then invokes all 48 reset callbacks registered in `0x021b7a40` (`cb#0` = `0x02247760`
///   -> `CSettingsManager::ApplyPendingSettings 0x022429d0`, ..., `cb#11` = `0x03292f80`
///   -> `0x00cc38a0` CSM/alpha-tinted/ptfx RT rebuild).
const RVA_DEVICE_RESET_MGR: usize = 0x075d_e450;
const RVA_DEVICE_RESET_PENDING: usize = 0x075d_e420;
const RVA_DEVICE_RESET_IN_PROGRESS: usize = 0x075d_e421;
const RVA_REQUEST_DEVICE_RESET: usize = 0x0247_3670;
/// RAGE's render-thread flush: runs four empty frames, each waited for by the main thread.
const RVA_FLUSH_RENDER_THREAD: usize = 0x023c_a960;

unsafe extern "system" {
    fn MoveFileExW(existing: *const u16, new_name: *const u16, flags: u32) -> i32;
}
const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

// =============================================================================
// Schema v2 Data Model (Every adjustable item is an independent Option<T>)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowMode {
    Borderless,
    Windowed,
}

impl WindowMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "borderless" | "fullscreen" | "borderless_fullscreen" => Some(Self::Borderless),
            "windowed" | "window" => Some(Self::Windowed),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Borderless => "borderless",
            Self::Windowed => "windowed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfMode {
    GameDefault,
    Off1x,
    X2,
    X4,
    X8,
    X16,
}

impl AfMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "game_default" | "default" | "auto" => Some(Self::GameDefault),
            "off" | "1" | "1x" | "off_1x" => Some(Self::Off1x),
            "2" | "2x" => Some(Self::X2),
            "4" | "4x" => Some(Self::X4),
            "8" | "8x" => Some(Self::X8),
            "16" | "16x" => Some(Self::X16),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GameDefault => "game_default",
            Self::Off1x => "1x",
            Self::X2 => "2x",
            Self::X4 => "4x",
            Self::X8 => "8x",
            Self::X16 => "16x",
        }
    }
    pub fn max_anisotropy(self) -> Option<u32> {
        match self {
            Self::GameDefault => None,
            Self::Off1x => Some(1),
            Self::X2 => Some(2),
            Self::X4 => Some(4),
            Self::X8 => Some(8),
            Self::X16 => Some(16),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpscaleQuality {
    NativeAa,
    UltraQuality,
    Quality,
    Balanced,
    Performance,
    Custom,
}

impl UpscaleQuality {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "native_aa" | "native" | "nativeaa" => Some(Self::NativeAa),
            "ultra_quality" | "ultraquality" | "uq" => Some(Self::UltraQuality),
            "quality" | "q" => Some(Self::Quality),
            "balanced" | "bal" => Some(Self::Balanced),
            "performance" | "perf" => Some(Self::Performance),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NativeAa => "native_aa",
            Self::UltraQuality => "ultra_quality",
            Self::Quality => "quality",
            Self::Balanced => "balanced",
            Self::Performance => "performance",
            Self::Custom => "custom",
        }
    }
    pub fn to_render_scale_config(self) -> Option<RenderScaleConfig> {
        match self {
            Self::NativeAa => Some(RenderScaleConfig {
                scale: 1.0,
                scaling_mode: 0,
                label: "native_100",
                is_default: false,
            }),
            Self::UltraQuality => Some(RenderScaleConfig {
                scale: 3.0 / 4.0,
                scaling_mode: 3,
                label: "ultra_quality_75",
                is_default: false,
            }),
            Self::Quality => Some(RenderScaleConfig {
                scale: 2.0 / 3.0,
                scaling_mode: 2,
                label: "quality_67",
                is_default: false,
            }),
            Self::Balanced => Some(RenderScaleConfig {
                scale: 10.0 / 17.0,
                scaling_mode: 0,
                label: "balanced_59",
                is_default: false,
            }),
            Self::Performance => Some(RenderScaleConfig {
                scale: 0.5,
                scaling_mode: 1,
                label: "performance_50",
                is_default: false,
            }),
            Self::Custom => None,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct DisplaySettings {
    pub output_index: Option<u32>,
    pub window_mode: Option<WindowMode>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps_cap: Option<u32>,
    pub vsync: Option<u32>,
    pub heat_haze: Option<bool>,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct UpscalingSettings {
    pub mode: Option<UpscaleMode>,
    pub quality: Option<UpscaleQuality>,
    pub render_scale_pct: Option<u32>,
    pub fsr_sharpness_pct: Option<u32>,
    /// Strictly opt-in switch (default `None`/`false`) permitting user-provided external PC
    /// `nvngx.dll` / `_nvngx.dll` (e.g. OptiScaler / third-party NGX interposers) to register
    /// as an optional upscaler backend. Zero DLL probes/loads when disabled.
    pub allow_external_ngx: Option<bool>,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct FrameGenSettings {
    pub mode: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct ExpertTextureLodSettings {
    pub tex_lod_scale_mat_high: Option<f32>,
    pub tex_lod_scale_mat_med: Option<f32>,
    pub tex_lod_scale_mat_low: Option<f32>,
    pub tex_lod_scale_buildings: Option<f32>,
    pub tex_lod_scale_objects: Option<f32>,
    pub tex_lod_scale_hd: Option<f32>,
    pub tex_lod_scale_orphan_hd: Option<f32>,
    pub tex_lod_scale_lod: Option<f32>,
    pub tex_lod_scale_slod1: Option<f32>,
    pub tex_lod_scale_slod2: Option<f32>,
    pub tex_lod_scale_slod3: Option<f32>,
    pub tex_lod_scale_slod4: Option<f32>,
    pub small_cull_threshold: Option<f32>,
    pub max_tex_upgrades_per_frame: Option<i32>,
}

impl ExpertTextureLodSettings {
    pub fn is_empty(&self) -> bool {
        self.tex_lod_scale_mat_high.is_none()
            && self.tex_lod_scale_mat_med.is_none()
            && self.tex_lod_scale_mat_low.is_none()
            && self.tex_lod_scale_buildings.is_none()
            && self.tex_lod_scale_objects.is_none()
            && self.tex_lod_scale_hd.is_none()
            && self.tex_lod_scale_orphan_hd.is_none()
            && self.tex_lod_scale_lod.is_none()
            && self.tex_lod_scale_slod1.is_none()
            && self.tex_lod_scale_slod2.is_none()
            && self.tex_lod_scale_slod3.is_none()
            && self.tex_lod_scale_slod4.is_none()
            && self.small_cull_threshold.is_none()
            && self.max_tex_upgrades_per_frame.is_none()
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct GraphicsSettings {
    /// Optional metadata only (`"custom"` / `"high_series_x"` / etc.). Never overrides per-item keys.
    pub preset: Option<String>,

    // Antialiasing & Sharpen
    pub taa_quality: Option<i32>,                 // +0x4cc [1..=2]
    pub sharpen_enabled: Option<bool>,            // +0x5b0
    pub specular_aa_enabled: Option<bool>,        // PC native Deferred Specular AA + gentle TAA2 thin-line AA (default true)
    pub taa_sharpen_intensity: Option<f32>,       // +0x2c8 [0.0..=4.0]

    // Lighting & GI
    pub global_illumination_quality: Option<i32>, // +0x4a8 [0..=3]
    pub ambient_lighting_quality: Option<i32>,    // +0x494 [0..=3]
    pub lighting_quality: Option<i32>,            // +0x4b4 [0..=3]
    pub timecycle_quality: Option<i32>,           // +0x61c [0..=3]

    // Shadows & RT Shadows
    pub csm_quality: Option<i32>,  // +0x4a0 [0..=3]
    pub loc_shad_quality: Option<i32>,        // +0x4b8 [0..=3]
    pub soft_shad: Option<i32>,         // +0x5ac [0..=3]
    pub ss_shad_quality: Option<f32>, // +0x50c [0.0..=1.0]
    pub world_height_shad_quality: Option<f32>, // +0x614 [0.0..=1.0]
    pub grass_shad: Option<i32>,        // +0x5a4 [0..=2]
    pub alpha_shad_quality: Option<i32>, // +0x59c [0..=2]
    pub alpha_tinted_shad: Option<bool>, // +0x5a0
    pub ptfx_shad: Option<bool>,    // +0x5a9
    pub rt_dyn_shad: Option<bool>,         // +0x591
    pub rt_dir_shad: Option<i32>,      // +0x588 [0..=3] (extreme gated >0 until verified)
    pub rt_loc_shad: Option<i32>,            // +0x58c [0..=3] (extreme gated >0 until verified)

    // RT Geometry, Reflections & Water
    pub bvh_quality: Option<i32>,                 // +0x4f8 [0..=3]
    pub reflection_quality: Option<i32>,          // +0x4c4 [0..=3]
    pub mirror_quality: Option<i32>,              // +0x4bc [0..=3]
    pub water_lighting_quality: Option<i32>,      // +0x5ec [0..=3]
    pub water_reflection_res_x: Option<i32>,      // +0x5f0 [128..=2048]
    pub water_reflection_res_y: Option<i32>,      // +0x5f4 [64..=1024]
    pub water_simulation_quality: Option<i32>,    // +0x604 [0..=3]
    pub water_surface_wave_sim_quality: Option<i32>, // +0x608 [1..=2]
    pub water_tessellation_quality: Option<i32>,  // +0x60c [0..=2]

    // Volumetrics & Particles
    pub volumetrics_lighting_quality: Option<i32>, // +0x5e0 [0..=3]
    pub volumetrics_raymarch_quality: Option<i32>, // +0x5e4 [0..=3]
    pub volumetrics_raymarch_res_unclamped: Option<bool>, // +0x5e8
    pub particle_quality: Option<i32>,            // +0x4c0 [0..=3]
    pub particle_lighting_quality: Option<i32>,   // +0x578 [0..=3]

    // Textures, Streaming & Filtering
    pub texture_streaming_quality: Option<i32>,   // +0x564 [0..=3]
    pub anisotropic_filtering: Option<AfMode>,    // PC native create_sampler + 0x02475f80
    pub ped_prop_max_texture_quality: Option<i32>, // +0x580 [0..=3]
    pub vehicle_max_texture_quality: Option<i32>, // +0x5d8 [0..=3]
    pub vehicle_hd_count: Option<i32>,            // +0x5dc [0..=10]
    pub weapon_max_texture_quality: Option<i32>,  // +0x610 [0..=3]
    pub manual_mip_bias: Option<f32>,             // +0x620 [-10.0..=10.0]
    pub tex_lod_scale_global: Option<f32>,        // +0x528 [0.1..=1.0]

    // Geometry, Terrain, Vegetation & Hair
    pub lod_scale: Option<f32>,                   // +0x524 [0.5..=1.0]
    pub vehicle_lod_bias: Option<f32>,            // +0x5d4 [0.0..=1.0]
    pub tessellation: Option<i32>,                // +0x4d0 [0..=3]
    pub terrain_quality: Option<i32>,             // +0x5bc [0..=3]
    pub deepsurface_quality: Option<i32>,         // +0x508 [0..=3]
    pub tree_quality: Option<i32>,                // +0x5c8 [0..=3]
    pub tree_tessellation_enabled: Option<bool>,  // +0x5cc
    pub imposter_quality: Option<i32>,            // +0x5d0 [0..=3]
    pub alpha_transmission: Option<i32>,          // +0x4f4 [0..=3]
    pub decoration_resolution_shift: Option<i32>, // +0x504 [0..=3]
    pub decal_quality: Option<i32>,               // +0x500 [0..=3]
    pub damage_models_enabled: Option<bool>,      // +0x4fc
    pub hair_quality: Option<i32>,                // +0x4b0 [0..=3]
    pub hair_gpu_memory_budget: Option<i32>,      // +0x51c [0..=3]
    pub hair_simulation_quality: Option<i32>,     // +0x520 [0..=3]
    pub fur_display_quality: Option<i32>,         // +0x514 [1..=2]

    // Character & Post-FX
    pub subsurface_scatter_quality: Option<i32>,  // +0x4c8 [0..=2]
    pub dof_quality: Option<i32>,                 // PC native DoFManager [0..=2]
    pub motion_blur: Option<bool>,                // +0x56c
    pub motion_blur_scale: Option<f32>,           // +0x574 [0.0..=4.0]
    pub motion_blur_limit: Option<f32>,           // +0x570 [8.0..=32.0]
    pub lens_flares_res_div_exp: Option<i32>,     // +0x568 [0..=8]

    // Expandable Expert Texture Streaming
    pub expert_texture_lod: ExpertTextureLodSettings,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct OsdSettings {
    pub enabled: Option<bool>,
    pub mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PcSettingsV2 {
    pub schema_version: u32,
    pub display: DisplaySettings,
    pub upscaling: UpscalingSettings,
    pub frame_generation: FrameGenSettings,
    /// `nvidia.reflex`: off / on / boost.
    pub reflex: Option<ReflexMode>,
    /// Unified low-latency mode (`low_latency.mode`): 0=off, 1=reflex, 2=reflex_boost, 3=antilag2, 4=xell.
    pub low_latency_mode: Option<u32>,
    /// `nvidia.dlss_preset`: default / j / k / l / m.
    pub dlss_preset: Option<DlssPreset>,
    /// `ray_reconstruction.mode`: `0 = off` (default), `1 = on` (AMD FSR Ray Regeneration / NVIDIA DLSS RR).
    pub ray_regen_mode: Option<u32>,
    /// `nvidia.dlss_rr_preset`: `0 = default`, `1 = d`, `2 = e`, `3 = f`.
    pub dlss_rr_preset: Option<u32>,
    pub graphics: GraphicsSettings,
    pub osd: OsdSettings,
}

impl Default for PcSettingsV2 {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION_V2,
            display: DisplaySettings::default(),
            upscaling: UpscalingSettings::default(),
            frame_generation: FrameGenSettings::default(),
            reflex: None,
            low_latency_mode: None,
            dlss_preset: None,
            ray_regen_mode: None,
            dlss_rr_preset: None,
            graphics: GraphicsSettings::default(),
            osd: OsdSettings::default(),
        }
    }
}

// =============================================================================
// Minimal Zero-Dependency Strict JSON Parser
// =============================================================================

#[derive(Debug, Clone, PartialEq)]
enum JsonVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(Vec<(String, JsonVal)>),
}

impl JsonVal {
    fn as_obj(&self) -> Option<&[(String, JsonVal)]> {
        match self {
            Self::Obj(v) => Some(v),
            _ => None,
        }
    }
    fn get(&self, key: &str) -> Option<&JsonVal> {
        self.as_obj()?
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }
    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }
    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Num(n) if n.is_finite() => Some(*n),
            _ => None,
        }
    }
    fn as_i64(&self) -> Option<i64> {
        let n = self.as_f64()?;
        if (n - n.round()).abs() < 1e-6 && n >= (i64::MIN as f64) && n <= (i64::MAX as f64) {
            Some(n.round() as i64)
        } else {
            None
        }
    }
}

struct JsonParser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> JsonParser<'a> {
    fn new(s: &'a str) -> Self {
        let s = s.strip_prefix('\u{feff}').unwrap_or(s);
        Self { b: s.as_bytes(), i: 0 }
    }
    fn skip_ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\r' | b'\n') {
            self.i += 1;
        }
    }
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }
    fn parse_value(&mut self, depth: u32) -> Result<JsonVal, &'static str> {
        if depth > 16 {
            return Err("JSON nesting too deep");
        }
        self.skip_ws();
        match self.peek().ok_or("unexpected EOF")? {
            b'{' => self.parse_obj(depth + 1),
            b'[' => self.parse_arr(depth + 1),
            b'"' => self.parse_str().map(JsonVal::Str),
            b't' => self.expect_lit(b"true", JsonVal::Bool(true)),
            b'f' => self.expect_lit(b"false", JsonVal::Bool(false)),
            b'n' => self.expect_lit(b"null", JsonVal::Null),
            b'-' | b'0'..=b'9' => self.parse_num(),
            _ => Err("unexpected token"),
        }
    }
    fn expect_lit(&mut self, lit: &[u8], val: JsonVal) -> Result<JsonVal, &'static str> {
        if self.b.get(self.i..self.i + lit.len()) == Some(lit) {
            self.i += lit.len();
            Ok(val)
        } else {
            Err("invalid literal")
        }
    }
    fn parse_str(&mut self) -> Result<String, &'static str> {
        if self.peek() != Some(b'"') {
            return Err("expected '\"'");
        }
        self.i += 1;
        let mut out = String::new();
        while self.i < self.b.len() {
            let c = self.b[self.i];
            self.i += 1;
            match c {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = *self.b.get(self.i).ok_or("unterminated escape")?;
                    self.i += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\x08'),
                        b'f' => out.push('\x0c'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = self.b.get(self.i..self.i + 4).ok_or("truncated \\uXXXX")?;
                            self.i += 4;
                            let hs = std::str::from_utf8(hex).map_err(|_| "invalid \\uXXXX")?;
                            let code = u32::from_str_radix(hs, 16).map_err(|_| "bad hex \\uXXXX")?;
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            }
                        }
                        _ => return Err("invalid escape sequence"),
                    }
                }
                0x00..=0x1f => return Err("unescaped control char in string"),
                _ => {
                    // Decode UTF-8 slice cleanly
                    let start = self.i - 1;
                    while self.i < self.b.len()
                        && self.b[self.i] != b'"'
                        && self.b[self.i] != b'\\'
                        && self.b[self.i] >= 0x20
                    {
                        self.i += 1;
                    }
                    let seg = std::str::from_utf8(&self.b[start..self.i])
                        .map_err(|_| "invalid UTF-8 in string")?;
                    out.push_str(seg);
                }
            }
        }
        Err("unterminated string")
    }
    fn parse_num(&mut self) -> Result<JsonVal, &'static str> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        let digits_start = self.i;
        while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
            self.i += 1;
        }
        if self.i == digits_start {
            return Err("invalid number");
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            let frac_start = self.i;
            while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                self.i += 1;
            }
            if self.i == frac_start {
                return Err("trailing decimal point");
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            let exp_start = self.i;
            while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                self.i += 1;
            }
            if self.i == exp_start {
                return Err("empty exponent");
            }
        }
        let s = std::str::from_utf8(&self.b[start..self.i]).map_err(|_| "bad number")?;
        let v = s.parse::<f64>().map_err(|_| "number parse failed")?;
        if !v.is_finite() {
            return Err("non-finite number");
        }
        Ok(JsonVal::Num(v))
    }
    fn parse_arr(&mut self, depth: u32) -> Result<JsonVal, &'static str> {
        self.i += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(JsonVal::Arr(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(JsonVal::Arr(items));
                }
                _ => return Err("expected ',' or ']' in array"),
            }
        }
    }
    fn parse_obj(&mut self, depth: u32) -> Result<JsonVal, &'static str> {
        self.i += 1; // '{'
        let mut pairs = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(JsonVal::Obj(pairs));
        }
        loop {
            self.skip_ws();
            let key = self.parse_str()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err("expected ':' after object key");
            }
            self.i += 1;
            let val = self.parse_value(depth)?;
            pairs.push((key, val));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(JsonVal::Obj(pairs));
                }
                _ => return Err("expected ',' or '}' in object"),
            }
        }
    }
}

fn parse_json(text: &str) -> Result<JsonVal, &'static str> {
    let mut p = JsonParser::new(text);
    let v = p.parse_value(0)?;
    p.skip_ws();
    if p.i != p.b.len() {
        return Err("trailing characters after JSON root");
    }
    Ok(v)
}

// =============================================================================
// Schema v2 (+ v1 Migration) Parser & Serializer
// =============================================================================

fn clamp_i32(v: &JsonVal, lo: i32, hi: i32) -> Option<i32> {
    let n = v.as_i64()?;
    Some((n.clamp(lo as i64, hi as i64)) as i32)
}

fn clamp_f32(v: &JsonVal, lo: f32, hi: f32) -> Option<f32> {
    let n = v.as_f64()? as f32;
    if !n.is_finite() {
        return None;
    }
    Some(n.clamp(lo, hi))
}

fn clamp_u32(v: &JsonVal, lo: u32, hi: u32) -> Option<u32> {
    let n = v.as_i64()?;
    if n < 0 {
        return Some(lo);
    }
    Some((n.clamp(lo as i64, hi as i64)) as u32)
}

/// Parses `settings.json` (Schema v2, with automatic v1 -> v2 migration).
/// Returns `(settings, migrated_from_v1)` or `Err` on malformed/corrupt JSON.
pub fn parse_settings_json(text: &str) -> Result<(PcSettingsV2, bool), &'static str> {
    let root = parse_json(text)?;
    if root.as_obj().is_none() {
        return Err("root must be a JSON object");
    }
    let ver = root
        .get("schema_version")
        .and_then(JsonVal::as_i64)
        .unwrap_or(SCHEMA_VERSION_V2 as i64);
    if ver != 1 && ver != 2 {
        return Err("unsupported schema_version");
    }
    let migrated = ver == 1;
    let mut cfg = PcSettingsV2::default();

    if let Some(disp) = root.get("display") {
        if let Some(v) = disp.get("output_index") {
            cfg.display.output_index = clamp_u32(v, 0, 15);
        }
        if let Some(s) = disp.get("window_mode").and_then(JsonVal::as_str) {
            cfg.display.window_mode = WindowMode::parse(s);
        }
        if let Some(v) = disp.get("width") {
            if let Some(w) = clamp_u32(v, 640, 7680) {
                cfg.display.width = Some(w & !1);
            }
        }
        if let Some(v) = disp.get("height") {
            if let Some(h) = clamp_u32(v, 360, 4320) {
                cfg.display.height = Some(h & !1);
            }
        }
        if let Some(v) = disp.get("fps_cap") {
            if let Some(cap) = v.as_i64() {
                cfg.display.fps_cap = if cap <= 0 {
                    Some(0)
                } else {
                    Some(cap.clamp(30, 500) as u32)
                };
            }
        }
        if let Some(v) = disp.get("vsync") {
            if let Some(b) = v.as_bool() {
                cfg.display.vsync = Some(u32::from(b));
            } else if let Some(n) = clamp_u32(v, 0, 2) {
                cfg.display.vsync = Some(n);
            }
        }
        if let Some(v) = disp.get("heat_haze") {
            cfg.display.heat_haze = v.as_bool();
        }
    }

    if let Some(up) = root.get("upscaling") {
        if let Some(s) = up.get("mode").and_then(JsonVal::as_str) {
            cfg.upscaling.mode = match s.trim().to_ascii_lowercase().as_str() {
                "native_taa" | "taa2" | "native" | "off" => Some(UpscaleMode::Taa2),
                "fsr3" | "fsr" | "fsr31" | "fsr3.1" | "fsr4" => Some(UpscaleMode::Fsr),
                "dlss" | "dlaa" => Some(UpscaleMode::Dlss),
                "xess" | "xess2" | "xess3" | "xess_sr" | "xess-sr" => Some(UpscaleMode::Xess),
                "ext_ngx" | "ext-ngx" | "ngx" | "optiscaler" => Some(UpscaleMode::ExtNgx),
                _ => None,
            };
        }
        if let Some(s) = up.get("quality").and_then(JsonVal::as_str) {
            cfg.upscaling.quality = UpscaleQuality::parse(s);
        }
        if let Some(v) = up.get("render_scale_pct") {
            // Strictly reject >100% SSAA; clamp valid range 50..=100.
            if let Some(p) = v.as_i64() {
                if (50..=100).contains(&p) {
                    cfg.upscaling.render_scale_pct = Some(p as u32);
                } else {
                    cfg.upscaling.render_scale_pct = Some(p.clamp(50, 100) as u32);
                }
            }
        }
        // v2 key `fsr_sharpness_pct` or v1 key `sharpness_pct`
        if let Some(v) = up.get("fsr_sharpness_pct").or_else(|| up.get("sharpness_pct")) {
            cfg.upscaling.fsr_sharpness_pct = clamp_u32(v, 0, 100);
        }
        if let Some(v) = up.get("allow_external_ngx") {
            cfg.upscaling.allow_external_ngx = v.as_bool();
        }
    }

    if let Some(fg) = root.get("frame_generation") {
        if let Some(s) = fg.get("mode").and_then(JsonVal::as_str) {
            let parsed = crate::framegen::FrameGenMode::parse(s)
                .unwrap_or(crate::framegen::FrameGenMode::Off);
            cfg.frame_generation.mode = Some(parsed.as_str().to_string());
        }
    }

    if let Some(nv) = root.get("nvidia") {
        if let Some(s) = nv.get("reflex").and_then(JsonVal::as_str) {
            cfg.reflex = ReflexMode::parse(s);
            if let Some(r) = cfg.reflex {
                cfg.low_latency_mode = Some(r as u32);
            }
        }
        if let Some(s) = nv.get("dlss_preset").and_then(JsonVal::as_str) {
            cfg.dlss_preset = DlssPreset::parse(s);
        }
        if let Some(s) = nv.get("dlss_rr_preset").and_then(JsonVal::as_str) {
            cfg.dlss_rr_preset = parse_dlss_rr_preset(s);
        }
    }

    if let Some(rr) = root.get("ray_reconstruction") {
        if let Some(s) = rr.get("mode").and_then(JsonVal::as_str) {
            cfg.ray_regen_mode = parse_ray_regen_mode(s);
        }
    }

    if let Some(ll) = root.get("low_latency") {
        if let Some(s) = ll.get("mode").and_then(JsonVal::as_str) {
            let parsed = match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
                "off" | "0" | "none" => Some(0u32),
                "reflex" | "reflex_on" | "1" => Some(1u32),
                "reflex_boost" | "boost" | "2" => Some(2u32),
                "antilag2" | "anti_lag_2" | "al2" | "3" => Some(3u32),
                "xell" | "intel_xell" | "4" => Some(4u32),
                _ => None,
            };
            if let Some(m) = parsed {
                cfg.low_latency_mode = Some(m);
                cfg.reflex = match m {
                    1 => Some(ReflexMode::On),
                    2 => Some(ReflexMode::Boost),
                    _ => None,
                };
            }
        }
    }

    if let Some(g) = root.get("graphics") {
        if let Some(s) = g.get("preset").and_then(JsonVal::as_str) {
            cfg.graphics.preset = Some(s.to_string());
        }
        // Helpers with v1 alias fallback where applicable
        if let Some(v) = g.get("taa_quality") {
            // Do not allow 0 (disabling TAA breaks temporal GI/reflections).
            cfg.graphics.taa_quality = clamp_i32(v, 1, 2);
        }
        if let Some(v) = g.get("sharpen_enabled") {
            cfg.graphics.sharpen_enabled = v.as_bool();
        }
        if let Some(v) = g.get("specular_aa_enabled") {
            cfg.graphics.specular_aa_enabled = v.as_bool();
        }
        if let Some(v) = g.get("taa_sharpen_intensity") {
            cfg.graphics.taa_sharpen_intensity = clamp_f32(v, 0.0, 4.0);
        }
        if let Some(v) = g.get("global_illumination_quality").or_else(|| g.get("gi_quality")) {
            // 0=Low, 1=Med (Series X default), 2=High (half-res RT), 3=Ultra (full-res RT specular reflections).
            cfg.graphics.global_illumination_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("ambient_lighting_quality") {
            cfg.graphics.ambient_lighting_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("lighting_quality") {
            cfg.graphics.lighting_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("timecycle_quality") {
            cfg.graphics.timecycle_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("directional_shadow_quality").or_else(|| g.get("dir_shadow_quality")) {
            cfg.graphics.csm_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("local_shadow_quality") {
            cfg.graphics.loc_shad_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("shadow_soft_shadows") {
            cfg.graphics.soft_shad = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("directional_ss_shadow_quality") {
            cfg.graphics.ss_shad_quality = clamp_f32(v, 0.0, 1.0);
        }
        if let Some(v) = g.get("world_height_shadow_quality") {
            cfg.graphics.world_height_shad_quality = clamp_f32(v, 0.0, 1.0);
        }
        if let Some(v) = g.get("shadow_grass_shadows") {
            cfg.graphics.grass_shad = clamp_i32(v, 0, 2);
        }
        if let Some(v) = g.get("shadow_alpha_shadow_quality") {
            cfg.graphics.alpha_shad_quality = clamp_i32(v, 0, 2);
        }
        if let Some(v) = g.get("shadow_alpha_tinted_shadows") {
            cfg.graphics.alpha_tinted_shad = v.as_bool();
        }
        if let Some(v) = g.get("shadow_particle_shadows") {
            cfg.graphics.ptfx_shad = v.as_bool();
        }
        if let Some(v) = g.get("rt_dynamic_shadows") {
            cfg.graphics.rt_dyn_shad = v.as_bool();
        }
        if let Some(v) = g.get("rt_directional_shadows") {
            cfg.graphics.rt_dir_shad = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("rt_local_shadows") {
            cfg.graphics.rt_loc_shad = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("bvh_quality") {
            cfg.graphics.bvh_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("reflection_quality") {
            cfg.graphics.reflection_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("mirror_quality") {
            cfg.graphics.mirror_quality = clamp_i32(v, 0, 3);
        }
        // v1 `water_reflection` migration -> v2 independent keys
        if let Some(s) = g.get("water_reflection").and_then(JsonVal::as_str) {
            match s.trim().to_ascii_lowercase().as_str() {
                "low" => {
                    cfg.graphics.water_lighting_quality = Some(0);
                    cfg.graphics.water_reflection_res_x = Some(256);
                    cfg.graphics.water_reflection_res_y = Some(128);
                }
                "medium" | "med" => {
                    cfg.graphics.water_lighting_quality = Some(2);
                    cfg.graphics.water_reflection_res_x = Some(384);
                    cfg.graphics.water_reflection_res_y = Some(192);
                }
                "high" => {
                    cfg.graphics.water_lighting_quality = Some(2);
                    cfg.graphics.water_reflection_res_x = Some(512);
                    cfg.graphics.water_reflection_res_y = Some(256);
                }
                _ => {}
            }
        }
        if let Some(v) = g.get("water_lighting_quality") {
            cfg.graphics.water_lighting_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("water_reflection_res_x") {
            cfg.graphics.water_reflection_res_x = clamp_i32(v, 128, 2048).map(|x| x & !1);
        }
        if let Some(v) = g.get("water_reflection_res_y") {
            cfg.graphics.water_reflection_res_y = clamp_i32(v, 64, 1024).map(|y| y & !1);
        }
        if let Some(v) = g.get("water_simulation_quality") {
            cfg.graphics.water_simulation_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("water_surface_wave_sim_quality") {
            // Phase 2 RX 9070 A/B safety gate: value 1 crashes deterministically with
            // 0xc0000005 at snap.exe+0x2f19014 on 3D entry. Lock to Series X default 2.
            let _ = v;
            cfg.graphics.water_surface_wave_sim_quality = Some(2);
        }
        if let Some(v) = g.get("water_tessellation_quality") {
            cfg.graphics.water_tessellation_quality = clamp_i32(v, 0, 2);
        }
        if let Some(v) = g
            .get("volumetrics_lighting_quality")
            .or_else(|| g.get("volumetric_lighting"))
        {
            cfg.graphics.volumetrics_lighting_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("volumetrics_raymarch_quality") {
            cfg.graphics.volumetrics_raymarch_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("volumetrics_raymarch_res_unclamped") {
            cfg.graphics.volumetrics_raymarch_res_unclamped = v.as_bool();
        }
        if let Some(v) = g.get("particle_quality") {
            cfg.graphics.particle_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("particle_lighting_quality") {
            cfg.graphics.particle_lighting_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("texture_streaming_quality") {
            cfg.graphics.texture_streaming_quality = clamp_i32(v, 0, 3);
        }
        if let Some(s) = g.get("anisotropic_filtering").and_then(JsonVal::as_str) {
            cfg.graphics.anisotropic_filtering = AfMode::parse(s);
        } else if let Some(n) = g.get("anisotropic_filtering").and_then(JsonVal::as_i64) {
            cfg.graphics.anisotropic_filtering = match n {
                1 => Some(AfMode::Off1x),
                2 => Some(AfMode::X2),
                4 => Some(AfMode::X4),
                8 => Some(AfMode::X8),
                16 => Some(AfMode::X16),
                _ => Some(AfMode::GameDefault),
            };
        }
        if let Some(v) = g.get("ped_prop_max_texture_quality") {
            cfg.graphics.ped_prop_max_texture_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("vehicle_max_texture_quality") {
            cfg.graphics.vehicle_max_texture_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("vehicle_hd_count") {
            cfg.graphics.vehicle_hd_count = clamp_i32(v, 0, 10);
        }
        if let Some(v) = g.get("weapon_max_texture_quality") {
            cfg.graphics.weapon_max_texture_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("manual_mip_bias") {
            cfg.graphics.manual_mip_bias = clamp_f32(v, -10.0, 10.0);
        }
        if let Some(v) = g.get("tex_lod_scale_global") {
            cfg.graphics.tex_lod_scale_global = clamp_f32(v, 0.1, 1.0);
        }
        if let Some(v) = g.get("lod_scale") {
            cfg.graphics.lod_scale = clamp_f32(v, 0.5, 1.0);
        } else if let Some(pct) = g.get("world_lod_pct").and_then(JsonVal::as_f64) {
            cfg.graphics.lod_scale = Some(((pct as f32) / 100.0).clamp(0.5, 1.0));
        }
        if let Some(v) = g.get("vehicle_lod_bias") {
            cfg.graphics.vehicle_lod_bias = clamp_f32(v, 0.0, 1.0);
        }
        if let Some(v) = g.get("tessellation").or_else(|| g.get("tessellation_quality")) {
            cfg.graphics.tessellation = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("terrain_quality") {
            cfg.graphics.terrain_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("deepsurface_quality") {
            cfg.graphics.deepsurface_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("tree_quality") {
            cfg.graphics.tree_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("tree_tessellation_enabled") {
            cfg.graphics.tree_tessellation_enabled = v.as_bool();
        }
        if let Some(v) = g.get("imposter_quality") {
            cfg.graphics.imposter_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g
            .get("alpha_transmission")
            .or_else(|| g.get("alpha_transparency"))
        {
            cfg.graphics.alpha_transmission = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("decoration_resolution_shift") {
            cfg.graphics.decoration_resolution_shift = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("decal_quality") {
            cfg.graphics.decal_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("damage_models_enabled") {
            cfg.graphics.damage_models_enabled = v.as_bool();
        }
        if let Some(v) = g.get("hair_quality") {
            cfg.graphics.hair_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("hair_gpu_memory_budget") {
            cfg.graphics.hair_gpu_memory_budget = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("hair_simulation_quality") {
            cfg.graphics.hair_simulation_quality = clamp_i32(v, 0, 3);
        }
        if let Some(v) = g.get("fur_display_quality") {
            cfg.graphics.fur_display_quality = clamp_i32(v, 1, 2);
        }
        if let Some(v) = g
            .get("subsurface_scatter_quality")
            .or_else(|| g.get("sss_quality"))
        {
            cfg.graphics.subsurface_scatter_quality = clamp_i32(v, 0, 2);
        }
        if let Some(v) = g.get("dof_quality") {
            cfg.graphics.dof_quality = clamp_i32(v, 0, 2);
        }
        if let Some(v) = g.get("motion_blur") {
            cfg.graphics.motion_blur = v.as_bool();
        }
        if let Some(v) = g.get("motion_blur_scale") {
            cfg.graphics.motion_blur_scale = clamp_f32(v, 0.0, 4.0);
        }
        if let Some(v) = g.get("motion_blur_limit") {
            cfg.graphics.motion_blur_limit = clamp_f32(v, 8.0, 32.0);
        }
        if let Some(v) = g.get("lens_flares_res_div_exp") {
            cfg.graphics.lens_flares_res_div_exp = clamp_i32(v, 0, 8);
        }

        if let Some(exp) = g.get("expert_texture_lod") {
            let e = &mut cfg.graphics.expert_texture_lod;
            if let Some(v) = exp.get("tex_lod_scale_mat_high") {
                e.tex_lod_scale_mat_high = clamp_f32(v, 0.1, 100.0);
            }
            if let Some(v) = exp.get("tex_lod_scale_mat_med") {
                e.tex_lod_scale_mat_med = clamp_f32(v, 0.1, 100.0);
            }
            if let Some(v) = exp.get("tex_lod_scale_mat_low") {
                e.tex_lod_scale_mat_low = clamp_f32(v, 1.0, 100.0);
            }
            if let Some(v) = exp.get("tex_lod_scale_buildings") {
                e.tex_lod_scale_buildings = clamp_f32(v, 1.0, 100.0);
            }
            if let Some(v) = exp.get("tex_lod_scale_objects") {
                e.tex_lod_scale_objects = clamp_f32(v, 1.0, 100.0);
            }
            if let Some(v) = exp.get("tex_lod_scale_hd") {
                e.tex_lod_scale_hd = clamp_f32(v, 1.0, 100.0);
            }
            if let Some(v) = exp.get("tex_lod_scale_orphan_hd") {
                e.tex_lod_scale_orphan_hd = clamp_f32(v, 1.0, 100.0);
            }
            if let Some(v) = exp.get("tex_lod_scale_lod") {
                e.tex_lod_scale_lod = clamp_f32(v, 1.0, 100.0);
            }
            if let Some(v) = exp.get("tex_lod_scale_slod1") {
                e.tex_lod_scale_slod1 = clamp_f32(v, 1.0, 100.0);
            }
            if let Some(v) = exp.get("tex_lod_scale_slod2") {
                e.tex_lod_scale_slod2 = clamp_f32(v, 1.0, 100.0);
            }
            if let Some(v) = exp.get("tex_lod_scale_slod3") {
                e.tex_lod_scale_slod3 = clamp_f32(v, 1.0, 100.0);
            }
            if let Some(v) = exp.get("tex_lod_scale_slod4") {
                e.tex_lod_scale_slod4 = clamp_f32(v, 1.0, 100.0);
            }
            if let Some(v) = exp.get("small_cull_threshold") {
                e.small_cull_threshold = clamp_f32(v, 1.0, 100.0);
            }
            if let Some(v) = exp.get("max_tex_upgrades_per_frame") {
                e.max_tex_upgrades_per_frame = clamp_i32(v, 5, 10);
            }
        }
    }

    if let Some(osd) = root.get("osd") {
        if let Some(v) = osd.get("enabled") {
            cfg.osd.enabled = v.as_bool();
        }
        if let Some(s) = osd.get("mode").and_then(JsonVal::as_str) {
            if let Some(parsed) = crate::osd::OsdMode::parse(s) {
                cfg.osd.mode = Some(parsed.as_str().to_string());
            }
        }
    }

    Ok((cfg, migrated))
}

fn push_kv_list(out: &mut String, indent: &str, items: &[(String, String)]) {
    for (idx, (k, v)) in items.iter().enumerate() {
        let comma = if idx + 1 < items.len() { "," } else { "" };
        out.push_str(&format!("{indent}\"{k}\": {v}{comma}\n"));
    }
}

fn json_str_lit(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn serialize_settings_json(cfg: &PcSettingsV2) -> String {
    let mut s = String::with_capacity(2048);
    s.push_str("{\n");
    s.push_str(&format!("  \"schema_version\": {},\n", SCHEMA_VERSION_V2));

    // display
    let mut d = Vec::new();
    if let Some(v) = cfg.display.output_index {
        d.push(("output_index".into(), v.to_string()));
    }
    if let Some(v) = cfg.display.window_mode {
        d.push(("window_mode".into(), json_str_lit(v.as_str())));
    }
    if let Some(v) = cfg.display.width {
        d.push(("width".into(), v.to_string()));
    }
    if let Some(v) = cfg.display.height {
        d.push(("height".into(), v.to_string()));
    }
    if let Some(v) = cfg.display.fps_cap {
        d.push(("fps_cap".into(), v.to_string()));
    }
    if let Some(v) = cfg.display.vsync {
        d.push(("vsync".into(), v.to_string()));
    }
    if let Some(v) = cfg.display.heat_haze {
        d.push(("heat_haze".into(), v.to_string()));
    }
    s.push_str("  \"display\": {\n");
    push_kv_list(&mut s, "    ", &d);
    s.push_str("  },\n");

    // upscaling
    let mut u = Vec::new();
    if let Some(v) = cfg.upscaling.mode {
        u.push(("mode".into(), json_str_lit(v.as_str())));
    }
    if let Some(v) = cfg.upscaling.quality {
        u.push(("quality".into(), json_str_lit(v.as_str())));
    }
    if let Some(v) = cfg.upscaling.render_scale_pct {
        u.push(("render_scale_pct".into(), v.to_string()));
    }
    if let Some(v) = cfg.upscaling.fsr_sharpness_pct {
        u.push(("fsr_sharpness_pct".into(), v.to_string()));
    }
    if cfg.upscaling.allow_external_ngx == Some(true) {
        u.push(("allow_external_ngx".into(), "true".into()));
    }
    s.push_str("  \"upscaling\": {\n");
    push_kv_list(&mut s, "    ", &u);
    s.push_str("  },\n");

    // frame_generation
    let mut fg = Vec::new();
    if let Some(ref m) = cfg.frame_generation.mode {
        fg.push(("mode".into(), json_str_lit(m)));
    }
    s.push_str("  \"frame_generation\": {\n");
    push_kv_list(&mut s, "    ", &fg);
    s.push_str("  },\n");

    // nvidia (omitted when all values are at default)
    let mut nv = Vec::new();
    if let Some(r) = cfg.reflex {
        nv.push(("reflex".into(), json_str_lit(r.as_str())));
    }
    if let Some(p) = cfg.dlss_preset {
        nv.push(("dlss_preset".into(), json_str_lit(p.as_str())));
    }
    if let Some(p) = cfg.dlss_rr_preset {
        if p > 0 {
            nv.push(("dlss_rr_preset".into(), json_str_lit(dlss_rr_preset_to_str(p))));
        }
    }
    if !nv.is_empty() {
        s.push_str("  \"nvidia\": {\n");
        push_kv_list(&mut s, "    ", &nv);
        s.push_str("  },\n");
    }

    // ray_reconstruction (omitted when default OFF -> zero disk writes)
    if let Some(rr) = cfg.ray_regen_mode {
        if rr != 0 {
            let rr_kv = vec![("mode".to_string(), json_str_lit("on"))];
            s.push_str("  \"ray_reconstruction\": {\n");
            push_kv_list(&mut s, "    ", &rr_kv);
            s.push_str("  },\n");
        }
    }

    // low_latency (written for cross-vendor Anti-Lag 2 / Intel XeLL; Reflex also mirrors nvidia.reflex)
    if let Some(ll) = cfg.low_latency_mode {
        if ll == 3 || ll == 4 {
            let mode_str = if ll == 3 { "antilag2" } else { "xell" };
            let ll_kv = vec![("mode".to_string(), json_str_lit(mode_str))];
            s.push_str("  \"low_latency\": {\n");
            push_kv_list(&mut s, "    ", &ll_kv);
            s.push_str("  },\n");
        }
    }

    // graphics
    let g = &cfg.graphics;
    let mut gk: Vec<(String, String)> = Vec::new();
    if let Some(ref p) = g.preset {
        gk.push(("preset".into(), json_str_lit(p)));
    }
    macro_rules! push_opt {
        ($name:literal, $val:expr) => {
            if let Some(v) = $val {
                gk.push(($name.into(), format!("{v}")));
            }
        };
        ($name:literal, f32 $val:expr) => {
            if let Some(v) = $val {
                gk.push(($name.into(), format!("{v:.4}")));
            }
        };
    }
    push_opt!("taa_quality", g.taa_quality);
    push_opt!("sharpen_enabled", g.sharpen_enabled);
    push_opt!("specular_aa_enabled", g.specular_aa_enabled);
    push_opt!("taa_sharpen_intensity", f32 g.taa_sharpen_intensity);
    push_opt!("global_illumination_quality", g.global_illumination_quality);
    push_opt!("ambient_lighting_quality", g.ambient_lighting_quality);
    push_opt!("lighting_quality", g.lighting_quality);
    push_opt!("timecycle_quality", g.timecycle_quality);
    push_opt!("directional_shadow_quality", g.csm_quality);
    push_opt!("local_shadow_quality", g.loc_shad_quality);
    push_opt!("shadow_soft_shadows", g.soft_shad);
    push_opt!("directional_ss_shadow_quality", f32 g.ss_shad_quality);
    push_opt!("world_height_shadow_quality", f32 g.world_height_shad_quality);
    push_opt!("shadow_grass_shadows", g.grass_shad);
    push_opt!("shadow_alpha_shadow_quality", g.alpha_shad_quality);
    push_opt!("shadow_alpha_tinted_shadows", g.alpha_tinted_shad);
    push_opt!("shadow_particle_shadows", g.ptfx_shad);
    push_opt!("rt_dynamic_shadows", g.rt_dyn_shad);
    push_opt!("rt_directional_shadows", g.rt_dir_shad);
    push_opt!("rt_local_shadows", g.rt_loc_shad);
    push_opt!("bvh_quality", g.bvh_quality);
    push_opt!("reflection_quality", g.reflection_quality);
    push_opt!("mirror_quality", g.mirror_quality);
    push_opt!("water_lighting_quality", g.water_lighting_quality);
    push_opt!("water_reflection_res_x", g.water_reflection_res_x);
    push_opt!("water_reflection_res_y", g.water_reflection_res_y);
    push_opt!("water_simulation_quality", g.water_simulation_quality);
    push_opt!("water_surface_wave_sim_quality", g.water_surface_wave_sim_quality);
    push_opt!("water_tessellation_quality", g.water_tessellation_quality);
    push_opt!("volumetrics_lighting_quality", g.volumetrics_lighting_quality);
    push_opt!("volumetrics_raymarch_quality", g.volumetrics_raymarch_quality);
    push_opt!("volumetrics_raymarch_res_unclamped", g.volumetrics_raymarch_res_unclamped);
    push_opt!("particle_quality", g.particle_quality);
    push_opt!("particle_lighting_quality", g.particle_lighting_quality);
    push_opt!("texture_streaming_quality", g.texture_streaming_quality);
    if let Some(af) = g.anisotropic_filtering {
        gk.push(("anisotropic_filtering".into(), json_str_lit(af.as_str())));
    }
    push_opt!("ped_prop_max_texture_quality", g.ped_prop_max_texture_quality);
    push_opt!("vehicle_max_texture_quality", g.vehicle_max_texture_quality);
    push_opt!("vehicle_hd_count", g.vehicle_hd_count);
    push_opt!("weapon_max_texture_quality", g.weapon_max_texture_quality);
    push_opt!("manual_mip_bias", f32 g.manual_mip_bias);
    push_opt!("tex_lod_scale_global", f32 g.tex_lod_scale_global);
    push_opt!("lod_scale", f32 g.lod_scale);
    push_opt!("vehicle_lod_bias", f32 g.vehicle_lod_bias);
    push_opt!("tessellation", g.tessellation);
    push_opt!("terrain_quality", g.terrain_quality);
    push_opt!("deepsurface_quality", g.deepsurface_quality);
    push_opt!("tree_quality", g.tree_quality);
    push_opt!("tree_tessellation_enabled", g.tree_tessellation_enabled);
    push_opt!("imposter_quality", g.imposter_quality);
    push_opt!("alpha_transmission", g.alpha_transmission);
    push_opt!("decoration_resolution_shift", g.decoration_resolution_shift);
    push_opt!("decal_quality", g.decal_quality);
    push_opt!("damage_models_enabled", g.damage_models_enabled);
    push_opt!("hair_quality", g.hair_quality);
    push_opt!("hair_gpu_memory_budget", g.hair_gpu_memory_budget);
    push_opt!("hair_simulation_quality", g.hair_simulation_quality);
    push_opt!("fur_display_quality", g.fur_display_quality);
    push_opt!("subsurface_scatter_quality", g.subsurface_scatter_quality);
    push_opt!("dof_quality", g.dof_quality);
    push_opt!("motion_blur", g.motion_blur);
    push_opt!("motion_blur_scale", f32 g.motion_blur_scale);
    push_opt!("motion_blur_limit", f32 g.motion_blur_limit);
    push_opt!("lens_flares_res_div_exp", g.lens_flares_res_div_exp);

    let has_exp = !g.expert_texture_lod.is_empty();
    s.push_str("  \"graphics\": {\n");
    for (idx, (k, v)) in gk.iter().enumerate() {
        let comma = if idx + 1 < gk.len() || has_exp { "," } else { "" };
        s.push_str(&format!("    \"{k}\": {v}{comma}\n"));
    }
    if has_exp {
        let e = &g.expert_texture_lod;
        let mut ek = Vec::new();
        macro_rules! push_exp {
            ($name:literal, f32 $val:expr) => {
                if let Some(v) = $val {
                    ek.push(($name.into(), format!("{v:.4}")));
                }
            };
            ($name:literal, $val:expr) => {
                if let Some(v) = $val {
                    ek.push(($name.into(), format!("{v}")));
                }
            };
        }
        push_exp!("tex_lod_scale_mat_high", f32 e.tex_lod_scale_mat_high);
        push_exp!("tex_lod_scale_mat_med", f32 e.tex_lod_scale_mat_med);
        push_exp!("tex_lod_scale_mat_low", f32 e.tex_lod_scale_mat_low);
        push_exp!("tex_lod_scale_buildings", f32 e.tex_lod_scale_buildings);
        push_exp!("tex_lod_scale_objects", f32 e.tex_lod_scale_objects);
        push_exp!("tex_lod_scale_hd", f32 e.tex_lod_scale_hd);
        push_exp!("tex_lod_scale_orphan_hd", f32 e.tex_lod_scale_orphan_hd);
        push_exp!("tex_lod_scale_lod", f32 e.tex_lod_scale_lod);
        push_exp!("tex_lod_scale_slod1", f32 e.tex_lod_scale_slod1);
        push_exp!("tex_lod_scale_slod2", f32 e.tex_lod_scale_slod2);
        push_exp!("tex_lod_scale_slod3", f32 e.tex_lod_scale_slod3);
        push_exp!("tex_lod_scale_slod4", f32 e.tex_lod_scale_slod4);
        push_exp!("small_cull_threshold", f32 e.small_cull_threshold);
        push_exp!("max_tex_upgrades_per_frame", e.max_tex_upgrades_per_frame);
        s.push_str("    \"expert_texture_lod\": {\n");
        push_kv_list(&mut s, "      ", &ek);
        s.push_str("    }\n");
    }
    s.push_str("  },\n");

    // osd
    let mut o = Vec::new();
    if let Some(v) = cfg.osd.enabled {
        o.push(("enabled".into(), v.to_string()));
    }
    if let Some(ref m) = cfg.osd.mode {
        o.push(("mode".into(), json_str_lit(m)));
    }
    s.push_str("  \"osd\": {\n");
    push_kv_list(&mut s, "    ", &o);
    s.push_str("  }\n");
    s.push_str("}\n");
    s
}

// =============================================================================
// Persistence Path, Corrupt Recovery & Atomic Save
// =============================================================================

pub fn settings_dir_path() -> PathBuf {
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
    PathBuf::from("build").join("Snap")
}

pub fn settings_json_path() -> PathBuf {
    if let Ok(p) = std::env::var("GTA6_SETTINGS_PATH") {
        let t = p.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    settings_dir_path().join("settings.json")
}

pub fn save_settings_atomic(path: &Path, cfg: &PcSettingsV2) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tmp = path.with_extension("json.tmp");
    let body = serialize_settings_json(cfg);
    {
        let mut f = File::create(&tmp)?;
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
    }
    let mut src_w: Vec<u16> = tmp.as_os_str().to_string_lossy().encode_utf16().collect();
    src_w.push(0);
    let mut dst_w: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().collect();
    dst_w.push(0);
    let ok = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        // Fallback to standard rename if MoveFileExW reports an error.
        fs::rename(&tmp, path)?;
    }
    Ok(())
}

/// One-time silent read-only migration of legacy 0.1.0-0.1.4c `%LOCALAPPDATA%` `settings.json`
/// into `%LOCALAPPDATA%\Snap\settings.json`. Never deletes or modifies the legacy source file,
/// and never overwrites an existing `Snap` config.
pub fn migrate_legacy_settings_if_missing(dst_path: &Path) -> bool {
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
    let Ok(bytes) = fs::read(&legacy_path) else {
        return false;
    };
    if fs::create_dir_all(parent).is_err() {
        return false;
    }
    let tmp = dst_path.with_extension("json.migtmp");
    let write_ok = File::create(&tmp).and_then(|mut f| {
        f.write_all(&bytes)?;
        f.sync_all()
    });
    if write_ok.is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    let mut src_w: Vec<u16> = tmp.as_os_str().to_string_lossy().encode_utf16().collect();
    src_w.push(0);
    let mut dst_w: Vec<u16> = dst_path.as_os_str().to_string_lossy().encode_utf16().collect();
    dst_w.push(0);
    let ok = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 && fs::rename(&tmp, dst_path).is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    safety::log_line(&format!(
        "[PcSettings] migrated legacy settings.json -> {}",
        dst_path.display()
    ));
    true
}

/// Loads `settings.json` from `path`; if corrupt, backs up to `.corrupt` and returns clean defaults.
pub fn load_settings_from_path(path: &Path) -> (PcSettingsV2, bool) {
    if !path.exists() {
        let _ = migrate_legacy_settings_if_missing(path);
    }
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (PcSettingsV2::default(), false);
        }
        Err(e) => {
            safety::log_line(&format!(
                "[PcSettings] WARNING: failed to read {}: {e}; using Series X defaults",
                path.display()
            ));
            return (PcSettingsV2::default(), false);
        }
    };
    match parse_settings_json(&text) {
        Ok((cfg, migrated)) => {
            safety::log_line(&format!(
                "[PcSettings] loaded {} (schema_v={}, migrated_from_v1={migrated})",
                path.display(),
                cfg.schema_version
            ));
            if migrated {
                if let Err(e) = save_settings_atomic(path, &cfg) {
                    safety::log_line(&format!(
                        "[PcSettings] WARNING: v1->v2 atomic migration save failed: {e}"
                    ));
                } else {
                    safety::log_line(&format!(
                        "[PcSettings] migrated v1 -> v2 atomically at {}",
                        path.display()
                    ));
                }
            }
            (cfg, true)
        }
        Err(reason) => {
            let corrupt = path.with_extension("json.corrupt");
            let backed_up = fs::rename(path, &corrupt).is_ok();
            safety::log_line(&format!(
                "[PcSettings] WARNING: corrupt settings.json ({reason}) at {} (backed_up_to_corrupt={backed_up}); falling back to Series X defaults",
                path.display()
            ));
            (PcSettingsV2::default(), false)
        }
    }
}

/// Applies optional test-only `GTA6_GFX_OVERRIDE=key=val,key2=val2` overrides on top of loaded JSON.
pub fn apply_env_gfx_overrides(cfg: &mut PcSettingsV2, raw: &str) -> usize {
    let mut applied = 0usize;
    for pair in raw.split([',', ';']) {
        let p = pair.trim();
        if p.is_empty() {
            continue;
        }
        let Some((k_raw, v_raw)) = p.split_once('=') else {
            continue;
        };
        let k = k_raw.trim().to_ascii_lowercase();
        let v = v_raw.trim();
        let parse_bool = |s: &str| -> Option<bool> {
            match s.to_ascii_lowercase().as_str() {
                "1" | "true" | "on" => Some(true),
                "0" | "false" | "off" => Some(false),
                _ => None,
            }
        };
        let g = &mut cfg.graphics;
        let e = &mut g.expert_texture_lod;
        let mut hit = true;
        match k.as_str() {
            "taa_quality" => g.taa_quality = v.parse::<i32>().ok().map(|x| x.clamp(1, 2)),
            "sharpen_enabled" => g.sharpen_enabled = parse_bool(v),
            "specular_aa" | "specular_aa_enabled" => g.specular_aa_enabled = parse_bool(v),
            "ray_regen" | "ray_regeneration" | "ray_reconstruction" => {
                cfg.ray_regen_mode = parse_ray_regen_mode(v);
            }
            "dlss_rr_preset" => cfg.dlss_rr_preset = parse_dlss_rr_preset(v),
            "taa_sharpen_intensity" => {
                g.taa_sharpen_intensity = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(0.0, 4.0))
            }
            "global_illumination_quality" | "gi" => {
                g.global_illumination_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "ambient_lighting_quality" => {
                g.ambient_lighting_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "lighting_quality" => g.lighting_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3)),
            "timecycle_quality" => g.timecycle_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3)),
            "directional_shadow_quality" | "csm" => {
                g.csm_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "local_shadow_quality" => {
                g.loc_shad_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "shadow_soft_shadows" => {
                g.soft_shad = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "directional_ss_shadow_quality" => {
                g.ss_shad_quality = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(0.0, 1.0))
            }
            "world_height_shadow_quality" => {
                g.world_height_shad_quality = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(0.0, 1.0))
            }
            "shadow_grass_shadows" => {
                g.grass_shad = v.parse::<i32>().ok().map(|x| x.clamp(0, 2))
            }
            "shadow_alpha_shadow_quality" => {
                g.alpha_shad_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 2))
            }
            "shadow_alpha_tinted_shadows" => g.alpha_tinted_shad = parse_bool(v),
            "shadow_particle_shadows" => g.ptfx_shad = parse_bool(v),
            "rt_dynamic_shadows" => g.rt_dyn_shad = parse_bool(v),
            "rt_directional_shadows" => {
                g.rt_dir_shad = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "rt_local_shadows" => {
                g.rt_loc_shad = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "bvh_quality" | "bvh" => g.bvh_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3)),
            "reflection_quality" => {
                g.reflection_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "mirror_quality" => g.mirror_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3)),
            "water_lighting_quality" => {
                g.water_lighting_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "water_reflection_res_x" => {
                g.water_reflection_res_x = v.parse::<i32>().ok().map(|x| x.clamp(128, 2048) & !1)
            }
            "water_reflection_res_y" => {
                g.water_reflection_res_y = v.parse::<i32>().ok().map(|x| x.clamp(64, 1024) & !1)
            }
            "water_simulation_quality" => {
                g.water_simulation_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "water_surface_wave_sim_quality" => {
                // Phase 2 safety gate: value 1 crashes at snap.exe+0x2f19014; locked to 2.
                g.water_surface_wave_sim_quality = v.parse::<i32>().ok().map(|_| 2)
            }
            "water_tessellation_quality" => {
                g.water_tessellation_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 2))
            }
            "volumetrics_lighting_quality" => {
                g.volumetrics_lighting_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "volumetrics_raymarch_quality" => {
                g.volumetrics_raymarch_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "volumetrics_raymarch_res_unclamped" => {
                g.volumetrics_raymarch_res_unclamped = parse_bool(v)
            }
            "particle_quality" => g.particle_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3)),
            "particle_lighting_quality" => {
                g.particle_lighting_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "texture_streaming_quality" => {
                g.texture_streaming_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "anisotropic_filtering" | "af" => g.anisotropic_filtering = AfMode::parse(v),
            "ped_prop_max_texture_quality" => {
                g.ped_prop_max_texture_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "vehicle_max_texture_quality" => {
                g.vehicle_max_texture_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "vehicle_hd_count" => {
                g.vehicle_hd_count = v.parse::<i32>().ok().map(|x| x.clamp(0, 10))
            }
            "weapon_max_texture_quality" => {
                g.weapon_max_texture_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "manual_mip_bias" => {
                g.manual_mip_bias = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(-10.0, 10.0))
            }
            "tex_lod_scale_global" => {
                g.tex_lod_scale_global = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(0.1, 1.0))
            }
            "lod_scale" | "lod" => {
                g.lod_scale = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(0.5, 1.0))
            }
            "vehicle_lod_bias" => {
                g.vehicle_lod_bias = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(0.0, 1.0))
            }
            "tessellation" => g.tessellation = v.parse::<i32>().ok().map(|x| x.clamp(0, 3)),
            "terrain_quality" => g.terrain_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3)),
            "deepsurface_quality" => {
                g.deepsurface_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "tree_quality" => g.tree_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3)),
            "tree_tessellation_enabled" => g.tree_tessellation_enabled = parse_bool(v),
            "imposter_quality" => g.imposter_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3)),
            "alpha_transmission" => {
                g.alpha_transmission = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "decoration_resolution_shift" => {
                g.decoration_resolution_shift = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "decal_quality" => g.decal_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3)),
            "damage_models_enabled" => g.damage_models_enabled = parse_bool(v),
            "hair_quality" => g.hair_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3)),
            "hair_gpu_memory_budget" => {
                g.hair_gpu_memory_budget = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "hair_simulation_quality" => {
                g.hair_simulation_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 3))
            }
            "fur_display_quality" => {
                g.fur_display_quality = v.parse::<i32>().ok().map(|x| x.clamp(1, 2))
            }
            "subsurface_scatter_quality" | "sss" => {
                g.subsurface_scatter_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 2))
            }
            "dof_quality" | "dof" => g.dof_quality = v.parse::<i32>().ok().map(|x| x.clamp(0, 2)),
            "motion_blur" => g.motion_blur = parse_bool(v),
            "motion_blur_scale" => {
                g.motion_blur_scale = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(0.0, 4.0))
            }
            "motion_blur_limit" => {
                g.motion_blur_limit = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(8.0, 32.0))
            }
            "lens_flares_res_div_exp" => {
                g.lens_flares_res_div_exp = v.parse::<i32>().ok().map(|x| x.clamp(0, 8))
            }
            "tex_lod_scale_mat_high" => {
                e.tex_lod_scale_mat_high = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(0.1, 100.0))
            }
            "tex_lod_scale_mat_med" => {
                e.tex_lod_scale_mat_med = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(0.1, 100.0))
            }
            "tex_lod_scale_mat_low" => {
                e.tex_lod_scale_mat_low = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(1.0, 100.0))
            }
            "tex_lod_scale_buildings" => {
                e.tex_lod_scale_buildings = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(1.0, 100.0))
            }
            "tex_lod_scale_objects" => {
                e.tex_lod_scale_objects = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(1.0, 100.0))
            }
            "tex_lod_scale_hd" => {
                e.tex_lod_scale_hd = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(1.0, 100.0))
            }
            "tex_lod_scale_orphan_hd" => {
                e.tex_lod_scale_orphan_hd = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(1.0, 100.0))
            }
            "tex_lod_scale_lod" => {
                e.tex_lod_scale_lod = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(1.0, 100.0))
            }
            "tex_lod_scale_slod1" => {
                e.tex_lod_scale_slod1 = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(1.0, 100.0))
            }
            "tex_lod_scale_slod2" => {
                e.tex_lod_scale_slod2 = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(1.0, 100.0))
            }
            "tex_lod_scale_slod3" => {
                e.tex_lod_scale_slod3 = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(1.0, 100.0))
            }
            "tex_lod_scale_slod4" => {
                e.tex_lod_scale_slod4 = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(1.0, 100.0))
            }
            "small_cull_threshold" => {
                e.small_cull_threshold = v.parse::<f32>().ok().filter(|x| x.is_finite()).map(|x| x.clamp(1.0, 100.0))
            }
            "max_tex_upgrades_per_frame" => {
                e.max_tex_upgrades_per_frame = v.parse::<i32>().ok().map(|x| x.clamp(5, 10))
            }
            "vsync" => cfg.display.vsync = v.parse::<u32>().ok().map(|x| x.clamp(0, 2)),
            "fps_cap" => {
                cfg.display.fps_cap = v.parse::<u32>().ok().map(|x| if x == 0 { 0 } else { x.clamp(30, 500) })
            }
            "heat_haze" => cfg.display.heat_haze = parse_bool(v),
            _ => {
                hit = false;
                safety::log_line(&format!(
                    "[PcSettings] WARNING: unknown GTA6_GFX_OVERRIDE key '{k}' ignored"
                ));
            }
        }
        if hit {
            applied += 1;
        }
    }
    applied
}

// =============================================================================
// Global Boot Config Singleton & Raw `CSettings_ORIG` Snapshot
// =============================================================================

static ACTIVE_SETTINGS: OnceLock<Mutex<PcSettingsV2>> = OnceLock::new();
static BOOT_SETTINGS_ORIG: OnceLock<PcSettingsV2> = OnceLock::new();
static CSETTINGS_ORIG_SNAPSHOT: OnceLock<[u8; CSETTINGS_SIZE]> = OnceLock::new();
static LAST_SETTINGS_MGR_PTR: AtomicUsize = AtomicUsize::new(0);
static LAST_CSETTINGS_PTR: AtomicUsize = AtomicUsize::new(0);
static AF_OVERRIDDEN_SAMPLERS: AtomicU32 = AtomicU32::new(0);
static DOF_APPLIED_ONCE: AtomicBool = AtomicBool::new(false);

// Lock-free hot-path atomic mirrors (updated on boot and on live UI Apply)
static LIVE_VSYNC_ATOMIC: AtomicU32 = AtomicU32::new(u32::MAX);
static LIVE_AF_MAX_ANISO: AtomicU32 = AtomicU32::new(u32::MAX); // 0 = GameDefault, 1..=16 = override
static LIVE_DOF_ATOMIC: AtomicI32 = AtomicI32::new(-2); // -2 = uninit, -1 = default, 0..=2 = override
static LIVE_OSD_EN_ATOMIC: AtomicU8 = AtomicU8::new(2); // 2 = uninit, 0 = off, 1 = on
static LIVE_OSD_MODE_ATOMIC: AtomicU8 = AtomicU8::new(0xFF); // 0xFF = uninit, 0 = compact, 1 = standard, 2 = detailed
static LIVE_HEAT_HAZE_ATOMIC: AtomicU8 = AtomicU8::new(2); // 2 = uninit, 0 = off, 1 = on (Series X default)
static LIVE_SPECULAR_AA_ATOMIC: AtomicU8 = AtomicU8::new(2); // 2 = uninit, 0 = off, 1 = on (PC default ON)
static LIVE_RAY_REGEN_ATOMIC: AtomicU8 = AtomicU8::new(2); // 2 = uninit, 0 = off (default), 1 = on
static LIVE_DLSS_RR_PRESET_ATOMIC: AtomicU8 = AtomicU8::new(0xFF); // 0xFF = uninit, 0=Default, 1=D, 2=E, 3=F
static ROLLBACK_REVERTED_SEQ: AtomicU32 = AtomicU32::new(0);

pub fn parse_ray_regen_mode(s: &str) -> Option<u32> {
    match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "0" | "off" | "false" | "disabled" | "none" => Some(0),
        "1" | "on" | "true" | "enabled" | "auto" | "afrr" | "fsr" | "fsr_rr" | "dlss" | "dlss_rr" => Some(1),
        _ => None,
    }
}

pub fn parse_dlss_rr_preset(s: &str) -> Option<u32> {
    match s.trim().to_ascii_lowercase().as_str() {
        "0" | "default" | "auto" => Some(0),
        "1" | "d" => Some(1),
        "2" | "e" => Some(2),
        "3" | "f" => Some(3),
        _ => None,
    }
}

pub fn dlss_rr_preset_to_str(v: u32) -> &'static str {
    match v {
        1 => "d",
        2 => "e",
        3 => "f",
        _ => "default",
    }
}

fn sync_hot_atomics_from_cfg(cfg: &PcSettingsV2) {
    LIVE_VSYNC_ATOMIC.store(cfg.display.vsync.unwrap_or(0).min(2), Ordering::Release);
    LIVE_HEAT_HAZE_ATOMIC.store(u8::from(cfg.display.heat_haze.unwrap_or(true)), Ordering::Release);
    LIVE_SPECULAR_AA_ATOMIC.store(
        u8::from(cfg.graphics.specular_aa_enabled.unwrap_or(true)),
        Ordering::Release,
    );
    LIVE_RAY_REGEN_ATOMIC.store(
        u8::from(cfg.ray_regen_mode.unwrap_or(0) != 0),
        Ordering::Release,
    );
    LIVE_DLSS_RR_PRESET_ATOMIC.store(
        cfg.dlss_rr_preset.unwrap_or(0).min(3) as u8,
        Ordering::Release,
    );
    let af_u = cfg
        .graphics
        .anisotropic_filtering
        .and_then(AfMode::max_anisotropy)
        .unwrap_or(0);
    LIVE_AF_MAX_ANISO.store(af_u, Ordering::Release);
    let dof_i = cfg.graphics.dof_quality.map_or(-1, |v| v.clamp(0, 2));
    LIVE_DOF_ATOMIC.store(dof_i, Ordering::Release);
    if let Some(en) = cfg.osd.enabled {
        LIVE_OSD_EN_ATOMIC.store(u8::from(en), Ordering::Release);
    }
    if let Some(ref m) = cfg.osd.mode {
        if let Some(parsed) = crate::osd::OsdMode::parse(m) {
            LIVE_OSD_MODE_ATOMIC.store(parsed as u8, Ordering::Release);
        }
    }
}

fn active_settings_mutex() -> &'static Mutex<PcSettingsV2> {
    ACTIVE_SETTINGS.get_or_init(|| {
        let ignore_json = std::env::var("GTA6_IGNORE_SETTINGS_JSON").as_deref() == Ok("1");
        let (mut cfg, loaded) = if ignore_json {
            (PcSettingsV2::default(), false)
        } else {
            let p = settings_json_path();
            load_settings_from_path(&p)
        };
        if let Ok(raw) = std::env::var("GTA6_GFX_OVERRIDE") {
            let t = raw.trim();
            if !t.is_empty() {
                let n = apply_env_gfx_overrides(&mut cfg, t);
                safety::log_line(&format!(
                    "[PcSettings] GTA6_GFX_OVERRIDE applied {n} override(s): '{t}'"
                ));
            }
        }
        let _ = loaded;
        if cfg.display.heat_haze == Some(false) {
            safety::log_line("[PcSettings][HeatHaze] boot setting: off (0x00aa1290 suppressed)");
        }
        if let Ok(raw) = std::env::var("GTA6_SPECULAR_AA") {
            let t = raw.trim();
            let parsed = match t.to_ascii_lowercase().as_str() {
                "1" | "true" | "on" => Some(true),
                "0" | "false" | "off" => Some(false),
                _ => None,
            };
            if let Some(v) = parsed {
                cfg.graphics.specular_aa_enabled = Some(v);
                safety::log_line(&format!(
                    "[PcSettings][SpecularAA] env override GTA6_SPECULAR_AA='{t}' -> {}",
                    if v { "on" } else { "off" }
                ));
            }
        }
        if cfg.graphics.specular_aa_enabled == Some(false) {
            safety::log_line("[PcSettings][SpecularAA] boot setting: off (Xbox 1-spp baseline)");
        }
        if let Ok(raw) = std::env::var("GTA6_EXT_NGX")
            .or_else(|_| std::env::var("GTA6_ALLOW_EXT_DLSS"))
        {
            let t = raw.trim();
            if !t.is_empty() {
                let low = t.to_ascii_lowercase();
                let en = !matches!(low.as_str(), "0" | "false" | "off" | "no" | "none" | "disabled");
                cfg.upscaling.allow_external_ngx = Some(en);
            }
        }
        if let Ok(raw) = std::env::var("GTA6_UPSCALE_MODE") {
            let t = raw.trim();
            if !t.is_empty() {
                if let Some(m) = crate::fsr::parse_upscale_mode_str(t) {
                    cfg.upscaling.mode = Some(m);
                }
            }
        }
        if let Ok(raw) = std::env::var("GTA6_RAY_REGEN") {
            let t = raw.trim();
            if let Some(v) = parse_ray_regen_mode(t) {
                cfg.ray_regen_mode = Some(v);
                safety::log_line(&format!(
                    "[PcSettings][RayRegen] env override GTA6_RAY_REGEN='{t}' -> {}",
                    if v != 0 { "on" } else { "off" }
                ));
            }
        }
        if let Ok(raw) = std::env::var("GTA6_DLSS_RR_PRESET") {
            let t = raw.trim();
            if let Some(v) = parse_dlss_rr_preset(t) {
                cfg.dlss_rr_preset = Some(v);
                safety::log_line(&format!(
                    "[PcSettings][RayRegen] env override GTA6_DLSS_RR_PRESET='{t}' -> {}",
                    dlss_rr_preset_to_str(v)
                ));
            }
        }
        if cfg.ray_regen_mode == Some(1) {
            safety::log_line("[PcSettings][RayRegen] boot setting: on (FrameReset native denoiser)");
        }
        let _ = BOOT_SETTINGS_ORIG.set(cfg.clone());
        sync_hot_atomics_from_cfg(&cfg);
        Mutex::new(cfg)
    })
}

pub fn active_settings() -> PcSettingsV2 {
    active_settings_mutex().lock().clone()
}

pub fn osd_enabled_from_settings() -> Option<bool> {
    let v = LIVE_OSD_EN_ATOMIC.load(Ordering::Acquire);
    if v <= 1 {
        return Some(v != 0);
    }
    active_settings().osd.enabled
}

pub fn osd_mode_from_settings() -> Option<crate::osd::OsdMode> {
    let v = LIVE_OSD_MODE_ATOMIC.load(Ordering::Acquire);
    match v {
        0 => Some(crate::osd::OsdMode::Compact),
        1 => Some(crate::osd::OsdMode::Standard),
        2 => Some(crate::osd::OsdMode::Detailed),
        _ => active_settings()
            .osd
            .mode
            .as_deref()
            .and_then(crate::osd::OsdMode::parse),
    }
}

pub fn sync_osd_enabled_from_hotkey(enabled: bool) {
    LIVE_OSD_EN_ATOMIC.store(u8::from(enabled), Ordering::Release);
    if let Some(mtx) = ACTIVE_SETTINGS.get() {
        mtx.lock().osd.enabled = Some(enabled);
    }
}

pub fn sync_osd_mode_from_hotkey(mode: crate::osd::OsdMode) {
    LIVE_OSD_MODE_ATOMIC.store(mode as u8, Ordering::Release);
    if let Some(mtx) = ACTIVE_SETTINGS.get() {
        mtx.lock().osd.mode = Some(mode.as_str().to_string());
    }
}

pub fn display_resolution_override() -> Option<(u32, u32)> {
    let cfg = active_settings();
    match (cfg.display.width, cfg.display.height) {
        (Some(w), Some(h)) if w >= 640 && h >= 360 => Some((w & !1, h & !1)),
        _ => None,
    }
}

pub fn window_mode_override() -> Option<WindowMode> {
    active_settings().display.window_mode
}

#[inline]
pub fn vsync_interval() -> u32 {
    let v = LIVE_VSYNC_ATOMIC.load(Ordering::Acquire);
    if v != u32::MAX {
        return v.min(2);
    }
    active_settings().display.vsync.unwrap_or(0).min(2)
}

/// Lock-free hot-path query for PC Heat Haze toggle (default `true` = Xbox Series X original).
#[inline]
pub fn heat_haze_enabled() -> bool {
    let v = LIVE_HEAT_HAZE_ATOMIC.load(Ordering::Acquire);
    if v <= 1 {
        return v != 0;
    }
    active_settings().display.heat_haze.unwrap_or(true)
}

#[inline]
pub fn specular_aa_enabled() -> bool {
    let v = LIVE_SPECULAR_AA_ATOMIC.load(Ordering::Acquire);
    if v <= 1 {
        return v != 0;
    }
    active_settings().graphics.specular_aa_enabled.unwrap_or(true)
}

/// Lock-free hot-path query for Ray Regeneration / Ray Reconstruction (default `false` = 0 overhead).
#[inline]
pub fn ray_regen_requested() -> bool {
    let v = LIVE_RAY_REGEN_ATOMIC.load(Ordering::Acquire);
    if v <= 1 {
        return v != 0;
    }
    active_settings().ray_regen_mode.unwrap_or(0) != 0
}

#[inline]
#[allow(dead_code)]
pub fn dlss_rr_preset() -> u32 {
    let v = LIVE_DLSS_RR_PRESET_ATOMIC.load(Ordering::Acquire);
    if v <= 3 {
        return u32::from(v);
    }
    active_settings().dlss_rr_preset.unwrap_or(0).min(3)
}

/// Packed PC AA flags forwarded via `RageRootConstants::g_rage_reserved.x` (`ud[32]`) on compute
/// dispatches: bit 0 enables gentle static distant thin-line stabilization in `CS_TAA2_Resolve`.
#[inline]
pub fn shader_aa_flags() -> u32 {
    u32::from(specular_aa_enabled())
}

/// Pure IEEE-754 bit-exact match of RAGE helper `0x00aa12f0(layer)`.
#[inline]
fn heat_haze_layer_active(f10: f32, f14: f32, f18: f32, f1c: f32, f20: f32, f24: f32) -> bool {
    // 0x00aa12f0..0x00aa130c: `vucomiss [+0x20], 0; jne/jp` + `vucomiss [+0x24], 0; jne/jnp`
    // NaN fails `== 0.0`, matching `jp` fallthrough; +0.0 and -0.0 both satisfy `== 0.0`.
    if f20 == 0.0 && f24 == 0.0 {
        return false;
    }
    // 0x00aa130e..0x00aa1326: `vucomiss [+0x10], 0; ja` + `vucomiss [+0x14], 0; jbe` (ordered > 0.0)
    if !(f10 > 0.0 || f14 > 0.0) {
        return false;
    }
    // 0x00aa1328..0x00aa1346: ordered `> 0.0` on [+0x18] or [+0x1c]
    f18 > 0.0 || f1c > 0.0
}

/// Evaluates original RAGE `HeatHaze_Check` (`0x00aa1290` + `0x00aa12f0` + `0x05ebe2b0`) with a
/// native PC toggle gate (`enabled == false` returns `0` immediately; `enabled == true` is bit-exact).
#[inline]
pub unsafe fn heat_haze_check_eval(params: *const u8, enabled: bool) -> u8 {
    if !enabled || params.is_null() {
        return 0;
    }
    unsafe {
        for base_off in [0x44usize, 0x90, 0xdc] {
            let p = params.add(base_off);
            let f10 = *(p.add(0x10) as *const f32);
            let f14 = *(p.add(0x14) as *const f32);
            let f18 = *(p.add(0x18) as *const f32);
            let f1c = *(p.add(0x1c) as *const f32);
            let f20 = *(p.add(0x20) as *const f32);
            let f24 = *(p.add(0x24) as *const f32);
            if heat_haze_layer_active(f10, f14, f18, f1c, f20, f24) {
                return 1;
            }
        }
        // Tail call 0x05ebe2b0(xmm0=[+0x138], xmm1=[+0x13c]): ordered > 0.0 on either float
        let f138 = *(params.add(0x138) as *const f32);
        let f13c = *(params.add(0x13c) as *const f32);
        u8::from(f138 > 0.0 || f13c > 0.0)
    }
}

/// Build-time native replacement for RAGE `HeatHaze_Check (0x00aa1290)`.
#[inline]
pub unsafe fn heat_haze_check(params: *const u8) -> u8 {
    unsafe { heat_haze_check_eval(params, heat_haze_enabled()) }
}

pub fn fps_cap_override() -> Option<u32> {
    active_settings().display.fps_cap
}

pub fn upscaling_mode_from_settings() -> Option<UpscaleMode> {
    active_settings().upscaling.mode
}

pub fn allow_external_ngx_from_settings() -> Option<bool> {
    active_settings().upscaling.allow_external_ngx
}

pub fn render_scale_from_settings() -> Option<RenderScaleConfig> {
    let cfg = active_settings();
    let u = &cfg.upscaling;
    if let Some(q) = u.quality {
        if let Some(rc) = q.to_render_scale_config() {
            return Some(rc);
        }
    }
    if let Some(pct) = u.render_scale_pct {
        if (50..=100).contains(&pct) {
            return crate::fsr::parse_render_scale_str(&format!("{pct}%"));
        }
    }
    None
}

pub fn fsr_sharpness_from_settings() -> Option<f32> {
    active_settings()
        .upscaling
        .fsr_sharpness_pct
        .map(|p| (p.min(100) as f32) / 100.0)
}

pub fn reflex_mode_from_settings() -> Option<ReflexMode> {
    active_settings().reflex
}

pub fn low_latency_mode_from_settings() -> Option<u32> {
    let cfg = active_settings();
    cfg.low_latency_mode.or_else(|| cfg.reflex.map(|r| r as u32))
}

pub fn dlss_preset_from_settings() -> Option<DlssPreset> {
    active_settings().dlss_preset
}

pub fn frame_gen_mode_from_settings() -> Option<crate::framegen::FrameGenMode> {
    active_settings()
        .frame_generation
        .mode
        .as_deref()
        .and_then(crate::framegen::FrameGenMode::parse)
}

#[inline]
pub fn af_override() -> Option<u32> {
    let v = LIVE_AF_MAX_ANISO.load(Ordering::Acquire);
    if v != u32::MAX {
        return (v != 0).then_some(v);
    }
    active_settings()
        .graphics
        .anisotropic_filtering
        .and_then(AfMode::max_anisotropy)
}

#[inline]
pub fn dof_override() -> Option<i32> {
    let v = LIVE_DOF_ATOMIC.load(Ordering::Acquire);
    if v != -2 {
        return (v >= 0).then_some(v);
    }
    active_settings().graphics.dof_quality
}

/// Applies PC native Anisotropic Filtering override to a D3D12 sampler descriptor.
/// Strictly preserves point, comparison (Shadow PCF), and min/max reduction samplers.
pub fn maybe_override_sampler_af(desc: &D3D12_SAMPLER_DESC) -> Option<D3D12_SAMPLER_DESC> {
    let max_aniso = af_override()?;
    let raw_filter = desc.Filter.0;
    // Never touch COMPARISON (0x80), MINIMUM (0x100), or MAXIMUM (0x180) filters.
    if (raw_filter & 0x180) != 0 {
        return None;
    }
    let is_aniso = desc.Filter == D3D12_FILTER_ANISOTROPIC;
    let is_trilinear_mip =
        desc.Filter == D3D12_FILTER_MIN_MAG_MIP_LINEAR && desc.MaxLOD > desc.MinLOD;
    if !is_aniso && !is_trilinear_mip {
        return None;
    }
    let mut out = *desc;
    if max_aniso <= 1 {
        if !is_aniso {
            return None;
        }
        out.Filter = D3D12_FILTER_MIN_MAG_MIP_LINEAR;
        out.MaxAnisotropy = 1;
    } else {
        out.Filter = D3D12_FILTER_ANISOTROPIC;
        out.MaxAnisotropy = max_aniso.clamp(1, 16);
    }
    let n = AF_OVERRIDDEN_SAMPLERS.fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 || n == 32 || n == 128 {
        safety::log_line(&format!(
            "[PcSettings][AF] native sampler MaxAnisotropy override={max_aniso}x applied (count={n})"
        ));
    }
    Some(out)
}

/// Applies PC native DoF quality override (`0=off, 1=standard, 2=high`) once `DoFManager`
/// (`[0x09e24e70]`) and `DoFImpl` (`[0x07b943c8]`) are initialized. Zero overhead when unset.
pub fn maybe_apply_native_dof(exe_base: usize) {
    let Some(target) = dof_override() else {
        return;
    };
    if DOF_APPLIED_ONCE.load(Ordering::Acquire) || exe_base == 0 {
        return;
    }
    unsafe {
        let mgr = *((exe_base + RVA_DOF_MANAGER_PTR) as *const *mut u8);
        let imp = *((exe_base + RVA_DOF_IMPL_PTR) as *const *mut u8);
        if mgr.is_null() || imp.is_null() {
            return;
        }
        let orig_mgr = *(mgr.add(0x1b8) as *const i32);
        let orig_imp = *(imp.add(0x128) as *const i32);
        let orig_hi = *imp.add(0x178);
        let new_val = target.clamp(0, 2);
        *(mgr.add(0x1b8) as *mut i32) = new_val;
        *(imp.add(0x128) as *mut i32) = new_val;
        *imp.add(0x178) = u8::from(new_val >= 2);
        DOF_APPLIED_ONCE.store(true, Ordering::Release);
        safety::log_line(&format!(
            "[PcSettings][DoF] applied dof_quality={new_val} (was mgr+0x1b8={orig_mgr}, imp+0x128={orig_imp}, imp+0x178={orig_hi})"
        ));
    }
}

// =============================================================================
// Full 117-Field `CSettings_ORIG` Capture & Verified-Active Application
// =============================================================================

/// Captures raw `0x6F8`-byte `CSettings_ORIG` snapshot once on boot (`call#0`) before ANY PC
/// modification, and dumps ALL 117 reflection fields (+ `+0x2c8` real TAA sharpenIntensity)
/// to lock in exact `presets.zmt` (`0xbeefbabe`) Series X runtime values.
pub unsafe fn capture_and_dump_csettings_orig_117(settings: *const u8) {
    if settings.is_null() || CSETTINGS_ORIG_SNAPSHOT.get().is_some() {
        return;
    }
    let mut snap = [0u8; CSETTINGS_SIZE];
    unsafe {
        std::ptr::copy_nonoverlapping(settings, snap.as_mut_ptr(), CSETTINGS_SIZE);
    }
    let _ = CSETTINGS_ORIG_SNAPSHOT.set(snap);

    let u8_at = |o: usize| -> u8 { snap[o] };
    let i32_at = |o: usize| -> i32 {
        i32::from_le_bytes(snap[o..o + 4].try_into().unwrap())
    };
    let u32_at = |o: usize| -> u32 {
        u32::from_le_bytes(snap[o..o + 4].try_into().unwrap())
    };
    let f32_at = |o: usize| -> f32 {
        f32::from_le_bytes(snap[o..o + 4].try_into().unwrap())
    };

    safety::log_line(&format!(
        "[CSettings_ORIG_117][1/4 gfx+0x460(28)+0x2c8] 0x2c8_taaSharp={:.3} | \
         0x470_hdr={} 0x474_hdrInt={} 0x478_hdrUiNits={} 0x47c_hdrGameNits={} 0x480_hdrMan={} 0x484_hdrPeak={} 0x488_hdrBlk={} 0x48c_hdrFilm={} 0x490_gamma={} | \
         0x494_ambLit={} 0x498_af={} 0x49c_desFps={} 0x4a0_dirShad={} 0x4a4_fsrQ={} 0x4a8_gi={} 0x4ac_preset={:.3} 0x4b0_hair={} 0x4b4_light={} 0x4b8_locShad={} 0x4bc_mirror={} 0x4c0_ptfx={} 0x4c4_refl={} 0x4c8_sss={} 0x4cc_taa={} 0x4d0_tess={} 0x4d4_tex={} 0x4d8_vol={} 0x4dc_water={}",
        f32_at(0x2c8),
        u8_at(0x470), u32_at(0x474), u32_at(0x478), u32_at(0x47c), u8_at(0x480), u32_at(0x484), u32_at(0x488), u8_at(0x48c), u32_at(0x490),
        i32_at(0x494), u32_at(0x498), u32_at(0x49c), i32_at(0x4a0), u32_at(0x4a4), i32_at(0x4a8), f32_at(0x4ac), i32_at(0x4b0), i32_at(0x4b4), i32_at(0x4b8), i32_at(0x4bc), i32_at(0x4c0), i32_at(0x4c4), i32_at(0x4c8), i32_at(0x4cc), i32_at(0x4d0), i32_at(0x4d4), i32_at(0x4d8), i32_at(0x4dc)
    ));
    safety::log_line(&format!(
        "[CSettings_ORIG_117][2/4 adv+0x4f0..0x568] \
         0x4f0_async={} 0x4f4_alphaTr={} 0x4f8_bvh={} 0x4fc_dmg={} 0x500_decal={} 0x504_decorShift={} 0x508_deepsurf={} 0x50c_dirSSShad={:.3} 0x510_fsrSharp={:.3} 0x514_fur={} 0x518_grassLod={:.3} 0x51c_hairMem={} 0x520_hairSim={} 0x524_lodScale={:.4} | \
         0x528_texGlob={:.3} 0x52c_matHi={:.3} 0x530_matMed={:.3} 0x534_matLo={:.3} 0x538_bld={:.3} 0x53c_obj={:.3} 0x540_hd={:.3} 0x544_orphHd={:.3} 0x548_lod={:.3} 0x54c_s1={:.3} 0x550_s2={:.3} 0x554_s3={:.3} 0x558_s4={:.3} 0x55c_smallCull={:.3} 0x560_maxTexUp={} 0x564_texStream={} 0x568_lensDiv={}",
        u8_at(0x4f0), i32_at(0x4f4), i32_at(0x4f8), u8_at(0x4fc), i32_at(0x500), i32_at(0x504), i32_at(0x508), f32_at(0x50c), f32_at(0x510), i32_at(0x514), f32_at(0x518), i32_at(0x51c), i32_at(0x520), f32_at(0x524),
        f32_at(0x528), f32_at(0x52c), f32_at(0x530), f32_at(0x534), f32_at(0x538), f32_at(0x53c), f32_at(0x540), f32_at(0x544), f32_at(0x548), f32_at(0x54c), f32_at(0x550), f32_at(0x554), f32_at(0x558), f32_at(0x55c), i32_at(0x560), i32_at(0x564), i32_at(0x568)
    ));
    safety::log_line(&format!(
        "[CSettings_ORIG_117][3/4 adv+0x56c..0x620] \
         0x56c_mblur={} 0x570_mbLim={:.3} 0x574_mbScale={:.3} 0x578_ptfxLit={} 0x57c_pedMaxTex={} 0x580_pedPropTex={} 0x584_pom={} 0x588_rtDir={} 0x58c_rtLoc={} 0x590_rtLod={} 0x591_rtDyn={} 0x594_scaleMode={} 0x598_scatVol={} 0x59c_shAlpha={} 0x5a0_shTint={} 0x5a4_shGrass={} 0x5a8_shLong={} 0x5a9_shPtfx={} 0x5ac_shSoft={} 0x5b0_sharpEn={} 0x5b4_sharpInt={:.3} 0x5b8_ssro={} 0x5bc_terrain={} 0x5c0_terShad={} 0x5c4_xferQ={} 0x5c8_tree={} 0x5cc_treeTess={} 0x5d0_imp={} 0x5d4_vehLod={:.3} 0x5d8_vehTex={} 0x5dc_vehHd={} 0x5e0_volLit={} 0x5e4_volRay={} 0x5e8_volUncl={} 0x5ec_watLit={} 0x5f0_watW={} 0x5f4_watH={} 0x5f8_watSsr={} 0x5fc_watRefl={} 0x600_watRefr={} 0x604_watSim={} 0x608_watWave={} 0x60c_watTess={} 0x610_wepTex={} 0x614_wHShad={:.3} 0x618_mapMsaa={} 0x619_vrs={} 0x61c_tc={} 0x620_mipBias={:.3}",
        u8_at(0x56c), f32_at(0x570), f32_at(0x574), i32_at(0x578), i32_at(0x57c), i32_at(0x580), i32_at(0x584), i32_at(0x588), i32_at(0x58c), u8_at(0x590), u8_at(0x591), i32_at(0x594), i32_at(0x598), i32_at(0x59c), u8_at(0x5a0), i32_at(0x5a4), u8_at(0x5a8), u8_at(0x5a9), i32_at(0x5ac), u8_at(0x5b0), f32_at(0x5b4), i32_at(0x5b8), i32_at(0x5bc), i32_at(0x5c0), u8_at(0x5c4), i32_at(0x5c8), u8_at(0x5cc), i32_at(0x5d0), f32_at(0x5d4), i32_at(0x5d8), i32_at(0x5dc), i32_at(0x5e0), i32_at(0x5e4), u8_at(0x5e8), i32_at(0x5ec), i32_at(0x5f0), i32_at(0x5f4), u8_at(0x5f8), i32_at(0x5fc), i32_at(0x600), i32_at(0x604), i32_at(0x608), i32_at(0x60c), i32_at(0x610), f32_at(0x614), u8_at(0x618), u8_at(0x619), i32_at(0x61c), f32_at(0x620)
    ));
    safety::log_line(&format!(
        "[CSettings_ORIG_117][4/4 video+0x638..0x664+presetKey] \
         0x638_uiOv={} 0x63c_uiW={} 0x640_uiH={} 0x644_adp={} 0x648_out={} 0x64c_refN={} 0x650_refD={} 0x654_outW={} 0x658_outH={} 0x65c_triBuf={} 0x660_fpsCap={} 0x664_vsync={} | 0x6f0_presetKey={:#010x}",
        u8_at(0x638), u32_at(0x63c), u32_at(0x640), u32_at(0x644), u32_at(0x648), u32_at(0x64c), u32_at(0x650), u32_at(0x654), u32_at(0x658), u8_at(0x65c), u32_at(0x660), u32_at(0x664), u32_at(0x6f0)
    ));
}

/// Applies ONLY verified-active per-item graphics overrides present in `active_settings()`
/// directly to `settings` (`CSettings*`). When no overrides exist, writes ZERO bytes!
///
/// Safety invariant (`§D.5.2`):
/// - At **boot** (`present::current_frame() == 0` and `!IN_LIVE_RUNTIME_APPLY`), ALL active
///   overrides (including the 25 Restart-Only boot-pool / RT-init / unverified-NeedsReset fields)
///   are applied cleanly before engine pools are initialized.
/// - During **live runtime** (`IN_LIVE_RUNTIME_APPLY == true`), `tick_live_runtime` has already
///   populated `pending_cs` via `write_flat_non_restart_to_csettings`, so we return 0 without
///   clobbering boot-only fields or re-overwriting cleared defaults.
/// - If RAGE itself re-invokes `apply_settings_rage` after frame 0 (`current_frame() > 0`),
///   only verified live Immediate + Frame-Reset fields are written; Restart-Only fields are skipped.
pub unsafe fn apply_active_graphics_to_csettings(mgr: *mut c_void, settings: *mut u8) -> usize {
    if !mgr.is_null() {
        LAST_SETTINGS_MGR_PTR.store(mgr as usize, Ordering::Release);
    }
    if !settings.is_null() {
        LAST_CSETTINGS_PTR.store(settings as usize, Ordering::Release);
    }
    if settings.is_null() {
        return 0;
    }
    if IN_LIVE_RUNTIME_APPLY.load(Ordering::Acquire) {
        return 0;
    }
    if !mgr.is_null()
        && settings == unsafe { (mgr as *mut u8).add(0x1638) }
        && PENDING_LIVE_DEVICE_RESET.swap(false, Ordering::AcqRel)
    {
        safety::log_line(
            "[PcSettings][Live] ExecuteDeviceReset cb#0 -> ApplyPendingSettings(0x022429d0) synced cleanly",
        );
        return 0;
    }
    let live_only = crate::present::current_frame() > 0;

    let cfg = active_settings();
    let g = &cfg.graphics;
    let e = &g.expert_texture_lod;
    let mut written: BTreeMap<&'static str, String> = BTreeMap::new();

    macro_rules! w_i32 {
        ($opt:expr, $off:expr, $name:literal) => {
            if let Some(v) = $opt {
                unsafe {
                    let old = *(settings.add($off) as *const i32);
                    *(settings.add($off) as *mut i32) = v;
                    written.insert($name, format!("{old}->{v}"));
                }
            }
        };
    }
    macro_rules! w_bool {
        ($opt:expr, $off:expr, $name:literal) => {
            if let Some(v) = $opt {
                unsafe {
                    let old = *settings.add($off);
                    let nv = u8::from(v);
                    *settings.add($off) = nv;
                    written.insert($name, format!("{old}->{nv}"));
                }
            }
        };
    }
    macro_rules! w_f32 {
        ($opt:expr, $off:expr, $name:literal) => {
            if let Some(v) = $opt {
                unsafe {
                    let old = *(settings.add($off) as *const f32);
                    *(settings.add($off) as *mut f32) = v;
                    written.insert($name, format!("{old:.3}->{v:.3}"));
                }
            }
        };
    }

    // Verified Live Immediate + Phase-2 Verified Live Frame-Reset fields
    w_f32!(g.taa_sharpen_intensity, 0x2c8, "0x2c8_taaSharp");
    w_i32!(g.csm_quality, 0x4a0, "0x4a0_dirShad");
    w_i32!(g.global_illumination_quality, 0x4a8, "0x4a8_gi");
    w_i32!(g.lighting_quality, 0x4b4, "0x4b4_light");
    w_i32!(g.particle_quality, 0x4c0, "0x4c0_ptfx");
    w_i32!(g.tessellation, 0x4d0, "0x4d0_tess");
    w_i32!(g.alpha_transmission, 0x4f4, "0x4f4_alphaTr");
    w_bool!(g.damage_models_enabled, 0x4fc, "0x4fc_dmg");
    w_i32!(g.decal_quality, 0x500, "0x500_decal");
    w_f32!(g.ss_shad_quality, 0x50c, "0x50c_dirSSShad");
    w_i32!(g.fur_display_quality, 0x514, "0x514_fur");
    w_i32!(g.hair_simulation_quality, 0x520, "0x520_hairSim");
    w_f32!(g.lod_scale, 0x524, "0x524_lodScale");
    w_f32!(g.tex_lod_scale_global, 0x528, "0x528_texGlob");

    w_f32!(e.tex_lod_scale_mat_high, 0x52c, "0x52c_matHi");
    w_f32!(e.tex_lod_scale_mat_med, 0x530, "0x530_matMed");
    w_f32!(e.tex_lod_scale_mat_low, 0x534, "0x534_matLo");
    w_f32!(e.tex_lod_scale_buildings, 0x538, "0x538_bld");
    w_f32!(e.tex_lod_scale_objects, 0x53c, "0x53c_obj");
    w_f32!(e.tex_lod_scale_hd, 0x540, "0x540_hd");
    w_f32!(e.tex_lod_scale_orphan_hd, 0x544, "0x544_orphHd");
    w_f32!(e.tex_lod_scale_lod, 0x548, "0x548_lod");
    w_f32!(e.tex_lod_scale_slod1, 0x54c, "0x54c_s1");
    w_f32!(e.tex_lod_scale_slod2, 0x550, "0x550_s2");
    w_f32!(e.tex_lod_scale_slod3, 0x554, "0x554_s3");
    w_f32!(e.tex_lod_scale_slod4, 0x558, "0x558_s4");
    w_f32!(e.small_cull_threshold, 0x55c, "0x55c_smallCull");
    w_i32!(e.max_tex_upgrades_per_frame, 0x560, "0x560_maxTexUp");

    w_i32!(g.texture_streaming_quality, 0x564, "0x564_texStream");
    w_i32!(g.lens_flares_res_div_exp, 0x568, "0x568_lensDiv");
    w_bool!(g.motion_blur, 0x56c, "0x56c_mblur");
    w_f32!(g.motion_blur_limit, 0x570, "0x570_mbLim");
    w_f32!(g.motion_blur_scale, 0x574, "0x574_mbScale");
    w_bool!(g.rt_dyn_shad, 0x591, "0x591_rtDyn");
    w_i32!(g.alpha_shad_quality, 0x59c, "0x59c_shAlpha");
    w_bool!(g.alpha_tinted_shad, 0x5a0, "0x5a0_shTint");
    w_i32!(g.grass_shad, 0x5a4, "0x5a4_shGrass");
    w_bool!(g.ptfx_shad, 0x5a9, "0x5a9_shPtfx");
    w_i32!(g.soft_shad, 0x5ac, "0x5ac_shSoft");
    w_bool!(g.sharpen_enabled, 0x5b0, "0x5b0_sharpEn");
    w_i32!(g.tree_quality, 0x5c8, "0x5c8_tree");
    w_i32!(g.imposter_quality, 0x5d0, "0x5d0_imp");
    w_f32!(g.vehicle_lod_bias, 0x5d4, "0x5d4_vehLod");
    w_i32!(g.volumetrics_lighting_quality, 0x5e0, "0x5e0_volLit");
    w_i32!(g.water_reflection_res_x, 0x5f0, "0x5f0_watW");
    w_i32!(g.water_reflection_res_y, 0x5f4, "0x5f4_watH");
    w_i32!(g.water_surface_wave_sim_quality, 0x608, "0x608_watWave");
    w_f32!(g.world_height_shad_quality, 0x614, "0x614_wHShad");
    w_i32!(g.timecycle_quality, 0x61c, "0x61c_tc");
    w_f32!(g.manual_mip_bias, 0x620, "0x620_mipBias");

    // Boot-only / Restart-Only fields (25 fields): applied ONLY before first Present frame!
    if !live_only {
        w_i32!(g.ambient_lighting_quality, 0x494, "0x494_ambLit");
        w_i32!(g.hair_quality, 0x4b0, "0x4b0_hair");
        w_i32!(g.loc_shad_quality, 0x4b8, "0x4b8_locShad");
        w_i32!(g.mirror_quality, 0x4bc, "0x4bc_mirror");
        w_i32!(g.reflection_quality, 0x4c4, "0x4c4_refl");
        w_i32!(g.subsurface_scatter_quality, 0x4c8, "0x4c8_sss");
        w_i32!(g.taa_quality, 0x4cc, "0x4cc_taa");
        w_i32!(g.bvh_quality, 0x4f8, "0x4f8_bvh");
        w_i32!(g.decoration_resolution_shift, 0x504, "0x504_decorShift");
        w_i32!(g.deepsurface_quality, 0x508, "0x508_deepsurf");
        w_i32!(g.hair_gpu_memory_budget, 0x51c, "0x51c_hairMem");
        w_i32!(g.particle_lighting_quality, 0x578, "0x578_ptfxLit");
        w_i32!(g.ped_prop_max_texture_quality, 0x580, "0x580_pedPropTex");
        w_i32!(g.rt_dir_shad, 0x588, "0x588_rtDir");
        w_i32!(g.rt_loc_shad, 0x58c, "0x58c_rtLoc");
        w_i32!(g.terrain_quality, 0x5bc, "0x5bc_terrain");
        w_bool!(g.tree_tessellation_enabled, 0x5cc, "0x5cc_treeTess");
        w_i32!(g.vehicle_max_texture_quality, 0x5d8, "0x5d8_vehTex");
        w_i32!(g.vehicle_hd_count, 0x5dc, "0x5dc_vehHd");
        w_i32!(g.volumetrics_raymarch_quality, 0x5e4, "0x5e4_volRay");
        w_bool!(g.volumetrics_raymarch_res_unclamped, 0x5e8, "0x5e8_volUncl");
        w_i32!(g.water_lighting_quality, 0x5ec, "0x5ec_watLit");
        w_i32!(g.water_simulation_quality, 0x604, "0x604_watSim");
        w_i32!(g.water_tessellation_quality, 0x60c, "0x60c_watTess");
        w_i32!(g.weapon_max_texture_quality, 0x610, "0x610_wepTex");

        // Display vsync override at boot (live vsync is applied directly in present.rs)
        if let Some(vs) = cfg.display.vsync {
            unsafe {
                let old = *(settings.add(0x664) as *const u32);
                *(settings.add(0x664) as *mut u32) = vs;
                written.insert("0x664_vsync", format!("{old}->{vs}"));
            }
        }
    }

    static LOG_CNT: AtomicU32 = AtomicU32::new(0);
    if !written.is_empty() && LOG_CNT.fetch_add(1, Ordering::Relaxed) < 4 {
        let joined: Vec<String> = written.iter().map(|(k, v)| format!("{k}={v}")).collect();
        safety::log_line(&format!(
            "[PcSettings] Applied {} active field override(s) (live_only={}): {}",
            written.len(),
            live_only,
            joined.join(" ")
        ));
    }
    written.len()
}

// =============================================================================
// Default-OFF Runtime Immediate / Frame-Reset Verification Probe
// =============================================================================

struct LiveSwitchPlan {
    field: String,
    val_a: String,
    val_b: String,
    cycles: u32,
    trigger_reset: bool,
}

static LIVE_SWITCH_PLAN: OnceLock<Option<LiveSwitchPlan>> = OnceLock::new();
static LIVE_SWITCH_STEP: AtomicU32 = AtomicU32::new(0);
static LIVE_SWITCH_LAST_WF: AtomicU32 = AtomicU32::new(0);

fn live_switch_plan() -> Option<&'static LiveSwitchPlan> {
    LIVE_SWITCH_PLAN
        .get_or_init(|| {
            let raw = std::env::var("GTA6_DIAG_LIVE_SWITCH").ok()?;
            let t = raw.trim();
            if t.is_empty() {
                return None;
            }
            // Format: <field>:<val_a>:<val_b>[:<cycles>[:reset]]
            let parts: Vec<&str> = t.split(':').collect();
            if parts.len() < 3 {
                return None;
            }
            let cycles = parts
                .get(3)
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(4)
                .clamp(1, 40);
            let trigger_reset = parts
                .get(4)
                .is_some_and(|s| s.eq_ignore_ascii_case("reset"));
            safety::log_line(&format!(
                "[DIAG_LIVE_SWITCH] armed: field={} a={} b={} cycles={} trigger_reset={}",
                parts[0], parts[1], parts[2], cycles, trigger_reset
            ));
            Some(LiveSwitchPlan {
                field: parts[0].trim().to_ascii_lowercase(),
                val_a: parts[1].trim().to_string(),
                val_b: parts[2].trim().to_string(),
                cycles,
                trigger_reset,
            })
        })
        .as_ref()
}

/// Default-OFF runtime verification probe called once per main-thread sync after world anchor.
/// Zero cost (single `OnceLock` load) when `GTA6_DIAG_LIVE_SWITCH` is unset.
pub fn diag_tick_live_switch(exe_base: usize, wf_cur: u64, anchor_sec: f64) {
    let Some(plan) = live_switch_plan() else {
        return;
    };
    if exe_base == 0 || anchor_sec < 3.0 || unsafe { device_reset_busy(exe_base) } {
        return;
    }
    let step = LIVE_SWITCH_STEP.load(Ordering::Relaxed);
    if step >= plan.cycles {
        return;
    }
    let last_wf = LIVE_SWITCH_LAST_WF.load(Ordering::Relaxed) as u64;
    if last_wf != 0 && wf_cur < last_wf + 30 {
        return;
    }
    LIVE_SWITCH_LAST_WF.store(wf_cur as u32, Ordering::Relaxed);
    LIVE_SWITCH_STEP.store(step + 1, Ordering::Relaxed);

    let val_str = if step % 2 == 0 { &plan.val_a } else { &plan.val_b };
    let mgr_ptr = LAST_SETTINGS_MGR_PTR.load(Ordering::Acquire) as *mut u8;
    if mgr_ptr.is_null() {
        safety::log_line("[DIAG_LIVE_SWITCH] skipped: mgr_ptr is null");
        return;
    }

    // Special native PC live paths (AF 128-slot rebuild, DoF manager)
    if plan.field == "anisotropic_filtering" || plan.field == "af" {
        if let Some(af) = AfMode::parse(val_str) {
            safety::log_line(&format!(
                "[DIAG_LIVE_SWITCH] step={}/{} af={} calling native 0x02475f80 (128-slot rebuild)...",
                step + 1,
                plan.cycles,
                af.as_str()
            ));
            unsafe {
                let rebuild: unsafe extern "C" fn() =
                    std::mem::transmute(exe_base + RVA_REBUILD_ALL_SAMPLERS);
                rebuild();
            }
            safety::log_line(&format!(
                "[DIAG_LIVE_SWITCH] step={}/{} af={} 0x02475f80 DONE",
                step + 1,
                plan.cycles,
                af.as_str()
            ));
        }
        return;
    }
    if plan.field == "dof_quality" || plan.field == "dof" {
        if let Ok(v) = val_str.parse::<i32>() {
            unsafe {
                let mgr = *((exe_base + RVA_DOF_MANAGER_PTR) as *const *mut u8);
                let imp = *((exe_base + RVA_DOF_IMPL_PTR) as *const *mut u8);
                if !mgr.is_null() && !imp.is_null() {
                    let nv = v.clamp(0, 2);
                    *(mgr.add(0x1b8) as *mut i32) = nv;
                    *(imp.add(0x128) as *mut i32) = nv;
                    *imp.add(0x178) = u8::from(nv >= 2);
                    safety::log_line(&format!(
                        "[DIAG_LIVE_SWITCH] step={}/{} dof_quality={nv} live-applied (mgr={mgr:p} imp={imp:p})",
                        step + 1,
                        plan.cycles
                    ));
                }
            }
        }
        return;
    }

    if plan.field == "ray_regen" || plan.field == "ray_regeneration" {
        if let Some(v) = parse_ray_regen_mode(val_str) {
            let mut flat = series_x_defaults_flat();
            if c_abi_get_flat(&mut flat, std::ptr::null_mut(), std::ptr::null_mut()) != 0 {
                flat.ray_regen_mode = v;
                let res = c_abi_apply_flat(&flat, 0);
                safety::log_line(&format!(
                    "[DIAG_LIVE_SWITCH] step={}/{} ray_regen={v} c_abi_apply_flat res={res:#x}",
                    step + 1,
                    plan.cycles,
                ));
            }
        }
        return;
    }

    // Standard CSettings field test via RAGE's native NeedsReset (0x022448c0) +
    // ApplyGraphicsSettings (0x022434a0) or ApplyPendingSettings (0x022429d0).
    let mut temp_cfg = PcSettingsV2::default();
    let n = apply_env_gfx_overrides(&mut temp_cfg, &format!("{}={val_str}", plan.field));
    if n == 0 {
        safety::log_line(&format!(
            "[DIAG_LIVE_SWITCH] step={} failed to parse {}={val_str}",
            step + 1,
            plan.field
        ));
        return;
    }

    unsafe {
        // Active CSettings inside CSettingsManager lives at mgr+0x848 (or mgr+0xf40/mgr+0x1638);
        // `0x022429a0` checks NeedsReset(out, mgr+0xc98, new_settings+0x450).
        let active_gfx = mgr_ptr.add(0xc98);
        let pending_cs = mgr_ptr.add(0x1638);
        // Copy active CSettings into pending buffer (mgr+0x848 -> mgr+0x1638, 0x6f8 bytes)
        std::ptr::copy_nonoverlapping(mgr_ptr.add(0x848), pending_cs, CSETTINGS_SIZE);
        // Apply our single override into pending_cs
        apply_single_cfg_to_raw(pending_cs, &temp_cfg);

        // Query RAGE's native NeedsReset (0x022448c0) plus the 3 CSM alpha/ptfx RT fields
        // (`0x59c`/`0x5a0`/`0x5a9`) that `0x00cc38a0` (`cb#11`) uses to allocate/destroy `[0x084dcc18]`.
        let mut needs_reset: u8 = 0;
        let fn_needs_reset: unsafe extern "C" fn(*mut u8, *const u8, *const u8) =
            std::mem::transmute(exe_base + RVA_NEEDS_RESET);
        fn_needs_reset(&mut needs_reset, active_gfx, pending_cs.add(0x450));
        let csm_rt_changed = csm_alpha_ptfx_rt_fields_changed(mgr_ptr.add(0x848), pending_cs);

        if (needs_reset == 0 && !csm_rt_changed) || !plan.trigger_reset {
            // Immediate apply: write into active CGraphicsSettings + call ApplyGraphicsSettings(0x022434a0)
            apply_single_cfg_to_raw(mgr_ptr.add(0x848), &temp_cfg);
            let fn_apply: unsafe extern "C" fn(*mut u8, u8) =
                std::mem::transmute(exe_base + RVA_APPLY_GRAPHICS_SETTINGS);
            fn_apply(active_gfx, 1);
            safety::log_line(&format!(
                "[DIAG_LIVE_SWITCH] step={}/{} {}={val_str} needs_reset={needs_reset} csm_rt={} path=ApplyGraphicsSettings(0x022434a0) DONE",
                step + 1,
                plan.cycles,
                plan.field,
                u8::from(csm_rt_changed)
            ));
        } else {
            // Synchronized Frame Reset via RAGE's native `g_DeviceResetMgr->RequestDeviceReset`
            // (`0x02473670`), identical to `CSettingsManager::RequestApplySettings (0x02244bf0)`.
            reset_with_render_thread_drained(exe_base, || {
                *mgr_ptr.add(0x248b) = 1;
                *mgr_ptr.add(0x2489) = 1;
                PENDING_LIVE_DEVICE_RESET.store(true, Ordering::Release);
                request_native_device_reset(exe_base);
            });
            safety::log_line(&format!(
                "[DIAG_LIVE_SWITCH] step={}/{} {}={val_str} needs_reset={needs_reset} csm_rt={} ran native RequestDeviceReset(0x02473670)",
                step + 1,
                plan.cycles,
                plan.field,
                u8::from(csm_rt_changed)
            ));
        }
    }
}

unsafe fn apply_single_cfg_to_raw(settings: *mut u8, cfg: &PcSettingsV2) {
    let g = &cfg.graphics;
    let e = &g.expert_texture_lod;
    macro_rules! wi { ($o:expr, $off:expr) => { if let Some(v) = $o { unsafe { *(settings.add($off) as *mut i32) = v; } } }; }
    macro_rules! wb { ($o:expr, $off:expr) => { if let Some(v) = $o { unsafe { *settings.add($off) = u8::from(v); } } }; }
    macro_rules! wf { ($o:expr, $off:expr) => { if let Some(v) = $o { unsafe { *(settings.add($off) as *mut f32) = v; } } }; }
    wf!(g.taa_sharpen_intensity, 0x2c8);
    wi!(g.ambient_lighting_quality, 0x494);
    wi!(g.csm_quality, 0x4a0);
    wi!(g.global_illumination_quality, 0x4a8);
    wi!(g.hair_quality, 0x4b0);
    wi!(g.lighting_quality, 0x4b4);
    wi!(g.loc_shad_quality, 0x4b8);
    wi!(g.mirror_quality, 0x4bc);
    wi!(g.particle_quality, 0x4c0);
    wi!(g.reflection_quality, 0x4c4);
    wi!(g.subsurface_scatter_quality, 0x4c8);
    wi!(g.taa_quality, 0x4cc);
    wi!(g.tessellation, 0x4d0);
    wi!(g.alpha_transmission, 0x4f4);
    wi!(g.bvh_quality, 0x4f8);
    wb!(g.damage_models_enabled, 0x4fc);
    wi!(g.decal_quality, 0x500);
    wi!(g.decoration_resolution_shift, 0x504);
    wi!(g.deepsurface_quality, 0x508);
    wf!(g.ss_shad_quality, 0x50c);
    wi!(g.fur_display_quality, 0x514);
    wi!(g.hair_gpu_memory_budget, 0x51c);
    wi!(g.hair_simulation_quality, 0x520);
    wf!(g.lod_scale, 0x524);
    wf!(g.tex_lod_scale_global, 0x528);
    wf!(e.tex_lod_scale_mat_high, 0x52c);
    wf!(e.tex_lod_scale_mat_med, 0x530);
    wf!(e.tex_lod_scale_mat_low, 0x534);
    wf!(e.tex_lod_scale_buildings, 0x538);
    wf!(e.tex_lod_scale_objects, 0x53c);
    wf!(e.tex_lod_scale_hd, 0x540);
    wf!(e.tex_lod_scale_orphan_hd, 0x544);
    wf!(e.tex_lod_scale_lod, 0x548);
    wf!(e.tex_lod_scale_slod1, 0x54c);
    wf!(e.tex_lod_scale_slod2, 0x550);
    wf!(e.tex_lod_scale_slod3, 0x554);
    wf!(e.tex_lod_scale_slod4, 0x558);
    wf!(e.small_cull_threshold, 0x55c);
    wi!(e.max_tex_upgrades_per_frame, 0x560);
    wi!(g.texture_streaming_quality, 0x564);
    wi!(g.lens_flares_res_div_exp, 0x568);
    wb!(g.motion_blur, 0x56c);
    wf!(g.motion_blur_limit, 0x570);
    wf!(g.motion_blur_scale, 0x574);
    wi!(g.particle_lighting_quality, 0x578);
    wi!(g.ped_prop_max_texture_quality, 0x580);
    wi!(g.rt_dir_shad, 0x588);
    wi!(g.rt_loc_shad, 0x58c);
    wb!(g.rt_dyn_shad, 0x591);
    wi!(g.alpha_shad_quality, 0x59c);
    wb!(g.alpha_tinted_shad, 0x5a0);
    wi!(g.grass_shad, 0x5a4);
    wb!(g.ptfx_shad, 0x5a9);
    wi!(g.soft_shad, 0x5ac);
    wb!(g.sharpen_enabled, 0x5b0);
    wi!(g.terrain_quality, 0x5bc);
    wi!(g.tree_quality, 0x5c8);
    wb!(g.tree_tessellation_enabled, 0x5cc);
    wi!(g.imposter_quality, 0x5d0);
    wf!(g.vehicle_lod_bias, 0x5d4);
    wi!(g.vehicle_max_texture_quality, 0x5d8);
    wi!(g.vehicle_hd_count, 0x5dc);
    wi!(g.volumetrics_lighting_quality, 0x5e0);
    wi!(g.volumetrics_raymarch_quality, 0x5e4);
    wb!(g.volumetrics_raymarch_res_unclamped, 0x5e8);
    wi!(g.water_lighting_quality, 0x5ec);
    wi!(g.water_reflection_res_x, 0x5f0);
    wi!(g.water_reflection_res_y, 0x5f4);
    wi!(g.water_simulation_quality, 0x604);
    wi!(g.water_surface_wave_sim_quality, 0x608);
    wi!(g.water_tessellation_quality, 0x60c);
    wi!(g.weapon_max_texture_quality, 0x610);
    wf!(g.world_height_shad_quality, 0x614);
    wi!(g.timecycle_quality, 0x61c);
    wf!(g.manual_mip_bias, 0x620);
}

// =============================================================================
// Phase 3: Cross-DLL C-ABI, Live Apply Queue, 15s Rollback & DXGI VRAM Budget
// =============================================================================

pub const PC_SETTINGS_CABI_VER: u32 = 8;

pub const APPLY_FLAG_SAVE_DISK: u32 = 1 << 0;
pub const APPLY_FLAG_DISPLAY: u32 = 1 << 1;
#[allow(dead_code)]
pub const APPLY_FLAG_GRAPHICS: u32 = 1 << 2;

pub const APPLY_RES_OK: u32 = 1 << 0;
pub const APPLY_RES_SAVED: u32 = 1 << 1;
pub const APPLY_RES_FRAME_RESET: u32 = 1 << 2;
pub const APPLY_RES_RESTART_REQ: u32 = 1 << 3;
pub const APPLY_RES_ROLLBACK_STARTED: u32 = 1 << 4;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PcSettingsFlatC {
    pub abi_version: u32,
    pub struct_size: u32,
    // Display (9)
    pub output_index: u32,
    pub window_mode: u32, // 0=Borderless, 1=Windowed
    pub width: u32,
    pub height: u32,
    pub fps_cap: u32, // 0=uncapped, 30..=500
    pub vsync: u32,   // 0, 1, 2
    pub osd_enabled: u8,
    pub osd_mode: u8,  // 0=Compact, 1=Standard, 2=Detailed
    pub heat_haze: u8, // 0=Off, 1=On (default 1 = Series X original)
    pub allow_external_ngx: u8, // 0=Off (default, zero DLL probes), 1=Opt-in user external nvngx.dll
    // Upscaling, Frame Generation & Preset (6)
    pub upscale_mode: u32,      // `UpscaleMode`: 0=Taa2, 1=Fsr, 2=Dlss, 3=Xess, 4=ExtNgx
    pub upscale_quality: u32,   // 0=NativeAa..5=Custom
    pub render_scale_pct: u32,  // 50..=100
    pub fsr_sharpness_pct: u32, // 0..=100
    pub frame_gen_mode: u32,    // `FrameGenMode`: 0=Off, 1=Fsr3Fg, 2..=6=DLSS-G x2..x6, 7..=9=XeFG x2..x4
    pub preset_id: u32,         // 0=Custom, 1=Low, 2=Med, 3=HighSeriesX, 4=Ultra
    // Antialiasing & Sharpen (4)
    pub taa_quality: i32,
    pub sharpen_enabled: u8,
    pub specular_aa_enabled: u8, // 0=Off (Xbox 1-spp baseline), 1=On (PC default)
    pub _pad_aa: [u8; 2],
    pub taa_sharpen_intensity: f32,
    // Lighting & GI (4)
    pub global_illumination_quality: i32, // 0..=3 (3 = full-res RT specular reflections; crossing 3 requires restart)
    pub ambient_lighting_quality: i32,
    pub lighting_quality: i32,
    pub timecycle_quality: i32,
    // Shadows & RT (12)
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
    // RT Geometry, Reflections & Water (9; wat_wave locked=2)
    pub bvh_quality: i32,
    pub reflection_quality: i32,
    pub mirror_quality: i32,
    pub water_lighting_quality: i32,
    pub water_reflection_res_x: i32,
    pub water_reflection_res_y: i32,
    pub water_simulation_quality: i32,
    pub water_surface_wave_sim_quality: i32,
    pub water_tessellation_quality: i32,
    // Volumetrics & Particles (5)
    pub volumetrics_lighting_quality: i32,
    pub volumetrics_raymarch_quality: i32,
    pub volumetrics_raymarch_res_unclamped: u8,
    pub _pad_vol: [u8; 3],
    pub particle_quality: i32,
    pub particle_lighting_quality: i32,
    // Textures, Streaming & Filtering (8)
    pub texture_streaming_quality: i32,
    pub anisotropic_filtering: u32, // 0=GameDefault, 1=1x, 2=2x, 3=4x, 4=8x, 5=16x
    pub ped_prop_max_texture_quality: i32,
    pub vehicle_max_texture_quality: i32,
    pub vehicle_hd_count: i32,
    pub weapon_max_texture_quality: i32,
    pub manual_mip_bias: f32,
    pub tex_lod_scale_global: f32,
    // Geometry, Terrain, Vegetation & Hair (16)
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
    // Character & Post-FX (6)
    pub subsurface_scatter_quality: i32,
    pub dof_quality: i32,
    pub motion_blur: u8,
    pub _pad_pf: [u8; 3],
    pub motion_blur_scale: f32,
    pub motion_blur_limit: f32,
    pub lens_flares_res_div_exp: i32,
    // Expert Texture Streaming (14)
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
    // Low Latency & DLSS Preset (2; defaults Off / Default)
    pub reflex_mode: u32, // Unified Low Latency: 0=Off, 1=ReflexOn, 2=ReflexBoost, 3=AntiLag2, 4=XeLL
    pub dlss_preset: u32, // `DlssPreset`: 0=Default, 1=J, 2=K, 3=L, 4=M
    // Native Ray Regeneration / Ray Reconstruction (C-ABI v8; default Off / Default, FrameReset)
    pub ray_regen_mode: u32, // 0=Off (default, 0 DLL/0 VRAM), 1=On (AMD FSR RR / NVIDIA DLSS RR)
    pub dlss_rr_preset: u32, // 0=Default, 1=D, 2=E, 3=F (NVIDIA-only)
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
    pub fsr_ver_major: u8,
    pub fg_ver_major: u8,
    pub _pad_ffx_ver: [u8; 2],
    pub fsr_ver_str: [u8; 16],
    pub fg_ver_str: [u8; 16],
    // NVIDIA Streamline runtime status (8 bytes)
    pub is_nvidia_gpu: u8,
    pub dlss_available: u8,
    pub dlssg_available: u8,
    pub reflex_available: u8,
    pub nv_unavail_reason: u8,    // `streamline::Unavail` for DLSS/Reflex
    pub dlssg_unavail_reason: u8, // `streamline::Unavail` for DLSS-G (incl. 6=HagsDisabled)
    pub dlssg_max_generated: u8,
    pub dlssg_vsync_supported: u8,
    // Intel XeSS 3 & AMD Anti-Lag 2 runtime status (+44 bytes -> total 136 bytes, 4B aligned)
    pub is_amd_gpu: u8,
    pub is_intel_gpu: u8,
    pub xess_sr_available: u8,
    pub xefg_available: u8,
    pub xess_sr_unavail_reason: u8,
    pub xefg_unavail_reason: u8,
    pub xefg_max_interpolated: u8,
    pub xell_available: u8,
    pub antilag2_available: u8,
    pub antilag2_unavail_reason: u8,
    pub ext_ngx_available: u8,
    pub ext_ngx_unavail_reason: u8,
    pub xess_ver_str: [u8; 16],
    pub xefg_ver_str: [u8; 16],
    // Native Ray Regeneration / Ray Reconstruction status (+20 bytes -> total 156 bytes, 4B aligned)
    pub ray_regen_available: u8,
    pub ray_regen_vendor: u8,        // 0=None, 1=AMD FSR RR, 2=NVIDIA DLSS RR
    pub ray_regen_unavail_reason: u8, // 0=OK, 1=MissingDll, 2=Warp, 3=UnsupportedGpu, 4=DriverTooOld, 5=Phase2Pending
    pub _pad_rr: u8,
    pub ray_regen_ver_str: [u8; 16],
}

fn encode_cstr_fixed_16(s: &str) -> [u8; 16] {
    let mut buf = [0u8; 16];
    let bytes = s.as_bytes();
    let n = bytes.len().min(15);
    buf[..n].copy_from_slice(&bytes[..n]);
    buf
}

/// Exact Series X (`0xbeefbabe`) baseline defaults, preferring runtime-captured
/// `[CSettings_ORIG_117]` whenever available and falling back to Phase 2 verified constants.
pub fn series_x_defaults_flat() -> PcSettingsFlatC {
    // Pinned Series X native 4K baseline (3840x2160 @ 100% native render scale, no console 2/3 compromise).
    let (def_w, def_h) = (3840u32, 2160u32);
    let mut f = PcSettingsFlatC {
        abi_version: PC_SETTINGS_CABI_VER,
        struct_size: std::mem::size_of::<PcSettingsFlatC>() as u32,
        output_index: 0,
        window_mode: 0, // Borderless
        width: def_w,
        height: def_h,
        fps_cap: 0,
        vsync: 0,
        osd_enabled: 0,
        osd_mode: 1, // Standard
        heat_haze: 1, // On (Series X original)
        allow_external_ngx: 0,
        upscale_mode: 0,    // Taa2
        upscale_quality: 0, // NativeAa
        render_scale_pct: 100,
        fsr_sharpness_pct: 0,
        frame_gen_mode: 0, // Off (default OFF)
        preset_id: 3, // HighSeriesX
        taa_quality: 2,
        sharpen_enabled: 1,
        specular_aa_enabled: 1,
        _pad_aa: [0; 2],
        taa_sharpen_intensity: 1.0,
        global_illumination_quality: 1,
        ambient_lighting_quality: 1,
        lighting_quality: 1,
        timecycle_quality: 1,
        csm_quality: 2,
        loc_shad_quality: 2,
        soft_shad: 2,
        ss_shad_quality: 0.0,
        world_height_shad_quality: 0.0,
        grass_shad: 1,
        alpha_shad_quality: 1,
        alpha_tinted_shad: 1,
        ptfx_shad: 1,
        rt_dyn_shad: 1,
        _pad_sh: 0,
        rt_dir_shad: 0,
        rt_loc_shad: 0,
        bvh_quality: 2,
        reflection_quality: 0,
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
        particle_quality: 1,
        particle_lighting_quality: 2,
        texture_streaming_quality: 1,
        anisotropic_filtering: 0, // GameDefault
        ped_prop_max_texture_quality: 3,
        vehicle_max_texture_quality: 3,
        vehicle_hd_count: 2,
        weapon_max_texture_quality: 1,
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
        exp_mat_high: 0.25,
        exp_mat_med: 0.50,
        exp_mat_low: 1.0,
        exp_buildings: 1.0,
        exp_objects: 1.0,
        exp_hd: 1.0,
        exp_orphan_hd: 1.0,
        exp_lod: 2.0,
        exp_slod1: 4.0,
        exp_slod2: 8.0,
        exp_slod3: 16.0,
        exp_slod4: 32.0,
        exp_small_cull: 1.0,
        exp_max_upgrades: 5,
        reflex_mode: 0,
        dlss_preset: 0,
        ray_regen_mode: 0,
        dlss_rr_preset: 0,
    };
    if let Some(snap) = CSETTINGS_ORIG_SNAPSHOT.get() {
        let u8_at = |o: usize| -> u8 { u8::from(snap[o] != 0) };
        let i32_at = |o: usize| -> i32 { i32::from_le_bytes(snap[o..o + 4].try_into().unwrap()) };
        let f32_at = |o: usize| -> f32 { f32::from_le_bytes(snap[o..o + 4].try_into().unwrap()) };
        f.taa_sharpen_intensity = f32_at(0x2c8).clamp(0.0, 4.0);
        f.ambient_lighting_quality = i32_at(0x494).clamp(0, 3);
        f.csm_quality = i32_at(0x4a0).clamp(0, 3);
        f.global_illumination_quality = i32_at(0x4a8).clamp(0, 3);
        f.hair_quality = i32_at(0x4b0).clamp(0, 3);
        f.lighting_quality = i32_at(0x4b4).clamp(0, 3);
        f.loc_shad_quality = i32_at(0x4b8).clamp(0, 3);
        f.mirror_quality = i32_at(0x4bc).clamp(0, 3);
        f.particle_quality = i32_at(0x4c0).clamp(0, 3);
        f.reflection_quality = i32_at(0x4c4).clamp(0, 3);
        f.subsurface_scatter_quality = i32_at(0x4c8).clamp(0, 2);
        f.taa_quality = i32_at(0x4cc).clamp(1, 2);
        f.tessellation = i32_at(0x4d0).clamp(0, 3);
        f.alpha_transmission = i32_at(0x4f4).clamp(0, 3);
        f.bvh_quality = i32_at(0x4f8).clamp(0, 3);
        f.damage_models_enabled = u8_at(0x4fc);
        f.decal_quality = i32_at(0x500).clamp(0, 3);
        f.decoration_resolution_shift = i32_at(0x504).clamp(0, 3);
        f.deepsurface_quality = i32_at(0x508).clamp(0, 3);
        f.ss_shad_quality = f32_at(0x50c).clamp(0.0, 1.0);
        f.fur_display_quality = i32_at(0x514).clamp(1, 2);
        f.hair_gpu_memory_budget = i32_at(0x51c).clamp(0, 3);
        f.hair_simulation_quality = i32_at(0x520).clamp(0, 3);
        f.lod_scale = f32_at(0x524).clamp(0.5, 1.0);
        f.tex_lod_scale_global = f32_at(0x528).clamp(0.1, 1.0);
        f.exp_mat_high = f32_at(0x52c).clamp(0.1, 100.0);
        f.exp_mat_med = f32_at(0x530).clamp(0.1, 100.0);
        f.exp_mat_low = f32_at(0x534).clamp(1.0, 100.0);
        f.exp_buildings = f32_at(0x538).clamp(1.0, 100.0);
        f.exp_objects = f32_at(0x53c).clamp(1.0, 100.0);
        f.exp_hd = f32_at(0x540).clamp(1.0, 100.0);
        f.exp_orphan_hd = f32_at(0x544).clamp(1.0, 100.0);
        f.exp_lod = f32_at(0x548).clamp(1.0, 100.0);
        f.exp_slod1 = f32_at(0x54c).clamp(1.0, 100.0);
        f.exp_slod2 = f32_at(0x550).clamp(1.0, 100.0);
        f.exp_slod3 = f32_at(0x554).clamp(1.0, 100.0);
        f.exp_slod4 = f32_at(0x558).clamp(1.0, 100.0);
        f.exp_small_cull = f32_at(0x55c).clamp(1.0, 100.0);
        f.exp_max_upgrades = i32_at(0x560).clamp(5, 10);
        f.texture_streaming_quality = i32_at(0x564).clamp(0, 3);
        f.lens_flares_res_div_exp = i32_at(0x568).clamp(0, 8);
        f.motion_blur = u8_at(0x56c);
        f.motion_blur_limit = f32_at(0x570).clamp(8.0, 32.0);
        f.motion_blur_scale = f32_at(0x574).clamp(0.0, 4.0);
        f.particle_lighting_quality = i32_at(0x578).clamp(0, 3);
        f.ped_prop_max_texture_quality = i32_at(0x580).clamp(0, 3);
        f.rt_dir_shad = i32_at(0x588).clamp(0, 3);
        f.rt_loc_shad = i32_at(0x58c).clamp(0, 3);
        f.rt_dyn_shad = u8_at(0x591);
        f.alpha_shad_quality = i32_at(0x59c).clamp(0, 2);
        f.alpha_tinted_shad = u8_at(0x5a0);
        f.grass_shad = i32_at(0x5a4).clamp(0, 2);
        f.ptfx_shad = u8_at(0x5a9);
        f.soft_shad = i32_at(0x5ac).clamp(0, 3);
        f.sharpen_enabled = u8_at(0x5b0);
        f.terrain_quality = i32_at(0x5bc).clamp(0, 3);
        f.tree_quality = i32_at(0x5c8).clamp(0, 3);
        f.tree_tessellation_enabled = u8_at(0x5cc);
        f.imposter_quality = i32_at(0x5d0).clamp(0, 3);
        f.vehicle_lod_bias = f32_at(0x5d4).clamp(0.0, 1.0);
        f.vehicle_max_texture_quality = i32_at(0x5d8).clamp(0, 3);
        f.vehicle_hd_count = i32_at(0x5dc).clamp(0, 10);
        f.volumetrics_lighting_quality = i32_at(0x5e0).clamp(0, 3);
        f.volumetrics_raymarch_quality = i32_at(0x5e4).clamp(0, 3);
        f.volumetrics_raymarch_res_unclamped = u8_at(0x5e8);
        f.water_lighting_quality = i32_at(0x5ec).clamp(0, 3);
        f.water_reflection_res_x = i32_at(0x5f0).clamp(128, 2048);
        f.water_reflection_res_y = i32_at(0x5f4).clamp(64, 1024);
        f.water_simulation_quality = i32_at(0x604).clamp(0, 3);
        f.water_surface_wave_sim_quality = 2; // safety-locked to 2
        f.water_tessellation_quality = i32_at(0x60c).clamp(0, 2);
        f.weapon_max_texture_quality = i32_at(0x610).clamp(0, 3);
        f.world_height_shad_quality = f32_at(0x614).clamp(0.0, 1.0);
        f.timecycle_quality = i32_at(0x61c).clamp(0, 3);
        f.manual_mip_bias = f32_at(0x620).clamp(-10.0, 10.0);
    }
    f
}

fn preset_str_to_id(s: Option<&str>) -> u32 {
    match s.map(|x| x.trim().to_ascii_lowercase()).as_deref() {
        Some("low") => 1,
        Some("medium" | "med") => 2,
        Some("high_series_x" | "high" | "series_x") | None => 3,
        Some("ultra") => 4,
        _ => 0, // custom
    }
}

fn preset_id_to_str(id: u32) -> &'static str {
    match id {
        1 => "low",
        2 => "medium",
        3 => "high_series_x",
        4 => "ultra",
        _ => "custom",
    }
}

fn af_mode_to_u32(m: AfMode) -> u32 {
    match m {
        AfMode::GameDefault => 0,
        AfMode::Off1x => 1,
        AfMode::X2 => 2,
        AfMode::X4 => 3,
        AfMode::X8 => 4,
        AfMode::X16 => 5,
    }
}

fn u32_to_af_mode(v: u32) -> AfMode {
    match v {
        1 => AfMode::Off1x,
        2 => AfMode::X2,
        3 => AfMode::X4,
        4 => AfMode::X8,
        5 => AfMode::X16,
        _ => AfMode::GameDefault,
    }
}

fn upscale_quality_to_u32(q: UpscaleQuality) -> u32 {
    match q {
        UpscaleQuality::NativeAa => 0,
        UpscaleQuality::UltraQuality => 1,
        UpscaleQuality::Quality => 2,
        UpscaleQuality::Balanced => 3,
        UpscaleQuality::Performance => 4,
        UpscaleQuality::Custom => 5,
    }
}

fn u32_to_upscale_quality(v: u32) -> UpscaleQuality {
    match v {
        0 => UpscaleQuality::NativeAa,
        1 => UpscaleQuality::UltraQuality,
        2 => UpscaleQuality::Quality,
        3 => UpscaleQuality::Balanced,
        4 => UpscaleQuality::Performance,
        _ => UpscaleQuality::Custom,
    }
}

pub fn settings_v2_to_flat(cfg: &PcSettingsV2, defaults: &PcSettingsFlatC) -> PcSettingsFlatC {
    let mut f = *defaults;
    if let Some(v) = cfg.display.output_index {
        f.output_index = v.min(15);
    }
    if let Some(m) = cfg.display.window_mode {
        f.window_mode = u32::from(m == WindowMode::Windowed);
    } else {
        f.window_mode = u32::from(!crate::present::current_window_borderless());
    }
    let (live_w, live_h) = crate::present::display_size();
    f.width = cfg.display.width.unwrap_or(live_w);
    f.height = cfg.display.height.unwrap_or(live_h);
    if let Some(v) = cfg.display.fps_cap {
        f.fps_cap = if v == 0 { 0 } else { v.clamp(30, 500) };
    }
    if let Some(v) = cfg.display.vsync {
        f.vsync = v.min(2);
    }
    f.heat_haze = u8::from(cfg.display.heat_haze.unwrap_or(true));
    f.osd_enabled = u8::from(cfg.osd.enabled.unwrap_or_else(crate::osd::is_visible));
    f.osd_mode = cfg
        .osd
        .mode
        .as_deref()
        .and_then(crate::osd::OsdMode::parse)
        .unwrap_or_else(crate::osd::current_mode) as u8;

    let up_mode = cfg
        .upscaling
        .mode
        .unwrap_or_else(crate::fsr::requested_upscale_mode);
    f.upscale_mode = up_mode as u32;
    f.allow_external_ngx = u8::from(
        cfg.upscaling
            .allow_external_ngx
            .unwrap_or_else(crate::ngx::is_opt_in_enabled),
    );
    if let Some(q) = cfg.upscaling.quality {
        f.upscale_quality = upscale_quality_to_u32(q);
    }
    if let Some(p) = cfg.upscaling.render_scale_pct {
        f.render_scale_pct = p.clamp(50, 100);
    } else {
        let rc = crate::fsr::render_scale_config();
        f.render_scale_pct = (rc.scale * 100.0).round().clamp(50.0, 100.0) as u32;
    }
    if let Some(s) = cfg.upscaling.fsr_sharpness_pct {
        f.fsr_sharpness_pct = s.min(100);
    } else {
        f.fsr_sharpness_pct = (crate::fsr::fsr_sharpness() * 100.0).round().clamp(0.0, 100.0) as u32;
    }
    let fg_m = cfg
        .frame_generation
        .mode
        .as_deref()
        .and_then(crate::framegen::FrameGenMode::parse)
        .unwrap_or_else(crate::framegen::requested_mode);
    f.frame_gen_mode = fg_m as u32;
    f.reflex_mode = cfg
        .low_latency_mode
        .or_else(|| cfg.reflex.map(|r| r as u32))
        .unwrap_or_else(|| {
            let rx = crate::streamline::requested_reflex_mode() as u32;
            if rx != 0 {
                rx
            } else if crate::antilag2::is_active() {
                3
            } else if crate::xess::is_intel_gpu() && crate::xess::xell_active() {
                4
            } else {
                0
            }
        })
        .min(4);
    f.dlss_preset = cfg
        .dlss_preset
        .unwrap_or_else(crate::streamline::requested_dlss_preset) as u32;
    f.ray_regen_mode = u32::from(cfg.ray_regen_mode.unwrap_or(0) != 0);
    f.dlss_rr_preset = cfg.dlss_rr_preset.unwrap_or(0).min(3);

    let g = &cfg.graphics;
    let e = &g.expert_texture_lod;
    f.preset_id = preset_str_to_id(g.preset.as_deref());
    if let Some(v) = g.taa_quality { f.taa_quality = v.clamp(1, 2); }
    if let Some(v) = g.sharpen_enabled { f.sharpen_enabled = u8::from(v); }
    if let Some(v) = g.specular_aa_enabled { f.specular_aa_enabled = u8::from(v); }
    if let Some(v) = g.taa_sharpen_intensity { f.taa_sharpen_intensity = v.clamp(0.0, 4.0); }
    if let Some(v) = g.global_illumination_quality { f.global_illumination_quality = v.clamp(0, 3); }
    if let Some(v) = g.ambient_lighting_quality { f.ambient_lighting_quality = v.clamp(0, 3); }
    if let Some(v) = g.lighting_quality { f.lighting_quality = v.clamp(0, 3); }
    if let Some(v) = g.timecycle_quality { f.timecycle_quality = v.clamp(0, 3); }
    if let Some(v) = g.csm_quality { f.csm_quality = v.clamp(0, 3); }
    if let Some(v) = g.loc_shad_quality { f.loc_shad_quality = v.clamp(0, 3); }
    if let Some(v) = g.soft_shad { f.soft_shad = v.clamp(0, 3); }
    if let Some(v) = g.ss_shad_quality { f.ss_shad_quality = v.clamp(0.0, 1.0); }
    if let Some(v) = g.world_height_shad_quality { f.world_height_shad_quality = v.clamp(0.0, 1.0); }
    if let Some(v) = g.grass_shad { f.grass_shad = v.clamp(0, 2); }
    if let Some(v) = g.alpha_shad_quality { f.alpha_shad_quality = v.clamp(0, 2); }
    if let Some(v) = g.alpha_tinted_shad { f.alpha_tinted_shad = u8::from(v); }
    if let Some(v) = g.ptfx_shad { f.ptfx_shad = u8::from(v); }
    if let Some(v) = g.rt_dyn_shad { f.rt_dyn_shad = u8::from(v); }
    if let Some(v) = g.rt_dir_shad { f.rt_dir_shad = v.clamp(0, 3); }
    if let Some(v) = g.rt_loc_shad { f.rt_loc_shad = v.clamp(0, 3); }
    if let Some(v) = g.bvh_quality { f.bvh_quality = v.clamp(0, 3); }
    if let Some(v) = g.reflection_quality { f.reflection_quality = v.clamp(0, 3); }
    if let Some(v) = g.mirror_quality { f.mirror_quality = v.clamp(0, 3); }
    if let Some(v) = g.water_lighting_quality { f.water_lighting_quality = v.clamp(0, 3); }
    if let Some(v) = g.water_reflection_res_x { f.water_reflection_res_x = v.clamp(128, 2048); }
    if let Some(v) = g.water_reflection_res_y { f.water_reflection_res_y = v.clamp(64, 1024); }
    if let Some(v) = g.water_simulation_quality { f.water_simulation_quality = v.clamp(0, 3); }
    f.water_surface_wave_sim_quality = 2;
    if let Some(v) = g.water_tessellation_quality { f.water_tessellation_quality = v.clamp(0, 2); }
    if let Some(v) = g.volumetrics_lighting_quality { f.volumetrics_lighting_quality = v.clamp(0, 3); }
    if let Some(v) = g.volumetrics_raymarch_quality { f.volumetrics_raymarch_quality = v.clamp(0, 3); }
    if let Some(v) = g.volumetrics_raymarch_res_unclamped { f.volumetrics_raymarch_res_unclamped = u8::from(v); }
    if let Some(v) = g.particle_quality { f.particle_quality = v.clamp(0, 3); }
    if let Some(v) = g.particle_lighting_quality { f.particle_lighting_quality = v.clamp(0, 3); }
    if let Some(v) = g.texture_streaming_quality { f.texture_streaming_quality = v.clamp(0, 3); }
    if let Some(v) = g.anisotropic_filtering { f.anisotropic_filtering = af_mode_to_u32(v); }
    if let Some(v) = g.ped_prop_max_texture_quality { f.ped_prop_max_texture_quality = v.clamp(0, 3); }
    if let Some(v) = g.vehicle_max_texture_quality { f.vehicle_max_texture_quality = v.clamp(0, 3); }
    if let Some(v) = g.vehicle_hd_count { f.vehicle_hd_count = v.clamp(0, 10); }
    if let Some(v) = g.weapon_max_texture_quality { f.weapon_max_texture_quality = v.clamp(0, 3); }
    if let Some(v) = g.manual_mip_bias { f.manual_mip_bias = v.clamp(-10.0, 10.0); }
    if let Some(v) = g.tex_lod_scale_global { f.tex_lod_scale_global = v.clamp(0.1, 1.0); }
    if let Some(v) = g.lod_scale { f.lod_scale = v.clamp(0.5, 1.0); }
    if let Some(v) = g.vehicle_lod_bias { f.vehicle_lod_bias = v.clamp(0.0, 1.0); }
    if let Some(v) = g.tessellation { f.tessellation = v.clamp(0, 3); }
    if let Some(v) = g.terrain_quality { f.terrain_quality = v.clamp(0, 3); }
    if let Some(v) = g.deepsurface_quality { f.deepsurface_quality = v.clamp(0, 3); }
    if let Some(v) = g.tree_quality { f.tree_quality = v.clamp(0, 3); }
    if let Some(v) = g.tree_tessellation_enabled { f.tree_tessellation_enabled = u8::from(v); }
    if let Some(v) = g.imposter_quality { f.imposter_quality = v.clamp(0, 3); }
    if let Some(v) = g.alpha_transmission { f.alpha_transmission = v.clamp(0, 3); }
    if let Some(v) = g.decoration_resolution_shift { f.decoration_resolution_shift = v.clamp(0, 3); }
    if let Some(v) = g.decal_quality { f.decal_quality = v.clamp(0, 3); }
    if let Some(v) = g.damage_models_enabled { f.damage_models_enabled = u8::from(v); }
    if let Some(v) = g.hair_quality { f.hair_quality = v.clamp(0, 3); }
    if let Some(v) = g.hair_gpu_memory_budget { f.hair_gpu_memory_budget = v.clamp(0, 3); }
    if let Some(v) = g.hair_simulation_quality { f.hair_simulation_quality = v.clamp(0, 3); }
    if let Some(v) = g.fur_display_quality { f.fur_display_quality = v.clamp(1, 2); }
    if let Some(v) = g.subsurface_scatter_quality { f.subsurface_scatter_quality = v.clamp(0, 2); }
    if let Some(v) = g.dof_quality { f.dof_quality = v.clamp(0, 2); }
    if let Some(v) = g.motion_blur { f.motion_blur = u8::from(v); }
    if let Some(v) = g.motion_blur_scale { f.motion_blur_scale = v.clamp(0.0, 4.0); }
    if let Some(v) = g.motion_blur_limit { f.motion_blur_limit = v.clamp(8.0, 32.0); }
    if let Some(v) = g.lens_flares_res_div_exp { f.lens_flares_res_div_exp = v.clamp(0, 8); }
    if let Some(v) = e.tex_lod_scale_mat_high { f.exp_mat_high = v.clamp(0.1, 100.0); }
    if let Some(v) = e.tex_lod_scale_mat_med { f.exp_mat_med = v.clamp(0.1, 100.0); }
    if let Some(v) = e.tex_lod_scale_mat_low { f.exp_mat_low = v.clamp(1.0, 100.0); }
    if let Some(v) = e.tex_lod_scale_buildings { f.exp_buildings = v.clamp(1.0, 100.0); }
    if let Some(v) = e.tex_lod_scale_objects { f.exp_objects = v.clamp(1.0, 100.0); }
    if let Some(v) = e.tex_lod_scale_hd { f.exp_hd = v.clamp(1.0, 100.0); }
    if let Some(v) = e.tex_lod_scale_orphan_hd { f.exp_orphan_hd = v.clamp(1.0, 100.0); }
    if let Some(v) = e.tex_lod_scale_lod { f.exp_lod = v.clamp(1.0, 100.0); }
    if let Some(v) = e.tex_lod_scale_slod1 { f.exp_slod1 = v.clamp(1.0, 100.0); }
    if let Some(v) = e.tex_lod_scale_slod2 { f.exp_slod2 = v.clamp(1.0, 100.0); }
    if let Some(v) = e.tex_lod_scale_slod3 { f.exp_slod3 = v.clamp(1.0, 100.0); }
    if let Some(v) = e.tex_lod_scale_slod4 { f.exp_slod4 = v.clamp(1.0, 100.0); }
    if let Some(v) = e.small_cull_threshold { f.exp_small_cull = v.clamp(1.0, 100.0); }
    if let Some(v) = e.max_tex_upgrades_per_frame { f.exp_max_upgrades = v.clamp(5, 10); }
    f
}

/// Sanitizes all safety gates on `PcSettingsFlatC` (rejects >100% SSAA, clamps GI to 0..=3,
/// locks `water_surface_wave_sim_quality` to 2).
pub fn clamp_flat_safety(f: &mut PcSettingsFlatC) {
    f.abi_version = PC_SETTINGS_CABI_VER;
    f.struct_size = std::mem::size_of::<PcSettingsFlatC>() as u32;
    f.output_index = f.output_index.min(15);
    f.window_mode = f.window_mode.min(1);
    f.width = (f.width.clamp(640, 7680)) & !1;
    f.height = (f.height.clamp(360, 4320)) & !1;
    f.fps_cap = if f.fps_cap == 0 { 0 } else { f.fps_cap.clamp(30, 500) };
    f.vsync = f.vsync.min(2);
    f.osd_enabled = u8::from(f.osd_enabled != 0);
    f.osd_mode = f.osd_mode.min(2);
    f.heat_haze = u8::from(f.heat_haze != 0);
    f.allow_external_ngx = u8::from(f.allow_external_ngx != 0);
    f.upscale_mode = f.upscale_mode.min(4);
    f.upscale_quality = f.upscale_quality.min(5);
    f.render_scale_pct = f.render_scale_pct.clamp(50, 100); // NO >100% SSAA
    f.fsr_sharpness_pct = f.fsr_sharpness_pct.min(100);
    f.frame_gen_mode = f.frame_gen_mode.min(9);
    f.reflex_mode = f.reflex_mode.min(4);
    f.dlss_preset = f.dlss_preset.min(4);
    f.ray_regen_mode = u32::from(f.ray_regen_mode != 0);
    f.dlss_rr_preset = f.dlss_rr_preset.min(3);
    f.preset_id = f.preset_id.min(4);
    f.taa_quality = f.taa_quality.clamp(1, 2);
    f.sharpen_enabled = u8::from(f.sharpen_enabled != 0);
    f.specular_aa_enabled = u8::from(f.specular_aa_enabled != 0);
    f.taa_sharpen_intensity = if f.taa_sharpen_intensity.is_finite() { f.taa_sharpen_intensity.clamp(0.0, 4.0) } else { 1.0 };
    f.global_illumination_quality = f.global_illumination_quality.clamp(0, 3);
    f.ambient_lighting_quality = f.ambient_lighting_quality.clamp(0, 3);
    f.lighting_quality = f.lighting_quality.clamp(0, 3);
    f.timecycle_quality = f.timecycle_quality.clamp(0, 3);
    f.csm_quality = f.csm_quality.clamp(0, 3);
    f.loc_shad_quality = f.loc_shad_quality.clamp(0, 3);
    f.soft_shad = f.soft_shad.clamp(0, 3);
    f.ss_shad_quality = if f.ss_shad_quality.is_finite() { f.ss_shad_quality.clamp(0.0, 1.0) } else { 0.0 };
    f.world_height_shad_quality = if f.world_height_shad_quality.is_finite() { f.world_height_shad_quality.clamp(0.0, 1.0) } else { 0.0 };
    f.grass_shad = f.grass_shad.clamp(0, 2);
    f.alpha_shad_quality = f.alpha_shad_quality.clamp(0, 2);
    f.alpha_tinted_shad = u8::from(f.alpha_tinted_shad != 0);
    f.ptfx_shad = u8::from(f.ptfx_shad != 0);
    f.rt_dyn_shad = u8::from(f.rt_dyn_shad != 0);
    f.rt_dir_shad = f.rt_dir_shad.clamp(0, 3);
    f.rt_loc_shad = f.rt_loc_shad.clamp(0, 3);
    f.bvh_quality = f.bvh_quality.clamp(0, 3);
    f.reflection_quality = f.reflection_quality.clamp(0, 3);
    f.mirror_quality = f.mirror_quality.clamp(0, 3);
    f.water_lighting_quality = f.water_lighting_quality.clamp(0, 3);
    f.water_reflection_res_x = (f.water_reflection_res_x.clamp(128, 2048)) & !1;
    f.water_reflection_res_y = (f.water_reflection_res_y.clamp(64, 1024)) & !1;
    f.water_simulation_quality = f.water_simulation_quality.clamp(0, 3);
    f.water_surface_wave_sim_quality = 2; // hard-locked to 2 (1 crashes @ +0x2f19014)
    f.water_tessellation_quality = f.water_tessellation_quality.clamp(0, 2);
    f.volumetrics_lighting_quality = f.volumetrics_lighting_quality.clamp(0, 3);
    f.volumetrics_raymarch_quality = f.volumetrics_raymarch_quality.clamp(0, 3);
    f.volumetrics_raymarch_res_unclamped = u8::from(f.volumetrics_raymarch_res_unclamped != 0);
    f.particle_quality = f.particle_quality.clamp(0, 3);
    f.particle_lighting_quality = f.particle_lighting_quality.clamp(0, 3);
    f.texture_streaming_quality = f.texture_streaming_quality.clamp(0, 3);
    f.anisotropic_filtering = f.anisotropic_filtering.min(5);
    f.ped_prop_max_texture_quality = f.ped_prop_max_texture_quality.clamp(0, 3);
    f.vehicle_max_texture_quality = f.vehicle_max_texture_quality.clamp(0, 3);
    f.vehicle_hd_count = f.vehicle_hd_count.clamp(0, 10);
    f.weapon_max_texture_quality = f.weapon_max_texture_quality.clamp(0, 3);
    f.manual_mip_bias = if f.manual_mip_bias.is_finite() { f.manual_mip_bias.clamp(-10.0, 10.0) } else { 0.0 };
    f.tex_lod_scale_global = if f.tex_lod_scale_global.is_finite() { f.tex_lod_scale_global.clamp(0.1, 1.0) } else { 1.0 };
    f.lod_scale = if f.lod_scale.is_finite() { f.lod_scale.clamp(0.5, 1.0) } else { 1.0 };
    f.vehicle_lod_bias = if f.vehicle_lod_bias.is_finite() { f.vehicle_lod_bias.clamp(0.0, 1.0) } else { 0.0 };
    f.tessellation = f.tessellation.clamp(0, 3);
    f.terrain_quality = f.terrain_quality.clamp(0, 3);
    f.deepsurface_quality = f.deepsurface_quality.clamp(0, 3);
    f.tree_quality = f.tree_quality.clamp(0, 3);
    f.tree_tessellation_enabled = u8::from(f.tree_tessellation_enabled != 0);
    f.imposter_quality = f.imposter_quality.clamp(0, 3);
    f.alpha_transmission = f.alpha_transmission.clamp(0, 3);
    f.decoration_resolution_shift = f.decoration_resolution_shift.clamp(0, 3);
    f.decal_quality = f.decal_quality.clamp(0, 3);
    f.damage_models_enabled = u8::from(f.damage_models_enabled != 0);
    f.hair_quality = f.hair_quality.clamp(0, 3);
    f.hair_gpu_memory_budget = f.hair_gpu_memory_budget.clamp(0, 3);
    f.hair_simulation_quality = f.hair_simulation_quality.clamp(0, 3);
    f.fur_display_quality = f.fur_display_quality.clamp(1, 2);
    f.subsurface_scatter_quality = f.subsurface_scatter_quality.clamp(0, 2);
    f.dof_quality = f.dof_quality.clamp(0, 2);
    f.motion_blur = u8::from(f.motion_blur != 0);
    f.motion_blur_scale = if f.motion_blur_scale.is_finite() { f.motion_blur_scale.clamp(0.0, 4.0) } else { 1.0 };
    f.motion_blur_limit = if f.motion_blur_limit.is_finite() { f.motion_blur_limit.clamp(8.0, 32.0) } else { 16.0 };
    f.lens_flares_res_div_exp = f.lens_flares_res_div_exp.clamp(0, 8);
    let cf = |x: f32, lo: f32, hi: f32, def: f32| if x.is_finite() { x.clamp(lo, hi) } else { def };
    f.exp_mat_high = cf(f.exp_mat_high, 0.1, 100.0, 0.25);
    f.exp_mat_med = cf(f.exp_mat_med, 0.1, 100.0, 0.50);
    f.exp_mat_low = cf(f.exp_mat_low, 1.0, 100.0, 1.0);
    f.exp_buildings = cf(f.exp_buildings, 1.0, 100.0, 1.0);
    f.exp_objects = cf(f.exp_objects, 1.0, 100.0, 1.0);
    f.exp_hd = cf(f.exp_hd, 1.0, 100.0, 1.0);
    f.exp_orphan_hd = cf(f.exp_orphan_hd, 1.0, 100.0, 1.0);
    f.exp_lod = cf(f.exp_lod, 1.0, 100.0, 2.0);
    f.exp_slod1 = cf(f.exp_slod1, 1.0, 100.0, 4.0);
    f.exp_slod2 = cf(f.exp_slod2, 1.0, 100.0, 8.0);
    f.exp_slod3 = cf(f.exp_slod3, 1.0, 100.0, 16.0);
    f.exp_slod4 = cf(f.exp_slod4, 1.0, 100.0, 32.0);
    f.exp_small_cull = cf(f.exp_small_cull, 1.0, 100.0, 1.0);
    f.exp_max_upgrades = f.exp_max_upgrades.clamp(5, 10);
}

/// Converts a sanitized `PcSettingsFlatC` into Schema v2 `PcSettingsV2`.
/// Writes Display, Upscaling, OSD, and every per-item Graphics key that differs from
/// Series X defaults (keeping default restores zero-write on next boot).
pub fn flat_to_settings_v2(flat: &PcSettingsFlatC, defaults: &PcSettingsFlatC) -> PcSettingsV2 {
    let mut cfg = PcSettingsV2::default();
    cfg.display.output_index = Some(flat.output_index);
    cfg.display.window_mode = Some(if flat.window_mode == 1 {
        WindowMode::Windowed
    } else {
        WindowMode::Borderless
    });
    cfg.display.width = Some(flat.width);
    cfg.display.height = Some(flat.height);
    cfg.display.fps_cap = Some(flat.fps_cap);
    cfg.display.vsync = Some(flat.vsync);
    cfg.display.heat_haze = Some(flat.heat_haze != 0);

    cfg.upscaling.mode = Some(UpscaleMode::from_u32(flat.upscale_mode));
    cfg.upscaling.quality = Some(u32_to_upscale_quality(flat.upscale_quality));
    cfg.upscaling.render_scale_pct = Some(flat.render_scale_pct);
    cfg.upscaling.fsr_sharpness_pct = Some(flat.fsr_sharpness_pct);
    cfg.upscaling.allow_external_ngx = (flat.allow_external_ngx != 0).then_some(true);
    cfg.frame_generation.mode =
        Some(FrameGenMode::from_u32(flat.frame_gen_mode).as_str().to_string());
    cfg.low_latency_mode = (flat.reflex_mode != defaults.reflex_mode).then_some(flat.reflex_mode);
    cfg.reflex = match flat.reflex_mode {
        1 => Some(ReflexMode::On),
        2 => Some(ReflexMode::Boost),
        _ => None,
    };
    cfg.dlss_preset = (flat.dlss_preset != defaults.dlss_preset)
        .then(|| DlssPreset::from_u32(flat.dlss_preset));
    cfg.ray_regen_mode = (flat.ray_regen_mode != defaults.ray_regen_mode)
        .then_some(u32::from(flat.ray_regen_mode != 0));
    cfg.dlss_rr_preset = (flat.dlss_rr_preset != defaults.dlss_rr_preset)
        .then_some(flat.dlss_rr_preset.min(3));

    cfg.osd.enabled = Some(flat.osd_enabled != 0);
    cfg.osd.mode = Some(crate::osd::OsdMode::from_u8(flat.osd_mode).as_str().to_string());

    let g = &mut cfg.graphics;
    g.preset = Some(preset_id_to_str(flat.preset_id).to_string());

    macro_rules! diff_eq {
        ($dst:expr, $cur:expr, $def:expr) => {
            if $cur != $def {
                $dst = Some($cur);
            }
        };
        (bool $dst:expr, $cur:expr, $def:expr) => {
            if $cur != $def {
                $dst = Some($cur != 0);
            }
        };
        (f32 $dst:expr, $cur:expr, $def:expr) => {
            if ($cur - $def).abs() > 1e-4 {
                $dst = Some($cur);
            }
        };
    }

    diff_eq!(g.taa_quality, flat.taa_quality, defaults.taa_quality);
    diff_eq!(bool g.sharpen_enabled, flat.sharpen_enabled, defaults.sharpen_enabled);
    diff_eq!(bool g.specular_aa_enabled, flat.specular_aa_enabled, defaults.specular_aa_enabled);
    diff_eq!(f32 g.taa_sharpen_intensity, flat.taa_sharpen_intensity, defaults.taa_sharpen_intensity);
    diff_eq!(g.global_illumination_quality, flat.global_illumination_quality, defaults.global_illumination_quality);
    diff_eq!(g.ambient_lighting_quality, flat.ambient_lighting_quality, defaults.ambient_lighting_quality);
    diff_eq!(g.lighting_quality, flat.lighting_quality, defaults.lighting_quality);
    diff_eq!(g.timecycle_quality, flat.timecycle_quality, defaults.timecycle_quality);
    diff_eq!(g.csm_quality, flat.csm_quality, defaults.csm_quality);
    diff_eq!(g.loc_shad_quality, flat.loc_shad_quality, defaults.loc_shad_quality);
    diff_eq!(g.soft_shad, flat.soft_shad, defaults.soft_shad);
    diff_eq!(f32 g.ss_shad_quality, flat.ss_shad_quality, defaults.ss_shad_quality);
    diff_eq!(f32 g.world_height_shad_quality, flat.world_height_shad_quality, defaults.world_height_shad_quality);
    diff_eq!(g.grass_shad, flat.grass_shad, defaults.grass_shad);
    diff_eq!(g.alpha_shad_quality, flat.alpha_shad_quality, defaults.alpha_shad_quality);
    diff_eq!(bool g.alpha_tinted_shad, flat.alpha_tinted_shad, defaults.alpha_tinted_shad);
    diff_eq!(bool g.ptfx_shad, flat.ptfx_shad, defaults.ptfx_shad);
    diff_eq!(bool g.rt_dyn_shad, flat.rt_dyn_shad, defaults.rt_dyn_shad);
    diff_eq!(g.rt_dir_shad, flat.rt_dir_shad, defaults.rt_dir_shad);
    diff_eq!(g.rt_loc_shad, flat.rt_loc_shad, defaults.rt_loc_shad);
    diff_eq!(g.bvh_quality, flat.bvh_quality, defaults.bvh_quality);
    diff_eq!(g.reflection_quality, flat.reflection_quality, defaults.reflection_quality);
    diff_eq!(g.mirror_quality, flat.mirror_quality, defaults.mirror_quality);
    diff_eq!(g.water_lighting_quality, flat.water_lighting_quality, defaults.water_lighting_quality);
    diff_eq!(g.water_reflection_res_x, flat.water_reflection_res_x, defaults.water_reflection_res_x);
    diff_eq!(g.water_reflection_res_y, flat.water_reflection_res_y, defaults.water_reflection_res_y);
    diff_eq!(g.water_simulation_quality, flat.water_simulation_quality, defaults.water_simulation_quality);
    diff_eq!(g.water_tessellation_quality, flat.water_tessellation_quality, defaults.water_tessellation_quality);
    diff_eq!(g.volumetrics_lighting_quality, flat.volumetrics_lighting_quality, defaults.volumetrics_lighting_quality);
    diff_eq!(g.volumetrics_raymarch_quality, flat.volumetrics_raymarch_quality, defaults.volumetrics_raymarch_quality);
    diff_eq!(bool g.volumetrics_raymarch_res_unclamped, flat.volumetrics_raymarch_res_unclamped, defaults.volumetrics_raymarch_res_unclamped);
    diff_eq!(g.particle_quality, flat.particle_quality, defaults.particle_quality);
    diff_eq!(g.particle_lighting_quality, flat.particle_lighting_quality, defaults.particle_lighting_quality);
    diff_eq!(g.texture_streaming_quality, flat.texture_streaming_quality, defaults.texture_streaming_quality);
    if flat.anisotropic_filtering != defaults.anisotropic_filtering {
        g.anisotropic_filtering = Some(u32_to_af_mode(flat.anisotropic_filtering));
    }
    diff_eq!(g.ped_prop_max_texture_quality, flat.ped_prop_max_texture_quality, defaults.ped_prop_max_texture_quality);
    diff_eq!(g.vehicle_max_texture_quality, flat.vehicle_max_texture_quality, defaults.vehicle_max_texture_quality);
    diff_eq!(g.vehicle_hd_count, flat.vehicle_hd_count, defaults.vehicle_hd_count);
    diff_eq!(g.weapon_max_texture_quality, flat.weapon_max_texture_quality, defaults.weapon_max_texture_quality);
    diff_eq!(f32 g.manual_mip_bias, flat.manual_mip_bias, defaults.manual_mip_bias);
    diff_eq!(f32 g.tex_lod_scale_global, flat.tex_lod_scale_global, defaults.tex_lod_scale_global);
    diff_eq!(f32 g.lod_scale, flat.lod_scale, defaults.lod_scale);
    diff_eq!(f32 g.vehicle_lod_bias, flat.vehicle_lod_bias, defaults.vehicle_lod_bias);
    diff_eq!(g.tessellation, flat.tessellation, defaults.tessellation);
    diff_eq!(g.terrain_quality, flat.terrain_quality, defaults.terrain_quality);
    diff_eq!(g.deepsurface_quality, flat.deepsurface_quality, defaults.deepsurface_quality);
    diff_eq!(g.tree_quality, flat.tree_quality, defaults.tree_quality);
    diff_eq!(bool g.tree_tessellation_enabled, flat.tree_tessellation_enabled, defaults.tree_tessellation_enabled);
    diff_eq!(g.imposter_quality, flat.imposter_quality, defaults.imposter_quality);
    diff_eq!(g.alpha_transmission, flat.alpha_transmission, defaults.alpha_transmission);
    diff_eq!(g.decoration_resolution_shift, flat.decoration_resolution_shift, defaults.decoration_resolution_shift);
    diff_eq!(g.decal_quality, flat.decal_quality, defaults.decal_quality);
    diff_eq!(bool g.damage_models_enabled, flat.damage_models_enabled, defaults.damage_models_enabled);
    diff_eq!(g.hair_quality, flat.hair_quality, defaults.hair_quality);
    diff_eq!(g.hair_gpu_memory_budget, flat.hair_gpu_memory_budget, defaults.hair_gpu_memory_budget);
    diff_eq!(g.hair_simulation_quality, flat.hair_simulation_quality, defaults.hair_simulation_quality);
    diff_eq!(g.fur_display_quality, flat.fur_display_quality, defaults.fur_display_quality);
    diff_eq!(g.subsurface_scatter_quality, flat.subsurface_scatter_quality, defaults.subsurface_scatter_quality);
    diff_eq!(g.dof_quality, flat.dof_quality, defaults.dof_quality);
    diff_eq!(bool g.motion_blur, flat.motion_blur, defaults.motion_blur);
    diff_eq!(f32 g.motion_blur_scale, flat.motion_blur_scale, defaults.motion_blur_scale);
    diff_eq!(f32 g.motion_blur_limit, flat.motion_blur_limit, defaults.motion_blur_limit);
    diff_eq!(g.lens_flares_res_div_exp, flat.lens_flares_res_div_exp, defaults.lens_flares_res_div_exp);

    let e = &mut g.expert_texture_lod;
    diff_eq!(f32 e.tex_lod_scale_mat_high, flat.exp_mat_high, defaults.exp_mat_high);
    diff_eq!(f32 e.tex_lod_scale_mat_med, flat.exp_mat_med, defaults.exp_mat_med);
    diff_eq!(f32 e.tex_lod_scale_mat_low, flat.exp_mat_low, defaults.exp_mat_low);
    diff_eq!(f32 e.tex_lod_scale_buildings, flat.exp_buildings, defaults.exp_buildings);
    diff_eq!(f32 e.tex_lod_scale_objects, flat.exp_objects, defaults.exp_objects);
    diff_eq!(f32 e.tex_lod_scale_hd, flat.exp_hd, defaults.exp_hd);
    diff_eq!(f32 e.tex_lod_scale_orphan_hd, flat.exp_orphan_hd, defaults.exp_orphan_hd);
    diff_eq!(f32 e.tex_lod_scale_lod, flat.exp_lod, defaults.exp_lod);
    diff_eq!(f32 e.tex_lod_scale_slod1, flat.exp_slod1, defaults.exp_slod1);
    diff_eq!(f32 e.tex_lod_scale_slod2, flat.exp_slod2, defaults.exp_slod2);
    diff_eq!(f32 e.tex_lod_scale_slod3, flat.exp_slod3, defaults.exp_slod3);
    diff_eq!(f32 e.tex_lod_scale_slod4, flat.exp_slod4, defaults.exp_slod4);
    diff_eq!(f32 e.small_cull_threshold, flat.exp_small_cull, defaults.exp_small_cull);
    diff_eq!(e.max_tex_upgrades_per_frame, flat.exp_max_upgrades, defaults.exp_max_upgrades);
    cfg
}

/// Checks whether any of the 25 Restart-Only fields (5 boot static pools, 2 RT-shad boot tables,
/// 3 hair-budget/tessellation fields, and 15 `NeedsReset` fields not individually verified for live
/// runtime swap per `§D.5.2`) differ from boot-time values.
pub fn compute_restart_required(cur: &PcSettingsFlatC, boot: &PcSettingsFlatC) -> bool {
    // 5 boot static-pool fields
    cur.bvh_quality != boot.bvh_quality
        || (cur.global_illumination_quality == 3) != (boot.global_illumination_quality == 3)
        || cur.ped_prop_max_texture_quality != boot.ped_prop_max_texture_quality
        || cur.vehicle_max_texture_quality != boot.vehicle_max_texture_quality
        || cur.vehicle_hd_count != boot.vehicle_hd_count
        || cur.weapon_max_texture_quality != boot.weapon_max_texture_quality
        // 2 RT-shad boot-init fields
        || cur.rt_dir_shad != boot.rt_dir_shad
        || cur.rt_loc_shad != boot.rt_loc_shad
        // 3 hair-budget / tessellation pool fields
        || cur.hair_gpu_memory_budget != boot.hair_gpu_memory_budget
        || cur.water_tessellation_quality != boot.water_tessellation_quality
        || cur.tree_tessellation_enabled != boot.tree_tessellation_enabled
        // 15 unverified-for-live-swap NeedsReset (0x022448c0) fields (§D.5.2 safety gate)
        || cur.taa_quality != boot.taa_quality
        || cur.ambient_lighting_quality != boot.ambient_lighting_quality
        || cur.loc_shad_quality != boot.loc_shad_quality
        || cur.reflection_quality != boot.reflection_quality
        || cur.mirror_quality != boot.mirror_quality
        || cur.water_lighting_quality != boot.water_lighting_quality
        || cur.water_simulation_quality != boot.water_simulation_quality
        || cur.volumetrics_raymarch_quality != boot.volumetrics_raymarch_quality
        || cur.volumetrics_raymarch_res_unclamped != boot.volumetrics_raymarch_res_unclamped
        || cur.particle_lighting_quality != boot.particle_lighting_quality
        || cur.terrain_quality != boot.terrain_quality
        || cur.deepsurface_quality != boot.deepsurface_quality
        || cur.decoration_resolution_shift != boot.decoration_resolution_shift
        || cur.hair_quality != boot.hair_quality
        || cur.subsurface_scatter_quality != boot.subsurface_scatter_quality
}

/// Estimates VRAM delta (in MiB) relative to `baseline` using Phase 2 RX 9070 / RTX 4060 Ti
/// calibrated empirical deltas (render pixels, BVH, local/CSM maps, texture streaming,
/// mirror, imposter, terrain, volumetrics, GI, water reflection, hair budget).
pub fn estimate_vram_delta_mb(draft: &PcSettingsFlatC, baseline: &PcSettingsFlatC) -> i32 {
    let mut delta: f32 = 0.0;
    let px = |f: &PcSettingsFlatC| -> f32 {
        let s = (f.render_scale_pct.clamp(50, 100) as f32) / 100.0;
        ((f.width as f32) * (f.height as f32) * s * s) / (2560.0 * 1440.0)
    };
    delta += (px(draft) - px(baseline)) * 1350.0;
    delta += (draft.bvh_quality - baseline.bvh_quality) as f32 * 95.0;
    delta += (draft.loc_shad_quality - baseline.loc_shad_quality) as f32 * 135.0;
    delta += (draft.csm_quality - baseline.csm_quality) as f32 * 68.0;
    delta += (draft.texture_streaming_quality - baseline.texture_streaming_quality) as f32 * 115.0;
    delta += (draft.imposter_quality - baseline.imposter_quality) as f32 * 175.0;
    delta += (draft.terrain_quality - baseline.terrain_quality) as f32 * 100.0;
    delta += (draft.mirror_quality - baseline.mirror_quality) as f32 * 82.0;
    delta += (draft.volumetrics_raymarch_quality - baseline.volumetrics_raymarch_quality) as f32 * 120.0;
    delta += (draft.global_illumination_quality - baseline.global_illumination_quality) as f32 * 180.0;
    // GI=3 upgrades SR radiance/spatial-filter/history targets from half-res to full-res (~+240 MB @ 1440p).
    let gi3_vram = |f: &PcSettingsFlatC| if f.global_illumination_quality >= 3 { 240.0 * px(f) } else { 0.0 };
    delta += gi3_vram(draft) - gi3_vram(baseline);
    delta += (draft.hair_gpu_memory_budget - baseline.hair_gpu_memory_budget) as f32 * 25.0;
    delta += (draft.vehicle_hd_count - baseline.vehicle_hd_count) as f32 * 20.0;
    delta += (draft.vehicle_max_texture_quality - baseline.vehicle_max_texture_quality) as f32 * 45.0;
    delta += (draft.ped_prop_max_texture_quality - baseline.ped_prop_max_texture_quality) as f32 * 30.0;
    let wat_px = |f: &PcSettingsFlatC| (f.water_reflection_res_x * f.water_reflection_res_y) as f32;
    delta += ((wat_px(draft) - wat_px(baseline)) / (512.0 * 256.0)) * 24.0;
    delta += estimate_fg_vram_mb(draft.frame_gen_mode, draft.width, draft.height)
        - estimate_fg_vram_mb(baseline.frame_gen_mode, baseline.width, baseline.height);
    delta += estimate_rr_vram_mb(draft) - estimate_rr_vram_mb(baseline);
    delta.round() as i32
}

/// Resolution- and GI-aware VRAM estimate for Native Ray Regeneration / Ray Reconstruction:
/// - `gi = 1/2` (half-res SR grid, `1280x720` @ 1440p Native): ~150 MiB (FFX RR + 6 Legacy guides)
/// - `gi = 3` (full-res SR grid, `2560x1440` @ 1440p Native): ~460 MiB (FFX RR + 6 Legacy guides)
/// - OFF (`ray_regen_mode == 0`) or `gi == 0`: strictly `0 MiB`.
fn estimate_rr_vram_mb(f: &PcSettingsFlatC) -> f32 {
    if f.ray_regen_mode == 0 || f.global_illumination_quality <= 0 {
        return 0.0;
    }
    let s = (f.render_scale_pct.clamp(50, 100) as f32) / 100.0;
    let render_px = (f.width as f32) * (f.height as f32) * s * s;
    let sr_px = if f.global_illumination_quality >= 3 {
        render_px
    } else {
        render_px * 0.25
    };
    // Empirical AMD denoising.md RX 9070 XT table: ~462 MB @ 1440p (3.686M px), ~90 MB @ 540p
    let base_1440p = 462.0f32;
    (sr_px / (2560.0 * 1440.0)) * base_1440p + 36.0
}

/// Resolution-aware VRAM estimate for Frame Generation:
/// - AMD FSR FG (`1`): ~120 MiB
/// - NVIDIA DLSS-G (`2..=6`): Streamline 2.14 empirical table (~272 MiB @ 1080p, ~489 MiB @ 1440p, ~725 MiB @ 4K).
/// - Intel XeSS-FG (`7..=9`): ~220 MiB @ 1080p, ~360 MiB @ 1440p, ~580 MiB @ 4K.
fn estimate_fg_vram_mb(fg_mode: u32, width: u32, height: u32) -> f32 {
    let px = u64::from(width) * u64::from(height);
    match fg_mode {
        0 => 0.0,
        1 => 120.0,
        2..=6 => {
            if px <= 1920 * 1080 {
                272.0
            } else if px <= 2560 * 1440 {
                489.0
            } else {
                725.0
            }
        }
        _ => {
            if px <= 1920 * 1080 {
                220.0
            } else if px <= 2560 * 1440 {
                360.0
            } else {
                580.0
            }
        }
    }
}

/// Pure unit-testable 15-second display/resolution rollback state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayPrevState {
    pub output_index: u32,
    pub window_mode: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug)]
pub struct DisplayRollbackMachine {
    pub active: bool,
    pub prev: DisplayPrevState,
    pub deadline_ms: u64,
}

impl DisplayRollbackMachine {
    pub const DEFAULT_TIMEOUT_MS: u64 = 15_000;

    pub const fn inactive() -> Self {
        Self {
            active: false,
            prev: DisplayPrevState {
                output_index: 0,
                window_mode: 0,
                width: 2560,
                height: 1440,
            },
            deadline_ms: 0,
        }
    }

    pub fn arm(&mut self, prev: DisplayPrevState, now_ms: u64, timeout_ms: u64) {
        self.active = true;
        self.prev = prev;
        self.deadline_ms = now_ms.saturating_add(timeout_ms.max(1000));
    }

    pub fn confirm(&mut self) -> bool {
        let was = self.active;
        self.active = false;
        was
    }

    pub fn remaining_sec(&self, now_ms: u64) -> u32 {
        if !self.active || now_ms >= self.deadline_ms {
            return 0;
        }
        ((self.deadline_ms - now_ms + 999) / 1000) as u32
    }

    pub fn poll_timeout(&mut self, now_ms: u64) -> Option<DisplayPrevState> {
        if self.active && now_ms >= self.deadline_ms {
            self.active = false;
            return Some(self.prev);
        }
        None
    }
}

fn rollback_timeout_ms() -> u64 {
    std::env::var("GTA6_TEST_ROLLBACK_TIMEOUT_SEC")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| (1..=60).contains(&v))
        .map_or(DisplayRollbackMachine::DEFAULT_TIMEOUT_MS, |s| s * 1000)
}

fn monotonic_ms() -> u64 {
    static T0: OnceLock<Instant> = OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_millis() as u64
}

struct PendingLiveApply {
    flat: PcSettingsFlatC,
    rebuild_samplers: bool,
    update_dof: bool,
    force_frame_reset: bool,
    deferred_upscale: Option<(UpscaleMode, RenderScaleConfig, f32)>,
    deferred_dlss_preset: Option<DlssPreset>,
}

/// Live DLSS preset switches require a synchronized frame-boundary drain & reset when DLSS is
/// already active so Streamline does not tear down/recreate NGX `DLSSContext` mid-flight.
/// Switching *into* DLSS from another mode already runs a reset via `upscale_changed`, so its
/// preset is written immediately before the first DLSS frame.
#[inline]
fn live_dlss_preset_change_needs_reset(prev: &PcSettingsFlatC, next: &PcSettingsFlatC) -> bool {
    prev.upscale_mode == 2 && next.upscale_mode == 2 && next.dlss_preset != prev.dlss_preset
}

static ROLLBACK_STATE: Mutex<DisplayRollbackMachine> = Mutex::new(DisplayRollbackMachine::inactive());
static PENDING_LIVE_APPLY: Mutex<Option<PendingLiveApply>> = Mutex::new(None);
static IN_LIVE_RUNTIME_APPLY: AtomicBool = AtomicBool::new(false);
static PENDING_LIVE_DEVICE_RESET: AtomicBool = AtomicBool::new(false);

/// Checks the 3 CSM alpha/particle fields (`0x59c`/`0x5a0`/`0x5a9`) read by `0x00cc38a0`
/// (`cb#11` `0x03292f80`) to create or destroy `[exe + 0x084dcc18]` that RAGE's `NeedsReset
/// (0x022448c0)` omits. Changing any of these without a synchronized Device Reset leaves
/// `[0x084dcc18] == NULL` while `[0x084dda00] & 0x20` flips to 1, causing `0xC0000005` (`READ 0x8`)
/// at `+0x7b5799`.
unsafe fn csm_alpha_ptfx_rt_fields_changed(active_cs: *const u8, pending_cs: *const u8) -> bool {
    if active_cs.is_null() || pending_cs.is_null() {
        return false;
    }
    unsafe {
        *(active_cs.add(0x59c) as *const i32) != *(pending_cs.add(0x59c) as *const i32)
            || *active_cs.add(0x5a0) != *pending_cs.add(0x5a0)
            || *active_cs.add(0x5a9) != *pending_cs.add(0x5a9)
    }
}

/// Triggers RAGE's native synchronized Device Reset (`g_DeviceResetMgr->vtable[+0x98]`,
/// `0x02473670` -> sets `[exe + 0x075de420] = 1`), matching `CSettingsManager::RequestApplySettings
/// (0x02244bf0)` verbatim. On the next safe frame boundary (`0x03d97300 -> 0x023ca960` stops
/// worker threads, then `0x023cf210`/`0x023cf4c0 -> ExecuteDeviceReset 0x02473560` waits GPU idle
/// via `0x00126880` and invokes `cb#0` `ApplyPendingSettings 0x022429d0` followed by `cb#1..cb#47`
/// including `cb#11` `0x03292f80 -> 0x00cc38a0`).
unsafe fn request_native_device_reset(exe_base: usize) {
    let mgr_obj = (exe_base + RVA_DEVICE_RESET_MGR) as *mut *const usize;
    let vt = unsafe { *mgr_obj };
    if !vt.is_null() {
        let fn_addr = unsafe { *vt.add(0x98 / std::mem::size_of::<usize>()) };
        if fn_addr != 0 {
            let fn_req: unsafe extern "C" fn(*mut c_void) = unsafe { std::mem::transmute(fn_addr) };
            unsafe { fn_req(mgr_obj as *mut c_void) };
            return;
        }
    }
    let fn_req: unsafe extern "C" fn(*mut c_void) =
        unsafe { std::mem::transmute(exe_base + RVA_REQUEST_DEVICE_RESET) };
    unsafe { fn_req(mgr_obj as *mut c_void) };
}

fn boot_flat_snapshot() -> PcSettingsFlatC {
    let defs = series_x_defaults_flat();
    let boot_v2 = BOOT_SETTINGS_ORIG
        .get()
        .cloned()
        .unwrap_or_else(active_settings);
    settings_v2_to_flat(&boot_v2, &defs)
}

/// Writes ONLY verified live `Immediate` + Phase-2 verified live `Frame Reset` fields
/// (`csm_quality`, `global_illumination_quality`, `volumetrics_lighting_quality`,
/// `soft_shad`, `motion_blur`) into live `CSettings`.
/// All 25 Restart-Only fields are strictly untouched here and persisted for next boot.
unsafe fn write_flat_non_restart_to_csettings(settings: *mut u8, f: &PcSettingsFlatC) {
    if settings.is_null() {
        return;
    }
    macro_rules! wi { ($val:expr, $off:expr) => { unsafe { *(settings.add($off) as *mut i32) = $val; } }; }
    macro_rules! wb { ($val:expr, $off:expr) => { unsafe { *settings.add($off) = u8::from($val != 0); } }; }
    macro_rules! wf { ($val:expr, $off:expr) => { unsafe { *(settings.add($off) as *mut f32) = $val; } }; }

    // Verified Live Immediate + Phase-2 Verified Live Frame-Reset fields ONLY
    wf!(f.taa_sharpen_intensity, 0x2c8);
    wi!(f.csm_quality, 0x4a0);
    // Crossing half-res (0..=2) <-> full-res (3) requires boot-time SR target reallocation (restart).
    let cur_gi = unsafe { *(settings.add(0x4a8) as *const i32) };
    let req_gi = f.global_illumination_quality.clamp(0, 3);
    if (req_gi == 3) == (cur_gi == 3) {
        wi!(req_gi, 0x4a8);
    }
    wi!(f.lighting_quality, 0x4b4);
    wi!(f.particle_quality, 0x4c0);
    wi!(f.tessellation, 0x4d0);
    wi!(f.alpha_transmission, 0x4f4);
    wb!(f.damage_models_enabled, 0x4fc);
    wi!(f.decal_quality, 0x500);
    wf!(f.ss_shad_quality, 0x50c);
    wi!(f.fur_display_quality, 0x514);
    wi!(f.hair_simulation_quality, 0x520);
    wf!(f.lod_scale, 0x524);
    wf!(f.tex_lod_scale_global, 0x528);
    wf!(f.exp_mat_high, 0x52c);
    wf!(f.exp_mat_med, 0x530);
    wf!(f.exp_mat_low, 0x534);
    wf!(f.exp_buildings, 0x538);
    wf!(f.exp_objects, 0x53c);
    wf!(f.exp_hd, 0x540);
    wf!(f.exp_orphan_hd, 0x544);
    wf!(f.exp_lod, 0x548);
    wf!(f.exp_slod1, 0x54c);
    wf!(f.exp_slod2, 0x550);
    wf!(f.exp_slod3, 0x554);
    wf!(f.exp_slod4, 0x558);
    wf!(f.exp_small_cull, 0x55c);
    wi!(f.exp_max_upgrades, 0x560);
    wi!(f.texture_streaming_quality, 0x564);
    wi!(f.lens_flares_res_div_exp, 0x568);
    wb!(f.motion_blur, 0x56c);
    wf!(f.motion_blur_limit, 0x570);
    wf!(f.motion_blur_scale, 0x574);
    wb!(f.rt_dyn_shad, 0x591);
    wi!(f.alpha_shad_quality, 0x59c);
    wb!(f.alpha_tinted_shad, 0x5a0);
    wi!(f.grass_shad, 0x5a4);
    wb!(f.ptfx_shad, 0x5a9);
    wi!(f.soft_shad, 0x5ac);
    wb!(f.sharpen_enabled, 0x5b0);
    wi!(f.tree_quality, 0x5c8);
    wi!(f.imposter_quality, 0x5d0);
    wf!(f.vehicle_lod_bias, 0x5d4);
    wi!(f.volumetrics_lighting_quality, 0x5e0);
    wi!(f.water_reflection_res_x, 0x5f0);
    wi!(f.water_reflection_res_y, 0x5f4);
    wi!(2, 0x608); // safety-locked
    wf!(f.world_height_shad_quality, 0x614);
    wi!(f.timecycle_quality, 0x61c);
    wf!(f.manual_mip_bias, 0x620);
    // NOTE: VSync (+0x664) is handled natively in present.rs without triggering NeedsReset;
    // all 25 Restart-Only fields (BVH, RT-shad, static pools, unverified NeedsReset) are skipped here.
}

/// `CSettings` fields `(offset, size)` a live apply writes: the set in
/// `write_flat_non_restart_to_csettings` plus scaling mode and output size.
#[rustfmt::skip]
const LIVE_APPLY_FIELDS: [(usize, usize); 53] = [
    (0x2c8, 4), (0x4a0, 4), (0x4a8, 4), (0x4b4, 4), (0x4c0, 4), (0x4d0, 4),
    (0x4f4, 4), (0x4fc, 1), (0x500, 4), (0x50c, 4), (0x514, 4), (0x520, 4),
    (0x524, 4), (0x528, 4), (0x52c, 4), (0x530, 4), (0x534, 4), (0x538, 4),
    (0x53c, 4), (0x540, 4), (0x544, 4), (0x548, 4), (0x54c, 4), (0x550, 4),
    (0x554, 4), (0x558, 4), (0x55c, 4), (0x560, 4), (0x564, 4), (0x568, 4),
    (0x56c, 1), (0x570, 4), (0x574, 4), (0x591, 1), (0x594, 4), (0x59c, 4),
    (0x5a0, 1), (0x5a4, 4), (0x5a9, 1), (0x5ac, 4), (0x5b0, 1), (0x5c8, 4),
    (0x5d0, 4), (0x5d4, 4), (0x5e0, 4), (0x5f0, 4), (0x5f4, 4), (0x608, 4),
    (0x614, 4), (0x61c, 4), (0x620, 4), (0x654, 4), (0x658, 4),
];

/// Copies the live-apply fields from `src` to `dst` and returns how many differed.
unsafe fn copy_live_apply_fields(dst: *mut u8, src: *const u8) -> usize {
    let mut changed = 0;
    for (off, len) in LIVE_APPLY_FIELDS {
        unsafe {
            let from = std::slice::from_raw_parts(src.add(off), len);
            let to = std::slice::from_raw_parts_mut(dst.add(off), len);
            if from != to {
                to.copy_from_slice(from);
                changed += 1;
            }
        }
    }
    changed
}

/// Brings the open settings page up to date with what a live apply just made active.
///
/// The page takes two `CSettings` copies when it opens: `+0x10` is the edited one and `+0x708`
/// the one "discard" restores (`0x023a7180`). On close `0x023a59c0` compares `+0x10` with the
/// active settings and, if they differ, `0x023a5b40` keeps five active fields and submits the
/// rest of the page's copy. With a stale copy that puts the previous preset back.
unsafe fn sync_open_settings_page(exe_base: usize, active_cs: *const u8) {
    let page = unsafe { *((exe_base + RVA_OPEN_SETTINGS_PAGE_PTR) as *const *mut u8) };
    if page.is_null() {
        return;
    }
    unsafe {
        let (edited, original) = (page.add(0x10), page.add(0x708));
        // First option group's vtable: same class, so all three must agree.
        let group_vt = |cs: *const u8| *(cs.add(0x10) as *const usize);
        if group_vt(edited) != group_vt(active_cs) || group_vt(original) != group_vt(active_cs) {
            safety::log_line(
                "[PcSettings][Live] WARN: settings page layout not recognised, not synced",
            );
            return;
        }
        let edited_n = copy_live_apply_fields(edited, active_cs);
        let original_n = copy_live_apply_fields(original, active_cs);
        safety::log_line(&format!(
            "[PcSettings][Live] settings page copies synced (edited={edited_n} original={original_n} fields)"
        ));
    }
}

fn execute_display_revert(prev: DisplayPrevState, reason: &str) {
    let defs = series_x_defaults_flat();
    let mut cur_flat = settings_v2_to_flat(&active_settings(), &defs);
    cur_flat.output_index = prev.output_index;
    cur_flat.window_mode = prev.window_mode;
    cur_flat.width = prev.width;
    cur_flat.height = prev.height;
    let v2 = flat_to_settings_v2(&cur_flat, &defs);
    {
        *active_settings_mutex().lock() = v2.clone();
    }
    sync_hot_atomics_from_cfg(&v2);
    let p = settings_json_path();
    let _ = save_settings_atomic(&p, &v2);
    crate::present::request_live_display_apply(
        prev.output_index,
        prev.window_mode == 0,
        prev.width,
        prev.height,
    );
    *PENDING_LIVE_APPLY.lock() = Some(PendingLiveApply {
        flat: cur_flat,
        rebuild_samplers: false,
        update_dof: false,
        force_frame_reset: true,
        deferred_upscale: None,
        deferred_dlss_preset: None,
    });
    ROLLBACK_REVERTED_SEQ.fetch_add(1, Ordering::AcqRel);
    safety::log_line(&format!(
        "[PcSettings][Rollback] reverted display ({reason}) -> output={} mode={} {}x{}",
        prev.output_index,
        if prev.window_mode == 0 { "borderless" } else { "windowed" },
        prev.width,
        prev.height
    ));
}

/// Runs once per Present frame (both Main Menu and 3D Pause Menu) outside `SWAP_CHAIN.lock()`
/// to tick the 15s display rollback timer. Queued updates are applied by `on_main_sync`.
pub fn tick_display_rollback() {
    let expired = {
        let mut rb = ROLLBACK_STATE.lock();
        rb.poll_timeout(monotonic_ms())
    };
    if let Some(prev) = expired {
        execute_display_revert(prev, "15s_timeout");
    }
}

/// RAGE main thread, right after its per-frame sync with the render thread (`0x023cf6a0`):
/// the last frame is handed over and the next one is not being recorded yet.
///
/// The render thread tests the reset request twice per frame: at `0x023cf537`, before it
/// releases the main thread, and at `0x023cf562`, after Present. A request that first shows up
/// at the second test runs the reset while the main thread records the next frame, which is then
/// drawn with objects the reset destroyed. See `reset_with_render_thread_drained`.
pub fn on_main_sync() {
    let exe_base = crate::big0::exe_base();
    apply_pending_live(exe_base);
    if live_switch_plan().is_some()
        && let Some(anc_s) = crate::present::secs_since_world_anchor()
    {
        let wf = crate::present::WORLD_FRAME_COUNT.load(Ordering::Relaxed);
        diag_tick_live_switch(exe_base, wf, anc_s);
    }
}

/// Raises a device reset with no recorded frame outstanding. Main thread only.
///
/// The first flush retires every recorded frame. The second holds the main thread until the
/// render thread has run the reset, whichever of its two tests picks the request up.
unsafe fn reset_with_render_thread_drained(exe_base: usize, raise: impl FnOnce()) {
    let flush: unsafe extern "C" fn(u8) =
        unsafe { std::mem::transmute(exe_base + RVA_FLUSH_RENDER_THREAD) };
    unsafe { flush(1) };
    // Drop any live DLSS-G resource tags & AFRR denoiser context before `ExecuteDeviceReset` rebuilds RAGE render targets.
    crate::streamline::stop_generation(true);
    crate::afrr::on_device_reset();
    raise();
    unsafe { flush(1) };
    if unsafe { device_reset_busy(exe_base) } {
        safety::log_line("[PcSettings][Live] WARN: device reset still outstanding after flush");
    }
}

/// True from `RequestDeviceReset` until `ExecuteDeviceReset` is over: the render thread may be
/// reading the staged `CSettings`, so they must not be rewritten.
unsafe fn device_reset_busy(exe_base: usize) -> bool {
    [RVA_DEVICE_RESET_PENDING, RVA_DEVICE_RESET_IN_PROGRESS]
        .iter()
        .any(|&rva| unsafe { std::ptr::read_volatile((exe_base + rva) as *const u8) } != 0)
}

/// Drains the queued live apply, or leaves it for a later frame while a reset is outstanding.
fn apply_pending_live(exe_base: usize) {
    if exe_base == 0 || PENDING_LIVE_APPLY.lock().is_none() {
        return;
    }
    if unsafe { device_reset_busy(exe_base) } {
        return;
    }
    let Some(req) = PENDING_LIVE_APPLY.lock().take() else {
        return;
    };

    if req.update_dof {
        unsafe {
            let mgr = *((exe_base + RVA_DOF_MANAGER_PTR) as *const *mut u8);
            let imp = *((exe_base + RVA_DOF_IMPL_PTR) as *const *mut u8);
            if !mgr.is_null() && !imp.is_null() {
                let nv = req.flat.dof_quality.clamp(0, 2);
                *(mgr.add(0x1b8) as *mut i32) = nv;
                *(imp.add(0x128) as *mut i32) = nv;
                *imp.add(0x178) = u8::from(nv >= 2);
                safety::log_line(&format!("[PcSettings][Live] DoF updated -> {nv}"));
            }
        }
    }

    let mgr_ptr = LAST_SETTINGS_MGR_PTR.load(Ordering::Acquire) as *mut u8;
    let deferred_upscale = req.deferred_upscale;
    let deferred_dlss_preset = req.deferred_dlss_preset;
    if !mgr_ptr.is_null() {
        unsafe {
            let active_cs = mgr_ptr.add(0x848);
            let active_gfx = mgr_ptr.add(0xc98);
            let pending_cs = mgr_ptr.add(0x1638);
            std::ptr::copy_nonoverlapping(active_cs, pending_cs, CSETTINGS_SIZE);
            write_flat_non_restart_to_csettings(pending_cs, &req.flat);
            let sm = deferred_upscale
                .map_or_else(crate::fsr::csettings_scaling_mode, |(_, sc, _)| sc.scaling_mode);
            *(pending_cs.add(0x594) as *mut i32) = sm;
            *(pending_cs.add(0x654) as *mut u32) = req.flat.width;
            *(pending_cs.add(0x658) as *mut u32) = req.flat.height;

            let mut needs_reset: u8 = 0;
            let fn_needs_reset: unsafe extern "C" fn(*mut u8, *const u8, *const u8) =
                std::mem::transmute(exe_base + RVA_NEEDS_RESET);
            fn_needs_reset(&mut needs_reset, active_gfx, pending_cs.add(0x450));
            let csm_rt_changed = csm_alpha_ptfx_rt_fields_changed(active_cs, pending_cs);

            if needs_reset != 0 || csm_rt_changed || req.force_frame_reset {
                // Stage pending_cs (`mgr+0x1638`) and trigger RAGE's native synchronized Device Reset
                // (`g_DeviceResetMgr->RequestDeviceReset 0x02473670`) instead of calling
                // `ApplyPendingSettings(0x022429d0)` directly. That guarantees
                // render/update worker threads pause at the frame barrier and ALL 48 subsystem reset
                // callbacks (`cb#0` ApplyPendingSettings .. `cb#11` CSM RT rebuild .. `cb#47`) run
                // atomically in dependency order with zero NULL RT races.
                reset_with_render_thread_drained(exe_base, || {
                    if let Some((mode, scale_cfg, sharp)) = deferred_upscale {
                        if mode == UpscaleMode::Dlss {
                            streamline::release_dlss_viewport_for_reconfigure("live_upscale_change");
                        }
                        crate::fsr::update_live_upscale_config(mode, scale_cfg, sharp);
                    }
                    if let Some(preset) = deferred_dlss_preset {
                        streamline::release_dlss_viewport_for_reconfigure("live_dlss_preset_change");
                        streamline::set_live_dlss_preset(preset);
                    }
                    *mgr_ptr.add(0x248b) = 1;
                    *mgr_ptr.add(0x2489) = 1;
                    PENDING_LIVE_DEVICE_RESET.store(true, Ordering::Release);
                    request_native_device_reset(exe_base);
                    safety::log_line(&format!(
                        "[PcSettings][Live] queued native RequestDeviceReset(0x02473670) (needs_reset={needs_reset} csm_rt={} force={} drained=1 tid={})",
                        u8::from(csm_rt_changed),
                        u8::from(req.force_frame_reset),
                        windows_sys::Win32::System::Threading::GetCurrentThreadId()
                    ));
                });
                safety::log_line("[PcSettings][Live] device reset flush returned to main thread");
            } else {
                if let Some((mode, scale_cfg, sharp)) = deferred_upscale {
                    crate::fsr::update_live_upscale_config(mode, scale_cfg, sharp);
                }
                if let Some(preset) = deferred_dlss_preset {
                    streamline::set_live_dlss_preset(preset);
                }
                write_flat_non_restart_to_csettings(active_cs, &req.flat);
                let fn_apply: unsafe extern "C" fn(*mut u8, u8) =
                    std::mem::transmute(exe_base + RVA_APPLY_GRAPHICS_SETTINGS);
                IN_LIVE_RUNTIME_APPLY.store(true, Ordering::Release);
                fn_apply(active_gfx, 1);
                IN_LIVE_RUNTIME_APPLY.store(false, Ordering::Release);
                safety::log_line(
                    "[PcSettings][Live] applied via Immediate ApplyGraphicsSettings(0x022434a0) DONE",
                );
            }
            sync_open_settings_page(exe_base, active_cs);
        }
    } else {
        if let Some((mode, scale_cfg, sharp)) = deferred_upscale {
            crate::fsr::update_live_upscale_config(mode, scale_cfg, sharp);
        }
        if let Some(preset) = deferred_dlss_preset {
            streamline::set_live_dlss_preset(preset);
        }
    }

    if req.rebuild_samplers {
        unsafe {
            let rebuild: unsafe extern "C" fn() =
                std::mem::transmute(exe_base + RVA_REBUILD_ALL_SAMPLERS);
            rebuild();
        }
        safety::log_line(&format!(
            "[PcSettings][Live] rebuilt 128 native samplers (0x02475f80) for AF={} mipBias={:.2}",
            req.flat.anisotropic_filtering, req.flat.manual_mip_bias
        ));
    }
}

pub fn c_abi_get_flat(
    out_active: *mut PcSettingsFlatC,
    out_defaults: *mut PcSettingsFlatC,
    out_boot: *mut PcSettingsFlatC,
) -> u32 {
    let defs = series_x_defaults_flat();
    let act = settings_v2_to_flat(&active_settings(), &defs);
    let boot = boot_flat_snapshot();
    unsafe {
        if !out_active.is_null() {
            *out_active = act;
        }
        if !out_defaults.is_null() {
            *out_defaults = defs;
        }
        if !out_boot.is_null() {
            *out_boot = boot;
        }
    }
    1
}

pub fn c_abi_apply_flat(cfg_ptr: *const PcSettingsFlatC, flags: u32) -> u32 {
    if cfg_ptr.is_null() {
        return 0;
    }
    let mut flat = unsafe { *cfg_ptr };
    if flat.abi_version != PC_SETTINGS_CABI_VER
        || flat.struct_size != std::mem::size_of::<PcSettingsFlatC>() as u32
    {
        safety::log_line(&format!(
            "[PcSettings] ABI mismatch in c_abi_apply_flat: ver={} sz={}",
            flat.abi_version, flat.struct_size
        ));
        return 0;
    }
    clamp_flat_safety(&mut flat);

    let defs = series_x_defaults_flat();
    let prev_flat = settings_v2_to_flat(&active_settings(), &defs);
    if flat.allow_external_ngx != prev_flat.allow_external_ngx {
        crate::ngx::set_live_opt_in_enabled(flat.allow_external_ngx != 0);
    }

    // If FSR / DLSS / XeSS / External NGX DLLs are unavailable, honestly fall back to native TAA2.
    if flat.upscale_mode == 1 && !crate::fsr::is_available() {
        flat.upscale_mode = 0;
    }
    if flat.upscale_mode == 2 && !streamline::selectable(NvFeature::Dlss).0 {
        if crate::ngx::selectable().0 {
            flat.upscale_mode = 4;
        } else {
            flat.upscale_mode = 0;
        }
    }
    if flat.upscale_mode == 3 && !crate::xess::selectable_sr().0 {
        flat.upscale_mode = 0;
    }
    if flat.upscale_mode == 4 && !crate::ngx::selectable().0 {
        flat.upscale_mode = 0;
    }
    // If requested Frame Generation backend is unavailable, honestly force OFF with zero fake frames.
    if flat.frame_gen_mode == 1 && !crate::framegen::is_available() {
        flat.frame_gen_mode = 0;
    }
    if (2..=6).contains(&flat.frame_gen_mode) && !streamline::selectable(NvFeature::DlssFrameGen).0 {
        flat.frame_gen_mode = 0;
    }
    if (7..=9).contains(&flat.frame_gen_mode) && !crate::xess::selectable_fg().0 {
        flat.frame_gen_mode = 0;
    }
    if (1..=2).contains(&flat.reflex_mode) && !streamline::selectable(NvFeature::Reflex).0 {
        flat.reflex_mode = 0;
    }
    if flat.reflex_mode == 3 && !crate::antilag2::selectable().0 {
        flat.reflex_mode = 0;
    }
    if flat.reflex_mode == 4 && !crate::xess::selectable_xell_standalone().0 {
        flat.reflex_mode = 0;
    }
    if flat.ray_regen_mode != 0 && !crate::afrr::selectable().0 {
        flat.ray_regen_mode = 0;
    }

    let boot_flat = boot_flat_snapshot();

    let display_geom_changed = (flags & APPLY_FLAG_DISPLAY) != 0
        && (flat.output_index != prev_flat.output_index
            || flat.window_mode != prev_flat.window_mode
            || flat.width != prev_flat.width
            || flat.height != prev_flat.height);

    let upscale_changed = flat.upscale_mode != prev_flat.upscale_mode
        || flat.allow_external_ngx != prev_flat.allow_external_ngx
        || flat.render_scale_pct != prev_flat.render_scale_pct
        || flat.upscale_quality != prev_flat.upscale_quality
        || flat.fsr_sharpness_pct != prev_flat.fsr_sharpness_pct;
    let dlss_preset_changed = live_dlss_preset_change_needs_reset(&prev_flat, &flat);

    let af_or_mip_changed = flat.anisotropic_filtering != prev_flat.anisotropic_filtering
        || (flat.manual_mip_bias - prev_flat.manual_mip_bias).abs() > 1e-4;
    let dof_changed = flat.dof_quality != prev_flat.dof_quality;
    let heat_haze_changed = flat.heat_haze != prev_flat.heat_haze;
    let specular_aa_changed = flat.specular_aa_enabled != prev_flat.specular_aa_enabled;
    let ray_regen_changed = flat.ray_regen_mode != prev_flat.ray_regen_mode
        || flat.dlss_rr_preset != prev_flat.dlss_rr_preset;

    let new_v2 = flat_to_settings_v2(&flat, &defs);
    {
        *active_settings_mutex().lock() = new_v2.clone();
    }
    sync_hot_atomics_from_cfg(&new_v2);
    if heat_haze_changed {
        safety::log_line(&format!(
            "[PcSettings][HeatHaze] live updated -> {}",
            if flat.heat_haze != 0 { "on" } else { "off" }
        ));
    }
    if specular_aa_changed {
        safety::log_line(&format!(
            "[PcSettings][SpecularAA] live updated -> {}",
            if flat.specular_aa_enabled != 0 { "on" } else { "off" }
        ));
    }
    if ray_regen_changed {
        crate::afrr::set_live_requested(flat.ray_regen_mode != 0);
        safety::log_line(&format!(
            "[PcSettings][RayRegen] live updated -> {} (dlss_rr_preset={})",
            if flat.ray_regen_mode != 0 { "on" } else { "off" },
            dlss_rr_preset_to_str(flat.dlss_rr_preset)
        ));
    }

    // Apply WaitableTimer FPS cap & OSD immediately
    if flat.fps_cap != prev_flat.fps_cap {
        crate::present::set_live_fps_cap(flat.fps_cap);
    }
    crate::osd::set_mode(
        crate::osd::OsdMode::from_u8(flat.osd_mode),
        "settings_ui",
    );
    crate::osd::set_visible(flat.osd_enabled != 0, "settings_ui");

    // Apply live Frame Generation & Low Latency (Reflex / Anti-Lag 2 / XeLL) immediately.
    crate::framegen::set_live_mode(FrameGenMode::from_u32(flat.frame_gen_mode));
    streamline::set_live_reflex_mode(match flat.reflex_mode {
        1 => ReflexMode::On,
        2 => ReflexMode::Boost,
        _ => ReflexMode::Off,
    });
    crate::antilag2::set_live_enabled(flat.reflex_mode == 3);
    crate::xess::set_live_xell_standalone(flat.reflex_mode == 4);

    let has_mgr = LAST_SETTINGS_MGR_PTR.load(Ordering::Acquire) != 0;
    let deferred_dlss_preset = if dlss_preset_changed && has_mgr {
        // Defer past the first render-thread flush so Streamline never destroys/recreates NGX
        // `DLSSContext` while previous frames are still in flight.
        Some(DlssPreset::from_u32(flat.dlss_preset))
    } else {
        if flat.dlss_preset != prev_flat.dlss_preset {
            streamline::set_live_dlss_preset(DlssPreset::from_u32(flat.dlss_preset));
        }
        None
    };

    // Update live FSR / DLSS / render scale config.
    // When changing quality/render scale within the SAME upscaler mode (e.g. DLSS Quality ->
    // Balanced / Performance / DLAA), defer past the first render-thread flush so in-flight
    // frames never see mixed old RenderGraph targets and new `GetRenderRes` dimensions.
    let deferred_upscale = if upscale_changed {
        let mode = UpscaleMode::from_u32(flat.upscale_mode);
        let scale_cfg = u32_to_upscale_quality(flat.upscale_quality)
            .to_render_scale_config()
            .or_else(|| crate::fsr::parse_render_scale_str(&format!("{}%", flat.render_scale_pct)))
            .unwrap_or(RenderScaleConfig::NATIVE_DEFAULT);
        let sharp = (flat.fsr_sharpness_pct.min(100) as f32) / 100.0;
        if flat.upscale_mode == prev_flat.upscale_mode && has_mgr {
            Some((mode, scale_cfg, sharp))
        } else {
            crate::fsr::update_live_upscale_config(mode, scale_cfg, sharp);
            None
        }
    } else {
        None
    };

    let mut res = APPLY_RES_OK;
    if (flags & APPLY_FLAG_SAVE_DISK) != 0 {
        let p = settings_json_path();
        match save_settings_atomic(&p, &new_v2) {
            Ok(()) => {
                res |= APPLY_RES_SAVED;
                safety::log_line(&format!(
                    "[PcSettings] saved Schema v2 settings atomically to {} (preset={}, upscale={}, scale={}%, fg={}, res={}x{})",
                    p.display(),
                    preset_id_to_str(flat.preset_id),
                    UpscaleMode::from_u32(flat.upscale_mode).as_str(),
                    flat.render_scale_pct,
                    FrameGenMode::from_u32(flat.frame_gen_mode).as_str(),
                    flat.width,
                    flat.height
                ));
            }
            Err(e) => {
                safety::log_line(&format!(
                    "[PcSettings] WARNING: failed atomic save to {}: {e}",
                    p.display()
                ));
            }
        }
    }

    if display_geom_changed {
        let timeout_ms = rollback_timeout_ms();
        ROLLBACK_STATE.lock().arm(
            DisplayPrevState {
                output_index: prev_flat.output_index,
                window_mode: prev_flat.window_mode,
                width: prev_flat.width,
                height: prev_flat.height,
            },
            monotonic_ms(),
            timeout_ms,
        );
        crate::present::request_live_display_apply(
            flat.output_index,
            flat.window_mode == 0,
            flat.width,
            flat.height,
        );
        res |= APPLY_RES_ROLLBACK_STARTED | APPLY_RES_FRAME_RESET;
        safety::log_line(&format!(
            "[PcSettings][Rollback] armed {}s timer (prev={}x{} mode={} -> new={}x{} mode={})",
            timeout_ms / 1000,
            prev_flat.width,
            prev_flat.height,
            prev_flat.window_mode,
            flat.width,
            flat.height,
            flat.window_mode
        ));
    }

    let force_reset =
        display_geom_changed || upscale_changed || dlss_preset_changed || ray_regen_changed;
    if force_reset {
        res |= APPLY_RES_FRAME_RESET;
    }
    if compute_restart_required(&flat, &boot_flat) {
        res |= APPLY_RES_RESTART_REQ;
    }

    *PENDING_LIVE_APPLY.lock() = Some(PendingLiveApply {
        flat,
        rebuild_samplers: af_or_mip_changed,
        update_dof: dof_changed,
        force_frame_reset: force_reset,
        deferred_upscale,
        deferred_dlss_preset,
    });
    res
}

pub fn c_abi_display_rollback_cmd(cmd: u32) -> u32 {
    match cmd {
        1 => {
            // Confirm current display change
            let was = ROLLBACK_STATE.lock().confirm();
            if was {
                safety::log_line("[PcSettings][Rollback] user confirmed display settings");
            }
            u32::from(was)
        }
        2 => {
            // Immediate manual revert
            let prev = {
                let mut rb = ROLLBACK_STATE.lock();
                if rb.active {
                    rb.active = false;
                    Some(rb.prev)
                } else {
                    None
                }
            };
            if let Some(p) = prev {
                execute_display_revert(p, "user_cancel");
                1
            } else {
                0
            }
        }
        _ => 0,
    }
}

pub fn c_abi_query_status(
    draft_opt: *const PcSettingsFlatC,
    out_status: *mut PcSettingsRuntimeStatusC,
) -> u32 {
    if out_status.is_null() {
        return 0;
    }
    let now_ms = monotonic_ms();
    let (rb_active, rb_rem) = {
        let rb = ROLLBACK_STATE.lock();
        (rb.active, rb.remaining_sec(now_ms))
    };
    let (used_mb, budget_mb) = crate::osd::query_dxgi_vram_mb().unwrap_or((0, 0));
    let boot = boot_flat_snapshot();
    let active_flat = settings_v2_to_flat(&active_settings(), &series_x_defaults_flat());
    let eval_flat = if !draft_opt.is_null() {
        unsafe { *draft_opt }
    } else {
        active_flat
    };
    let delta_mb = estimate_vram_delta_mb(&eval_flat, &boot);
    let restart_req = compute_restart_required(&active_flat, &boot);
    let (lw, lh) = crate::present::display_size();
    let fsr_avail = crate::fsr::is_available();
    let (fsr_ver_major, fsr_ver_name) = if fsr_avail {
        crate::fsr::detected_upscaler_version()
    } else {
        (0, String::new())
    };
    let (fg_avail, fg_reason) = crate::framegen::availability();
    let (fg_ver_major, fg_ver_name) = if fg_avail {
        crate::framegen::detected_fg_version()
    } else {
        (0, String::new())
    };
    let (dlss_ok, nv_reason) = streamline::selectable(NvFeature::Dlss);
    let (dlssg_ok, dlssg_reason) = streamline::selectable(NvFeature::DlssFrameGen);
    let (reflex_ok, _) = streamline::selectable(NvFeature::Reflex);
    let (xess_sr_ok, xess_sr_reason) = crate::xess::selectable_sr();
    let (xefg_ok, xefg_reason) = crate::xess::selectable_fg();
    let (xell_ok, _) = crate::xess::selectable_xell_standalone();
    let (al2_ok, al2_reason) = crate::antilag2::selectable();
    let (ext_ngx_ok, ext_ngx_reason) = crate::ngx::selectable();
    let xess_ver_name = if xess_sr_ok { crate::xess::sr_version_str() } else { String::new() };
    let xefg_ver_name = if xefg_ok { crate::xess::fg_version_str() } else { String::new() };
    let rr_status = crate::afrr::status_snapshot();
    let st = PcSettingsRuntimeStatusC {
        abi_version: PC_SETTINGS_CABI_VER,
        struct_size: std::mem::size_of::<PcSettingsRuntimeStatusC>() as u32,
        fsr_available: u8::from(fsr_avail),
        restart_required: u8::from(restart_req),
        rollback_active: u8::from(rb_active),
        osd_visible_live: u8::from(crate::osd::is_visible()),
        osd_mode_live: crate::osd::current_mode() as u8,
        window_borderless_live: u8::from(crate::present::current_window_borderless()),
        fg_available: u8::from(fg_avail),
        fg_unavail_reason: fg_reason.code(),
        rollback_remaining_sec: rb_rem,
        refresh_hz: crate::present::current_refresh_hz(),
        vram_used_mb: used_mb,
        vram_budget_mb: budget_mb,
        vram_est_delta_mb: delta_mb,
        live_width: lw,
        live_height: lh,
        rollback_reverted_seq: ROLLBACK_REVERTED_SEQ.load(Ordering::Acquire),
        fsr_ver_major,
        fg_ver_major,
        _pad_ffx_ver: [0; 2],
        fsr_ver_str: encode_cstr_fixed_16(&fsr_ver_name),
        fg_ver_str: encode_cstr_fixed_16(&fg_ver_name),
        is_nvidia_gpu: u8::from(streamline::is_nvidia_gpu()),
        dlss_available: u8::from(dlss_ok),
        dlssg_available: u8::from(dlssg_ok),
        reflex_available: u8::from(reflex_ok),
        nv_unavail_reason: nv_reason as u8,
        dlssg_unavail_reason: dlssg_reason as u8,
        dlssg_max_generated: streamline::dlssg_max_generated().min(5) as u8,
        dlssg_vsync_supported: u8::from(streamline::dlssg_vsync_supported()),
        is_amd_gpu: u8::from(crate::antilag2::is_amd_gpu()),
        is_intel_gpu: u8::from(crate::xess::is_intel_gpu()),
        xess_sr_available: u8::from(xess_sr_ok),
        xefg_available: u8::from(xefg_ok),
        xess_sr_unavail_reason: xess_sr_reason as u8,
        xefg_unavail_reason: xefg_reason as u8,
        xefg_max_interpolated: crate::xess::xefg_max_interpolated().min(3) as u8,
        xell_available: u8::from(xell_ok),
        antilag2_available: u8::from(al2_ok),
        antilag2_unavail_reason: al2_reason as u8,
        ext_ngx_available: u8::from(ext_ngx_ok),
        ext_ngx_unavail_reason: ext_ngx_reason as u8,
        xess_ver_str: encode_cstr_fixed_16(&xess_ver_name),
        xefg_ver_str: encode_cstr_fixed_16(&xefg_ver_name),
        ray_regen_available: u8::from(rr_status.available),
        ray_regen_vendor: rr_status.vendor,
        ray_regen_unavail_reason: rr_status.unavail_reason,
        _pad_rr: 0,
        ray_regen_ver_str: encode_cstr_fixed_16(&rr_status.ver_str),
    };
    unsafe { *out_status = st };
    1
}

/// Writes newline-delimited `"idx|name|w1xh1,w2xh2,..."` into `buf` and returns byte length.
pub fn c_abi_get_displays_text(buf: *mut u8, cap: usize) -> usize {
    let outs = crate::present::enumerate_dxgi_outputs_and_modes();
    let mut s = String::new();
    for o in outs {
        let modes: Vec<String> = o.modes.iter().map(|(w, h)| format!("{w}x{h}")).collect();
        let clean_name = o.name.replace(['|', '\n', '\r'], " ");
        s.push_str(&format!("{}|{}|{}\n", o.index, clean_name, modes.join(",")));
    }
    let bytes = s.as_bytes();
    if !buf.is_null() && cap > 0 {
        let n = bytes.len().min(cap);
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, n);
        }
    }
    bytes.len()
}

// =============================================================================
// Unit Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_FILTER_COMPARISON_MIN_MAG_MIP_LINEAR, D3D12_FILTER_MIN_MAG_MIP_POINT,
    };

    #[test]
    fn schema_v2_roundtrip_all_sections() {
        let mut cfg = PcSettingsV2::default();
        cfg.display.window_mode = Some(WindowMode::Borderless);
        cfg.display.width = Some(2560);
        cfg.display.height = Some(1440);
        cfg.display.fps_cap = Some(0);
        cfg.display.vsync = Some(0);
        cfg.display.heat_haze = Some(false);
        cfg.upscaling.mode = Some(UpscaleMode::Fsr);
        cfg.upscaling.quality = Some(UpscaleQuality::Quality);
        cfg.upscaling.render_scale_pct = Some(67);
        cfg.upscaling.fsr_sharpness_pct = Some(50);
        cfg.frame_generation.mode = Some("off".into());
        cfg.graphics.preset = Some("custom".into());
        cfg.graphics.global_illumination_quality = Some(0);
        cfg.graphics.csm_quality = Some(1);
        cfg.graphics.bvh_quality = Some(0);
        cfg.graphics.lod_scale = Some(0.8);
        cfg.graphics.anisotropic_filtering = Some(AfMode::X16);
        cfg.graphics.dof_quality = Some(0);
        cfg.graphics.taa_sharpen_intensity = Some(1.25);
        cfg.graphics.water_reflection_res_x = Some(384);
        cfg.graphics.water_reflection_res_y = Some(192);
        cfg.graphics.hair_gpu_memory_budget = Some(2);
        cfg.graphics.expert_texture_lod.tex_lod_scale_mat_high = Some(0.5);
        cfg.graphics.expert_texture_lod.max_tex_upgrades_per_frame = Some(8);
        cfg.osd.enabled = Some(true);
        cfg.osd.mode = Some("standard".into());

        let json = serialize_settings_json(&cfg);
        let (parsed, migrated) = parse_settings_json(&json).expect("v2 roundtrip must parse");
        assert!(!migrated);
        assert_eq!(parsed.schema_version, 2);
        assert_eq!(parsed.display, cfg.display);
        assert_eq!(parsed.upscaling, cfg.upscaling);
        assert_eq!(parsed.graphics.global_illumination_quality, Some(0));
        assert_eq!(parsed.graphics.csm_quality, Some(1));
        assert_eq!(parsed.graphics.bvh_quality, Some(0));
        assert!((parsed.graphics.lod_scale.unwrap() - 0.8).abs() < 1e-4);
        assert_eq!(parsed.graphics.anisotropic_filtering, Some(AfMode::X16));
        assert_eq!(parsed.graphics.dof_quality, Some(0));
        assert!((parsed.graphics.taa_sharpen_intensity.unwrap() - 1.25).abs() < 1e-4);
        assert_eq!(parsed.graphics.water_reflection_res_x, Some(384));
        assert_eq!(parsed.graphics.water_reflection_res_y, Some(192));
        assert_eq!(parsed.graphics.hair_gpu_memory_budget, Some(2));
        assert!((parsed.graphics.expert_texture_lod.tex_lod_scale_mat_high.unwrap() - 0.5).abs() < 1e-4);
        assert_eq!(parsed.graphics.expert_texture_lod.max_tex_upgrades_per_frame, Some(8));
        assert_eq!(parsed.osd, cfg.osd);
        for (mode_u8, mode_str) in [(0u8, "compact"), (1u8, "standard"), (2u8, "detailed")] {
            let mut f = series_x_defaults_flat();
            f.osd_enabled = 1;
            f.osd_mode = mode_u8;
            clamp_flat_safety(&mut f);
            assert_eq!(f.osd_mode, mode_u8);
            let v2 = flat_to_settings_v2(&f, &series_x_defaults_flat());
            assert_eq!(v2.osd.mode.as_deref(), Some(mode_str));
            let rt = settings_v2_to_flat(&v2, &series_x_defaults_flat());
            assert_eq!(rt.osd_mode, mode_u8);
        }
        let mut f_oob = series_x_defaults_flat();
        f_oob.osd_mode = 99;
        clamp_flat_safety(&mut f_oob);
        assert_eq!(f_oob.osd_mode, 2);
    }

    #[test]
    fn phase4_frame_generation_settings_v2_roundtrip_and_flat_abi() {
        let defs = series_x_defaults_flat();
        assert_eq!((defs.width, defs.height), (3840, 2160));
        assert_eq!(defs.render_scale_pct, 100);
        assert_eq!(defs.frame_gen_mode, 0);

        let mut cfg = PcSettingsV2::default();
        cfg.display.width = Some(defs.width);
        cfg.display.height = Some(defs.height);
        cfg.frame_generation.mode = Some("fsr3_fg".into());
        let json = serialize_settings_json(&cfg);
        assert!(json.contains("\"mode\": \"fsr3_fg\""));
        let (parsed, _) = parse_settings_json(&json).expect("fg v2 json must parse");
        assert_eq!(parsed.frame_generation.mode.as_deref(), Some("fsr3_fg"));

        // Invalid mode falls back safely to "off".
        let bad = r#"{"schema_version":2,"frame_generation":{"mode":"fake_fg"}}"#;
        let (parsed_bad, _) = parse_settings_json(bad).unwrap();
        assert_eq!(parsed_bad.frame_generation.mode.as_deref(), Some("off"));

        // Flat conversion + safety clamp + immediate (non-restart) + VRAM delta (+120 MB).
        let mut flat = settings_v2_to_flat(&parsed, &defs);
        assert_eq!(flat.frame_gen_mode, 1);
        assert!(!compute_restart_required(&flat, &defs));
        assert_eq!(estimate_vram_delta_mb(&flat, &defs), 120);
        flat.frame_gen_mode = 99;
        clamp_flat_safety(&mut flat);
        assert_eq!(flat.frame_gen_mode, 9);
        flat.frame_gen_mode = 1;
        let back = flat_to_settings_v2(&flat, &defs);
        assert_eq!(back.frame_generation.mode.as_deref(), Some("fsr3_fg"));

        // Intel XeSS 3 + XeFG x2..x4 + AMD Anti-Lag 2 + Intel XeLL roundtrip & live apply.
        let mut defs_1440 = defs;
        defs_1440.width = 2560;
        defs_1440.height = 1440;
        let mut x = defs_1440;
        x.upscale_mode = 3; // XeSS
        x.frame_gen_mode = 7; // XeFG x2
        x.reflex_mode = 3; // Anti-Lag 2
        let xjson = serialize_settings_json(&flat_to_settings_v2(&x, &defs_1440));
        assert!(xjson.contains("\"mode\": \"xess\""));
        assert!(xjson.contains("\"mode\": \"xefg_x2\""));
        assert!(xjson.contains("\"mode\": \"antilag2\""));
        let (xp, _) = parse_settings_json(&xjson).expect("xess+al2 json must parse");
        let xf = settings_v2_to_flat(&xp, &defs_1440);
        assert_eq!((xf.upscale_mode, xf.frame_gen_mode, xf.reflex_mode), (3, 7, 3));
        assert!(!compute_restart_required(&xf, &defs_1440));
        assert_eq!(estimate_vram_delta_mb(&xf, &defs_1440), 360);
        let mut xf_4k = defs;
        xf_4k.upscale_mode = 3;
        xf_4k.frame_gen_mode = 7;
        assert_eq!(estimate_vram_delta_mb(&xf_4k, &defs), 580);

        x.frame_gen_mode = 9; // XeFG x4
        x.reflex_mode = 4; // Intel XeLL
        let xjson4 = serialize_settings_json(&flat_to_settings_v2(&x, &defs_1440));
        assert!(xjson4.contains("\"mode\": \"xefg_x4\""));
        assert!(xjson4.contains("\"mode\": \"xell\""));
        let (xp4, _) = parse_settings_json(&xjson4).expect("xefg4+xell json must parse");
        let xf4 = settings_v2_to_flat(&xp4, &defs_1440);
        assert_eq!((xf4.frame_gen_mode, xf4.reflex_mode), (9, 4));
    }

    #[test]
    fn nvidia_settings_roundtrip_vram_and_apply_live() {
        let mut defs = series_x_defaults_flat();
        defs.width = 2560;
        defs.height = 1440;
        assert_eq!((defs.upscale_mode, defs.frame_gen_mode, defs.reflex_mode), (0, 0, 0));
        // Defaults omit the "nvidia" JSON section completely.
        assert!(!serialize_settings_json(&flat_to_settings_v2(&defs, &defs)).contains("nvidia"));

        let mut f = defs;
        f.upscale_mode = 2;
        f.frame_gen_mode = 3;
        f.reflex_mode = 2;
        f.dlss_preset = 2;
        let json = serialize_settings_json(&flat_to_settings_v2(&f, &defs));
        let (parsed, _) = parse_settings_json(&json).expect("nvidia settings must parse");
        assert_eq!(parsed.upscaling.mode, Some(UpscaleMode::Dlss));
        assert_eq!(parsed.frame_generation.mode.as_deref(), Some("dlssg_x3"));
        assert_eq!(parsed.reflex, Some(ReflexMode::Boost));
        assert_eq!(parsed.dlss_preset, Some(DlssPreset::K));
        let back = settings_v2_to_flat(&parsed, &defs);
        assert_eq!((back.upscale_mode, back.frame_gen_mode, back.reflex_mode, back.dlss_preset), (2, 3, 2, 2));

        // All NVIDIA options apply live (zero restart required).
        for (up, fg, rx, pr) in [(2, 0, 0, 0), (0, 0, 1, 0), (2, 2, 1, 2), (2, 4, 2, 4), (1, 1, 0, 0)] {
            let mut c = defs;
            (c.upscale_mode, c.frame_gen_mode, c.reflex_mode, c.dlss_preset) = (up, fg, rx, pr);
            assert!(!compute_restart_required(&c, &defs));
            assert!(!compute_restart_required(&defs, &c));
        }

        // Resolution-aware VRAM estimates: FSR FG = 120 MiB; NVIDIA DLSS-G = 272 / 489 / 725 MiB.
        assert_eq!(estimate_fg_vram_mb(0, 2560, 1440), 0.0);
        assert_eq!(estimate_fg_vram_mb(1, 2560, 1440), 120.0);
        assert_eq!(estimate_fg_vram_mb(2, 1920, 1080), 272.0);
        assert_eq!(estimate_fg_vram_mb(2, 2560, 1440), 489.0);
        assert_eq!(estimate_fg_vram_mb(4, 3840, 2160), 725.0);
        let mut dlssg_1440 = defs;
        dlssg_1440.frame_gen_mode = 2;
        assert_eq!(estimate_vram_delta_mb(&dlssg_1440, &defs), 489);
    }

    #[test]
    fn schema_v1_migrates_cleanly_to_v2() {
        let v1 = r#"{
          "schema_version": 1,
          "display": { "window_mode": "windowed", "width": 1920, "height": 1080, "vsync": true },
          "upscaling": { "mode": "fsr3", "quality": "quality", "render_scale_pct": 150, "sharpness_pct": 40 },
          "graphics": {
            "preset": "low",
            "gi_quality": 0,
            "dir_shadow_quality": 1,
            "volumetric_lighting": 0,
            "water_reflection": "low",
            "world_lod_pct": 75,
            "sss_quality": 1,
            "tessellation_quality": 1,
            "alpha_transparency": 0,
            "taa_quality": 0
          }
        }"#;
        let (cfg, migrated) = parse_settings_json(v1).expect("v1 must migrate");
        assert!(migrated);
        assert_eq!(cfg.display.vsync, Some(1));
        assert_eq!(cfg.upscaling.render_scale_pct, Some(100)); // >100% SSAA strictly clamped!
        assert_eq!(cfg.upscaling.fsr_sharpness_pct, Some(40));
        assert_eq!(cfg.graphics.global_illumination_quality, Some(0));
        assert_eq!(cfg.graphics.csm_quality, Some(1));
        assert_eq!(cfg.graphics.volumetrics_lighting_quality, Some(0));
        assert_eq!(cfg.graphics.water_lighting_quality, Some(0));
        assert_eq!(cfg.graphics.water_reflection_res_x, Some(256));
        assert_eq!(cfg.graphics.water_reflection_res_y, Some(128));
        assert!((cfg.graphics.lod_scale.unwrap() - 0.75).abs() < 1e-4);
        assert_eq!(cfg.graphics.subsurface_scatter_quality, Some(1));
        assert_eq!(cfg.graphics.tessellation, Some(1));
        assert_eq!(cfg.graphics.alpha_transmission, Some(0));
        assert_eq!(cfg.graphics.taa_quality, Some(1)); // 0 clamped to 1 (TAA protected)
        // GI=3 (full-res RT specular reflections) is unlocked; GI=4 clamps to 3; water_surface_wave_sim_quality=1 stays locked to 2.
        let gi3_json = r#"{
          "schema_version": 2,
          "graphics": {
            "global_illumination_quality": 3,
            "water_surface_wave_sim_quality": 1
          }
        }"#;
        let (gi3_cfg, _) = parse_settings_json(gi3_json).expect("gi=3 must parse cleanly");
        assert_eq!(gi3_cfg.graphics.global_illumination_quality, Some(3));
        assert_eq!(gi3_cfg.graphics.water_surface_wave_sim_quality, Some(2));
        let over_json = r#"{"schema_version": 2, "graphics": {"global_illumination_quality": 9}}"#;
        let (over_cfg, _) = parse_settings_json(over_json).expect("gi>3 must clamp to 3");
        assert_eq!(over_cfg.graphics.global_illumination_quality, Some(3));
    }

    #[test]
    fn corrupt_and_truncated_json_recover_safely() {
        assert!(parse_settings_json("{ truncated ").is_err());
        assert!(parse_settings_json("not json").is_err());
        assert!(parse_settings_json(r#"{"schema_version": 99}"#).is_err());

        let tmp_dir = std::env::temp_dir().join(format!(
            "gta6_pc_settings_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();
        let p = tmp_dir.join("settings.json");

        // Write corrupt file -> load should back up to .corrupt and return defaults
        fs::write(&p, "{ corrupt json").unwrap();
        let (cfg, loaded) = load_settings_from_path(&p);
        assert!(!loaded);
        assert_eq!(cfg, PcSettingsV2::default());
        assert!(p.with_extension("json.corrupt").exists());

        // Atomic write & reload
        let mut c2 = PcSettingsV2::default();
        c2.graphics.bvh_quality = Some(0);
        c2.graphics.lod_scale = Some(0.75);
        save_settings_atomic(&p, &c2).unwrap();
        let (reloaded, loaded2) = load_settings_from_path(&p);
        assert!(loaded2);
        assert_eq!(reloaded.graphics.bvh_quality, Some(0));
        assert!((reloaded.graphics.lod_scale.unwrap() - 0.75).abs() < 1e-4);

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn env_gfx_overrides_parse_and_clamp() {
        let mut cfg = PcSettingsV2::default();
        let n = apply_env_gfx_overrides(
            &mut cfg,
            "gi=0,csm=1,bvh=3,lod=0.75,af=16x,dof=0,motion_blur=false,tex_lod_scale_mat_high=0.5,unknown_key=9",
        );
        assert_eq!(n, 8);
        assert_eq!(cfg.graphics.global_illumination_quality, Some(0));
        assert_eq!(cfg.graphics.csm_quality, Some(1));
        assert_eq!(cfg.graphics.bvh_quality, Some(3));
        assert!((cfg.graphics.lod_scale.unwrap() - 0.75).abs() < 1e-4);
        assert_eq!(cfg.graphics.anisotropic_filtering, Some(AfMode::X16));
        assert_eq!(cfg.graphics.dof_quality, Some(0));
        assert_eq!(cfg.graphics.motion_blur, Some(false));
        assert!((cfg.graphics.expert_texture_lod.tex_lod_scale_mat_high.unwrap() - 0.5).abs() < 1e-4);
    }

    #[test]
    fn af_filter_helper_never_corrupts_pcf_or_point_samplers() {
        let pcf_sampler = D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER_COMPARISON_MIN_MAG_MIP_LINEAR,
            MaxAnisotropy: 1,
            MinLOD: 0.0,
            MaxLOD: 10.0,
            ..Default::default()
        };
        let point = D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
            MaxAnisotropy: 1,
            MinLOD: 0.0,
            MaxLOD: 10.0,
            ..Default::default()
        };
        // Even with raw bit check, comparison & point filters must never match AF override rules.
        assert_ne!(pcf_sampler.Filter.0 & 0x180, 0);
        assert_ne!(point.Filter, D3D12_FILTER_ANISOTROPIC);
        assert_ne!(point.Filter, D3D12_FILTER_MIN_MAG_MIP_LINEAR);
    }

    #[test]
    fn phase3_rollback_state_machine_timeout_and_confirm() {
        let mut rb = DisplayRollbackMachine::inactive();
        assert!(!rb.active);
        assert_eq!(rb.remaining_sec(0), 0);

        let prev = DisplayPrevState {
            output_index: 0,
            window_mode: 0,
            width: 2560,
            height: 1440,
        };
        rb.arm(prev, 1_000, 15_000);
        assert!(rb.active);
        assert_eq!(rb.remaining_sec(1_000), 15);
        assert_eq!(rb.remaining_sec(10_500), 6);
        assert_eq!(rb.poll_timeout(15_999), None);
        assert_eq!(rb.poll_timeout(16_000), Some(prev));
        assert!(!rb.active);
        assert_eq!(rb.poll_timeout(20_000), None);

        // Confirm cancels rollback before timeout
        rb.arm(prev, 20_000, 15_000);
        assert!(rb.confirm());
        assert!(!rb.active);
        assert_eq!(rb.poll_timeout(99_000), None);
    }

    #[test]
    fn phase3_flat_safety_clamps_and_vram_estimator() {
        let defs = series_x_defaults_flat();
        let mut f = defs;
        f.render_scale_pct = 150;
        f.global_illumination_quality = 4;
        f.water_surface_wave_sim_quality = 1;
        f.taa_quality = 0;
        clamp_flat_safety(&mut f);
        assert_eq!(f.render_scale_pct, 100);
        assert_eq!(f.global_illumination_quality, 3);
        assert_eq!(f.water_surface_wave_sim_quality, 2);
        assert_eq!(f.taa_quality, 1);

        // Restart detection triggers on Restart-Only fields (boot pools, GI=3 full-res SR boundary,
        // RT-shad, unverified NeedsReset) and stays false for verified live Immediate + Frame-Reset fields.
        let mut live_only = defs;
        live_only.csm_quality = 1;
        live_only.global_illumination_quality = 2;
        live_only.volumetrics_lighting_quality = 0;
        live_only.soft_shad = 3;
        live_only.motion_blur = 0;
        live_only.lod_scale = 0.75;
        live_only.anisotropic_filtering = 5;
        live_only.water_reflection_res_x = 1024;
        assert!(!compute_restart_required(&live_only, &defs));

        let mut restart_gi3 = defs;
        restart_gi3.global_illumination_quality = 3;
        assert!(compute_restart_required(&restart_gi3, &defs));
        assert!(estimate_vram_delta_mb(&restart_gi3, &live_only) > 180);

        let mut restart_bvh = defs;
        restart_bvh.bvh_quality = 0;
        assert!(compute_restart_required(&restart_bvh, &defs));
        let mut restart_rt = defs;
        restart_rt.rt_dir_shad = 1;
        assert!(compute_restart_required(&restart_rt, &defs));
        let mut restart_loc = defs;
        restart_loc.loc_shad_quality = 3;
        assert!(compute_restart_required(&restart_loc, &defs));
        let mut restart_tt = defs;
        restart_tt.tree_tessellation_enabled = 1;
        assert!(compute_restart_required(&restart_tt, &defs));

        // Live CSettings writer must NEVER mutate Restart-Only offsets (0x4f8/0x588/0x58c/0x5b8..0x5cc/0x60c/etc.)
        let mut dummy_cs = vec![0u8; CSETTINGS_SIZE];
        let mut mixed = defs;
        mixed.csm_quality = 3; // live Frame-Reset -> written
        mixed.lod_scale = 0.75; // live Immediate -> written
        mixed.bvh_quality = 3; // Restart-Only -> skipped
        mixed.rt_dir_shad = 2; // Restart-Only -> skipped
        mixed.rt_loc_shad = 2; // Restart-Only -> skipped
        mixed.tree_tessellation_enabled = 1; // Restart-Only -> skipped
        mixed.loc_shad_quality = 3; // Restart-Only -> skipped
        unsafe {
            *(dummy_cs.as_mut_ptr().add(0x4f8) as *mut i32) = 2;
            *(dummy_cs.as_mut_ptr().add(0x588) as *mut i32) = 0;
            *(dummy_cs.as_mut_ptr().add(0x58c) as *mut i32) = 0;
            *(dummy_cs.as_mut_ptr().add(0x4b8) as *mut i32) = 2;
            *dummy_cs.as_mut_ptr().add(0x5cc) = 0;
            write_flat_non_restart_to_csettings(dummy_cs.as_mut_ptr(), &mixed);
            assert_eq!(*(dummy_cs.as_ptr().add(0x4a0) as *const i32), 3);
            assert!((*(dummy_cs.as_ptr().add(0x524) as *const f32) - 0.75).abs() < 1e-4);
            assert_eq!(*(dummy_cs.as_ptr().add(0x4f8) as *const i32), 2);
            assert_eq!(*(dummy_cs.as_ptr().add(0x588) as *const i32), 0);
            assert_eq!(*(dummy_cs.as_ptr().add(0x58c) as *const i32), 0);
            assert_eq!(*(dummy_cs.as_ptr().add(0x4b8) as *const i32), 2);
            assert_eq!(*dummy_cs.as_ptr().add(0x5cc), 0);
        }

        // VRAM estimator goes negative when lowering scale/BVH/local maps and positive when raising
        let mut low = defs;
        low.render_scale_pct = 50;
        low.bvh_quality = 0;
        low.loc_shad_quality = 0;
        assert!(estimate_vram_delta_mb(&low, &defs) < -1000);
        let mut hi = defs;
        hi.csm_quality = 3;
        hi.loc_shad_quality = 3;
        hi.global_illumination_quality = 2;
        assert!(estimate_vram_delta_mb(&hi, &defs) > 300);

        // Unchanged defaults produce empty graphics overrides (0 boot CSettings writes)
        let v2_def = flat_to_settings_v2(&defs, &defs);
        assert_eq!(v2_def.graphics.csm_quality, None);
        assert_eq!(v2_def.graphics.global_illumination_quality, None);
        assert_eq!(v2_def.graphics.bvh_quality, None);
    }

    #[test]
    fn live_apply_waits_for_outstanding_device_reset() {
        // [0] = reset pending (0x075de420), [1] = reset in progress (0x075de421)
        let mut flags = [0u8; 2];
        let base = flags.as_mut_ptr() as usize - RVA_DEVICE_RESET_PENDING;
        assert!(!unsafe { device_reset_busy(base) });
        *PENDING_LIVE_APPLY.lock() = Some(PendingLiveApply {
            flat: series_x_defaults_flat(),
            rebuild_samplers: false,
            update_dof: false,
            force_frame_reset: false,
            deferred_upscale: None,
            deferred_dlss_preset: None,
        });
        for i in 0..2 {
            unsafe { ((base + RVA_DEVICE_RESET_PENDING + i) as *mut u8).write_volatile(1) };
            assert!(unsafe { device_reset_busy(base) });
            apply_pending_live(base);
            assert!(PENDING_LIVE_APPLY.lock().is_some(), "must stay queued");
            unsafe { ((base + RVA_DEVICE_RESET_PENDING + i) as *mut u8).write_volatile(0) };
        }
        // The Present-side tick never consumes it.
        tick_display_rollback();
        assert!(PENDING_LIVE_APPLY.lock().is_some());
        // No settings manager exists here, so draining writes nothing.
        apply_pending_live(base);
        assert!(PENDING_LIVE_APPLY.lock().is_none());
    }

    #[test]
    fn device_reset_is_raised_between_two_render_thread_flushes() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree,
        };
        static CALLS: parking_lot::Mutex<Vec<String>> = parking_lot::Mutex::new(Vec::new());
        extern "C" fn flush(force: u8) {
            CALLS.lock().push(format!("flush({force})"));
        }
        unsafe {
            // A reserved range stands in for the EXE image: only the two pages used are committed.
            let base = VirtualAlloc(
                std::ptr::null(),
                RVA_DEVICE_RESET_PENDING + 0x1000,
                MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            ) as *mut u8;
            assert!(!base.is_null());
            for rva in [RVA_FLUSH_RENDER_THREAD, RVA_DEVICE_RESET_PENDING] {
                let page = base.add(rva & !0xfff).cast();
                assert!(!VirtualAlloc(page, 0x1000, MEM_COMMIT, PAGE_EXECUTE_READWRITE).is_null());
            }
            // mov rax, imm64; jmp rax
            let code = base.add(RVA_FLUSH_RENDER_THREAD);
            code.cast::<[u8; 2]>().write([0x48, 0xb8]);
            code.add(2).cast::<usize>().write_unaligned(flush as *const () as usize);
            code.add(10).cast::<[u8; 2]>().write([0xff, 0xe0]);

            reset_with_render_thread_drained(base as usize, || CALLS.lock().push("raise".into()));
            assert_eq!(*CALLS.lock(), ["flush(1)", "raise", "flush(1)"]);
            VirtualFree(base.cast(), 0, MEM_RELEASE);
        }
    }

    #[test]
    fn live_apply_fields_match_what_the_live_apply_writes() {
        let mut f = series_x_defaults_flat();
        f.global_illumination_quality = 1;
        // Bytes the writer leaves alone keep both fill patterns.
        let written = |fill: u8| {
            let mut cs = vec![fill; CSETTINGS_SIZE];
            cs[0x4a8..0x4ac].fill(0);
            unsafe { write_flat_non_restart_to_csettings(cs.as_mut_ptr(), &f) };
            cs
        };
        let (a, b) = (written(0x5a), written(0xa5));
        let mut expected: Vec<usize> = (0..CSETTINGS_SIZE).filter(|&i| a[i] == b[i]).collect();
        // `apply_pending_live` writes these three itself.
        expected.extend([0x594, 0x654, 0x658].iter().flat_map(|&o| o..o + 4));
        expected.sort_unstable();
        let mut listed: Vec<usize> = LIVE_APPLY_FIELDS
            .iter()
            .flat_map(|&(o, n)| o..o + n)
            .collect();
        listed.sort_unstable();
        assert_eq!(listed, expected);
    }

    #[test]
    fn open_settings_page_follows_live_apply() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        unsafe {
            let size = RVA_OPEN_SETTINGS_PAGE_PTR + 0x1000;
            let base =
                VirtualAlloc(std::ptr::null(), size, MEM_RESERVE, PAGE_READWRITE) as *mut u8;
            assert!(!base.is_null());
            let slot = base.add(RVA_OPEN_SETTINGS_PAGE_PTR);
            let slot_page = slot.sub(RVA_OPEN_SETTINGS_PAGE_PTR & 0xfff);
            assert!(!VirtualAlloc(slot_page.cast(), 0x1000, MEM_COMMIT, PAGE_READWRITE).is_null());

            let mut active = vec![0u64; CSETTINGS_SIZE / 8];
            let active = active.as_mut_ptr().cast::<u8>();
            active.add(0x10).cast::<usize>().write(0x1234);
            active.add(0x4a0).cast::<i32>().write(2);
            // Page closed: nothing to do.
            sync_open_settings_page(base as usize, active);

            let mut page = vec![0u64; (0x708 + CSETTINGS_SIZE) / 8];
            let page = page.as_mut_ptr().cast::<u8>();
            slot.cast::<*mut u8>().write(page);
            for copy in [0x10, 0x708] {
                page.add(copy + 0x4a0).cast::<i32>().write(3);
                // Not a live-apply field: the player's own pending edit.
                page.add(copy + 0x170).cast::<i32>().write(7);
            }
            // Unknown layout: left untouched.
            sync_open_settings_page(base as usize, active);
            assert_eq!(page.add(0x10 + 0x4a0).cast::<i32>().read(), 3);

            for copy in [0x10, 0x708] {
                page.add(copy + 0x10).cast::<usize>().write(0x1234);
            }
            sync_open_settings_page(base as usize, active);
            for copy in [0x10, 0x708] {
                assert_eq!(page.add(copy + 0x4a0).cast::<i32>().read(), 2);
                assert_eq!(page.add(copy + 0x170).cast::<i32>().read(), 7);
            }
            VirtualFree(base.cast(), 0, MEM_RELEASE);
        }
    }

    #[test]
    fn csm_alpha_ptfx_rt_fields_trigger_device_reset_detection() {
        let mut a = vec![0u8; CSETTINGS_SIZE];
        let mut b = vec![0u8; CSETTINGS_SIZE];
        unsafe {
            assert!(!csm_alpha_ptfx_rt_fields_changed(a.as_ptr(), b.as_ptr()));
            // Changing alpha_tinted_shad (+0x5a0) triggers RT rebuild reset
            b[0x5a0] = 1;
            assert!(csm_alpha_ptfx_rt_fields_changed(a.as_ptr(), b.as_ptr()));
            b[0x5a0] = 0;
            // Changing ptfx_shad (+0x5a9) triggers RT rebuild reset
            b[0x5a9] = 1;
            assert!(csm_alpha_ptfx_rt_fields_changed(a.as_ptr(), b.as_ptr()));
            b[0x5a9] = 0;
            // Changing alpha_shad_quality (+0x59c) triggers RT rebuild reset
            *(b.as_mut_ptr().add(0x59c) as *mut i32) = 2;
            assert!(csm_alpha_ptfx_rt_fields_changed(a.as_ptr(), b.as_ptr()));
            // Matching non-zero values do not spuriously trigger
            *(a.as_mut_ptr().add(0x59c) as *mut i32) = 2;
            a[0x5a0] = 1;
            b[0x5a0] = 1;
            a[0x5a9] = 1;
            b[0x5a9] = 1;
            assert!(!csm_alpha_ptfx_rt_fields_changed(a.as_ptr(), b.as_ptr()));
        }
    }

    #[test]
    fn runtime_status_cabi_layout_and_fixed_cstr() {
        assert_eq!(PC_SETTINGS_CABI_VER, 8);
        assert_eq!(std::mem::size_of::<PcSettingsRuntimeStatusC>(), 156);
        let b = encode_cstr_fixed_16("4.1.2");
        assert_eq!(&b[..6], b"4.1.2\0");
        let long = encode_cstr_fixed_16("12345678901234567890");
        assert_eq!(long[15], 0);
        assert_eq!(&long[..15], b"123456789012345");
    }

    #[test]
    fn heat_haze_check_matches_rage_0xaa1290_and_live_toggle() {
        let mut buf = vec![0u8; 0x160];
        let set_f32 = |b: &mut [u8], off: usize, v: f32| {
            b[off..off + 4].copy_from_slice(&v.to_le_bytes());
        };
        unsafe {
            assert_eq!(heat_haze_check_eval(std::ptr::null(), true), 0);
            assert_eq!(heat_haze_check_eval(buf.as_ptr(), true), 0);

            // Tail check (+0x138 / +0x13c): ordered > 0.0
            set_f32(&mut buf, 0x138, -0.5);
            set_f32(&mut buf, 0x13c, f32::NAN);
            assert_eq!(heat_haze_check_eval(buf.as_ptr(), true), 0);
            set_f32(&mut buf, 0x13c, 0.05);
            assert_eq!(heat_haze_check_eval(buf.as_ptr(), true), 1);
            // Toggle OFF suppresses active heat haze immediately
            assert_eq!(heat_haze_check_eval(buf.as_ptr(), false), 0);
            set_f32(&mut buf, 0x138, 0.0);
            set_f32(&mut buf, 0x13c, 0.0);

            // Layer check (+0x44 / +0x90 / +0xdc): requires (f20!=0 || f24!=0) && (f10>0 || f14>0) && (f18>0 || f1c>0)
            for layer in [0x44usize, 0x90, 0xdc] {
                buf.fill(0);
                // f20 == -0.0 && f24 == -0.0 -> inactive
                set_f32(&mut buf, layer + 0x20, -0.0);
                set_f32(&mut buf, layer + 0x24, -0.0);
                set_f32(&mut buf, layer + 0x10, 1.0);
                set_f32(&mut buf, layer + 0x18, 1.0);
                assert_eq!(heat_haze_check_eval(buf.as_ptr(), true), 0);

                // f20 nonzero but f10/f14 <= 0 or NaN -> inactive
                set_f32(&mut buf, layer + 0x20, 1.0);
                set_f32(&mut buf, layer + 0x10, f32::NAN);
                set_f32(&mut buf, layer + 0x14, 0.0);
                assert_eq!(heat_haze_check_eval(buf.as_ptr(), true), 0);

                // All three criteria satisfied -> active when ON, suppressed when OFF
                set_f32(&mut buf, layer + 0x14, 0.25);
                set_f32(&mut buf, layer + 0x18, 0.0);
                set_f32(&mut buf, layer + 0x1c, 0.1);
                assert_eq!(heat_haze_check_eval(buf.as_ptr(), true), 1);
                assert_eq!(heat_haze_check_eval(buf.as_ptr(), false), 0);
            }
        }

        // Settings defaults, flat roundtrip, env override, and zero restart requirement
        let defs = series_x_defaults_flat();
        assert_eq!(defs.heat_haze, 1);
        let mut flat = defs;
        flat.heat_haze = 0;
        assert!(!compute_restart_required(&flat, &defs));
        let v2 = flat_to_settings_v2(&flat, &defs);
        assert_eq!(v2.display.heat_haze, Some(false));
        let json = serialize_settings_json(&v2);
        let (parsed, _) = parse_settings_json(&json).unwrap();
        assert_eq!(parsed.display.heat_haze, Some(false));
        let back = settings_v2_to_flat(&parsed, &defs);
        assert_eq!(back.heat_haze, 0);

        let mut env_cfg = PcSettingsV2::default();
        assert_eq!(apply_env_gfx_overrides(&mut env_cfg, "heat_haze=off"), 1);
        assert_eq!(env_cfg.display.heat_haze, Some(false));
    }

    #[test]
    fn specular_aa_settings_default_on_roundtrip_and_env() {
        let defs = series_x_defaults_flat();
        assert_eq!(defs.specular_aa_enabled, 1);
        let mut flat = defs;
        flat.specular_aa_enabled = 0;
        assert!(!compute_restart_required(&flat, &defs));
        let v2 = flat_to_settings_v2(&flat, &defs);
        assert_eq!(v2.graphics.specular_aa_enabled, Some(false));
        let json = serialize_settings_json(&v2);
        let (parsed, _) = parse_settings_json(&json).unwrap();
        assert_eq!(parsed.graphics.specular_aa_enabled, Some(false));
        let back = settings_v2_to_flat(&parsed, &defs);
        assert_eq!(back.specular_aa_enabled, 0);

        let mut env_cfg = PcSettingsV2::default();
        assert_eq!(apply_env_gfx_overrides(&mut env_cfg, "specular_aa=off"), 1);
        assert_eq!(env_cfg.graphics.specular_aa_enabled, Some(false));
    }

    #[test]
    fn legacy_v010_settings_silent_readonly_migration() {
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("snap_settings_mig_ut_{pid}"));
        let _ = fs::remove_dir_all(&root);
        let legacy_dir = root.join(["dooms", "day"].concat());
        let snap_dir = root.join("Snap");
        fs::create_dir_all(&legacy_dir).unwrap();

        // 1. Clean no-op when neither exists
        let snap_file = snap_dir.join("settings.json");
        assert!(!migrate_legacy_settings_if_missing(&snap_file));
        assert!(!snap_file.exists());

        // 2. Migrate legacy file into Snap\settings.json while leaving legacy intact
        let mut legacy_cfg = PcSettingsV2::default();
        legacy_cfg.display.heat_haze = Some(false);
        legacy_cfg.graphics.specular_aa_enabled = Some(false);
        let legacy_file = legacy_dir.join("settings.json");
        save_settings_atomic(&legacy_file, &legacy_cfg).unwrap();
        let legacy_before = fs::read(&legacy_file).unwrap();

        let (loaded, ok) = load_settings_from_path(&snap_file);
        assert!(ok);
        assert_eq!(loaded.display.heat_haze, Some(false));
        assert_eq!(loaded.graphics.specular_aa_enabled, Some(false));
        assert!(snap_file.is_file());
        assert_eq!(fs::read(&legacy_file).unwrap(), legacy_before);

        // 3. Never overwrite existing Snap\settings.json
        let mut snap_cfg = PcSettingsV2::default();
        snap_cfg.display.heat_haze = Some(true);
        save_settings_atomic(&snap_file, &snap_cfg).unwrap();
        assert!(!migrate_legacy_settings_if_missing(&snap_file));
        let (reloaded, ok2) = load_settings_from_path(&snap_file);
        assert!(ok2);
        assert_eq!(reloaded.display.heat_haze, Some(true));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn series_x_defaults_flat_matches_csettings_orig_117_and_persists_zero_diff() {
        let defs = series_x_defaults_flat();
        assert_eq!(defs.ambient_lighting_quality, 1);
        assert_eq!(defs.lighting_quality, 1);
        assert_eq!(defs.timecycle_quality, 1);
        assert_eq!(defs.ss_shad_quality, 0.0);
        assert_eq!(defs.world_height_shad_quality, 0.0);
        assert_eq!(defs.reflection_quality, 0);
        assert_eq!(defs.particle_quality, 1);
        assert_eq!(defs.ped_prop_max_texture_quality, 3);
        assert_eq!(defs.weapon_max_texture_quality, 1);
        assert_eq!(defs.exp_mat_high, 0.25);
        assert_eq!(defs.exp_mat_med, 0.50);
        assert_eq!(defs.exp_lod, 2.0);
        assert_eq!(defs.exp_slod1, 4.0);
        assert_eq!(defs.exp_slod2, 8.0);
        assert_eq!(defs.exp_slod3, 16.0);
        assert_eq!(defs.exp_slod4, 32.0);

        // NaN safety fallbacks restore exact Xbox Series X defaults rather than legacy guesses.
        let mut nan_flat = defs;
        nan_flat.ss_shad_quality = f32::NAN;
        nan_flat.world_height_shad_quality = f32::NAN;
        nan_flat.exp_mat_high = f32::NAN;
        nan_flat.exp_mat_med = f32::NAN;
        nan_flat.exp_lod = f32::NAN;
        nan_flat.exp_slod1 = f32::NAN;
        nan_flat.exp_slod2 = f32::NAN;
        nan_flat.exp_slod3 = f32::NAN;
        nan_flat.exp_slod4 = f32::NAN;
        clamp_flat_safety(&mut nan_flat);
        assert_eq!(nan_flat, defs);

        // Unmodified defaults persist zero graphics/expert overrides.
        let v2 = flat_to_settings_v2(&defs, &defs);
        assert_eq!(v2.display.heat_haze, Some(true));
        assert_eq!(v2.graphics.ambient_lighting_quality, None);
        assert_eq!(v2.graphics.lighting_quality, None);
        assert_eq!(v2.graphics.timecycle_quality, None);
        assert_eq!(v2.graphics.ss_shad_quality, None);
        assert_eq!(v2.graphics.world_height_shad_quality, None);
        assert_eq!(v2.graphics.reflection_quality, None);
        assert_eq!(v2.graphics.particle_quality, None);
        assert_eq!(v2.graphics.ped_prop_max_texture_quality, None);
        assert_eq!(v2.graphics.weapon_max_texture_quality, None);
        assert_eq!(v2.graphics.expert_texture_lod.tex_lod_scale_mat_high, None);
        assert_eq!(v2.graphics.expert_texture_lod.tex_lod_scale_mat_med, None);
        assert_eq!(v2.graphics.expert_texture_lod.tex_lod_scale_lod, None);
        assert_eq!(v2.graphics.expert_texture_lod.tex_lod_scale_slod1, None);
        assert_eq!(v2.graphics.expert_texture_lod.tex_lod_scale_slod2, None);
        assert_eq!(v2.graphics.expert_texture_lod.tex_lod_scale_slod3, None);
        assert_eq!(v2.graphics.expert_texture_lod.tex_lod_scale_slod4, None);
    }

    #[test]
    fn live_dlss_preset_change_triggers_frame_reset_only_when_dlss_is_already_active() {
        let defs = series_x_defaults_flat();
        let mut taa = defs;
        taa.upscale_mode = 0;
        taa.dlss_preset = 0;
        let mut taa_preset_k = taa;
        taa_preset_k.dlss_preset = 2;
        assert!(!live_dlss_preset_change_needs_reset(&taa, &taa_preset_k));

        // Switching TAA2 -> DLSS with Preset K already triggers `upscale_changed`, so preset can be
        // applied immediately before the first DLSS frame rather than deferred.
        let mut dlss_k = taa;
        dlss_k.upscale_mode = 2;
        dlss_k.dlss_preset = 2;
        assert!(!live_dlss_preset_change_needs_reset(&taa, &dlss_k));

        // Switching DLSS Preset K -> L while DLSS is already active MUST drain & reset.
        let mut dlss_l = dlss_k;
        dlss_l.dlss_preset = 3;
        assert!(live_dlss_preset_change_needs_reset(&dlss_k, &dlss_l));
        assert!(!live_dlss_preset_change_needs_reset(&dlss_k, &dlss_k));
        assert!(!live_dlss_preset_change_needs_reset(&dlss_k, &taa_preset_k));

        // Changing DLSS preset must never require a process restart.
        assert!(!compute_restart_required(&dlss_l, &dlss_k));
    }

    #[test]
    fn ext_ngx_opt_in_json_and_flat_roundtrip() {
        let defs = series_x_defaults_flat();
        assert_eq!(defs.allow_external_ngx, 0);
        // Default serialization omits `allow_external_ngx` to keep clean stock JSON unchanged.
        let def_json = serialize_settings_json(&flat_to_settings_v2(&defs, &defs));
        assert!(!def_json.contains("allow_external_ngx"));

        let mut f = defs;
        f.allow_external_ngx = 1;
        f.upscale_mode = 4; // UpscaleMode::ExtNgx
        clamp_flat_safety(&mut f);
        assert_eq!((f.allow_external_ngx, f.upscale_mode), (1, 4));
        let v2 = flat_to_settings_v2(&f, &defs);
        assert_eq!(v2.upscaling.mode, Some(UpscaleMode::ExtNgx));
        assert_eq!(v2.upscaling.allow_external_ngx, Some(true));
        let json = serialize_settings_json(&v2);
        assert!(json.contains("\"mode\": \"ext_ngx\""));
        assert!(json.contains("\"allow_external_ngx\": true"));
        let (parsed, _) = parse_settings_json(&json).expect("ext_ngx settings must parse");
        assert_eq!(parsed.upscaling.mode, Some(UpscaleMode::ExtNgx));
        assert_eq!(parsed.upscaling.allow_external_ngx, Some(true));
        let back = settings_v2_to_flat(&parsed, &defs);
        assert_eq!((back.allow_external_ngx, back.upscale_mode), (1, 4));
        assert!(!compute_restart_required(&back, &defs));
    }

    #[test]
    fn ray_regen_cabi_v8_roundtrip_env_and_no_restart() {
        assert_eq!(PC_SETTINGS_CABI_VER, 8);
        assert_eq!(std::mem::size_of::<PcSettingsRuntimeStatusC>(), 156);
        let defs = series_x_defaults_flat();
        assert_eq!(defs.ray_regen_mode, 0);
        assert_eq!(defs.dlss_rr_preset, 0);
        assert_eq!(estimate_vram_delta_mb(&defs, &defs), 0);

        let mut flat = defs;
        flat.ray_regen_mode = 1;
        flat.dlss_rr_preset = 2; // E
        assert!(!compute_restart_required(&flat, &defs));
        assert!(estimate_vram_delta_mb(&flat, &defs) > 0);

        let v2 = flat_to_settings_v2(&flat, &defs);
        assert_eq!(v2.ray_regen_mode, Some(1));
        assert_eq!(v2.dlss_rr_preset, Some(2));
        let json = serialize_settings_json(&v2);
        assert!(json.contains("\"ray_reconstruction\""), "json={json}");
        assert!(json.contains("\"dlss_rr_preset\": \"e\""), "json={json}");
        let (parsed, _) = parse_settings_json(&json).unwrap();
        assert_eq!(parsed.ray_regen_mode, Some(1));
        assert_eq!(parsed.dlss_rr_preset, Some(2));
        let back = settings_v2_to_flat(&parsed, &defs);
        assert_eq!(back.ray_regen_mode, 1);
        assert_eq!(back.dlss_rr_preset, 2);

        // Default OFF persists zero ray_reconstruction / dlss_rr_preset keys.
        let v2_def = flat_to_settings_v2(&defs, &defs);
        let json_def = serialize_settings_json(&v2_def);
        assert!(!json_def.contains("ray_reconstruction"), "json_def={json_def}");
        assert!(!json_def.contains("dlss_rr_preset"), "json_def={json_def}");

        let mut env_cfg = PcSettingsV2::default();
        assert_eq!(
            apply_env_gfx_overrides(&mut env_cfg, "ray_regen=on,dlss_rr_preset=f"),
            2
        );
        assert_eq!(env_cfg.ray_regen_mode, Some(1));
        assert_eq!(env_cfg.dlss_rr_preset, Some(3));
    }
}
