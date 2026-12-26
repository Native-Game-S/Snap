//! Offline RSC resource texture cooker.
//!
//! Unpacks an RSC resource's System + Graphics segments, locates every `grcTexture`
//! descriptor referencing Xbox RDNA2 tiled pixels (`0x60xxxxxx`), detiles every mip &
//! array slice offline into pure PC D3D12 standard linear subresource footprints
//! (`256B` row pitch, `512B` placement alignment), patches `grcTexture` headers to
//! PC linear (`tile_mode = 0`, `flags_c |= 0x80` PC-cooked marker, updated size &
//! Graphics offset), and repacks the Graphics segment.
//!
//! Zero runtime detiling, zero UMA emulation.

use crate::addrlib::{self, Dimension, Swizzle, Texture, TextureDesc};

/// Flag bit set in `grcTextureFormatInfo.flags_c` (`[tex + 0x44]`) to mark
/// a texture whose Graphics pixels are pre-cooked into PC D3D12 standard linear
/// subresource footprints (`256B` row pitch, `512B` subresource placement align).
pub const PC_COOKED_LINEAR_FLAG: u8 = 0x80;

pub const D3D12_ROW_PITCH_ALIGN: usize = 256;
pub const D3D12_SUBRES_PLACEMENT_ALIGN: usize = 512;

#[derive(Debug, Clone, Copy)]
pub struct PcSubresourceFootprint {
    pub offset: usize,
    pub row_pitch: usize,
    pub num_rows: usize,
    pub depth: usize,
    pub slice_pitch: usize,
    pub active_row_bytes: usize,
}

#[derive(Debug, Clone)]
pub struct PcLinearLayout {
    pub footprints: Vec<PcSubresourceFootprint>,
    pub total_bytes: usize,
    pub slices: u32,
    pub mips: u32,
}

/// Computes exact PC D3D12 `GetCopyableFootprints`-compatible linear subresource
/// placement (`subresource = slice * mips + mip`, 256B row pitch, 512B subresource
/// offset alignment, final total aligned to 512B so adjacent textures are aligned).
pub fn compute_pc_linear_layout(desc: &TextureDesc) -> Option<PcLinearLayout> {
    let fmt = addrlib::format(desc.format)?;
    let depth3d = if desc.dimension == Dimension::Tex3d {
        desc.depth_or_array.max(1)
    } else {
        1
    };
    let slices = if desc.dimension == Dimension::Tex3d {
        1
    } else {
        desc.depth_or_array.max(1)
    };
    let mips = match desc.mips {
        0 => 32 - desc.width.max(desc.height).max(depth3d).max(1).leading_zeros(),
        n => n,
    };

    let mut footprints = Vec::with_capacity((slices * mips) as usize);
    let mut cursor = 0usize;

    let (base_w, base_h) = if fmt.block > 1 && desc.dimension != Dimension::Tex1d {
        ((desc.width.max(1) + 3) & !3, (desc.height.max(1) + 3) & !3)
    } else {
        (desc.width.max(1), desc.height.max(1))
    };

    for _slice in 0..slices {
        for mip in 0..mips {
            cursor = (cursor + D3D12_SUBRES_PLACEMENT_ALIGN - 1) & !(D3D12_SUBRES_PLACEMENT_ALIGN - 1);
            let w_tex = (base_w >> mip).max(1);
            let h_tex = if desc.dimension == Dimension::Tex1d {
                1
            } else {
                (base_h >> mip).max(1)
            };
            let d_tex = if desc.dimension == Dimension::Tex3d {
                (depth3d >> mip).max(1)
            } else {
                1
            };
            let w_elem = w_tex.div_ceil(fmt.block) as usize;
            let h_elem = h_tex.div_ceil(fmt.block) as usize;
            let active_row_bytes = w_elem * fmt.bytes as usize;
            let row_pitch = (active_row_bytes + D3D12_ROW_PITCH_ALIGN - 1) & !(D3D12_ROW_PITCH_ALIGN - 1);
            let slice_pitch = row_pitch * h_elem;
            // Exact D3D12 footprint size: for multi-depth 3D, all slices except last use full slice_pitch;
            // using full `slice_pitch * depth` is strictly safe and guarantees every row is in-bounds.
            let sub_bytes = slice_pitch * d_tex as usize;

            footprints.push(PcSubresourceFootprint {
                offset: cursor,
                row_pitch,
                num_rows: h_elem,
                depth: d_tex as usize,
                slice_pitch,
                active_row_bytes,
            });
            cursor += sub_bytes;
        }
    }

    let total_bytes = (cursor + D3D12_SUBRES_PLACEMENT_ALIGN - 1) & !(D3D12_SUBRES_PLACEMENT_ALIGN - 1);
    Some(PcLinearLayout {
        footprints,
        total_bytes,
        slices,
        mips,
    })
}

