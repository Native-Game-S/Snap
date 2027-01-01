//! Clean-room diagnostic capture input resolution, filtering, integrity validation,
//! and `G6CAP1` serialization helpers for offline shader equivalence capture.
//!
//! Strictly default-OFF diagnostic support module (zero effect on normal rendering,
//! submission sync, resource lifetimes, or production defaults).
//!
//! Sub-item 1 (Selective `pool0` Bindless SRV inputs):
//! - Contract C (`CascadesSingleSlot`): 8 `CS_ShadowRenderTiledCascades*` variants sharing
//!   one contact-shadow depth `Texture2D` SRV slot at `table0+68` byte offset `+536` (`& 0x07FF_FFFF`).
//! - Contract A (`ShadowMaskAtlas`): `b690dcdb564a` / `ee48bcb1aac8` selective caster shadow atlas
//!   (`table0+0` 136B records, `table0+27` 512B light-table bounds check) + contact-shadow depths
//!   (`table0+178` `+536/+540`), 100% aligned with `tools/shader_verify/src/pool0_input.rs`.
//!
//! Hard invariants:
//! - Never dumps the full `0..327_680` `pool0` heap.
//! - Never pads missing/truncated inputs with zeros.
//! - Explicitly reports every missing, stale, out-of-range, wrong-kind, or truncated input.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

/// Persistent `POOL0` bindless descriptor heap upper bound in RAGE PC layout (`0..327_680`).
pub const POOL0_SLOT_LIMIT: u32 = 327_680;
/// Total shader-visible view heap limit (`VIEW_HEAP_LIMIT` in `shader_verify`).
pub const VIEW_HEAP_LIMIT: u32 = 997_920;
/// Maximum single resource readback size (matches `diag_shader_capture.rs`).
pub const MAX_TEXTURE_CAPTURE_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum single buffer readback size (matches `diag_shader_capture.rs`).
pub const MAX_BUFFER_CAPTURE_BYTES: u64 = 64 * 1024 * 1024;
/// Hard cap on per-target capture count even when `GTA6_CAPTURE_MAX_COUNT` is overridden.
pub const MAX_CAPTURES_PER_KEY_HARD_CAP: u32 = 4;

/// D3D12 SRV/UAV dimension numeric tags matching `G6CAP1` `view_dim`.
pub const VIEW_DIM_BUFFER: u32 = 1;
pub const VIEW_DIM_TEX1D: u32 = 2;
pub const VIEW_DIM_TEX1D_ARRAY: u32 = 3;
pub const VIEW_DIM_TEX2D: u32 = 4;
pub const VIEW_DIM_TEX2D_ARRAY: u32 = 5;
pub const VIEW_DIM_TEX2DMS: u32 = 6;
pub const VIEW_DIM_TEX2DMS_ARRAY: u32 = 7;
pub const VIEW_DIM_TEX3D: u32 = 8;
pub const VIEW_DIM_TEXCUBE: u32 = 9;
pub const VIEW_DIM_TEXCUBE_ARRAY: u32 = 10;

/// Exact 8 `cascadeshadows_rendering:CS_ShadowRenderTiledCascades*` keys (Contract C).
pub const CASCADES_SINGLE_SLOT_KEYS: &[&str] = &[
    "c143868fdbb12d366ee2e01f76e4593d",
    "c50e8d3d5edda2655e8d0b8a6ea28049",
    "5e9fcef8720eceee9ccd9aa1ee0b1a8a",
    "80fc24c85c813dec7ee633d1ce451293",
    "39d2983b3f1a41e093907e218a8d1177",
    "77510107217bb5ff15b06a510ed1ea3c",
    "96145550a0c67e48d3e75f0b06011f7e",
    "e387b84fdc0cf22389a6f89195b72176",
];

/// Exact 2 `shadowmask:CS_GenerateShadowMasks_*` keys (Contract A).
pub const SMASK_ATLAS_KEYS: &[&str] = &[
    "b690dcdb564a9e2589e317b5f33c6962",
    "ee48bcb1aac85b7a51a61c237a4e104b",
];

/// Selective `pool0` contract profile inferred from a 32-hex shader key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectivePool0Profile {
    CascadesSingleSlot,
    SMaskAtlas,
}

impl SelectivePool0Profile {
    pub fn from_key_hex(key_hex: &str) -> Option<Self> {
        let lower = key_hex.trim().to_ascii_lowercase();
        if CASCADES_SINGLE_SLOT_KEYS.iter().any(|&k| k == lower) {
            Some(Self::CascadesSingleSlot)
        } else if SMASK_ATLAS_KEYS.iter().any(|&k| k == lower) {
            Some(Self::SMaskAtlas)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::CascadesSingleSlot => "cascades_single_slot",
            Self::SMaskAtlas => "shadowmask_b690",
        }
    }
}

/// Deterministic capture gating decision (proves zero-work when disabled or over budget).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureGateDecision {
    Disabled,
    UnmatchedKey,
    BeforeTargetOccurrence,
    CountLimitReached,
    Capture { capture_index: u32 },
}

/// Evaluates whether the current dispatch/draw invocation should record a diagnostic snapshot.
///
/// Guarantees:
/// - `diag_enabled == false` always returns `Disabled` with zero side effects.
/// - `key_matched == false` always returns `UnmatchedKey`.
/// - `max_captures` is clamped to `1..=MAX_CAPTURES_PER_KEY_HARD_CAP`.
/// - Only captures occurrences `target_occurrence .. target_occurrence + max_captures`.
#[inline]
pub fn evaluate_capture_gate(
    diag_enabled: bool,
    key_matched: bool,
    occurrence_1based: u32,
    target_occurrence: u32,
    captured_so_far: u32,
    max_captures: u32,
) -> CaptureGateDecision {
    if !diag_enabled {
        return CaptureGateDecision::Disabled;
    }
    if !key_matched {
        return CaptureGateDecision::UnmatchedKey;
    }
    let cap_limit = max_captures.clamp(1, MAX_CAPTURES_PER_KEY_HARD_CAP);
    if captured_so_far >= cap_limit {
        return CaptureGateDecision::CountLimitReached;
    }
    let target = target_occurrence.max(1);
    if occurrence_1based < target {
        return CaptureGateDecision::BeforeTargetOccurrence;
    }
    CaptureGateDecision::Capture {
        capture_index: captured_so_far + 1,
    }
}

/// One required selective `pool0` (`heap_slot < 327_680`) bindless SRV descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pool0SlotReq {
    pub heap_slot: u32,
    /// Expected `D3D12_RESOURCE_DIMENSION` (`3` = Texture2D).
    pub expected_res_dim: u32,
    /// Optional expected `D3D12_SRV_DIMENSION` (`Some(4)` = Tex2D, `Some(5)` = Tex2DArray).
    pub expected_view_dim: Option<u32>,
    pub source_tag: String,
}

/// Cascades Contract C resolution from `table0+68` (`+536` dword).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CascadesPool0Resolution {
    /// Raw slot masked with `0x07FF_FFFF` is `0`: shader clamps to `RAGE_NULL_SRV_TEX2D`
    /// (contact shadow disabled; 0 `pool0` slots should be captured).
    DisabledTypedNull,
    /// Active single `pool0` `Texture2D` contact-shadow depth slot (`1..327_680`).
    SingleSlot(Pool0SlotReq),
}

/// Structured diagnostic error for selective `pool0` resolution or validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureInputError {
    pub code: &'static str,
    pub detail: String,
}

impl CaptureInputError {
    pub fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for CaptureInputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

/// Exact Cascades Contract C parser (`table0+68` byte offset `+536`, masked `& 0x07FF_FFFF`).
pub fn resolve_cascades_pool0_from_table0_68(
    table0_68_bytes: &[u8],
) -> Result<CascadesPool0Resolution, CaptureInputError> {
    if table0_68_bytes.len() < 540 {
        return Err(CaptureInputError::new(
            "incomplete_cascades_params_buffer",
            format!(
                "cascades table0+68 truncated: {} B < 540 B (need dword at +536)",
                table0_68_bytes.len()
            ),
        ));
    }
    let raw = u32::from_le_bytes(table0_68_bytes[536..540].try_into().unwrap());
    let slot = raw & 0x07FF_FFFF;
    if slot == 0 {
        return Ok(CascadesPool0Resolution::DisabledTypedNull);
    }
    if slot >= POOL0_SLOT_LIMIT {
        return Err(CaptureInputError::new(
            "invalid_pool0_slot_index",
            format!(
                "cascades table0+68+536 slot {slot} (raw={raw:#x}) >= POOL0_SLOT_LIMIT ({POOL0_SLOT_LIMIT})"
            ),
        ));
    }
    Ok(CascadesPool0Resolution::SingleSlot(Pool0SlotReq {
        heap_slot: slot,
        expected_res_dim: 3,
        expected_view_dim: Some(VIEW_DIM_TEX2D),
        source_tag: "cascades_contact_depth(t0+68+536)".to_string(),
    }))
}

/// Deterministically resolved ShadowMask Contract A requirements (matches `shader_verify::pool0_input`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SMaskPool0Plan {
    pub caster_entry_count: usize,
    pub light_entry_count: usize,
    pub required_slots: Vec<Pool0SlotReq>,
}

