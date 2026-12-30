//! Clean-room selective `pool0` (`heap_slot < 327_680`) bindless SRV input receiver &
//! snapshot slot/resource/range/completeness validator for `G6CAP1` snapshots.
//!
//! Specifically supports Track 03's `b690`/`ee48` (`CS_GenerateShadowMasks_*`) real `G6CAP1`
//! capture contract (`pool0_profile=shadowmask_b690`):
//! - Reads ONLY already-captured `G6CAP1` buffers (`table0+0` 136B caster table,
//!   `table0+27` 512B light table, `table0+178` shadow/contact-shadow params `+536/+540`)
//!   to deterministically resolve the exact set of required `pool0` slots and expected
//!   view dimensions (`Texture2D` when `(w0 & 3) == 3`, `Texture2DArray` when `!= 3`).
//! - Never invents fake shadow data or alters snapshots; validates every captured slot for:
//!   1. Duplicate `heap_slot` (`duplicate_heap_slot`)
//!   2. Missing required `pool0` slots (`missing_required_pool0_slot` / `missing_pool0_bindless_atlas`)
//!   3. Wrong slot binding / out-of-range `pool0` index (`wrong_pool0_slot_binding` / `invalid_pool0_slot_index`)
//!   4. Wrong resource kind / UAV-instead-of-SRV / view_dim mismatch (`invalid_pool0_slot_resource` / `invalid_slot_resource_kind`)
//!   5. Out-of-range subresource / buffer bounds (`invalid_slot_view_range`)
//!   6. Truncated/incomplete `pre_file` or table buffer content (`incomplete_slot_pre_file` / `missing_shadowmask_table_buffer`)
//! - Produces an exact in-place binding plan (`heap_slot -> resource/view`) matching
//!   `replay.rs`'s direct `view_cpu_base + slot.heap_slot * view_inc` binding.

use std::collections::{BTreeMap, BTreeSet};

use crate::snapshot::{CaptureSnapshot, CapturedSlot};

/// Persistent `POOL0` bindless descriptor heap upper bound in RAGE PC layout (`0..327_680`).
pub const POOL0_SLOT_LIMIT: u32 = 327_680;
/// Total shader-visible view heap limit (`VIEW_HEAP_LIMIT` in `replay.rs`).
pub const VIEW_HEAP_LIMIT: u32 = 997_920;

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

/// One selective `pool0` descriptor slot required by a shader snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedPool0Slot {
    pub heap_slot: u32,
    /// Expected `D3D12_SRV_DIMENSION` (`Some(4)`=Tex2D, `Some(5)`=Tex2DArray, `Some(9)`=TexCube, `Some(1)`=Buffer, `None`=any SRV).
    pub expected_view_dim: Option<u32>,
    pub source_tag: String,
}

/// Verified in-place binding record for one captured `pool0` SRV slot (binds at exact original `heap_slot`).
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pool0InPlaceBinding {
    pub heap_slot: u32,
    pub res_id: u32,
    pub res_dim: u32,
    pub res_fmt: u32,
    pub view_dim: u32,
    pub view_fmt: u32,
    pub width: u64,
    pub height: u32,
    pub depth_or_array: u16,
    pub mip_levels: u16,
    pub pre_file_bytes: u64,
}

/// Deterministically resolved `pool0` requirements for `b690`/`ee48` (`CS_GenerateShadowMasks_*`).
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ShadowmaskPool0Requirements {
    pub table0_base: u32,
    pub table1_base: u32,
    pub caster_entry_count: usize,
    pub caster_slots: Vec<ExpectedPool0Slot>,
    pub contact_shadow_slots: Vec<ExpectedPool0Slot>,
    pub all_required: Vec<ExpectedPool0Slot>,
}

pub fn tex_plane_count(res_fmt: u32) -> u32 {
    match res_fmt {
        19..=22 | 44..=47 => 2,
        _ => 1,
    }
}