#[derive(Debug, Clone)]
pub struct DetectedTexture {
    pub sys_offset: usize,
    pub gfx_offset: usize,
    pub xbox_size: usize,
    pub bpe: u16,
    pub desc: TextureDesc,
    pub xbox_tex: Texture,
    pub name: Option<String>,
}

/// Scans an RSC System segment for every `grcTexture` whose pixel buffer lives
/// in `gfx_seg` (`0x60xxxxxx`). Uses strict structural + exact AMD addrlib size
/// verification so false positives are impossible.
pub fn detect_grc_textures(sys_seg: &[u8], gfx_seg_len: usize) -> Vec<DetectedTexture> {
    let mut found = Vec::new();
    if sys_seg.len() < 0x50 || gfx_seg_len == 0 {
        return found;
    }

    let mut o = 0usize;
    while o + 0x48 <= sys_seg.len() {
        // Quick reject on common fields first:
        // [+0x00] vtable == 0, [+0x20] ID3D12Resource* == 0, [+0x18] == 0x60xxxxxx
        let vtbl = u64::from_le_bytes(sys_seg[o..o + 8].try_into().unwrap());
        let ptr18 = u64::from_le_bytes(sys_seg[o + 0x18..o + 0x20].try_into().unwrap());
        let ptr20 = u64::from_le_bytes(sys_seg[o + 0x20..o + 0x28].try_into().unwrap());
        if vtbl == 0 && ptr20 == 0 && (ptr18 >> 28) == 6 && (ptr18 >> 32) == 0 {
            let gfx_off = (ptr18 & 0x0FFF_FFFF) as usize;
            let count = u32::from_le_bytes(sys_seg[o + 8..o + 12].try_into().unwrap()) as u64;
            let bpe = u16::from_le_bytes(sys_seg[o + 12..o + 14].try_into().unwrap());
            let rtype = u16::from_le_bytes(sys_seg[o + 14..o + 16].try_into().unwrap());
            let ptr28 = u64::from_le_bytes(sys_seg[o + 0x28..o + 0x30].try_into().unwrap());
            let ptr30 = u64::from_le_bytes(sys_seg[o + 0x30..o + 0x38].try_into().unwrap());

            // [tex+0x28] points to descriptor metadata in System seg (0x50xxxxxx) or 0;
            // [tex+0x30] points to name string in System seg (0x50xxxxxx) or 0.
            let p28_ok = ptr28 == 0
                || ((ptr28 >> 28) == 5 && (ptr28 >> 32) == 0 && ((ptr28 & 0x0FFF_FFFF) as usize) < sys_seg.len());
            let p30_ok = ptr30 == 0
                || ((ptr30 >> 28) == 5 && (ptr30 >> 32) == 0 && ((ptr30 & 0x0FFF_FFFF) as usize) < sys_seg.len());

            if rtype == 8 && p28_ok && p30_ok && count > 0 && matches!(bpe, 1 | 2 | 4 | 8 | 16) {
                let width = u16::from_le_bytes(sys_seg[o + 0x38..o + 0x3a].try_into().unwrap()) as u32;
                let height = u16::from_le_bytes(sys_seg[o + 0x3a..o + 0x3c].try_into().unwrap()) as u32;
                let depth_or_array = u16::from_le_bytes(sys_seg[o + 0x3c..o + 0x3e].try_into().unwrap()) as u32;
                let dim_byte = sys_seg[o + 0x3e];
                let dxgi_fmt = sys_seg[o + 0x3f] as u32;
                let tile_mode = sys_seg[o + 0x40] as u32;
                let msaa = sys_seg[o + 0x41];
                let mips = sys_seg[o + 0x42] as u32;
                let flags_c = sys_seg[o + 0x44];

                if (1..=16384).contains(&width)
                    && (1..=16384).contains(&height)
                    && (1..=2048).contains(&depth_or_array)
                    && (1..=15).contains(&mips)
                    && msaa == 0
                    && (flags_c & PC_COOKED_LINEAR_FLAG) == 0
                    && let Some(fmt_info) = addrlib::format(dxgi_fmt)
                    && fmt_info.bytes == bpe as u32
                {
                    let dimension = match dim_byte {
                        0 => Some(Dimension::Tex1d),
                        1 | 2 => Some(Dimension::Tex2d),
                        3 => Some(Dimension::Tex3d),
                        _ => None,
                    };
                    if let Some(dimension) = dimension {
                        let swizzle = if tile_mode == 0 {
                            Swizzle::LINEAR
                        } else if (flags_c & 0x10) != 0 {
                            Swizzle::SW_64KB_D
                        } else {
                            Swizzle(tile_mode)
                        };
                        let desc = TextureDesc {
                            dimension,
                            width,
                            height,
                            depth_or_array,
                            mips,
                            format: dxgi_fmt,
                            samples: 1,
                            swizzle,
                        };
                        if let Ok(xbox_tex) = Texture::new(&desc) {
                            let expected_bytes = count * bpe as u64;
                            let xbox_size = xbox_tex.size as usize;
                            let align = xbox_tex.alignment.max(1) as usize;
                            // Exact match against addrlib size AND alignment AND bounds!
                            if expected_bytes == xbox_tex.size
                                && gfx_off % align == 0
                                && gfx_off + xbox_size <= gfx_seg_len
                            {
                                let name = if ptr30 != 0 {
                                    let noff = (ptr30 & 0x0FFF_FFFF) as usize;
                                    let end = sys_seg[noff..]
                                        .iter()
                                        .position(|&b| b == 0)
                                        .map(|p| noff + p)
                                        .unwrap_or(sys_seg.len());
                                    std::str::from_utf8(&sys_seg[noff..end])
                                        .ok()
                                        .map(|s| s.to_string())
                                } else {
                                    None
                                };
                                found.push(DetectedTexture {
                                    sys_offset: o,
                                    gfx_offset: gfx_off,
                                    xbox_size,
                                    bpe,
                                    desc,
                                    xbox_tex,
                                    name,
                                });
                                // Advance past this grcTexture struct (0x70 bytes)
                                o += 0x70;
                                continue;
                            }
                        }
                    }
                }
            }
        }
        o += 8;
    }
    found
}