/// Exact ShadowMask Contract A parser (`table0+0` 136B caster table, `table0+27` 512B light table,
/// `table0+178` `+536/+540` contact-shadow depth slots).
///
/// Mirrors `tools/shader_verify/src/pool0_input.rs::resolve_shadowmask_b690_pool0_requirements`
/// bit-for-bit so producer filtering and 06 receiver validation never drift.
pub fn resolve_smask_pool0_from_tables(
    caster_bytes: &[u8],
    light_bytes: &[u8],
    params_bytes: &[u8],
) -> Result<SMaskPool0Plan, CaptureInputError> {
    if caster_bytes.len() < 136 || caster_bytes.len() % 136 != 0 {
        return Err(CaptureInputError::new(
            "incomplete_slot_pre_file",
            format!(
                "shadowmask caster_table (table0+0) size {} B invalid (must be non-empty multiple of 136 B)",
                caster_bytes.len()
            ),
        ));
    }
    let caster_entry_count = caster_bytes.len() / 136;

    if light_bytes.len() < 512 {
        return Err(CaptureInputError::new(
            "incomplete_slot_pre_file",
            format!(
                "shadowmask light_table (table0+27) truncated: {} B < 512 B",
                light_bytes.len()
            ),
        ));
    }
    let light_entry_count = light_bytes.len() / 512;
    for i in 0..light_entry_count {
        let off = i * 512 + 64;
        let w16 = u32::from_le_bytes(light_bytes[off..off + 4].try_into().unwrap());
        let cid = ((w16 >> 9) & 511) as usize;
        if cid != 511 && cid >= caster_entry_count {
            return Err(CaptureInputError::new(
                "incomplete_slot_pre_file",
                format!(
                    "shadowmask light[{i}] references caster_id={cid} >= captured caster_entry_count={caster_entry_count}"
                ),
            ));
        }
    }

    if params_bytes.len() < 544 {
        return Err(CaptureInputError::new(
            "incomplete_slot_pre_file",
            format!(
                "shadowmask shadow_params (table0+178) truncated: {} B < 544 B (need +536/+540)",
                params_bytes.len()
            ),
        ));
    }

    let mut by_slot: BTreeMap<u32, (u32, String)> = BTreeMap::new();
    for cid in 0..caster_entry_count {
        let off = cid * 136;
        let w0 = u32::from_le_bytes(caster_bytes[off..off + 4].try_into().unwrap());
        let p0 = u32::from_le_bytes(caster_bytes[off + 4..off + 8].try_into().unwrap());
        if p0 == 0 {
            continue;
        }
        if p0 >= POOL0_SLOT_LIMIT {
            return Err(CaptureInputError::new(
                "invalid_pool0_slot_index",
                format!(
                    "shadowmask caster[{cid}] references out-of-range pool0 slot {p0} >= {POOL0_SLOT_LIMIT}"
                ),
            ));
        }
        // Real GTA VI `table0+0` unused placeholder caster entries have `w0 == 0` and point to
        // RAGE's persistent dummy `Texture2D` (e.g. `pool0` slot 32, `view_dim=4`). Active spot
        // casters have `(w0 & 3) == 3` (`Texture2D`), while omni/cube casters have `(w0 & 3) == 1|2`
        // (`Texture2DArray`).
        let exp_vd = if (w0 & 3) == 3 || w0 == 0 {
            VIEW_DIM_TEX2D
        } else {
            VIEW_DIM_TEX2D_ARRAY
        };
        if let Some((prev_vd, prev_src)) = by_slot.get(&p0) {
            if *prev_vd != exp_vd {
                return Err(CaptureInputError::new(
                    "invalid_pool0_slot_resource",
                    format!(
                        "shadowmask pool0 slot {p0} has conflicting view_dim: {prev_src}={} vs caster[{cid}]={}",
                        view_dim_name(*prev_vd),
                        view_dim_name(exp_vd)
                    ),
                ));
            }
        } else {
            by_slot.insert(p0, (exp_vd, format!("caster[{cid}]")));
        }
    }

    for (byte_off, tag) in [(536usize, "contact_depth_0"), (540usize, "contact_depth_1")] {
        let p0 = u32::from_le_bytes(params_bytes[byte_off..byte_off + 4].try_into().unwrap());
        if p0 == 0 || p0 >= POOL0_SLOT_LIMIT {
            return Err(CaptureInputError::new(
                "invalid_pool0_slot_index",
                format!(
                    "shadowmask {tag} (table0+178+{byte_off}) has invalid pool0 slot {p0} (expected 1..{POOL0_SLOT_LIMIT})"
                ),
            ));
        }
        if let Some((prev_vd, prev_src)) = by_slot.get(&p0) {
            if *prev_vd != VIEW_DIM_TEX2D {
                return Err(CaptureInputError::new(
                    "invalid_pool0_slot_resource",
                    format!(
                        "shadowmask pool0 slot {p0} has conflicting view_dim: {prev_src}={} vs {tag}=Texture2D",
                        view_dim_name(*prev_vd)
                    ),
                ));
            }
        } else {
            by_slot.insert(p0, (VIEW_DIM_TEX2D, tag.to_string()));
        }
    }

    let required_slots = by_slot
        .into_iter()
        .map(|(heap_slot, (vd, source_tag))| Pool0SlotReq {
            heap_slot,
            expected_res_dim: 3,
            expected_view_dim: Some(vd),
            source_tag,
        })
        .collect();

    Ok(SMaskPool0Plan {
        caster_entry_count,
        light_entry_count,
        required_slots,
    })
}

/// Parses optional explicit `GTA6_CAPTURE_POOL0_SLOTS` allowlist (`<key12>=32,1341;...`).
/// Rejects out-of-range (`0` or `>= 327_680`) and deduplicates deterministically.
pub fn parse_explicit_pool0_allowlist(
    raw: &str,
) -> Result<BTreeMap<String, Vec<Pool0SlotReq>>, CaptureInputError> {
    let mut out: BTreeMap<String, Vec<Pool0SlotReq>> = BTreeMap::new();
    for entry in raw.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        let Some((kpref, body)) = entry.split_once('=') else {
            return Err(CaptureInputError::new(
                "invalid_pool0_allowlist_syntax",
                format!("expected '<key>=<slot1>,<slot2>', got {:?}", entry),
            ));
        };
        let key = kpref.trim().to_ascii_lowercase();
        if key.len() < 8 {
            return Err(CaptureInputError::new(
                "invalid_pool0_allowlist_syntax",
                format!("key prefix {:?} too short (min 8 hex chars)", key),
            ));
        }
        let mut seen: BTreeSet<u32> = BTreeSet::new();
        let mut list: Vec<Pool0SlotReq> = Vec::new();
        for tok in body.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let (slot_s, vd_opt) = match tok.split_once(':') {
                Some((s, kind)) => {
                    let vd = match kind.trim().to_ascii_lowercase().as_str() {
                        "tex2d" => Some(VIEW_DIM_TEX2D),
                        "tex2darray" => Some(VIEW_DIM_TEX2D_ARRAY),
                        "texcube" => Some(VIEW_DIM_TEXCUBE),
                        "tex3d" => Some(VIEW_DIM_TEX3D),
                        "buf" | "buffer" => Some(VIEW_DIM_BUFFER),
                        other => {
                            return Err(CaptureInputError::new(
                                "invalid_pool0_allowlist_syntax",
                                format!("unsupported view kind {:?} in {:?}", other, tok),
                            ));
                        }
                    };
                    (s.trim(), vd)
                }
                None => (tok, None),
            };
            let slot: u32 = slot_s.parse().map_err(|_| {
                CaptureInputError::new(
                    "invalid_pool0_slot_index",
                    format!("invalid integer slot {:?} in allowlist", slot_s),
                )
            })?;
            if slot == 0 || slot >= POOL0_SLOT_LIMIT {
                return Err(CaptureInputError::new(
                    "invalid_pool0_slot_index",
                    format!("explicit pool0 slot {slot} out of valid range 1..{POOL0_SLOT_LIMIT}"),
                ));
            }
            if seen.insert(slot) {
                let expected_res_dim = match vd_opt {
                    Some(VIEW_DIM_BUFFER) => 1,
                    Some(VIEW_DIM_TEX1D | VIEW_DIM_TEX1D_ARRAY) => 2,
                    Some(VIEW_DIM_TEX3D) => 4,
                    _ => 3,
                };
                list.push(Pool0SlotReq {
                    heap_slot: slot,
                    expected_res_dim,
                    expected_view_dim: vd_opt,
                    source_tag: format!("explicit_allowlist({slot})"),
                });
            }
        }
        out.insert(key, list);
    }
    Ok(out)
}

#[inline]
pub fn tex_plane_count(res_fmt: u32) -> u32 {
    match res_fmt {
        19..=22 | 44..=47 => 2,
        _ => 1,
    }
}

/// Returns `(is_block_compressed, bytes_per_pixel_or_4x4_block)` matching `shader_verify::pool0_input`.
pub fn dxgi_format_footprint(fmt: u32) -> (bool, u64) {
    match fmt {
        70..=72 | 79..=81 => (true, 8),
        73..=78 | 82..=84 | 94..=99 => (true, 16),
        1..=4 => (false, 16),
        5..=8 => (false, 12),
        9..=22 => (false, 8),
        23..=47 | 67 | 87..=93 => (false, 4),
        48..=59 | 85..=86 => (false, 2),
        60..=65 => (false, 1),
        _ => (false, 0),
    }
}

pub fn view_dim_name(vd: u32) -> &'static str {
    match vd {
        VIEW_DIM_BUFFER => "Buffer",
        VIEW_DIM_TEX1D => "Texture1D",
        VIEW_DIM_TEX1D_ARRAY => "Texture1DArray",
        VIEW_DIM_TEX2D => "Texture2D",
        VIEW_DIM_TEX2D_ARRAY => "Texture2DArray",
        VIEW_DIM_TEX2DMS => "Texture2DMS",
        VIEW_DIM_TEX2DMS_ARRAY => "Texture2DMSArray",
        VIEW_DIM_TEX3D => "Texture3D",
        VIEW_DIM_TEXCUBE => "TextureCube",
        VIEW_DIM_TEXCUBE_ARRAY => "TextureCubeArray",
        _ => "Unknown",
    }
}

/// Lightweight descriptor metadata snapshot (decoupled from D3D12 COM pointers for pure-CPU testing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotDescriptorMeta {
    pub heap_slot: u32,
    pub live: bool,
    pub is_uav: bool,
    pub res_dim: u32,
    pub res_fmt: u32,
    pub view_dim: u32,
    pub view_fmt: u32,
    pub width: u64,
    pub height: u32,
    pub depth_or_array: u16,
    pub mip_levels: u16,
    pub first_elem: u64,
    pub num_elems: u32,
    pub stride: u32,
    pub raw_flags: u32,
    pub mip_slice: u32,
    pub first_slice: u32,
    pub plane_slice: u32,
    pub row_pitch: u32,
    pub slice_pitch: u32,
    pub copy_bytes: u64,
}