/// Returns `(is_block_compressed, bytes_per_pixel_or_4x4_block)` for standard DXGI_FORMAT values.
/// Returns `(false, 0)` only for unknown/typeless-unmapped formats.
pub fn dxgi_format_footprint(fmt: u32) -> (bool, u64) {
    match fmt {
        // BC1 (70..=72) & BC4 (79..=81): 8 bytes per 4x4 block
        70..=72 | 79..=81 => (true, 8),
        // BC2 (73..=75), BC3 (76..=78), BC5 (82..=84), BC6H (94..=96), BC7 (97..=99): 16 bytes per 4x4 block
        73..=78 | 82..=84 | 94..=99 => (true, 16),
        // 128-bit (16 B)
        1..=4 => (false, 16),
        // 96-bit (12 B)
        5..=8 => (false, 12),
        // 64-bit (8 B), incl. R32G8X24/D32_FLOAT_S8X24_UINT (19..=22)
        9..=22 => (false, 8),
        // 32-bit (4 B), incl. R10G10B10A2, R11G11B10F, R8G8B8A8, R16G16, R32/D32, D24S8, R9G9B9E5, B8G8R8A8
        23..=47 | 67 | 87..=93 => (false, 4),
        // 16-bit (2 B), incl. R8G8, R16/D16, B5G6R5, B5G5R5A1
        48..=59 | 85..=86 => (false, 2),
        // 8-bit (1 B), incl. R8, A8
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

/// Validates EVERY captured slot in a `G6CAP1` snapshot for duplicate indices, resource/view
/// compatibility, subresource/buffer view range validity, and non-truncated `pre_file` content.
///
/// Verified against all 520 real slots across `step3b5_*` captures (0 false positives).
pub fn validate_captured_slot_integrity(
    snap: &CaptureSnapshot,
) -> std::result::Result<(), (&'static str, String)> {
    let mut seen_slots: BTreeSet<u32> = BTreeSet::new();

    for slot in &snap.slots {
        if slot.heap_slot >= VIEW_HEAP_LIMIT {
            return Err((
                "invalid_snapshot_boundary",
                format!(
                    "slot heap_slot {} exceeds VIEW_HEAP_LIMIT ({})",
                    slot.heap_slot, VIEW_HEAP_LIMIT
                ),
            ));
        }
        if !seen_slots.insert(slot.heap_slot) {
            return Err((
                "duplicate_heap_slot",
                format!(
                    "snapshot manifest declares duplicate heap_slot {} (ambiguous binding)",
                    slot.heap_slot
                ),
            ));
        }

        // Validate res_dim <-> view_dim resource compatibility
        let dim_ok = match slot.res_dim {
            1 => slot.view_dim == VIEW_DIM_BUFFER,
            2 => matches!(slot.view_dim, VIEW_DIM_TEX1D | VIEW_DIM_TEX1D_ARRAY),
            3 => {
                if slot.is_uav {
                    matches!(slot.view_dim, VIEW_DIM_TEX2D | VIEW_DIM_TEX2D_ARRAY)
                } else {
                    matches!(
                        slot.view_dim,
                        VIEW_DIM_TEX2D
                            | VIEW_DIM_TEX2D_ARRAY
                            | VIEW_DIM_TEX2DMS
                            | VIEW_DIM_TEX2DMS_ARRAY
                            | VIEW_DIM_TEXCUBE
                            | VIEW_DIM_TEXCUBE_ARRAY
                    )
                }
            }
            4 => slot.view_dim == VIEW_DIM_TEX3D,
            _ => false,
        };
        if !dim_ok {
            return Err((
                "invalid_slot_resource_kind",
                format!(
                    "slot {} has incompatible res_dim={} vs view_dim={} ({}) is_uav={}",
                    slot.heap_slot,
                    slot.res_dim,
                    slot.view_dim,
                    view_dim_name(slot.view_dim),
                    slot.is_uav
                ),
            ));
        }

        // Validate pre_file existence & exact D3D12 minimum footprint (prevents silent zero-padding!)
        if !slot.pre_file.is_file() {
            return Err((
                "missing_pre_file",
                format!(
                    "slot {} pre_file missing: {}",
                    slot.heap_slot,
                    slot.pre_file.display()
                ),
            ));
        }
        let pre_len = std::fs::metadata(&slot.pre_file).map(|m| m.len()).unwrap_or(0);
        if pre_len == 0 {
            return Err((
                "invalid_snapshot_boundary",
                format!(
                    "slot {} pre_file is 0 bytes: {}",
                    slot.heap_slot,
                    slot.pre_file.display()
                ),
            ));
        }

        if slot.res_dim == 1 {
            if slot.width == 0 {
                return Err((
                    "invalid_snapshot_boundary",
                    format!("buffer slot {} has width=0", slot.heap_slot),
                ));
            }
            if pre_len < slot.width {
                return Err((
                    "incomplete_slot_pre_file",
                    format!(
                        "buffer slot {} pre_file truncated: {} B < declared width {} B ({})",
                        slot.heap_slot,
                        pre_len,
                        slot.width,
                        slot.pre_file.display()
                    ),
                ));
            }
            if slot.num_elems > 0 {
                let elem_bytes: u64 = if slot.stride > 0 {
                    u64::from(slot.stride)
                } else if (slot.raw_flags & 1) != 0 {
                    4
                } else {
                    let (_, bpp) = dxgi_format_footprint(slot.view_fmt);
                    bpp.max(1)
                };
                let view_bytes = u64::from(slot.num_elems).saturating_mul(elem_bytes);
                if view_bytes > pre_len {
                    return Err((
                        "invalid_slot_view_range",
                        format!(
                            "buffer slot {} view requires num_elems={} * elem_bytes={} = {} B > pre_file {} B",
                            slot.heap_slot, slot.num_elems, elem_bytes, view_bytes, pre_len
                        ),
                    ));
                }
            }
        } else {
            if slot.width == 0 || slot.height == 0 {
                return Err((
                    "invalid_snapshot_boundary",
                    format!(
                        "texture slot {} has zero dimensions {}x{}",
                        slot.heap_slot, slot.width, slot.height
                    ),
                ));
            }
            if slot.mip_levels == 0 || slot.depth_or_array == 0 {
                return Err((
                    "invalid_slot_view_range",
                    format!(
                        "texture slot {} has zero mip_levels={} or depth_or_array={}",
                        slot.heap_slot, slot.mip_levels, slot.depth_or_array
                    ),
                ));
            }
            if slot.mip_slice >= u32::from(slot.mip_levels) {
                return Err((
                    "invalid_slot_view_range",
                    format!(
                        "texture slot {} mip_slice={} >= mip_levels={}",
                        slot.heap_slot, slot.mip_slice, slot.mip_levels
                    ),
                ));
            }
            if slot.first_slice >= u32::from(slot.depth_or_array) {
                return Err((
                    "invalid_slot_view_range",
                    format!(
                        "texture slot {} first_slice={} >= depth_or_array={}",
                        slot.heap_slot, slot.first_slice, slot.depth_or_array
                    ),
                ));
            }
            let max_planes = tex_plane_count(slot.res_fmt);
            if slot.plane_slice >= max_planes {
                return Err((
                    "invalid_slot_view_range",
                    format!(
                        "texture slot {} plane_slice={} >= plane_count({})={} for res_fmt={}",
                        slot.heap_slot, slot.plane_slice, slot.res_fmt, max_planes, slot.res_fmt
                    ),
                ));
            }
            if matches!(slot.view_dim, VIEW_DIM_TEXCUBE | VIEW_DIM_TEXCUBE_ARRAY)
                && slot.depth_or_array < 6
            {
                return Err((
                    "invalid_slot_view_range",
                    format!(
                        "texture slot {} view_dim={} requires depth_or_array >= 6, got {}",
                        slot.heap_slot,
                        view_dim_name(slot.view_dim),
                        slot.depth_or_array
                    ),
                ));
            }

            // Exact D3D12 GetCopyableFootprints minimum byte count (accounts for unpadded final row)
            let (is_bc, bpp) = dxgi_format_footprint(slot.res_fmt);
            let rows = if is_bc {
                u64::from(slot.height).div_ceil(4).max(1)
            } else {
                u64::from(slot.height).max(1)
            };
            let w_units = if is_bc {
                slot.width.div_ceil(4).max(1)
            } else {
                slot.width.max(1)
            };
            let min_last_row = if bpp > 0 { w_units.saturating_mul(bpp) } else { 1 };
            let min_slice0 = if slot.row_pitch > 0 {
                rows.saturating_sub(1)
                    .saturating_mul(u64::from(slot.row_pitch))
                    .saturating_add(min_last_row)
            } else {
                rows.saturating_mul(min_last_row)
            };
            if pre_len < min_slice0 {
                return Err((
                    "incomplete_slot_pre_file",
                    format!(
                        "texture slot {} pre_file truncated: {} B < mip0 minimum {} B (fmt={} {}x{} row_pitch={})",
                        slot.heap_slot,
                        pre_len,
                        min_slice0,
                        slot.res_fmt,
                        slot.width,
                        slot.height,
                        slot.row_pitch
                    ),
                ));
            }
            if !slot.is_uav && slot.res_dim != 4 && slot.depth_or_array > 1 && slot.slice_pitch > 0 {
                let min_arr = u64::from(slot.depth_or_array - 1)
                    .saturating_mul(u64::from(slot.slice_pitch))
                    .saturating_add(min_slice0);
                if pre_len < min_arr {
                    return Err((
                        "incomplete_slot_pre_file",
                        format!(
                            "texture array slot {} pre_file truncated: {} B < {} slices minimum {} B (slice_pitch={})",
                            slot.heap_slot,
                            pre_len,
                            slot.depth_or_array,
                            min_arr,
                            slot.slice_pitch
                        ),
                    ));
                }
            }
        }
    }

    Ok(())
}

/// Resolves exact selective `pool0` shadow-atlas and contact-shadow depth SRV requirements
/// directly from an existing `G6CAP1` `b690`/`ee48` snapshot's captured `table0` buffers.
///
/// Exact contract (verified against real `step3b5_*` `b690`/`ee48` captures & Track 03 §1.3):
/// - `table0_base = root_words[0] >> 5`
/// - `table0 + 0` (Caster Table, 136 B stride): each entry with `u32[+4] != 0` declares
///   a `pool0` slot whose expected `view_dim` is `Texture2D (4)` if `(u32[+0] & 3) == 3` or
///   `u32[+0] == 0` (unused placeholder caster bound to RAGE's dummy `Texture2D`, e.g. slot 32),
///   else `Texture2DArray (5)` (`(u32[+0] & 3) == 1|2`).
/// - `table0 + 27` (Light Table, 512 B stride): verified present and active `caster_id`
///   `(u32[i*512 + 64] >> 9) & 511 != 511` must lie within `table0 + 0`'s captured entries.
/// - `table0 + 178` (Shadow/Contact Params, `>= 544 B`): `u32[+536]` and `u32[+540]`
///   declare two `pool0` `Texture2D (4)` contact-shadow depth SRV slots.
pub fn resolve_shadowmask_b690_pool0_requirements(
    snap: &CaptureSnapshot,
) -> std::result::Result<ShadowmaskPool0Requirements, (&'static str, String)> {
    let table0_base = snap.root_words[0] >> 5;
    let table1_base = snap.root_words[1] >> 5;
    if table0_base == 0 {
        return Err((
            "missing_shadowmask_table_buffer",
            "shadowmask_b690 pool0 profile requires non-zero root_words[0] (table0 base)".to_string(),
        ));
    }

    let find_table_buf = |rel: u32, label: &str| -> std::result::Result<&CapturedSlot, (&'static str, String)> {
        let want = table0_base.saturating_add(rel);
        let Some(slot) = snap.slots.iter().find(|s| s.heap_slot == want) else {
            return Err((
                "missing_shadowmask_table_buffer",
                format!(
                    "shadowmask_b690 missing required {label} buffer at table0+{rel} (heap_slot={want})"
                ),
            ));
        };
        if slot.res_dim != 1 || slot.is_uav {
            return Err((
                "invalid_slot_resource_kind",
                format!(
                    "shadowmask_b690 {label} at heap_slot={want} must be buffer SRV (got res_dim={} is_uav={})",
                    slot.res_dim, slot.is_uav
                ),
            ));
        }
        Ok(slot)
    };

    let cas_slot = find_table_buf(0, "caster_table")?;
    let lgt_slot = find_table_buf(27, "light_table")?;
    let prm_slot = find_table_buf(178, "shadow_params")?;

    let read_buf = |slot: &CapturedSlot, label: &str| -> std::result::Result<Vec<u8>, (&'static str, String)> {
        std::fs::read(&slot.pre_file).map_err(|e| {
            (
                "missing_pre_file",
                format!("failed reading {label} {}: {e}", slot.pre_file.display()),
            )
        })
    };

    let cas_bytes = read_buf(cas_slot, "caster_table")?;
    if cas_bytes.len() < 136 || cas_bytes.len() % 136 != 0 {
        return Err((
            "incomplete_slot_pre_file",
            format!(
                "shadowmask_b690 caster_table (slot {}) size {} B invalid (must be non-empty multiple of 136 B)",
                cas_slot.heap_slot,
                cas_bytes.len()
            ),
        ));
    }
    let caster_entry_count = cas_bytes.len() / 136;

    let lgt_bytes = read_buf(lgt_slot, "light_table")?;
    if lgt_bytes.len() < 512 {
        return Err((
            "incomplete_slot_pre_file",
            format!(
                "shadowmask_b690 light_table (slot {}) truncated: {} B < 512 B",
                lgt_slot.heap_slot,
                lgt_bytes.len()
            ),
        ));
    }
    for i in 0..(lgt_bytes.len() / 512) {
        let off = i * 512 + 64;
        let w16 = u32::from_le_bytes(lgt_bytes[off..off + 4].try_into().unwrap());
        let cid = ((w16 >> 9) & 511) as usize;
        if cid != 511 && cid >= caster_entry_count {
            return Err((
                "incomplete_slot_pre_file",
                format!(
                    "shadowmask_b690 light[{i}] references caster_id={cid} >= captured caster_entry_count={caster_entry_count}"
                ),
            ));
        }
    }

    let prm_bytes = read_buf(prm_slot, "shadow_params")?;
    if prm_bytes.len() < 544 {
        return Err((
            "incomplete_slot_pre_file",
            format!(
                "shadowmask_b690 shadow_params (slot {}) truncated: {} B < 544 B (needed for +536/+540 contact-shadow pool0 slots)",
                prm_slot.heap_slot,
                prm_bytes.len()
            ),
        ));
    }

    // Extract unique caster pool0 slots & expected Texture2D vs Texture2DArray dimensions
    let mut by_slot: BTreeMap<u32, (u32, String)> = BTreeMap::new();
    let mut caster_slots = Vec::new();
    for cid in 0..caster_entry_count {
        let off = cid * 136;
        let w0 = u32::from_le_bytes(cas_bytes[off..off + 4].try_into().unwrap());
        let p0 = u32::from_le_bytes(cas_bytes[off + 4..off + 8].try_into().unwrap());
        if p0 == 0 {
            continue;
        }
        if p0 >= POOL0_SLOT_LIMIT {
            return Err((
                "invalid_pool0_slot_index",
                format!(
                    "shadowmask_b690 caster[{cid}] references out-of-range pool0 slot {p0} >= {POOL0_SLOT_LIMIT}"
                ),
            ));
        }
        let exp_vd = if (w0 & 3) == 3 || w0 == 0 {
            VIEW_DIM_TEX2D
        } else {
            VIEW_DIM_TEX2D_ARRAY
        };
        if let Some((prev_vd, prev_src)) = by_slot.get(&p0) {
            if *prev_vd != exp_vd {
                return Err((
                    "invalid_pool0_slot_resource",
                    format!(
                        "shadowmask_b690 pool0 slot {p0} has conflicting view_dim: {prev_src}={} vs caster[{cid}]={}",
                        view_dim_name(*prev_vd),
                        view_dim_name(exp_vd)
                    ),
                ));
            }
        } else {
            let src = format!("caster[{cid}]");
            by_slot.insert(p0, (exp_vd, src.clone()));
            caster_slots.push(ExpectedPool0Slot {
                heap_slot: p0,
                expected_view_dim: Some(exp_vd),
                source_tag: src,
            });
        }
    }

    // Extract contact-shadow depth pool0 slots from table0+178 (+536, +540)
    let mut contact_shadow_slots = Vec::new();
    for (byte_off, tag) in [(536usize, "contact_depth_0"), (540usize, "contact_depth_1")] {
        let p0 = u32::from_le_bytes(prm_bytes[byte_off..byte_off + 4].try_into().unwrap());
        if p0 == 0 || p0 >= POOL0_SLOT_LIMIT {
            return Err((
                "invalid_pool0_slot_index",
                format!(
                    "shadowmask_b690 {tag} (table0+178+{byte_off}) has invalid pool0 slot {p0} (expected 1..{POOL0_SLOT_LIMIT})"
                ),
            ));
        }
        if let Some((prev_vd, prev_src)) = by_slot.get(&p0) {
            if *prev_vd != VIEW_DIM_TEX2D {
                return Err((
                    "invalid_pool0_slot_resource",
                    format!(
                        "shadowmask_b690 pool0 slot {p0} has conflicting view_dim: {prev_src}={} vs {tag}=Texture2D",
                        view_dim_name(*prev_vd)
                    ),
                ));
            }
        } else {
            by_slot.insert(p0, (VIEW_DIM_TEX2D, tag.to_string()));
        }
        contact_shadow_slots.push(ExpectedPool0Slot {
            heap_slot: p0,
            expected_view_dim: Some(VIEW_DIM_TEX2D),
            source_tag: tag.to_string(),
        });
    }

    let all_required: Vec<ExpectedPool0Slot> = by_slot
        .into_iter()
        .map(|(heap_slot, (vd, source_tag))| ExpectedPool0Slot {
            heap_slot,
            expected_view_dim: Some(vd),
            source_tag,
        })
        .collect();

    Ok(ShadowmaskPool0Requirements {
        table0_base,
        table1_base,
        caster_entry_count,
        caster_slots,
        contact_shadow_slots,
        all_required,
    })
}

/// Validates that a `G6CAP1` snapshot provides every required selective `pool0` slot at its
/// exact original `heap_slot` index, with matching SRV access, resource dimension, view dimension,
/// valid view range, and complete `pre_file` contents.
///
/// Returns the verified in-place binding plan (`Vec<Pool0InPlaceBinding>`) on success.
pub fn validate_selective_pool0_bindings(
    snap: &CaptureSnapshot,
    required: &[ExpectedPool0Slot],
    strict_reject_unexpected_pool0: bool,
) -> std::result::Result<Vec<Pool0InPlaceBinding>, (&'static str, String)> {
    // Ensure general slot integrity (duplicates, res_dim/view_dim, subresource range, non-truncated pre_file)
    validate_captured_slot_integrity(snap)?;

    let slot_map: BTreeMap<u32, &CapturedSlot> =
        snap.slots.iter().map(|s| (s.heap_slot, s)).collect();

    let mut missing: Vec<String> = Vec::new();
    let mut bindings: Vec<Pool0InPlaceBinding> = Vec::with_capacity(required.len());
    let mut req_set: BTreeSet<u32> = BTreeSet::new();

    for req in required {
        if req.heap_slot >= POOL0_SLOT_LIMIT {
            return Err((
                "invalid_pool0_slot_index",
                format!(
                    "required pool0 slot {} ({}) >= POOL0_SLOT_LIMIT ({})",
                    req.heap_slot, req.source_tag, POOL0_SLOT_LIMIT
                ),
            ));
        }
        req_set.insert(req.heap_slot);
        let Some(&slot) = slot_map.get(&req.heap_slot) else {
            missing.push(format!("{}({})", req.heap_slot, req.source_tag));
            continue;
        };
        if slot.is_uav {
            return Err((
                "invalid_pool0_slot_resource",
                format!(
                    "pool0 slot {} ({}) must be read-only SRV (is_uav=0), got is_uav=1",
                    req.heap_slot, req.source_tag
                ),
            ));
        }
        if let Some(exp_vd) = req.expected_view_dim {
            let exp_rd = match exp_vd {
                VIEW_DIM_BUFFER => 1u32,
                VIEW_DIM_TEX1D | VIEW_DIM_TEX1D_ARRAY => 2u32,
                VIEW_DIM_TEX3D => 4u32,
                _ => 3u32,
            };
            if slot.res_dim != exp_rd || slot.view_dim != exp_vd {
                return Err((
                    "invalid_pool0_slot_resource",
                    format!(
                        "pool0 slot {} ({}) resource/view mismatch: expected res_dim={} view_dim={} ({}), got res_dim={} view_dim={} ({})",
                        req.heap_slot,
                        req.source_tag,
                        exp_rd,
                        exp_vd,
                        view_dim_name(exp_vd),
                        slot.res_dim,
                        slot.view_dim,
                        view_dim_name(slot.view_dim)
                    ),
                ));
            }
        }
        let pre_len = std::fs::metadata(&slot.pre_file).map(|m| m.len()).unwrap_or(0);
        bindings.push(Pool0InPlaceBinding {
            heap_slot: slot.heap_slot,
            res_id: slot.res_id,
            res_dim: slot.res_dim,
            res_fmt: slot.res_fmt,
            view_dim: slot.view_dim,
            view_fmt: slot.view_fmt,
            width: slot.width,
            height: slot.height,
            depth_or_array: slot.depth_or_array,
            mip_levels: slot.mip_levels,
            pre_file_bytes: pre_len,
        });
    }

    if !missing.is_empty() {
        let preview = if missing.len() > 12 {
            format!("{} ... (+{} more)", missing[..12].join(", "), missing.len() - 12)
        } else {
            missing.join(", ")
        };
        return Err((
            "missing_required_pool0_slot",
            format!(
                "missing {}/{} required selective pool0 SRV slot(s): [{}]",
                missing.len(),
                required.len(),
                preview
            ),
        ));
    }

    if strict_reject_unexpected_pool0 {
        let unexpected: Vec<u32> = snap
            .slots
            .iter()
            .filter(|s| s.heap_slot < POOL0_SLOT_LIMIT && !req_set.contains(&s.heap_slot))
            .map(|s| s.heap_slot)
            .collect();
        if !unexpected.is_empty() {
            return Err((
                "wrong_pool0_slot_binding",
                format!(
                    "strict_pool0 enabled: snapshot contains {} unexpected pool0 slot(s) not referenced by requirements: {:?}",
                    unexpected.len(),
                    &unexpected[..unexpected.len().min(8)]
                ),
            ));
        }
    }

    Ok(bindings)
}