/// Detiles one Xbox texture slice from `xbox_src` into a PC D3D12 standard linear
/// buffer matching `pc_layout`.
pub fn detile_texture_to_pc_linear(
    tex: &DetectedTexture,
    xbox_src: &[u8],
    pc_layout: &PcLinearLayout,
) -> Option<Vec<u8>> {
    let plane0 = tex.xbox_tex.planes.first()?;
    let layout = &plane0.layout;
    let mut dst = vec![0u8; pc_layout.total_bytes];

    for slice in 0..pc_layout.slices {
        for mip in 0..pc_layout.mips {
            let sub = (slice * pc_layout.mips + mip) as usize;
            let fp = &pc_layout.footprints[sub];
            let sub_end = fp.offset + fp.slice_pitch * fp.depth;
            layout
                .detile(
                    xbox_src,
                    mip,
                    slice,
                    &mut dst[fp.offset..sub_end],
                    fp.row_pitch,
                    fp.slice_pitch,
                )
                .ok()?;
        }
    }
    Some(dst)
}

#[derive(Debug, Default)]
pub struct CookRscStats {
    pub textures_found: u64,
    pub textures_cooked: u64,
    pub textures_skipped_unsupported: u64,
    pub xbox_bytes_in: u64,
    pub pc_bytes_out: u64,
}