/// Computes the exact minimum valid byte size for a captured slot `pre` buffer/texture file,
/// matching `shader_verify::pool0_input::validate_captured_slot_integrity` so truncated data
/// is rejected at capture time rather than silently zero-padded or emitted.
pub fn validate_slot_meta_and_byte_len(
    m: &SlotDescriptorMeta,
    actual_bytes: u64,
) -> Result<(), CaptureInputError> {
    if m.heap_slot >= VIEW_HEAP_LIMIT {
        return Err(CaptureInputError::new(
            "invalid_snapshot_boundary",
            format!("slot {} >= VIEW_HEAP_LIMIT ({VIEW_HEAP_LIMIT})", m.heap_slot),
        ));
    }
    if !m.live {
        return Err(CaptureInputError::new(
            "stale_pool0_resource",
            format!("slot {} references a retired/dead resource", m.heap_slot),
        ));
    }
    let dim_ok = match m.res_dim {
        1 => m.view_dim == VIEW_DIM_BUFFER,
        2 => matches!(m.view_dim, VIEW_DIM_TEX1D | VIEW_DIM_TEX1D_ARRAY),
        3 => {
            if m.is_uav {
                matches!(m.view_dim, VIEW_DIM_TEX2D | VIEW_DIM_TEX2D_ARRAY)
            } else {
                matches!(
                    m.view_dim,
                    VIEW_DIM_TEX2D
                        | VIEW_DIM_TEX2D_ARRAY
                        | VIEW_DIM_TEX2DMS
                        | VIEW_DIM_TEX2DMS_ARRAY
                        | VIEW_DIM_TEXCUBE
                        | VIEW_DIM_TEXCUBE_ARRAY
                )
            }
        }
        4 => m.view_dim == VIEW_DIM_TEX3D,
        _ => false,
    };
    if !dim_ok {
        return Err(CaptureInputError::new(
            "invalid_slot_resource_kind",
            format!(
                "slot {} incompatible res_dim={} vs view_dim={} ({}) is_uav={}",
                m.heap_slot,
                m.res_dim,
                m.view_dim,
                view_dim_name(m.view_dim),
                m.is_uav
            ),
        ));
    }
    if actual_bytes == 0 {
        return Err(CaptureInputError::new(
            "incomplete_slot_pre_file",
            format!("slot {} has 0 bytes", m.heap_slot),
        ));
    }
    if m.res_dim == 1 {
        if m.width == 0 || m.copy_bytes > MAX_BUFFER_CAPTURE_BYTES {
            return Err(CaptureInputError::new(
                "invalid_snapshot_boundary",
                format!(
                    "buffer slot {} invalid width={} copy_bytes={}",
                    m.heap_slot, m.width, m.copy_bytes
                ),
            ));
        }
        if actual_bytes < m.width {
            return Err(CaptureInputError::new(
                "incomplete_slot_pre_file",
                format!(
                    "buffer slot {} truncated: {} B < declared width {} B",
                    m.heap_slot, actual_bytes, m.width
                ),
            ));
        }
        if m.num_elems > 0 {
            let elem_bytes: u64 = if m.stride > 0 {
                u64::from(m.stride)
            } else if (m.raw_flags & 1) != 0 {
                4
            } else {
                let (_, bpp) = dxgi_format_footprint(m.view_fmt);
                bpp.max(1)
            };
            let view_bytes = u64::from(m.num_elems).saturating_mul(elem_bytes);
            if view_bytes > actual_bytes {
                return Err(CaptureInputError::new(
                    "invalid_slot_view_range",
                    format!(
                        "buffer slot {} view requires {}*{}={} B > actual {} B",
                        m.heap_slot, m.num_elems, elem_bytes, view_bytes, actual_bytes
                    ),
                ));
            }
        }
    } else {
        if m.width == 0 || m.height == 0 || m.copy_bytes > MAX_TEXTURE_CAPTURE_BYTES {
            return Err(CaptureInputError::new(
                "invalid_snapshot_boundary",
                format!(
                    "texture slot {} invalid dims {}x{} copy_bytes={}",
                    m.heap_slot, m.width, m.height, m.copy_bytes
                ),
            ));
        }
        if m.mip_levels == 0 || m.depth_or_array == 0 {
            return Err(CaptureInputError::new(
                "invalid_slot_view_range",
                format!(
                    "texture slot {} zero mip_levels={} or depth_or_array={}",
                    m.heap_slot, m.mip_levels, m.depth_or_array
                ),
            ));
        }
        if m.mip_slice >= u32::from(m.mip_levels) {
            return Err(CaptureInputError::new(
                "invalid_slot_view_range",
                format!(
                    "texture slot {} mip_slice={} >= mip_levels={}",
                    m.heap_slot, m.mip_slice, m.mip_levels
                ),
            ));
        }
        if m.first_slice >= u32::from(m.depth_or_array) {
            return Err(CaptureInputError::new(
                "invalid_slot_view_range",
                format!(
                    "texture slot {} first_slice={} >= depth_or_array={}",
                    m.heap_slot, m.first_slice, m.depth_or_array
                ),
            ));
        }
        let max_planes = tex_plane_count(m.res_fmt);
        if m.plane_slice >= max_planes {
            return Err(CaptureInputError::new(
                "invalid_slot_view_range",
                format!(
                    "texture slot {} plane_slice={} >= plane_count({})={}",
                    m.heap_slot, m.plane_slice, m.res_fmt, max_planes
                ),
            ));
        }
        if matches!(m.view_dim, VIEW_DIM_TEXCUBE | VIEW_DIM_TEXCUBE_ARRAY)
            && m.depth_or_array < 6
        {
            return Err(CaptureInputError::new(
                "invalid_slot_view_range",
                format!(
                    "texture slot {} view_dim={} requires depth_or_array >= 6, got {}",
                    m.heap_slot,
                    view_dim_name(m.view_dim),
                    m.depth_or_array
                ),
            ));
        }
        let (is_bc, bpp) = dxgi_format_footprint(m.res_fmt);
        let rows = if is_bc {
            u64::from(m.height).div_ceil(4).max(1)
        } else {
            u64::from(m.height).max(1)
        };
        let w_units = if is_bc {
            m.width.div_ceil(4).max(1)
        } else {
            m.width.max(1)
        };
        let min_last_row = if bpp > 0 { w_units.saturating_mul(bpp) } else { 1 };
        let min_slice0 = if m.row_pitch > 0 {
            rows.saturating_sub(1)
                .saturating_mul(u64::from(m.row_pitch))
                .saturating_add(min_last_row)
        } else {
            rows.saturating_mul(min_last_row)
        };
        if actual_bytes < min_slice0 {
            return Err(CaptureInputError::new(
                "incomplete_slot_pre_file",
                format!(
                    "texture slot {} truncated: {} B < mip0 min {} B (fmt={} {}x{} row_pitch={})",
                    m.heap_slot, actual_bytes, min_slice0, m.res_fmt, m.width, m.height, m.row_pitch
                ),
            ));
        }
        if !m.is_uav && m.res_dim != 4 && m.depth_or_array > 1 && m.slice_pitch > 0 {
            let min_arr = u64::from(m.depth_or_array - 1)
                .saturating_mul(u64::from(m.slice_pitch))
                .saturating_add(min_slice0);
            if actual_bytes < min_arr {
                return Err(CaptureInputError::new(
                    "incomplete_slot_pre_file",
                    format!(
                        "texture array slot {} truncated: {} B < {} slices min {} B (slice_pitch={})",
                        m.heap_slot, actual_bytes, m.depth_or_array, min_arr, m.slice_pitch
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Validates one selective `pool0` requirement against a candidate descriptor meta.
pub fn validate_pool0_candidate(
    req: &Pool0SlotReq,
    meta_opt: Option<&SlotDescriptorMeta>,
) -> Result<(), CaptureInputError> {
    if req.heap_slot == 0 || req.heap_slot >= POOL0_SLOT_LIMIT {
        return Err(CaptureInputError::new(
            "invalid_pool0_slot_index",
            format!(
                "pool0 slot {} ({}) out of valid range 1..{POOL0_SLOT_LIMIT}",
                req.heap_slot, req.source_tag
            ),
        ));
    }
    let Some(m) = meta_opt else {
        return Err(CaptureInputError::new(
            "missing_required_pool0_slot",
            format!(
                "pool0 slot {} ({}) missing from live GPU descriptor metadata",
                req.heap_slot, req.source_tag
            ),
        ));
    };
    if m.heap_slot != req.heap_slot {
        return Err(CaptureInputError::new(
            "wrong_pool0_slot_binding",
            format!(
                "pool0 request expected slot {} ({}), got descriptor for slot {}",
                req.heap_slot, req.source_tag, m.heap_slot
            ),
        ));
    }
    if m.is_uav {
        return Err(CaptureInputError::new(
            "invalid_pool0_slot_resource",
            format!(
                "pool0 slot {} ({}) must be read-only SRV (is_uav=0), got is_uav=1",
                req.heap_slot, req.source_tag
            ),
        ));
    }
    if let Some(exp_vd) = req.expected_view_dim {
        if m.res_dim != req.expected_res_dim || m.view_dim != exp_vd {
            return Err(CaptureInputError::new(
                "invalid_pool0_slot_resource",
                format!(
                    "pool0 slot {} ({}) mismatch: expected res_dim={} view_dim={} ({}), got res_dim={} view_dim={} ({})",
                    req.heap_slot,
                    req.source_tag,
                    req.expected_res_dim,
                    exp_vd,
                    view_dim_name(exp_vd),
                    m.res_dim,
                    m.view_dim,
                    view_dim_name(m.view_dim)
                ),
            ));
        }
    }
    validate_slot_meta_and_byte_len(m, m.copy_bytes)
}

/// Result of selective `pool0` filtering & integrity check for one dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectivePool0Report {
    pub profile: String,
    pub status: &'static str, // "COMPLETE" | "DISABLED_TYPED_NULL" | "INCOMPLETE"
    pub accepted_slots: Vec<u32>,
    pub issues: Vec<CaptureInputError>,
}

impl SelectivePool0Report {
    #[allow(dead_code)]
    pub fn is_complete(&self) -> bool {
        self.issues.is_empty() && matches!(self.status, "COMPLETE" | "DISABLED_TYPED_NULL")
    }

    pub fn format_diagnostics(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "# G6CAP1_SELECTIVE_POOL0_DIAG");
        let _ = writeln!(out, "profile={}", self.profile);
        let _ = writeln!(out, "status={}", self.status);
        let acc: Vec<String> = self.accepted_slots.iter().map(|s| s.to_string()).collect();
        let _ = writeln!(out, "accepted_pool0_slots={}", acc.join(","));
        let _ = writeln!(out, "issue_count={}", self.issues.len());
        for (i, err) in self.issues.iter().enumerate() {
            let _ = writeln!(out, "issue[{i}]={}: {}", err.code, err.detail);
        }
        out
    }
}

/// Deduplicates `reqs`, validates each against `lookup`, and returns accepted slots + explicit issues.
/// Never inserts missing/invalid slots and never pads zeros.
pub fn filter_and_validate_pool0_requests<F>(
    profile: &str,
    reqs: &[Pool0SlotReq],
    mut lookup: F,
) -> SelectivePool0Report
where
    F: FnMut(u32) -> Option<SlotDescriptorMeta>,
{
    let mut seen: BTreeSet<u32> = BTreeSet::new();
    let mut accepted_slots = Vec::new();
    let mut issues = Vec::new();

    for req in reqs {
        if !seen.insert(req.heap_slot) {
            continue;
        }
        let meta = lookup(req.heap_slot);
        match validate_pool0_candidate(req, meta.as_ref()) {
            Ok(()) => accepted_slots.push(req.heap_slot),
            Err(e) => issues.push(e),
        }
    }

    let status = if issues.is_empty() {
        "COMPLETE"
    } else {
        "INCOMPLETE"
    };
    SelectivePool0Report {
        profile: profile.to_string(),
        status,
        accepted_slots,
        issues,
    }
}

/// Post-readback verification of a completed snapshot's `table0` buffers vs captured `pool0` slots.
/// Runs AFTER GPU readback finishes so even if `table0` changed or could not be CPU-read before
/// dispatch, any missing/corrupt `pool0` slot is explicitly reported rather than silently accepted.
pub fn verify_captured_selective_pool0(
    profile: SelectivePool0Profile,
    root_words: &[u32; 36],
    captured_slots: &BTreeMap<u32, (SlotDescriptorMeta, Vec<u8>)>,
) -> SelectivePool0Report {
    let table0_base = root_words[0] >> 5;
    if table0_base == 0 {
        return SelectivePool0Report {
            profile: profile.as_str().to_string(),
            status: "INCOMPLETE",
            accepted_slots: Vec::new(),
            issues: vec![CaptureInputError::new(
                "missing_table0_base",
                "root_words[0] (table0 base) is 0; cannot resolve selective pool0 slots",
            )],
        };
    }

    let get_table_buf = |rel: u32, label: &str| -> Result<&[u8], CaptureInputError> {
        let want = table0_base.saturating_add(rel);
        let Some((meta, bytes)) = captured_slots.get(&want) else {
            return Err(CaptureInputError::new(
                "missing_table_buffer",
                format!("missing required {label} at table0+{rel} (heap_slot={want})"),
            ));
        };
        if meta.res_dim != 1 || meta.is_uav {
            return Err(CaptureInputError::new(
                "invalid_slot_resource_kind",
                format!(
                    "{label} at heap_slot={want} must be buffer SRV, got res_dim={} is_uav={}",
                    meta.res_dim, meta.is_uav
                ),
            ));
        }
        validate_slot_meta_and_byte_len(meta, bytes.len() as u64)?;
        Ok(bytes.as_slice())
    };

    match profile {
        SelectivePool0Profile::CascadesSingleSlot => {
            let t68 = match get_table_buf(68, "cascades_params") {
                Ok(b) => b,
                Err(e) => {
                    return SelectivePool0Report {
                        profile: profile.as_str().to_string(),
                        status: "INCOMPLETE",
                        accepted_slots: Vec::new(),
                        issues: vec![e],
                    };
                }
            };
            match resolve_cascades_pool0_from_table0_68(t68) {
                Ok(CascadesPool0Resolution::DisabledTypedNull) => SelectivePool0Report {
                    profile: profile.as_str().to_string(),
                    status: "DISABLED_TYPED_NULL",
                    accepted_slots: Vec::new(),
                    issues: Vec::new(),
                },
                Ok(CascadesPool0Resolution::SingleSlot(req)) => {
                    filter_and_validate_pool0_requests(profile.as_str(), &[req], |slot| {
                        captured_slots.get(&slot).map(|(m, b)| {
                            let mut cloned = m.clone();
                            cloned.copy_bytes = b.len() as u64;
                            cloned
                        })
                    })
                }
                Err(e) => SelectivePool0Report {
                    profile: profile.as_str().to_string(),
                    status: "INCOMPLETE",
                    accepted_slots: Vec::new(),
                    issues: vec![e],
                },
            }
        }
        SelectivePool0Profile::SMaskAtlas => {
            let cas = match get_table_buf(0, "caster_table") {
                Ok(b) => b,
                Err(e) => {
                    return SelectivePool0Report {
                        profile: profile.as_str().to_string(),
                        status: "INCOMPLETE",
                        accepted_slots: Vec::new(),
                        issues: vec![e],
                    };
                }
            };
            let lgt = match get_table_buf(27, "light_table") {
                Ok(b) => b,
                Err(e) => {
                    return SelectivePool0Report {
                        profile: profile.as_str().to_string(),
                        status: "INCOMPLETE",
                        accepted_slots: Vec::new(),
                        issues: vec![e],
                    };
                }
            };
            let prm = match get_table_buf(178, "shadow_params") {
                Ok(b) => b,
                Err(e) => {
                    return SelectivePool0Report {
                        profile: profile.as_str().to_string(),
                        status: "INCOMPLETE",
                        accepted_slots: Vec::new(),
                        issues: vec![e],
                    };
                }
            };
            match resolve_smask_pool0_from_tables(cas, lgt, prm) {
                Ok(plan) => filter_and_validate_pool0_requests(
                    profile.as_str(),
                    &plan.required_slots,
                    |slot| {
                        captured_slots.get(&slot).map(|(m, b)| {
                            let mut cloned = m.clone();
                            cloned.copy_bytes = b.len() as u64;
                            cloned
                        })
                    },
                ),
                Err(e) => SelectivePool0Report {
                    profile: profile.as_str().to_string(),
                    status: "INCOMPLETE",
                    accepted_slots: Vec::new(),
                    issues: vec![e],
                },
            }
        }
    }
}

/// Pure-CPU `G6CAP1` compute snapshot record for offline producer serialization & round-trip tests.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct G6Cap1SlotPayload {
    pub meta: SlotDescriptorMeta,
    pub srv_swizzle: u32,
    pub res_id: u32,
    pub pre_bytes: Vec<u8>,
    pub post_bytes: Option<Vec<u8>>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct G6Cap1SamplerRecord {
    pub slot: u32,
    pub filter: u32,
    pub addr_u: u32,
    pub addr_v: u32,
    pub addr_w: u32,
    pub mip_lod_bias_bits: u32,
    pub max_anisotropy: u32,
    pub comparison: u32,
    pub border_bits: [u32; 4],
    pub min_lod_bits: u32,
    pub max_lod_bits: u32,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct G6Cap1ComputeSnapshotSpec {
    pub key_hex: String,
    pub name: String,
    pub wave: u32,
    pub dispatch_xyz: [u32; 3],
    pub root_words: [u32; 36],
    pub root_srv_slots: [u8; 7],
    pub samplers: Vec<G6Cap1SamplerRecord>,
    pub slots: Vec<G6Cap1SlotPayload>,
}

/// Formats one exact 23-field `G6CAP1` `slot=` line (shared format contract with `shader_verify`).
pub fn format_g6cap1_slot_line(
    m: &SlotDescriptorMeta,
    pre_name: &str,
    post_name: &str,
    srv_swizzle: u32,
    res_id: u32,
) -> String {
    format!(
        "slot={},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
        m.heap_slot,
        u8::from(m.is_uav),
        m.res_dim,
        m.res_fmt,
        m.view_dim,
        m.view_fmt,
        m.width,
        m.height,
        m.depth_or_array,
        m.mip_levels,
        m.first_elem,
        m.num_elems,
        m.stride,
        m.raw_flags,
        if m.is_uav && m.mip_levels == 1 {
            0
        } else {
            m.mip_slice
        },
        m.first_slice,
        m.plane_slice,
        m.row_pitch,
        m.slice_pitch,
        pre_name,
        post_name,
        srv_swizzle,
        res_id,
    )
}

/// Writes a validated `G6CAP1` compute snapshot directory (with duplicate-slot & truncation guards).
/// Also writes `capture_diagnostics.txt` if a selective `pool0` report is attached, keeping
/// `manifest.txt` 100% compatible with existing `G6CAP1` receivers.
#[allow(dead_code)]
pub fn write_g6cap1_compute_snapshot(
    out_dir: &Path,
    spec: &G6Cap1ComputeSnapshotSpec,
    pool0_diag: Option<&SelectivePool0Report>,
) -> Result<(), CaptureInputError> {
    if spec.key_hex.len() != 32 || !spec.key_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CaptureInputError::new(
            "invalid_shader_key",
            format!("expected 32-hex shader key, got {:?}", spec.key_hex),
        ));
    }
    let mut seen_slots: BTreeSet<u32> = BTreeSet::new();
    for s in &spec.slots {
        if !seen_slots.insert(s.meta.heap_slot) {
            return Err(CaptureInputError::new(
                "duplicate_heap_slot",
                format!("duplicate heap_slot {} in snapshot spec", s.meta.heap_slot),
            ));
        }
        validate_slot_meta_and_byte_len(&s.meta, s.pre_bytes.len() as u64)?;
        if let Some(ref post) = s.post_bytes {
            validate_slot_meta_and_byte_len(&s.meta, post.len() as u64)?;
        }
    }

    std::fs::create_dir_all(out_dir).map_err(|e| {
        CaptureInputError::new(
            "io_error",
            format!("create_dir_all({}): {e}", out_dir.display()),
        )
    })?;

    let mut man = String::with_capacity(4096);
    let _ = writeln!(man, "# G6CAP1");
    let _ = writeln!(man, "key={}", spec.key_hex.to_ascii_lowercase());
    let _ = writeln!(man, "name={}", spec.name);
    let _ = writeln!(man, "wave={}", spec.wave);
    let _ = writeln!(man, "dispatch_kind=direct");
    let _ = writeln!(
        man,
        "dispatch_xyz={},{},{}",
        spec.dispatch_xyz[0], spec.dispatch_xyz[1], spec.dispatch_xyz[2]
    );
    let _ = writeln!(man, "ei_arg_off=0");
    let _ = writeln!(man, "ei_max_cnt=1");
    let _ = writeln!(man, "ei_stride=12");
    let _ = writeln!(man, "ei_has_cnt=0");
    let _ = writeln!(man, "ei_cnt_u32=0");

    let rw: Vec<String> = spec.root_words.iter().map(|w| w.to_string()).collect();
    let _ = writeln!(man, "root_words={}", rw.join(","));
    let rs: Vec<String> = spec.root_srv_slots.iter().map(|s| s.to_string()).collect();
    let _ = writeln!(man, "root_srv_slots={}", rs.join(","));

    for d in &spec.samplers {
        let _ = writeln!(
            man,
            "sampler={},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            d.slot,
            d.filter,
            d.addr_u,
            d.addr_v,
            d.addr_w,
            d.mip_lod_bias_bits,
            d.max_anisotropy,
            d.comparison,
            d.border_bits[0],
            d.border_bits[1],
            d.border_bits[2],
            d.border_bits[3],
            d.min_lod_bits,
            d.max_lod_bits,
        );
    }

    for s in &spec.slots {
        let pre_name = format!("slot_{}_pre.bin", s.meta.heap_slot);
        std::fs::write(out_dir.join(&pre_name), &s.pre_bytes).map_err(|e| {
            CaptureInputError::new("io_error", format!("write {pre_name}: {e}"))
        })?;
        let post_name = if let Some(ref post) = s.post_bytes {
            let pn = format!("slot_{}_post.bin", s.meta.heap_slot);
            std::fs::write(out_dir.join(&pn), post).map_err(|e| {
                CaptureInputError::new("io_error", format!("write {pn}: {e}"))
            })?;
            pn
        } else {
            "-".to_string()
        };
        let line = format_g6cap1_slot_line(&s.meta, &pre_name, &post_name, s.srv_swizzle, s.res_id);
        let _ = writeln!(man, "{line}");
    }

    std::fs::write(out_dir.join("manifest.txt"), man.as_bytes()).map_err(|e| {
        CaptureInputError::new("io_error", format!("write manifest.txt: {e}"))
    })?;
    if let Some(diag) = pool0_diag {
        std::fs::write(
            out_dir.join("capture_diagnostics.txt"),
            diag.format_diagnostics().as_bytes(),
        )
        .map_err(|e| {
            CaptureInputError::new("io_error", format!("write capture_diagnostics.txt: {e}"))
        })?;
    }
    Ok(())
}

/// Computes the exact CPU address inside unified `BIG0` for a resource handle & byte offset
/// (pure arithmetic helper shared by `diag_shader_capture.rs` and unit tests).
#[inline]
pub fn resolve_big0_cpu_offset(
    res_raw: usize,
    gpu_res_raw: usize,
    gpu_res_mod4_raw: usize,
    gpu_res_mod8_raw: usize,
    gpu_total_sz: u64,
    src_byte_offset: u64,
    len: u64,
) -> Option<u64> {
    if res_raw == 0 || len == 0 {
        return None;
    }
    let rel_off = if res_raw == gpu_res_raw {
        src_byte_offset
    } else if gpu_res_mod4_raw != 0 && res_raw == gpu_res_mod4_raw {
        src_byte_offset.checked_sub(131_072)?
    } else if gpu_res_mod8_raw != 0 && res_raw == gpu_res_mod8_raw {
        src_byte_offset.checked_sub(65_536)?
    } else {
        return None;
    };
    let end = rel_off.checked_add(len)?;
    (end <= gpu_total_sz).then_some(rel_off)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_tex_meta(heap_slot: u32, view_dim: u32, w: u64, h: u32, slices: u16) -> SlotDescriptorMeta {
        let row_pitch = ((w * 4).div_ceil(256) * 256) as u32;
        let slice_pitch = row_pitch * h;
        let copy_bytes = u64::from(slice_pitch) * u64::from(slices);
        SlotDescriptorMeta {
            heap_slot,
            live: true,
            is_uav: false,
            res_dim: 3,
            res_fmt: 41, // R32_FLOAT
            view_dim,
            view_fmt: 41,
            width: w,
            height: h,
            depth_or_array: slices,
            mip_levels: 1,
            first_elem: 0,
            num_elems: 0,
            stride: 0,
            raw_flags: 0,
            mip_slice: 0,
            first_slice: 0,
            plane_slice: 0,
            row_pitch,
            slice_pitch,
            copy_bytes,
        }
    }

    fn mk_buf_meta(heap_slot: u32, len: u64, is_uav: bool) -> SlotDescriptorMeta {
        SlotDescriptorMeta {
            heap_slot,
            live: true,
            is_uav,
            res_dim: 1,
            res_fmt: 0,
            view_dim: VIEW_DIM_BUFFER,
            view_fmt: 39, // R32_TYPELESS
            width: len,
            height: 1,
            depth_or_array: 1,
            mip_levels: 1,
            first_elem: 0,
            num_elems: (len / 4) as u32,
            stride: 0,
            raw_flags: 1,
            mip_slice: 0,
            first_slice: 0,
            plane_slice: 0,
            row_pitch: len as u32,
            slice_pitch: len as u32,
            copy_bytes: len,
        }
    }

    #[test]
    fn disabled_path_and_capture_budget_gates() {
        // Disabled -> always Disabled regardless of matching key/occurrence
        assert_eq!(
            evaluate_capture_gate(false, true, 30, 30, 0, 1),
            CaptureGateDecision::Disabled
        );
        // Unmatched key -> UnmatchedKey
        assert_eq!(
            evaluate_capture_gate(true, false, 30, 30, 0, 1),
            CaptureGateDecision::UnmatchedKey
        );
        // Before target occurrence -> BeforeTargetOccurrence
        assert_eq!(
            evaluate_capture_gate(true, true, 29, 30, 0, 1),
            CaptureGateDecision::BeforeTargetOccurrence
        );
        // First hit at target occurrence -> Capture(1)
        assert_eq!(
            evaluate_capture_gate(true, true, 30, 30, 0, 1),
            CaptureGateDecision::Capture { capture_index: 1 }
        );
        // Count cap reached -> CountLimitReached
        assert_eq!(
            evaluate_capture_gate(true, true, 31, 30, 1, 1),
            CaptureGateDecision::CountLimitReached
        );
        // Hard cap clamped to 4 even if env requests 99
        assert_eq!(
            evaluate_capture_gate(true, true, 34, 30, 4, 99),
            CaptureGateDecision::CountLimitReached
        );
    }

    #[test]
    fn cascades_contract_c_positive_disabled_and_negatives() {
        // All 8 Cascades variants map to CascadesSingleSlot
        assert_eq!(CASCADES_SINGLE_SLOT_KEYS.len(), 8);
        for &k in CASCADES_SINGLE_SLOT_KEYS {
            assert_eq!(
                SelectivePool0Profile::from_key_hex(k),
                Some(SelectivePool0Profile::CascadesSingleSlot)
            );
        }

        // Valid slot with upper flag bits masked (& 0x07FF_FFFF)
        let mut buf = vec![0u8; 544];
        let encoded = (0xA800_0000u32) | 10431u32;
        buf[536..540].copy_from_slice(&encoded.to_le_bytes());
        let res = resolve_cascades_pool0_from_table0_68(&buf).unwrap();
        assert_eq!(
            res,
            CascadesPool0Resolution::SingleSlot(Pool0SlotReq {
                heap_slot: 10431,
                expected_res_dim: 3,
                expected_view_dim: Some(VIEW_DIM_TEX2D),
                source_tag: "cascades_contact_depth(t0+68+536)".to_string(),
            })
        );

        // Slot == 0 -> DisabledTypedNull (never requests slot 0)
        buf[536..540].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            resolve_cascades_pool0_from_table0_68(&buf).unwrap(),
            CascadesPool0Resolution::DisabledTypedNull
        );

        // Slot >= 327_680 -> invalid_pool0_slot_index
        buf[536..540].copy_from_slice(&POOL0_SLOT_LIMIT.to_le_bytes());
        let err = resolve_cascades_pool0_from_table0_68(&buf).unwrap_err();
        assert_eq!(err.code, "invalid_pool0_slot_index");

        // Truncated buffer (< 540 B) -> incomplete_cascades_params_buffer
        let err = resolve_cascades_pool0_from_table0_68(&buf[..536]).unwrap_err();
        assert_eq!(err.code, "incomplete_cascades_params_buffer");
    }

    #[test]
    fn smask_contract_a_positive_dedup_and_all_negatives() {
        for &k in SMASK_ATLAS_KEYS {
            assert_eq!(
                SelectivePool0Profile::from_key_hex(k),
                Some(SelectivePool0Profile::SMaskAtlas)
            );
        }

        // Build 3 caster entries:
        // caster[0]: w0=3 (Tex2D), slot=32
        // caster[1]: w0=1 (Tex2DArray), slot=1341
        // caster[2]: duplicate of slot 1341 with same Tex2DArray (must deduplicate!)
        let mut cas = vec![0u8; 3 * 136];
        cas[0..4].copy_from_slice(&3u32.to_le_bytes());
        cas[4..8].copy_from_slice(&32u32.to_le_bytes());
        cas[136..140].copy_from_slice(&1u32.to_le_bytes());
        cas[140..144].copy_from_slice(&1341u32.to_le_bytes());
        cas[272..276].copy_from_slice(&2u32.to_le_bytes());
        cas[276..280].copy_from_slice(&1341u32.to_le_bytes());

        // 1 light referencing caster_id=1
        let mut lgt = vec![0u8; 512];
        lgt[64..68].copy_from_slice(&(1u32 << 9).to_le_bytes());

        // Shadow params with contact_depth_0=10431, contact_depth_1=10430
        let mut prm = vec![0u8; 544];
        prm[536..540].copy_from_slice(&10431u32.to_le_bytes());
        prm[540..544].copy_from_slice(&10430u32.to_le_bytes());

        let plan = resolve_smask_pool0_from_tables(&cas, &lgt, &prm).unwrap();
        assert_eq!(plan.caster_entry_count, 3);
        assert_eq!(plan.required_slots.len(), 4);
        assert_eq!(
            plan.required_slots
                .iter()
                .map(|r| (r.heap_slot, r.expected_view_dim))
                .collect::<Vec<_>>(),
            vec![
                (32, Some(VIEW_DIM_TEX2D)),
                (1341, Some(VIEW_DIM_TEX2D_ARRAY)),
                (10430, Some(VIEW_DIM_TEX2D)),
                (10431, Some(VIEW_DIM_TEX2D)),
            ]
        );

        // Regression: real GTA VI `table0+0` unused placeholder caster entries (`w0 == 0`,
        // `pool0 == 32`) bind RAGE's dummy `Texture2D` (`view_dim=4`), NOT `Texture2DArray`.
        let mut cas_unused_dummy = vec![0u8; 2 * 136];
        cas_unused_dummy[0..4].copy_from_slice(&0u32.to_le_bytes());
        cas_unused_dummy[4..8].copy_from_slice(&32u32.to_le_bytes());
        cas_unused_dummy[136..140].copy_from_slice(&1u32.to_le_bytes());
        cas_unused_dummy[140..144].copy_from_slice(&1347u32.to_le_bytes());
        let plan_dummy = resolve_smask_pool0_from_tables(&cas_unused_dummy, &lgt, &prm).unwrap();
        assert_eq!(
            plan_dummy
                .required_slots
                .iter()
                .map(|r| (r.heap_slot, r.expected_view_dim))
                .collect::<Vec<_>>(),
            vec![
                (32, Some(VIEW_DIM_TEX2D)),
                (1347, Some(VIEW_DIM_TEX2D_ARRAY)),
                (10430, Some(VIEW_DIM_TEX2D)),
                (10431, Some(VIEW_DIM_TEX2D)),
            ]
        );

        // Negative 1: conflicting view_dim on same slot (caster[2] claims Tex2D on 1341)
        let mut cas_conflict = cas.clone();
        cas_conflict[272..276].copy_from_slice(&3u32.to_le_bytes());
        assert_eq!(
            resolve_smask_pool0_from_tables(&cas_conflict, &lgt, &prm)
                .unwrap_err()
                .code,
            "invalid_pool0_slot_resource"
        );

        // Negative 2: light references OOB caster_id=5 >= 3
        let mut lgt_oob = lgt.clone();
        lgt_oob[64..68].copy_from_slice(&(5u32 << 9).to_le_bytes());
        assert_eq!(
            resolve_smask_pool0_from_tables(&cas, &lgt_oob, &prm)
                .unwrap_err()
                .code,
            "incomplete_slot_pre_file"
        );

        // Negative 3: contact_depth_0 out of range (>= 327_680)
        let mut prm_oob = prm.clone();
        prm_oob[536..540].copy_from_slice(&POOL0_SLOT_LIMIT.to_le_bytes());
        assert_eq!(
            resolve_smask_pool0_from_tables(&cas, &lgt, &prm_oob)
                .unwrap_err()
                .code,
            "invalid_pool0_slot_index"
        );

        // Negative 4: truncated params buffer (< 544 B)
        assert_eq!(
            resolve_smask_pool0_from_tables(&cas, &lgt, &prm[..540])
                .unwrap_err()
                .code,
            "incomplete_slot_pre_file"
        );
    }

    #[test]
    fn pool0_descriptor_validation_rejects_missing_stale_uav_wrong_dim_oob_and_truncation() {
        let req_2d = Pool0SlotReq {
            heap_slot: 32,
            expected_res_dim: 3,
            expected_view_dim: Some(VIEW_DIM_TEX2D),
            source_tag: "caster[0]".to_string(),
        };
        let req_arr = Pool0SlotReq {
            heap_slot: 1341,
            expected_res_dim: 3,
            expected_view_dim: Some(VIEW_DIM_TEX2D_ARRAY),
            source_tag: "caster[1]".to_string(),
        };

        // Missing descriptor -> missing_required_pool0_slot
        assert_eq!(
            validate_pool0_candidate(&req_2d, None).unwrap_err().code,
            "missing_required_pool0_slot"
        );

        // Stale retired resource -> stale_pool0_resource
        let mut stale = mk_tex_meta(32, VIEW_DIM_TEX2D, 4, 4, 1);
        stale.live = false;
        assert_eq!(
            validate_pool0_candidate(&req_2d, Some(&stale))
                .unwrap_err()
                .code,
            "stale_pool0_resource"
        );

        // UAV instead of SRV -> invalid_pool0_slot_resource
        let mut uav = mk_tex_meta(32, VIEW_DIM_TEX2D, 4, 4, 1);
        uav.is_uav = true;
        assert_eq!(
            validate_pool0_candidate(&req_2d, Some(&uav))
                .unwrap_err()
                .code,
            "invalid_pool0_slot_resource"
        );

        // Tex2D bound where Tex2DArray expected -> invalid_pool0_slot_resource
        let wrong_vd = mk_tex_meta(1341, VIEW_DIM_TEX2D, 4, 4, 1);
        assert_eq!(
            validate_pool0_candidate(&req_arr, Some(&wrong_vd))
                .unwrap_err()
                .code,
            "invalid_pool0_slot_resource"
        );

        // OOB first_slice -> invalid_slot_view_range
        let mut oob_slice = mk_tex_meta(1341, VIEW_DIM_TEX2D_ARRAY, 4, 4, 2);
        oob_slice.first_slice = 2;
        assert_eq!(
            validate_pool0_candidate(&req_arr, Some(&oob_slice))
                .unwrap_err()
                .code,
            "invalid_slot_view_range"
        );

        // Truncated texture array copy_bytes -> incomplete_slot_pre_file
        // (4x4 R32F 4-slice: min_slice0 = 3*256 + 16 = 784, min_arr = 3*1024 + 784 = 3856)
        let mut trunc = mk_tex_meta(1341, VIEW_DIM_TEX2D_ARRAY, 4, 4, 4);
        trunc.copy_bytes = 3855;
        assert_eq!(
            validate_pool0_candidate(&req_arr, Some(&trunc))
                .unwrap_err()
                .code,
            "incomplete_slot_pre_file"
        );

        // Valid descriptors pass & report COMPLETE
        let ok_2d = mk_tex_meta(32, VIEW_DIM_TEX2D, 4, 4, 1);
        let ok_arr = mk_tex_meta(1341, VIEW_DIM_TEX2D_ARRAY, 4, 4, 2);
        let rep = filter_and_validate_pool0_requests(
            "shadowmask_b690",
            &[req_2d.clone(), req_arr.clone(), req_2d],
            |s| match s {
                32 => Some(ok_2d.clone()),
                1341 => Some(ok_arr.clone()),
                _ => None,
            },
        );
        assert!(rep.is_complete());
        assert_eq!(rep.accepted_slots, vec![32, 1341]);
    }

    #[test]
    fn big0_cpu_offset_handles_r0_mod4_mod8_and_bounds() {
        let total = 256 * 1024 * 1024u64;
        assert_eq!(resolve_big0_cpu_offset(0x1000, 0x1000, 0x2000, 0x3000, total, 512, 64), Some(512));
        // mod4 starts 131_072 bytes before r0
        assert_eq!(resolve_big0_cpu_offset(0x2000, 0x1000, 0x2000, 0x3000, total, 131_072 + 256, 64), Some(256));
        assert_eq!(resolve_big0_cpu_offset(0x2000, 0x1000, 0x2000, 0x3000, total, 1024, 64), None);
        // mod8 starts 65_536 bytes before r0
        assert_eq!(resolve_big0_cpu_offset(0x3000, 0x1000, 0x2000, 0x3000, total, 65_536 + 128, 64), Some(128));
        // Non-BIG0 DEFAULT resource -> None (no stall / no invalid pointer deref)
        assert_eq!(resolve_big0_cpu_offset(0x9999, 0x1000, 0x2000, 0x3000, total, 0, 64), None);
        // Overflow past gpu_total_sz -> None
        assert_eq!(resolve_big0_cpu_offset(0x1000, 0x1000, 0x2000, 0x3000, total, total - 16, 64), None);
    }

    #[test]
    fn post_readback_verification_reports_missing_slot_honestly() {
        let mut root_words = [0u32; 36];
        root_words[0] = 328_080u32 << 5; // table0_base = 328080
        let mut t68 = vec![0u8; 544];
        t68[536..540].copy_from_slice(&10431u32.to_le_bytes());

        let mut captured = BTreeMap::new();
        captured.insert(328_080 + 68, (mk_buf_meta(328_080 + 68, 544, false), t68));

        // Missing pool0 slot 10431 -> INCOMPLETE with explicit missing_required_pool0_slot
        let rep = verify_captured_selective_pool0(
            SelectivePool0Profile::CascadesSingleSlot,
            &root_words,
            &captured,
        );
        assert_eq!(rep.status, "INCOMPLETE");
        assert_eq!(rep.issues.len(), 1);
        assert_eq!(rep.issues[0].code, "missing_required_pool0_slot");

        // Adding slot 10431 with valid Texture2D footprint -> COMPLETE
        let tex_meta = mk_tex_meta(10431, VIEW_DIM_TEX2D, 4, 4, 1);
        let tex_bytes = vec![0x3Fu8; tex_meta.copy_bytes as usize];
        captured.insert(10431, (tex_meta, tex_bytes));
        let rep_ok = verify_captured_selective_pool0(
            SelectivePool0Profile::CascadesSingleSlot,
            &root_words,
            &captured,
        );
        assert!(rep_ok.is_complete());
        assert_eq!(rep_ok.accepted_slots, vec![10431]);
    }

    fn resolve_shader_verify_exe() -> std::path::PathBuf {
        if let Ok(p) = std::env::var("GTA6_SHADER_VERIFY_EXE") {
            let pb = std::path::PathBuf::from(p);
            if pb.is_file() {
                return pb;
            }
        }
        let ws = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..");
        for rel in [
            "target/release/shader_verify.exe",
            "target/debug/shader_verify.exe",
        ] {
            let cand = ws.join(rel);
            if cand.is_file() {
                return cand;
            }
        }
        ws.join("target/release/shader_verify.exe")
    }

    fn resolve_readonly_w64_pak() -> std::path::PathBuf {
        let ws = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("assets")
            .join("shaders.w64.dxil.pak");
        if ws.is_file() {
            return ws;
        }
        ws
    }

    fn run_fixed_06_verifier(args: &[&str]) -> (i32, String) {
        let exe = resolve_shader_verify_exe();
        let out = std::process::Command::new(&exe)
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("invoke shader_verify.exe at {}: {e}", exe.display()));
        let code = out.status.code().unwrap_or(-1);
        let mut combined = String::from_utf8_lossy(&out.stdout).to_string();
        combined.push_str(&String::from_utf8_lossy(&out.stderr));
        (code, combined)
    }

    fn own_run_dir(sub: &str) -> std::path::PathBuf {
        let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("build")
            .join("hlsl_capture_runs")
            .join(sub);
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn mk_uav_tex2d(heap_slot: u32, fmt: u32, bpp: u64, w: u64, h: u32) -> G6Cap1SlotPayload {
        let row_pitch = ((w * bpp).div_ceil(256) * 256) as u32;
        let slice_pitch = row_pitch * h;
        let copy_bytes = u64::from(slice_pitch);
        let meta = SlotDescriptorMeta {
            heap_slot,
            live: true,
            is_uav: true,
            res_dim: 3,
            res_fmt: fmt,
            view_dim: VIEW_DIM_TEX2D,
            view_fmt: fmt,
            width: w,
            height: h,
            depth_or_array: 1,
            mip_levels: 1,
            first_elem: 0,
            num_elems: 0,
            stride: 0,
            raw_flags: 0,
            mip_slice: 0,
            first_slice: 0,
            plane_slice: 0,
            row_pitch,
            slice_pitch,
            copy_bytes,
        };
        G6Cap1SlotPayload {
            meta,
            srv_swizzle: 5768,
            res_id: heap_slot,
            pre_bytes: vec![0u8; copy_bytes as usize],
            post_bytes: Some(vec![0u8; copy_bytes as usize]),
        }
    }

    #[test]
    fn roundtrip_cascades_c143_single_slot_to_fixed_06_receiver() {
        let verifier = resolve_shader_verify_exe();
        assert!(
            verifier.is_file(),
            "shader_verify.exe missing at {} (build `-p shader_verify` first)",
            verifier.display()
        );
        let pak_path = resolve_readonly_w64_pak();
        assert!(
            pak_path.is_file(),
            "read-only w64 pak missing at {}",
            pak_path.display()
        );
        let pak_str = pak_path.to_str().unwrap();

        let root = own_run_dir("item1_cascades_c143");
        let table0_base = 328_080u32;
        let table1_base = 627_659u32;
        let mut root_words = [0u32; 36];
        root_words[0] = table0_base << 5;
        root_words[1] = table1_base << 5;

        let mut t68_bytes = vec![0u8; 544];
        t68_bytes[536..540].copy_from_slice(&10431u32.to_le_bytes());

        // Producer resolves Contract C single pool0 slot -> 10431 (Tex2D)
        let req = match resolve_cascades_pool0_from_table0_68(&t68_bytes).unwrap() {
            CascadesPool0Resolution::SingleSlot(r) => r,
            other => panic!("expected SingleSlot, got {other:?}"),
        };
        let p0_meta = mk_tex_meta(10431, VIEW_DIM_TEX2D, 4, 4, 1);
        let p0_bytes = vec![0x3Fu8; p0_meta.copy_bytes as usize];
        let pre_rep = filter_and_validate_pool0_requests("cascades_single_slot", &[req], |s| {
            (s == 10431).then(|| p0_meta.clone())
        });
        assert!(pre_rep.is_complete());

        let ok_dir = root.join("ok_c143");
        let spec = G6Cap1ComputeSnapshotSpec {
            key_hex: "c143868fdbb12d366ee2e01f76e4593d".to_string(),
            name: "cascadeshadows_rendering:CS_ShadowRenderTiledCascades_9945271c_Wrapped".to_string(),
            wave: 64,
            dispatch_xyz: [1, 1, 1],
            root_words,
            root_srv_slots: [0xFF; 7],
            samplers: Vec::new(),
            slots: vec![
                G6Cap1SlotPayload {
                    meta: mk_buf_meta(table0_base + 68, 544, false),
                    srv_swizzle: 5768,
                    res_id: 1,
                    pre_bytes: t68_bytes.clone(),
                    post_bytes: None,
                },
                G6Cap1SlotPayload {
                    meta: p0_meta.clone(),
                    srv_swizzle: 5768,
                    res_id: 2,
                    pre_bytes: p0_bytes.clone(),
                    post_bytes: None,
                },
                mk_uav_tex2d(table1_base, 28, 4, 4, 4),
            ],
        };
        write_g6cap1_compute_snapshot(&ok_dir, &spec, Some(&pre_rep)).unwrap();

        // 1) Positive round-trip into fixed 06 shader_verify -> exit 4 (PENDING_COMPARE, 0 slot errors)
        let j_ok = root.join("ok_c143.json");
        let (code, log) = run_fixed_06_verifier(&[
            "--snapshot",
            ok_dir.to_str().unwrap(),
            "--oracle-pak",
            pak_str,
            "--src-pak",
            pak_str,
            "--key",
            "c143868fdbb12d366ee2e01f76e4593d",
            "--backend",
            "none",
            "--preflight-only",
            "--json-out",
            j_ok.to_str().unwrap(),
        ]);
        assert_eq!(code, 4, "Cascades positive round-trip failed: {log}");
        let jtxt = std::fs::read_to_string(&j_ok).unwrap();
        assert!(jtxt.contains("\"status\": \"PENDING_COMPARE\""), "{jtxt}");

        // 2) Negative: producer refuses truncated pool0 texture before writing
        let mut bad_trunc = spec.clone();
        bad_trunc.slots[1].pre_bytes.truncate(64);
        assert_eq!(
            write_g6cap1_compute_snapshot(&root.join("prod_reject_trunc"), &bad_trunc, None)
                .unwrap_err()
                .code,
            "incomplete_slot_pre_file"
        );

        // 3) Negative: manually truncated pool0 file on disk -> fixed 06 rejects as MISSING_INPUT (exit 2)
        let trunc_dir = root.join("neg_trunc_c143");
        write_g6cap1_compute_snapshot(&trunc_dir, &spec, Some(&pre_rep)).unwrap();
        std::fs::write(trunc_dir.join("slot_10431_pre.bin"), vec![0xAAu8; 32]).unwrap();
        let j_tr = root.join("neg_trunc_c143.json");
        let (code_tr, log_tr) = run_fixed_06_verifier(&[
            "--snapshot",
            trunc_dir.to_str().unwrap(),
            "--oracle-pak",
            pak_str,
            "--src-pak",
            pak_str,
            "--key",
            "c143868fdbb12d366ee2e01f76e4593d",
            "--backend",
            "none",
            "--preflight-only",
            "--json-out",
            j_tr.to_str().unwrap(),
        ]);
        assert_eq!(code_tr, 2, "Truncated pool0 must fail as MISSING_INPUT: {log_tr}");
        let jtr = std::fs::read_to_string(&j_tr).unwrap();
        assert!(jtr.contains("incomplete_slot_pre_file"), "{jtr}");
    }

    #[test]
    fn roundtrip_smask_b690_selective_pool0_to_fixed_06_receiver() {
        let verifier = resolve_shader_verify_exe();
        assert!(
            verifier.is_file(),
            "shader_verify.exe missing at {} (build `-p shader_verify` first)",
            verifier.display()
        );
        let pak_path = resolve_readonly_w64_pak();
        assert!(
            pak_path.is_file(),
            "read-only w64 pak missing at {}",
            pak_path.display()
        );
        let pak_str = pak_path.to_str().unwrap();

        let root = own_run_dir("item1_shadowmask_b690");
        let table0_base = 328_080u32;
        let table1_base = 627_659u32;
        let mut root_words = [0u32; 36];
        root_words[0] = table0_base << 5;
        root_words[1] = table1_base << 5;

        // Synthetic Contract A tables: caster[0]=slot 32 (Tex2D), caster[1]=slot 1341 (Tex2DArray),
        // light[0] -> caster 0, shadow_params +536=10431, +540=10430.
        let mut cas = vec![0u8; 2 * 136];
        cas[0..4].copy_from_slice(&3u32.to_le_bytes());
        cas[4..8].copy_from_slice(&32u32.to_le_bytes());
        cas[136..140].copy_from_slice(&1u32.to_le_bytes());
        cas[140..144].copy_from_slice(&1341u32.to_le_bytes());

        let mut lgt = vec![0u8; 512];
        lgt[64..68].copy_from_slice(&(0u32 << 9).to_le_bytes());

        let mut prm = vec![0u8; 544];
        prm[536..540].copy_from_slice(&10431u32.to_le_bytes());
        prm[540..544].copy_from_slice(&10430u32.to_le_bytes());

        let plan = resolve_smask_pool0_from_tables(&cas, &lgt, &prm).unwrap();
        let p0_32 = mk_tex_meta(32, VIEW_DIM_TEX2D, 4, 4, 1);
        let p0_1341 = mk_tex_meta(1341, VIEW_DIM_TEX2D_ARRAY, 4, 4, 2);
        let p0_10430 = mk_tex_meta(10430, VIEW_DIM_TEX2D, 4, 4, 1);
        let p0_10431 = mk_tex_meta(10431, VIEW_DIM_TEX2D, 4, 4, 1);

        let pre_rep =
            filter_and_validate_pool0_requests("shadowmask_b690", &plan.required_slots, |s| {
                match s {
                    32 => Some(p0_32.clone()),
                    1341 => Some(p0_1341.clone()),
                    10430 => Some(p0_10430.clone()),
                    10431 => Some(p0_10431.clone()),
                    _ => None,
                }
            });
        assert!(pre_rep.is_complete());
        assert_eq!(pre_rep.accepted_slots, vec![32, 1341, 10430, 10431]);

        let base_slots = vec![
            // Required table0 buffers
            G6Cap1SlotPayload {
                meta: mk_buf_meta(table0_base, cas.len() as u64, false),
                srv_swizzle: 5768,
                res_id: 1,
                pre_bytes: cas.clone(),
                post_bytes: None,
            },
            G6Cap1SlotPayload {
                meta: mk_buf_meta(table0_base + 27, lgt.len() as u64, false),
                srv_swizzle: 5768,
                res_id: 2,
                pre_bytes: lgt.clone(),
                post_bytes: None,
            },
            G6Cap1SlotPayload {
                meta: mk_buf_meta(table0_base + 178, prm.len() as u64, false),
                srv_swizzle: 5768,
                res_id: 3,
                pre_bytes: prm.clone(),
                post_bytes: None,
            },
            // uav0..uav5 matching b690 table1 layout (+7,+8,+9,+12,+13,+14)
            G6Cap1SlotPayload {
                meta: mk_buf_meta(table1_base + 7, 52, true),
                srv_swizzle: 5768,
                res_id: 10,
                pre_bytes: vec![0u8; 52],
                post_bytes: Some(vec![0u8; 52]),
            },
            G6Cap1SlotPayload {
                meta: mk_buf_meta(table1_base + 8, 64, true),
                srv_swizzle: 5768,
                res_id: 11,
                pre_bytes: vec![0u8; 64],
                post_bytes: Some(vec![0u8; 64]),
            },
            G6Cap1SlotPayload {
                meta: mk_buf_meta(table1_base + 9, 64, true),
                srv_swizzle: 5768,
                res_id: 12,
                pre_bytes: vec![0u8; 64],
                post_bytes: Some(vec![0u8; 64]),
            },
            mk_uav_tex2d(table1_base + 12, 62, 1, 16, 16), // R8_UINT uav3
            mk_uav_tex2d(table1_base + 13, 62, 1, 16, 16), // R8_UINT uav4
            mk_uav_tex2d(table1_base + 14, 42, 4, 4, 2),   // R32_UINT uav5
        ];

        let mk_p0_payload = |m: &SlotDescriptorMeta, rid: u32| G6Cap1SlotPayload {
            meta: m.clone(),
            srv_swizzle: 5768,
            res_id: rid,
            pre_bytes: vec![0x3Fu8; m.copy_bytes as usize],
            post_bytes: None,
        };

        let mut ok_slots = base_slots.clone();
        ok_slots.push(mk_p0_payload(&p0_32, 20));
        ok_slots.push(mk_p0_payload(&p0_1341, 21));
        ok_slots.push(mk_p0_payload(&p0_10430, 22));
        ok_slots.push(mk_p0_payload(&p0_10431, 23));

        let ok_spec = G6Cap1ComputeSnapshotSpec {
            key_hex: "b690dcdb564a9e2589e317b5f33c6962".to_string(),
            name: "shadowmask:CS_GenerateShadowMasks_Checkerboard_NoHair_5e982407_Wrapped"
                .to_string(),
            wave: 64,
            dispatch_xyz: [1, 1, 1],
            root_words,
            root_srv_slots: [0xFF; 7],
            samplers: Vec::new(),
            slots: ok_slots,
        };
        let cross_spec = "name=b690,idx=uav5,id_base=256,cnt=uav0+0,payload=uav3:atlas2d:4x8,payload=uav4:atlas2d:4x8,pool0_profile=shadowmask_b690,strict_pool0=1";

        // 1) Positive round-trip: all 4 selective pool0 slots present -> fixed 06 accepts -> PENDING_COMPARE (exit 4)
        let ok_dir = root.join("ok_b690");
        write_g6cap1_compute_snapshot(&ok_dir, &ok_spec, Some(&pre_rep)).unwrap();
        let j_ok = root.join("ok_b690.json");
        let (code, log) = run_fixed_06_verifier(&[
            "--snapshot",
            ok_dir.to_str().unwrap(),
            "--oracle-pak",
            pak_str,
            "--src-pak",
            pak_str,
            "--key",
            "b690dcdb564a9e2589e317b5f33c6962",
            "--backend",
            "none",
            "--preflight-only",
            "--uav-cross-perm",
            cross_spec,
            "--json-out",
            j_ok.to_str().unwrap(),
        ]);
        assert_eq!(code, 4, "b690 selective pool0 positive round-trip failed: {log}");
        let jtxt = std::fs::read_to_string(&j_ok).unwrap();
        assert!(jtxt.contains("\"status\": \"PENDING_COMPARE\""), "{jtxt}");

        // 2) Negative: missing 1 required pool0 slot (drop 1341) -> exit 2 missing_required_pool0_slot
        let mut miss_spec = ok_spec.clone();
        miss_spec.slots.retain(|s| s.meta.heap_slot != 1341);
        let miss_dir = root.join("neg_miss_1341");
        write_g6cap1_compute_snapshot(&miss_dir, &miss_spec, None).unwrap();
        let j_m = root.join("neg_miss_1341.json");
        let (c_m, l_m) = run_fixed_06_verifier(&[
            "--snapshot",
            miss_dir.to_str().unwrap(),
            "--oracle-pak",
            pak_str,
            "--src-pak",
            pak_str,
            "--key",
            "b690dcdb564a9e2589e317b5f33c6962",
            "--backend",
            "none",
            "--preflight-only",
            "--uav-cross-perm",
            cross_spec,
            "--json-out",
            j_m.to_str().unwrap(),
        ]);
        assert_eq!(c_m, 2, "Missing 1341 must return MISSING_INPUT: {l_m}");
        assert!(
            std::fs::read_to_string(&j_m)
                .unwrap()
                .contains("missing_required_pool0_slot")
        );

        // 3) Negative: wrong view_dim (slot 1341 bound as Tex2D instead of Tex2DArray) -> exit 2 invalid_pool0_slot_resource
        let mut bad_vd = ok_spec.clone();
        for s in &mut bad_vd.slots {
            if s.meta.heap_slot == 1341 {
                s.meta = mk_tex_meta(1341, VIEW_DIM_TEX2D, 4, 4, 1);
                s.pre_bytes = vec![0x3Fu8; s.meta.copy_bytes as usize];
            }
        }
        let vd_dir = root.join("neg_wrong_vd_1341");
        write_g6cap1_compute_snapshot(&vd_dir, &bad_vd, None).unwrap();
        let j_vd = root.join("neg_wrong_vd_1341.json");
        let (c_vd, l_vd) = run_fixed_06_verifier(&[
            "--snapshot",
            vd_dir.to_str().unwrap(),
            "--oracle-pak",
            pak_str,
            "--src-pak",
            pak_str,
            "--key",
            "b690dcdb564a9e2589e317b5f33c6962",
            "--backend",
            "none",
            "--preflight-only",
            "--uav-cross-perm",
            cross_spec,
            "--json-out",
            j_vd.to_str().unwrap(),
        ]);
        assert_eq!(c_vd, 2, "Wrong view_dim must return MISSING_INPUT: {l_vd}");
        assert!(
            std::fs::read_to_string(&j_vd)
                .unwrap()
                .contains("invalid_pool0_slot_resource")
        );

        // 4) Negative: unexpected extra pool0 slot 999 under strict_pool0=1 -> exit 2 wrong_pool0_slot_binding
        let mut extra_spec = ok_spec.clone();
        extra_spec
            .slots
            .push(mk_p0_payload(&mk_tex_meta(999, VIEW_DIM_TEX2D, 4, 4, 1), 99));
        let ex_dir = root.join("neg_extra_999");
        write_g6cap1_compute_snapshot(&ex_dir, &extra_spec, None).unwrap();
        let j_ex = root.join("neg_extra_999.json");
        let (c_ex, l_ex) = run_fixed_06_verifier(&[
            "--snapshot",
            ex_dir.to_str().unwrap(),
            "--oracle-pak",
            pak_str,
            "--src-pak",
            pak_str,
            "--key",
            "b690dcdb564a9e2589e317b5f33c6962",
            "--backend",
            "none",
            "--preflight-only",
            "--uav-cross-perm",
            cross_spec,
            "--json-out",
            j_ex.to_str().unwrap(),
        ]);
        assert_eq!(c_ex, 2, "Extra pool0 slot under strict_pool0 must fail: {l_ex}");
        assert!(
            std::fs::read_to_string(&j_ex)
                .unwrap()
                .contains("wrong_pool0_slot_binding")
        );

        // 5) Negative: UAV bound at pool0 slot 32 instead of SRV -> exit 2 invalid_pool0_slot_resource
        let mut uav_p0 = ok_spec.clone();
        for s in &mut uav_p0.slots {
            if s.meta.heap_slot == 32 {
                s.meta.is_uav = true;
                s.post_bytes = Some(vec![0x3Fu8; s.meta.copy_bytes as usize]);
            }
        }
        let uav_dir = root.join("neg_uav_p0_32");
        write_g6cap1_compute_snapshot(&uav_dir, &uav_p0, None).unwrap();
        let j_uav = root.join("neg_uav_p0_32.json");
        let (c_uav, l_uav) = run_fixed_06_verifier(&[
            "--snapshot",
            uav_dir.to_str().unwrap(),
            "--oracle-pak",
            pak_str,
            "--src-pak",
            pak_str,
            "--key",
            "b690dcdb564a9e2589e317b5f33c6962",
            "--backend",
            "none",
            "--preflight-only",
            "--uav-cross-perm",
            cross_spec,
            "--json-out",
            j_uav.to_str().unwrap(),
        ]);
        assert_eq!(c_uav, 2, "UAV at pool0 slot 32 must fail: {l_uav}");
        assert!(
            std::fs::read_to_string(&j_uav)
                .unwrap()
                .contains("invalid_pool0_slot_resource")
        );

        // 6) Negative: truncated Texture2DArray slot_1341_pre.bin on disk -> exit 2 incomplete_slot_pre_file
        let tr_dir = root.join("neg_trunc_1341");
        write_g6cap1_compute_snapshot(&tr_dir, &ok_spec, Some(&pre_rep)).unwrap();
        std::fs::write(tr_dir.join("slot_1341_pre.bin"), vec![0x11u8; 512]).unwrap();
        let j_tr = root.join("neg_trunc_1341.json");
        let (c_tr, l_tr) = run_fixed_06_verifier(&[
            "--snapshot",
            tr_dir.to_str().unwrap(),
            "--oracle-pak",
            pak_str,
            "--src-pak",
            pak_str,
            "--key",
            "b690dcdb564a9e2589e317b5f33c6962",
            "--backend",
            "none",
            "--preflight-only",
            "--uav-cross-perm",
            cross_spec,
            "--json-out",
            j_tr.to_str().unwrap(),
        ]);
        assert_eq!(c_tr, 2, "Truncated pool0 array must fail: {l_tr}");
        assert!(
            std::fs::read_to_string(&j_tr)
                .unwrap()
                .contains("incomplete_slot_pre_file")
        );
    }
}