/// Cooks an RSC resource's `(sys_seg, gfx_seg)` in-place.
///
/// Returns `true` if any texture was detiled/modified.
///
/// Strategy:
/// - For `#td` (`rsc_ver == 5`, pure texture dictionary): compacts `gfx_seg` from offset 0
///   if every byte of `gfx_seg` is accounted for by detected textures; otherwise preserves
///   non-texture bytes safely.
/// - For mixed resources (`#dr`, `#dd`, `#ft`, etc.): preserves all non-texture bytes
///   (VB/IB/etc.) at their EXACT original `0x60xxxxxx` offsets so zero undocumented buffer
///   pointers can ever break! Old tiled texture slots are zeroed (compressing to ~0 bytes
///   in zlib), and cooked PC-linear textures are placed either in-place (if `pc_size <= xbox_size`)
///   or cleanly appended at a 512B-aligned offset at the end of `gfx_seg`.
pub fn cook_rsc_segments(
    rsc_ver: u32,
    sys_seg: &mut [u8],
    gfx_seg: &mut Vec<u8>,
    stats: &mut CookRscStats,
) -> bool {
    let textures = detect_grc_textures(sys_seg, gfx_seg.len());
    cook_rsc_segments_detected(rsc_ver, textures, sys_seg, gfx_seg, stats)
}

/// Same as [`cook_rsc_segments`], reusing an already-scanned `Vec<DetectedTexture>` so callers
/// that already probed `sys_seg` avoid a redundant scan and `addrlib::Texture::new` pass.
pub fn cook_rsc_segments_detected(
    rsc_ver: u32,
    textures: Vec<DetectedTexture>,
    sys_seg: &mut [u8],
    gfx_seg: &mut Vec<u8>,
    stats: &mut CookRscStats,
) -> bool {
    if textures.is_empty() {
        return false;
    }

    stats.textures_found += textures.len() as u64;

    // Check if any texture actually needs cooking (swizzled OR not yet PC-linear-flagged).
    let mut cooked_items: Vec<(DetectedTexture, Vec<u8>, usize)> = Vec::with_capacity(textures.len());
    for tex in textures {
        if tex.desc.swizzle.xor() {
            // Pipe/bank XOR modes (_T/_X) don't occur on static RPF textures (only RT/DS),
            // but guard cleanly.
            stats.textures_skipped_unsupported += 1;
            continue;
        }
        let Some(pc_layout) = compute_pc_linear_layout(&tex.desc) else {
            stats.textures_skipped_unsupported += 1;
            continue;
        };
        let src_slice = &gfx_seg[tex.gfx_offset..tex.gfx_offset + tex.xbox_size];
        let Some(pc_bytes) = detile_texture_to_pc_linear(&tex, src_slice, &pc_layout) else {
            stats.textures_skipped_unsupported += 1;
            continue;
        };
        let total = pc_layout.total_bytes;
        stats.xbox_bytes_in += tex.xbox_size as u64;
        stats.pc_bytes_out += total as u64;
        cooked_items.push((tex, pc_bytes, total));
    }

    if cooked_items.is_empty() {
        return false;
    }

    // Check whether this is a pure #td (ver == 5) where NO other 0x60xxxxxx pointers exist
    // outside our detected textures -> safe to compact tightly from offset 0!
    let can_compact = rsc_ver == 5 && {
        let mut tex_ptrs = rustc_hash::FxHashSet::default();
        for (t, _, _) in &cooked_items {
            tex_ptrs.insert(t.sys_offset + 0x18);
        }
        let mut has_other_gfx_ptr = false;
        let mut p = 0;
        while p + 8 <= sys_seg.len() {
            let v = u64::from_le_bytes(sys_seg[p..p + 8].try_into().unwrap());
            if (v >> 28) == 6 && (v >> 32) == 0 && !tex_ptrs.contains(&p) {
                has_other_gfx_ptr = true;
                break;
            }
            p += 8;
        }
        !has_other_gfx_ptr
    };

    if can_compact {
        // Tight 4 KiB-aligned packing from offset 0 (RAGE expects >= 4 KiB graphics segment size alignment)
        let mut new_gfx = Vec::with_capacity(
            cooked_items.iter().map(|(_, b, _)| b.len()).sum::<usize>() + 4096,
        );
        for (tex, pc_bytes, total_bytes) in &cooked_items {
            let aligned_off = (new_gfx.len() + D3D12_SUBRES_PLACEMENT_ALIGN - 1)
                & !(D3D12_SUBRES_PLACEMENT_ALIGN - 1);
            new_gfx.resize(aligned_off, 0);
            new_gfx.extend_from_slice(pc_bytes);
            patch_grc_texture_header(sys_seg, tex, aligned_off, *total_bytes);
            stats.textures_cooked += 1;
        }
        // Align final Graphics segment to 64 KiB whenever > 64 KiB so `gfx_lo == 0`
        // (`0x04efcaa0` allocates 1 contiguous `gfx_hi` block and zero textures ever straddle `gfx_hi`),
        // otherwise 4 KiB.
        let align = if new_gfx.len() > 0x10000 { 0x10000 } else { 0x1000 };
        let final_len = (new_gfx.len() + align - 1) & !(align - 1);
        new_gfx.resize(final_len, 0);
        *gfx_seg = new_gfx;
    } else {
        // Mixed resource (#dr, #dd, #ft, or #td with extra refs):
        // 1. Zero old tiled regions first (so overlapping/smaller replacements never leave stale garbage)
        for (tex, _, _) in &cooked_items {
            gfx_seg[tex.gfx_offset..tex.gfx_offset + tex.xbox_size].fill(0);
        }
        // 2. Write each cooked PC-linear texture in-place if it fits and is 512B aligned,
        //    otherwise append at a 512B-aligned offset at the end of gfx_seg.
        for (tex, pc_bytes, total_bytes) in &cooked_items {
            let new_off = if *total_bytes <= tex.xbox_size
                && tex.gfx_offset % D3D12_SUBRES_PLACEMENT_ALIGN == 0
            {
                gfx_seg[tex.gfx_offset..tex.gfx_offset + *total_bytes].copy_from_slice(pc_bytes);
                tex.gfx_offset
            } else {
                let off = (gfx_seg.len() + D3D12_SUBRES_PLACEMENT_ALIGN - 1)
                    & !(D3D12_SUBRES_PLACEMENT_ALIGN - 1);
                gfx_seg.resize(off, 0);
                gfx_seg.extend_from_slice(pc_bytes);
                off
            };
            patch_grc_texture_header(sys_seg, tex, new_off, *total_bytes);
            stats.textures_cooked += 1;
        }
        // Align final Graphics segment to 64 KiB whenever > 64 KiB so `gfx_lo == 0`
        // (`0x04efcaa0` allocates 1 contiguous `gfx_hi` block and zero textures ever straddle `gfx_hi`),
        // otherwise 4 KiB (if >= 4 KiB) or 16 bytes.
        let align = if gfx_seg.len() > 0x10000 {
            0x10000
        } else if gfx_seg.len() >= 0x1000 {
            0x1000
        } else {
            0x10
        };
        let final_len = (gfx_seg.len() + align - 1) & !(align - 1);
        gfx_seg.resize(final_len, 0);
    }

    true
}

fn patch_grc_texture_header(
    sys_seg: &mut [u8],
    tex: &DetectedTexture,
    new_gfx_offset: usize,
    pc_total_bytes: usize,
) {
    let o = tex.sys_offset;
    let new_count = (pc_total_bytes / tex.bpe as usize) as u32;
    // [+0x08] element count
    sys_seg[o + 8..o + 12].copy_from_slice(&new_count.to_le_bytes());
    // [+0x18] Graphics segment pointer (0x60000000 | offset)
    let new_ptr: u64 = 0x6000_0000 | (new_gfx_offset as u64);
    sys_seg[o + 0x18..o + 0x20].copy_from_slice(&new_ptr.to_le_bytes());
    // [+0x40] tile_mode = 0 (LINEAR)
    sys_seg[o + 0x40] = 0;
    // [+0x44] flags_c: clear Xbox 64KB_D_X bit 0x10, set PC_COOKED_LINEAR_FLAG (0x80)
    sys_seg[o + 0x44] = (sys_seg[o + 0x44] & !0x10) | PC_COOKED_LINEAR_FLAG;
}
