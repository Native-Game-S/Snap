//! Native Windows D3D12 PC Native v2 (`.ttpf` `ETPF[7]=0x52` + `G6T2 v2`) Texture Layout & Direct Staging.
//!
//! Hard architectural invariants (ZERO `tex_layout` / `addrlib` imports in this module):
//! 1. Uses the single shared pure specification `crate::pc_v2_layout` (`tools/rpf9_cooker/src/pc_v2_layout.rs`)
//!    with ZERO duplicate layout math and ZERO live GPU feedback into disk layouts.
//! 2. Direct single-`memcpy` subresource/texture staging into D3D12 `UPLOAD` buffers:
//!    - ZERO runtime Xbox detiling,
//!    - ZERO narrow-mip (`< 256 B/row`) row-by-row repacking (`row_repack_calls == 0`),
//!    - Fail-closed on ANY live D3D12 footprint or tile-shape mismatch (`LayoutReject`).
//! 3. Default PC Native v2 path via `LAYOUT_PC_V2_LINEAR` (`0x202`) and `LAYOUT_PC_V2_SPARSE` (`0x203`);
//!    legacy `0x50` and `tex_layout.rs` runtime repacking have been completely removed.

use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use std::sync::{Arc, OnceLock};

use crate::pc_v2_layout::{
    self, LayoutReject, PcLinearFootprints, PcTexDesc, PcTexDim, PcV2FourKbCoarsestLayout,
    PcV2SparseDiskLayout,
};
use crate::tex_cooked::CookedTexSpec;

/// Pure Microsoft `DXGI_FORMAT` element byte size & block edge length table
/// (for buffer views, `TextureMapper`, RPF9 footprints, and offline-free fallback estimates;
/// ZERO AMD/Xbox layout math).
#[inline]
pub const fn dxgi_format_bytes_block(dxgi: u32) -> Option<(u32, u32)> {
    match dxgi {
        1..=4 => Some((16, 1)),
        5..=8 => Some((12, 1)),
        9..=18 => Some((8, 1)),
        19..=22 => Some((4, 1)),
        23..=47 => Some((4, 1)),
        48..=59 => Some((2, 1)),
        60..=65 => Some((1, 1)),
        67 => Some((4, 1)),
        70..=72 | 79..=81 => Some((8, 4)),
        73..=78 | 82..=84 | 94..=99 => Some((16, 4)),
        85..=86 | 115 => Some((2, 1)),
        87..=93 | 116..=117 => Some((4, 1)),
        118..=120 => Some((2, 1)),
        _ => None,
    }
}

/// Explicit layout tag for PC Native v2 4 KiB non-sparse & `bit59=1` shifted `.ttpf` textures
/// (256B row pitch + 512B subresource placement directly matching `GetCopyableFootprints`).
pub const LAYOUT_PC_V2_LINEAR: u32 = 0x202;

/// Explicit layout tag for PC Native v2 64 KiB sparse (single & array) `.ttpf` textures
/// (canonical tail-first 64 KiB slots with 256B row-pitched subresources; 0 row-by-row repacking).
pub const LAYOUT_PC_V2_SPARSE: u32 = 0x203;

#[allow(dead_code)]
#[inline]
pub fn is_pc_v2_layout(layout: u32) -> bool {
    matches!(layout, LAYOUT_PC_V2_LINEAR | LAYOUT_PC_V2_SPARSE)
}

#[inline]
pub fn pc_tex_dim_from_d3d_u32(dim: u32) -> Option<PcTexDim> {
    match dim {
        2 => Some(PcTexDim::Tex1d),
        3 => Some(PcTexDim::Tex2d),
        4 => Some(PcTexDim::Tex3d),
        _ => None,
    }
}

#[inline]
pub fn pc_tex_desc_from_cooked(spec: &CookedTexSpec) -> Option<PcTexDesc> {
    let dimension = pc_tex_dim_from_d3d_u32(spec.dimension)?;
    Some(PcTexDesc {
        dimension,
        width: spec.width.max(1),
        height: if dimension == PcTexDim::Tex1d {
            1
        } else {
            spec.height.max(1)
        },
        depth_or_array: spec.depth_or_array.max(1) as u32,
        mips: spec.mips.max(1) as u32,
        format: spec.format,
        samples: 1,
    })
}

/// Decodes a raw 14-byte RAGE `sga::ImageDesc` (`img_desc`) into a pure `PcTexDesc`,
/// returning `(desc, swizzle_code, flags_0c)` with ZERO `tex_layout` calls.
///
/// # Safety
/// Caller must guarantee `img_desc` points to at least 14 readable bytes.
pub unsafe fn pc_tex_desc_from_img_desc(img_desc: *const u8) -> Option<(PcTexDesc, u8, u8)> {
    if img_desc.is_null() {
        return None;
    }
    let raw_w = (unsafe { std::ptr::read_unaligned(img_desc as *const u16) } as u32).max(1);
    let raw_h = unsafe { std::ptr::read_unaligned(img_desc.add(2) as *const u16) } as u32;
    let raw_d = unsafe { std::ptr::read_unaligned(img_desc.add(4) as *const u16) }.max(1) as u32;
    let dim_code = unsafe { *img_desc.add(6) };
    let (dimension, height) = match dim_code {
        0 => (PcTexDim::Tex1d, 1u32),
        3 => (PcTexDim::Tex3d, raw_h.max(1)),
        _ => (PcTexDim::Tex2d, raw_h.max(1)),
    };
    let format = unsafe { *img_desc.add(7) } as u32;
    let swizzle_code = unsafe { *img_desc.add(8) };
    let mips = (unsafe { *img_desc.add(0x0a) } as u32).max(1);
    let flags_0c = unsafe { *img_desc.add(0x0c) };
    Some((
        PcTexDesc {
            dimension,
            width: raw_w,
            height,
            depth_or_array: raw_d,
            mips,
            format,
            samples: 1,
        },
        swizzle_code,
        flags_0c,
    ))
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct PcV2ShapeKey {
    dim: PcTexDim,
    width: u32,
    height: u32,
    depth_or_array: u32,
    mips: u32,
    format: u32,
}

impl PcV2ShapeKey {
    #[inline]
    fn from_desc(d: &PcTexDesc) -> Self {
        Self {
            dim: d.dimension,
            width: d.width,
            height: d.height,
            depth_or_array: d.depth_or_array,
            mips: d.mips,
            format: d.format,
        }
    }
}

/// Cached pure PC v2 linear footprints (`compute_pc_copyable_footprints`, ZERO GPU / ZERO `tex_layout`).
pub fn cached_pc_v2_linear(desc: &PcTexDesc) -> Result<Arc<PcLinearFootprints>, LayoutReject> {
    static CACHE: OnceLock<RwLock<FxHashMap<PcV2ShapeKey, Arc<PcLinearFootprints>>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(FxHashMap::default()));
    let key = PcV2ShapeKey::from_desc(desc);
    if let Some(hit) = cache.read().get(&key) {
        return Ok(Arc::clone(hit));
    }
    let fp = pc_v2_layout::compute_pc_copyable_footprints(
        desc.dimension,
        desc.width,
        desc.height,
        desc.depth_or_array,
        desc.mips,
        desc.format,
    )?;
    let arc = Arc::new(fp);
    cache.write().insert(key, Arc::clone(&arc));
    Ok(arc)
}

/// Cached pure PC v2 4 KiB coarsest-first layout for all single-slice `.ttpf` 4 KiB textures
/// (Cat C + Cat D — ZERO GPU / ZERO `tex_layout` / ZERO `(m0, m1)` dependency).
pub fn cached_pc_v2_4kb_coarsest(
    desc: &PcTexDesc,
) -> Result<Arc<PcV2FourKbCoarsestLayout>, LayoutReject> {
    static CACHE: OnceLock<RwLock<FxHashMap<PcV2ShapeKey, Arc<PcV2FourKbCoarsestLayout>>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(FxHashMap::default()));
    let key = PcV2ShapeKey::from_desc(desc);
    if let Some(hit) = cache.read().get(&key) {
        return Ok(Arc::clone(hit));
    }
    let layout = pc_v2_layout::compute_pc_v2_4kb_coarsest_layout(desc)?;
    let arc = Arc::new(layout);
    cache.write().insert(key, Arc::clone(&arc));
    Ok(arc)
}

/// Cached pure PC v2 canonical 64 KiB sparse layout (`compute_pc_v2_sparse_canonical_layout`,
/// ZERO GPU / ZERO `tex_layout`).
pub fn cached_pc_v2_sparse(desc: &PcTexDesc) -> Result<Arc<PcV2SparseDiskLayout>, LayoutReject> {
    static CACHE: OnceLock<RwLock<FxHashMap<PcV2ShapeKey, Arc<PcV2SparseDiskLayout>>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(FxHashMap::default()));
    let key = PcV2ShapeKey::from_desc(desc);
    if let Some(hit) = cache.read().get(&key) {
        return Ok(Arc::clone(hit));
    }
    let disk = pc_v2_layout::compute_pc_v2_sparse_canonical_layout(desc)?;
    let arc = Arc::new(disk);
    cache.write().insert(key, Arc::clone(&arc));
    Ok(arc)
}

/// Pure PC v2 32-byte `SparseTilingInfo` builder (matches RAGE `0x003441f0`, ZERO `tex_layout`,
/// ZERO GPU calls, ZERO silent clamping).
pub fn build_sparse_tiling_info_pc_v2(desc: &PcTexDesc) -> Result<[u8; 32], LayoutReject> {
    let disk = cached_pc_v2_sparse(desc)?;
    pc_v2_layout::encode_pc_v2_sparse_tiling_info_32b(&disk)
}

/// Raw-pointer PC v2 `SparseTilingInfo` entry (`img_desc` -> 32B `out_info`, ZERO `tex_layout`).
///
/// # Safety
/// Caller must ensure `img_desc` points to >= 14 readable bytes and `out_info` points to >= 32 writable bytes.
pub unsafe fn query_sparse_tiling_pc_v2_raw(
    img_desc: *const u8,
    out_info: *mut u8,
) -> Result<(), LayoutReject> {
    if img_desc.is_null() || out_info.is_null() {
        return Err(LayoutReject::InvalidExtent {
            width: 0,
            height: 0,
            depth_or_array: 0,
            mips: 0,
        });
    }
    let Some((desc, _swz, flags_0c)) = (unsafe { pc_tex_desc_from_img_desc(img_desc) }) else {
        return Err(LayoutReject::InvalidExtent {
            width: 0,
            height: 0,
            depth_or_array: 0,
            mips: 0,
        });
    };
    if (flags_0c & 0x10) == 0 {
        return Err(LayoutReject::InvalidDiskEntryCount {
            entry_count: 0,
            available: 0,
        });
    }
    let info32 = build_sparse_tiling_info_pc_v2(&desc)?;
    unsafe {
        std::ptr::copy_nonoverlapping(info32.as_ptr(), out_info, 32);
    }
    Ok(())
}

/// Pure PC v2 `.ttpf` streaming byte size & alignment (replaces legacy `0x051fbd80` `.ttpf` branch).
pub fn stream_alloc_info_pc_v2(
    desc: &PcTexDesc,
    is_sparse_64kb: bool,
) -> Result<(u32, u32), LayoutReject> {
    if is_sparse_64kb {
        let disk = cached_pc_v2_sparse(desc)?;
        let sz = u32::try_from(disk.total_bytes).map_err(|_| LayoutReject::TotalTilesOverflow {
            total_tiles: disk.pc_total_pages_64k,
        })?;
        Ok((sz, 65536))
    } else {
        let slices = if desc.dimension == PcTexDim::Tex3d {
            1
        } else {
            desc.depth_or_array
        };
        let span = if slices > 1 {
            // Cat B (`bit59=1` multi-LOD cubemaps): each LOD is self-contained with disk length
            // `pc_v2_bit59_lut_ceil(align_4k(linear.total_bytes))` in `PC_V2_GLOBAL_LUT32[1..29]`.
            let linear = cached_pc_v2_linear(desc)?;
            let req = pc_v2_layout::align_pc_v2_4kb_span(linear.total_bytes);
            pc_v2_layout::pc_v2_bit59_lut_ceil(req)?.1
        } else {
            // Cat C + Cat D single-slice 4 KiB `.ttpf` textures: unified coarsest-first layout.
            cached_pc_v2_4kb_coarsest(desc)?.total_bytes
        };
        let align = if span >= 0x18001 { 65536u32 } else { 4096u32 };
        let sz = u32::try_from(span).map_err(|_| LayoutReject::PayloadSizeMismatch {
            expected: u32::MAX as usize,
            actual: span,
        })?;
        Ok((sz, align))
    }
}

/// Pure standard finest-to-coarsest `GetCopyableFootprints` sizing for non-`.ttpf` CPU-filled SRVs
/// (`TextureMapper` `0x0274c561` DDS/JPG/PNG).
pub fn stream_alloc_info_pc_linear_standard(desc: &PcTexDesc) -> Result<(u32, u32), LayoutReject> {
    let linear = cached_pc_v2_linear(desc)?;
    let span = pc_v2_layout::align_pc_v2_4kb_span(linear.total_bytes);
    let align = if span >= 0x18001 { 65536u32 } else { 4096u32 };
    let sz = u32::try_from(span).map_err(|_| LayoutReject::PayloadSizeMismatch {
        expected: u32::MAX as usize,
        actual: span,
    })?;
    Ok((sz, align))
}

/// Computes the slice-0 resident byte span covering `first_mip..mips` inside a tail-first PC v2
/// sparse slice buffer (`tail` at offset 0, coarsest standard mip next, mip 0 last).
pub fn pc_v2_sparse_resident_slice0_bytes(disk: &PcV2SparseDiskLayout, first_mip: u32) -> usize {
    if disk.mips == 0 || first_mip == 0 {
        return disk.slice_bytes;
    }
    let fm = first_mip.min(disk.mips.saturating_sub(1));
    if fm >= disk.canon_num_std {
        disk.tail_bytes
    } else {
        let off = disk.mip_off_in_slice[fm as usize];
        let pages = disk.pc_std_mip_pages_64k[fm as usize] as usize;
        off.saturating_add(pages * pc_v2_layout::PC_SPARSE_TILE_BYTES)
    }
}

/// Gathers `level-entry-major` PC v2 sparse array disk bytes into `slice-major` order using ONLY
/// pure `PcV2SparseDiskLayout::disk_entries` (inverse of `scatter_sparse_slice_major_to_disk`,
/// ZERO `tex_layout`, ZERO row repacking).
#[allow(dead_code)]
pub fn gather_pc_v2_sparse_disk_to_slice_major(
    disk: &PcV2SparseDiskLayout,
    disk_bytes: &[u8],
) -> Result<Vec<u8>, LayoutReject> {
    if disk_bytes.len() != disk.total_bytes {
        return Err(LayoutReject::PayloadSizeMismatch {
            expected: disk.total_bytes,
            actual: disk_bytes.len(),
        });
    }
    if disk.slices <= 1 {
        return Ok(disk_bytes.to_vec());
    }
    let mut slice_major = vec![0u8; disk.total_bytes];
    for ent in &disk.disk_entries {
        for s in 0..disk.slices as usize {
            let src_off = ent.disk_rel_off + s * ent.part_bytes_per_slice;
            let dst_off = s * disk.slice_bytes + ent.off_in_slice;
            slice_major[dst_off..dst_off + ent.part_bytes_per_slice]
                .copy_from_slice(&disk_bytes[src_off..src_off + ent.part_bytes_per_slice]);
        }
    }
    Ok(slice_major)
}

/// Pure POD description of one placed D3D12 staging destination subresource (allows CPU-only unit
/// testing without creating any `ID3D12Device`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlacedStagingTarget {
    pub sub: u32,
    pub dst_offset: u64,
    pub row_pitch: u32,
    pub num_rows: u32,
    pub row_size_bytes: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PcV2StageStats {
    pub subs_staged: usize,
    pub memcpy_calls: usize,
    pub bytes_copied: usize,
    /// Invariant: ALWAYS `0` on PC Native v2 paths (ZERO narrow-mip row-by-row repacking!).
    pub row_repack_calls: usize,
}

/// Direct single-`memcpy` staging for PC Native v2 4 KiB linear & `bit59=1` textures.
///
/// - `mip_shift == 0`: validates ALL placed footprints against `pc_v2_layout` (fail-closed!) and
///   performs ONE contiguous `copy_nonoverlapping` of `linear.total_bytes` into `staging_cpu`.
/// - `mip_shift > 0`: validates every destination subresource's `(row_pitch, num_rows, row_size_bytes)`
///   against `linear` (fail-closed!) and performs ONE contiguous `copy_nonoverlapping` per subresource.
/// - ZERO `tex_layout`, ZERO Xbox detiling, ZERO narrow-mip row-by-row repacking.
///
/// # Safety
/// Caller must ensure `src_base` is readable for `src_avail` bytes and `staging_cpu` is writable
/// for `dst_total_bytes` bytes (non-overlapping).
pub unsafe fn stage_pc_v2_linear_direct(
    linear: &PcLinearFootprints,
    src_base: *const u8,
    src_avail: usize,
    targets: &[PlacedStagingTarget],
    dst_total_bytes: u64,
    mip_shift: u32,
    sh_mips: u32,
    staging_cpu: *mut u8,
) -> Result<PcV2StageStats, LayoutReject> {
    if src_base.is_null() || staging_cpu.is_null() {
        return Err(LayoutReject::PayloadSizeMismatch {
            expected: linear.total_bytes as usize,
            actual: 0,
        });
    }
    if mip_shift == 0 {
        let live_offs: Vec<u64> = targets.iter().map(|t| t.dst_offset).collect();
        let live_rp: Vec<u32> = targets.iter().map(|t| t.row_pitch).collect();
        let live_nr: Vec<u32> = targets.iter().map(|t| t.num_rows).collect();
        let live_rsz: Vec<u64> = targets.iter().map(|t| t.row_size_bytes).collect();
        pc_v2_layout::validate_live_copyable_footprints(
            linear,
            &live_offs,
            &live_rp,
            &live_nr,
            &live_rsz,
            dst_total_bytes,
        )?;
        let need = linear.total_bytes as usize;
        if src_avail < need {
            return Err(LayoutReject::PayloadSizeMismatch {
                expected: need,
                actual: src_avail,
            });
        }
        unsafe {
            std::ptr::copy_nonoverlapping(src_base, staging_cpu, need);
        }
        return Ok(PcV2StageStats {
            subs_staged: targets.len(),
            memcpy_calls: 1,
            bytes_copied: need,
            row_repack_calls: 0,
        });
    }

    let expected_subs = (linear.slices * sh_mips) as usize;
    if targets.len() != expected_subs {
        return Err(LayoutReject::LiveFootprintMismatch {
            detail: format!(
                "shifted target count {} != expected {}",
                targets.len(),
                expected_subs
            ),
        });
    }
    let mut stats = PcV2StageStats::default();
    for s in 0..linear.slices {
        for local_mip in 0..sh_mips {
            let orig_mip = mip_shift + local_mip;
            if orig_mip >= linear.mips {
                return Err(LayoutReject::InvalidExtent {
                    width: linear.base_width,
                    height: linear.base_height,
                    depth_or_array: linear.slices,
                    mips: orig_mip + 1,
                });
            }
            let dst_idx = (s * sh_mips + local_mip) as usize;
            let src_idx = (s * linear.mips + orig_mip) as usize;
            let tgt = &targets[dst_idx];
            let sfp = &linear.subs[src_idx];
            if tgt.row_pitch != sfp.row_pitch
                || tgt.num_rows != sfp.num_rows
                || tgt.row_size_bytes != sfp.row_size_bytes
            {
                return Err(LayoutReject::LiveFootprintMismatch {
                    detail: format!(
                        "shifted sub[{dst_idx}] (s={s} m={orig_mip}) mismatch: spec=(rp={},nr={},rsz={}) vs live=(rp={},nr={},rsz={})",
                        sfp.row_pitch,
                        sfp.num_rows,
                        sfp.row_size_bytes,
                        tgt.row_pitch,
                        tgt.num_rows,
                        tgt.row_size_bytes
                    ),
                });
            }
            let copy_len = sfp.sub_exact_bytes as usize;
            let src_off = sfp.offset as usize;
            let dst_off = tgt.dst_offset as usize;
            if src_off.saturating_add(copy_len) > src_avail {
                return Err(LayoutReject::PayloadSizeMismatch {
                    expected: src_off.saturating_add(copy_len),
                    actual: src_avail,
                });
            }
            if dst_off.saturating_add(copy_len) > dst_total_bytes as usize {
                return Err(LayoutReject::LiveFootprintMismatch {
                    detail: format!(
                        "shifted dst range [{dst_off}..+{copy_len}) exceeds dst_total_bytes={dst_total_bytes}"
                    ),
                });
            }
            unsafe {
                std::ptr::copy_nonoverlapping(
                    src_base.add(src_off),
                    staging_cpu.add(dst_off),
                    copy_len,
                );
            }
            stats.subs_staged += 1;
            stats.memcpy_calls += 1;
            stats.bytes_copied += copy_len;
        }
    }
    Ok(stats)
}

/// Direct single-`memcpy`-per-mip staging for PC Native v2 single-slice 4 KiB coarsest-first `.ttpf`
/// textures (Cat C single-level AND Cat D multi-level streaming).
///
/// Validates EVERY destination subresource's `(row_pitch, num_rows, row_size_bytes)` against
/// `layout.linear.subs[orig_mip]` (fail-closed!) and copies each mip `mip_shift..mips` with ONE
/// contiguous `copy_nonoverlapping` (`row_repack_calls == 0`, ZERO `tex_layout`).
///
/// # Safety
/// Caller must ensure `src_base` is readable for `src_avail` bytes and `staging_cpu` is writable
/// for `dst_total_bytes` bytes (non-overlapping).
pub unsafe fn stage_pc_v2_4kb_coarsest_direct(
    layout: &PcV2FourKbCoarsestLayout,
    src_base: *const u8,
    src_avail: usize,
    targets: &[PlacedStagingTarget],
    dst_total_bytes: u64,
    mip_shift: u32,
    sh_mips: u32,
    staging_cpu: *mut u8,
) -> Result<PcV2StageStats, LayoutReject> {
    if src_base.is_null() || staging_cpu.is_null() {
        return Err(LayoutReject::PayloadSizeMismatch {
            expected: layout.resident_bytes(mip_shift),
            actual: 0,
        });
    }
    if targets.len() != sh_mips as usize {
        return Err(LayoutReject::LiveFootprintMismatch {
            detail: format!(
                "4kb coarsest target count {} != expected {}",
                targets.len(),
                sh_mips
            ),
        });
    }
    let mut stats = PcV2StageStats::default();
    for local_mip in 0..sh_mips {
        let orig_mip = mip_shift + local_mip;
        if orig_mip >= layout.mips {
            return Err(LayoutReject::InvalidExtent {
                width: layout.width,
                height: layout.height,
                depth_or_array: layout.depth_or_array,
                mips: orig_mip + 1,
            });
        }
        let tgt = &targets[local_mip as usize];
        let sfp = &layout.linear.subs[orig_mip as usize];
        if tgt.row_pitch != sfp.row_pitch
            || tgt.num_rows != sfp.num_rows
            || tgt.row_size_bytes != sfp.row_size_bytes
        {
            return Err(LayoutReject::LiveFootprintMismatch {
                detail: format!(
                    "4kb coarsest sub[{local_mip}] (m={orig_mip}) mismatch: spec=(rp={},nr={},rsz={}) vs live=(rp={},nr={},rsz={})",
                    sfp.row_pitch,
                    sfp.num_rows,
                    sfp.row_size_bytes,
                    tgt.row_pitch,
                    tgt.num_rows,
                    tgt.row_size_bytes
                ),
            });
        }
        let copy_len = sfp.sub_exact_bytes as usize;
        let src_off = layout.mip_off[orig_mip as usize];
        let dst_off = tgt.dst_offset as usize;
        if src_off.saturating_add(copy_len) > src_avail {
            return Err(LayoutReject::PayloadSizeMismatch {
                expected: src_off.saturating_add(copy_len),
                actual: src_avail,
            });
        }
        if dst_off.saturating_add(copy_len) > dst_total_bytes as usize {
            return Err(LayoutReject::LiveFootprintMismatch {
                detail: format!(
                    "4kb coarsest dst range [{dst_off}..+{copy_len}) exceeds dst_total_bytes={dst_total_bytes}"
                ),
            });
        }
        unsafe {
            std::ptr::copy_nonoverlapping(
                src_base.add(src_off),
                staging_cpu.add(dst_off),
                copy_len,
            );
        }
        stats.subs_staged += 1;
        stats.memcpy_calls += 1;
        stats.bytes_copied += copy_len;
    }
    Ok(stats)
}

/// One subresource request inside a PC Native v2 64 KiB sparse slice-major CPU buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SparsePcV2CopyItem {
    pub slice: u32,
    pub mip: u32,
    pub target: PlacedStagingTarget,
    /// Available committed bytes starting at `src_base + slice * slice_bytes + mip_off_in_slice[mip]`.
    pub mip_avail: usize,
}

/// Direct single-`memcpy` per-subresource staging for PC Native v2 64 KiB sparse textures
/// (both `CreateReservedResource` sparse uploads and Placed/Committed 64 KiB array uploads).
///
/// Validates EVERY target's `(row_pitch, num_rows, row_size_bytes)` against pure `pc_v2_layout`
/// (fail-closed on mismatch!) and executes ONE contiguous `copy_nonoverlapping` per subresource.
/// ZERO `tex_layout`, ZERO Xbox detiling, ZERO narrow-mip row-by-row repacking.
///
/// # Safety
/// Caller must guarantee each item's `src_base + src_off .. +mip_avail` is readable and
/// `staging_cpu + target.dst_offset .. +sub_exact_bytes` is writable (non-overlapping).
pub unsafe fn stage_pc_v2_sparse_slice_major_direct(
    disk: &PcV2SparseDiskLayout,
    src_base: *const u8,
    items: &[SparsePcV2CopyItem],
    staging_cpu: *mut u8,
) -> Result<PcV2StageStats, LayoutReject> {
    if items.is_empty() {
        return Ok(PcV2StageStats::default());
    }
    if src_base.is_null() || staging_cpu.is_null() {
        return Err(LayoutReject::PayloadSizeMismatch {
            expected: disk.total_bytes,
            actual: 0,
        });
    }
    let mut stats = PcV2StageStats::default();
    for item in items {
        if item.slice >= disk.slices || item.mip >= disk.mips {
            return Err(LayoutReject::InvalidExtent {
                width: disk.width,
                height: disk.height,
                depth_or_array: disk.slices,
                mips: disk.mips,
            });
        }
        let sfp = disk.linear.slice0_sub(item.mip);
        if item.target.row_pitch != sfp.row_pitch
            || item.target.num_rows != sfp.num_rows
            || item.target.row_size_bytes != sfp.row_size_bytes
        {
            return Err(LayoutReject::LiveFootprintMismatch {
                detail: format!(
                    "sparse sub (s={} m={}) mismatch: spec=(rp={},nr={},rsz={}) vs live=(rp={},nr={},rsz={})",
                    item.slice,
                    item.mip,
                    sfp.row_pitch,
                    sfp.num_rows,
                    sfp.row_size_bytes,
                    item.target.row_pitch,
                    item.target.num_rows,
                    item.target.row_size_bytes
                ),
            });
        }
        let copy_len = sfp.sub_exact_bytes as usize;
        if item.mip_avail < copy_len {
            return Err(LayoutReject::PayloadSizeMismatch {
                expected: copy_len,
                actual: item.mip_avail,
            });
        }
        let src_off = (item.slice as usize) * disk.slice_bytes
            + disk.mip_off_in_slice[item.mip as usize];
        let dst_off = item.target.dst_offset as usize;
        unsafe {
            std::ptr::copy_nonoverlapping(
                src_base.add(src_off),
                staging_cpu.add(dst_off),
                copy_len,
            );
        }
        stats.subs_staged += 1;
        stats.memcpy_calls += 1;
        stats.bytes_copied += copy_len;
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pc_v2_layout::{
        LiveGpuTiling, LiveVsCanonRelation, PC_V2_GLOBAL_LUT32, align_pc_v2_4kb_span,
        compute_pc_copyable_footprints, compute_pc_v2_4kb_coarsest_layout,
        compute_pc_v2_4kb_pool1_meta, compute_pc_v2_4kb_streaming_levels,
        compute_pc_v2_bit59_levels, compute_pc_v2_sparse_disk_layout, decode_etpf_desc_pure,
        open_and_validate_pc_v2_ttpf_handle, pc_v2_bit59_lut_ceil,
        plan_pc_v2_4kb_streaming_levels, read_v2_range_from_handle,
        scatter_sparse_slice_major_to_disk, sparse_level_chunk_spans, validate_live_gpu_compat,
        write_pc_v2_ttpf_archive_with_level,
    };
    use std::fs::File;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_path(tag: &str) -> PathBuf {
        let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "gta6_native_r53_{}_{}_{}.ttpf",
            std::process::id(),
            id,
            tag
        ))
    }

    fn make_etpf_lo(
        dim: PcTexDim,
        w: u32,
        h: u32,
        d_or_arr: u32,
        m0: u32,
        m1: u32,
        fmt: u32,
        is_64kb: bool,
        bit59: bool,
    ) -> u64 {
        let dim_bits: u64 = match dim {
            PcTexDim::Tex1d => 0,
            PcTexDim::Tex2d => 1,
            PcTexDim::Tex3d => 3,
        };
        let mut lo = ((w - 1) as u64 & 0x3FFF)
            | ((((h - 1) as u64) & 0x3FFF) << 14)
            | (((m0 as u64) & 0xF) << 28)
            | (((m1 as u64) & 0x7) << 32)
            | (((fmt as u64) & 0x7F) << 35)
            | ((((d_or_arr - 1) as u64) & 0x7FF) << 42)
            | ((dim_bits & 0x3) << 53);
        if !is_64kb {
            lo |= 1u64 << 56;
        }
        if bit59 {
            lo |= 1u64 << 59;
        }
        lo
    }

    fn synth_row(tex_idx: usize, level_idx: usize, slice: u32, mip: u32, z: u32, y: u32, len: usize) -> Vec<u8> {
        let mut row = vec![0u8; len];
        for (x, b) in row.iter_mut().enumerate() {
            let h = (tex_idx as u32).wrapping_mul(131)
                ^ (level_idx as u32).wrapping_mul(97)
                ^ slice.wrapping_mul(73)
                ^ mip.wrapping_mul(41)
                ^ z.wrapping_mul(29)
                ^ y.wrapping_mul(19)
                ^ (x as u32).wrapping_mul(7)
                ^ 0x5A;
            let v = (h ^ (h >> 8)) as u8;
            *b = if v == 0 { 0xA5 } else { v };
        }
        row
    }

    fn build_targets_from_linear(linear: &PcLinearFootprints) -> Vec<PlacedStagingTarget> {
        linear
            .subs
            .iter()
            .enumerate()
            .map(|(i, s)| PlacedStagingTarget {
                sub: i as u32,
                dst_offset: s.offset,
                row_pitch: s.row_pitch,
                num_rows: s.num_rows,
                row_size_bytes: s.row_size_bytes,
            })
            .collect()
    }

    #[test]
    fn r53_native_sparse_tiling_32b_and_stream_alloc_pure_pc_v2() {
        // 1. Single-slice 2048x2048 m=10 BC1: canon_std=4 (4x8, 2x4, 1x2, 1x1), tail=1 page -> slice=43 tiles
        let d_2k = PcTexDesc {
            dimension: PcTexDim::Tex2d,
            width: 2048,
            height: 2048,
            depth_or_array: 1,
            mips: 10,
            format: 71,
            samples: 1,
        };
        let info = build_sparse_tiling_info_pc_v2(&d_2k).unwrap();
        assert_eq!(info[0x18], 10); // total mips
        assert_eq!(info[0x19], 4); // canon_num_std
        let tot_tiles = u16::from_le_bytes(info[0x1a..0x1c].try_into().unwrap());
        let slice_tiles = u16::from_le_bytes(info[0x1c..0x1e].try_into().unwrap());
        let slices = u16::from_le_bytes(info[0x1e..0x20].try_into().unwrap());
        assert_eq!((tot_tiles, slice_tiles, slices), (44, 44, 1));
        // Tail slot at index 4: start=0, packed_pages=1, h=1
        let tail_slot = u32::from_le_bytes(info[16..20].try_into().unwrap());
        assert_eq!(tail_slot, (1 << 24) | (1 << 16) | 0);
        // Standard slots 3,2,1,0 start at tiles 1, 2, 4, 12
        let slot3 = u32::from_le_bytes(info[12..16].try_into().unwrap());
        let slot2 = u32::from_le_bytes(info[8..12].try_into().unwrap());
        let slot1 = u32::from_le_bytes(info[4..8].try_into().unwrap());
        let slot0 = u32::from_le_bytes(info[0..4].try_into().unwrap());
        assert_eq!(slot3 & 0xFFFF, 1);
        assert_eq!(slot2 & 0xFFFF, 2);
        assert_eq!(slot1 & 0xFFFF, 4);
        assert_eq!(slot0 & 0xFFFF, 12);
        assert_eq!(stream_alloc_info_pc_v2(&d_2k, true).unwrap(), (44 * 65536, 65536));

        // 2. Multi-slice array 512x512x3 m=8 BC1: canon_std=2, slice=4 tiles, total=12 tiles
        let d_arr = PcTexDesc {
            dimension: PcTexDim::Tex2d,
            width: 512,
            height: 512,
            depth_or_array: 3,
            mips: 8,
            format: 71,
            samples: 1,
        };
        let info_arr = build_sparse_tiling_info_pc_v2(&d_arr).unwrap();
        assert_eq!(info_arr[0x18], 8);
        assert_eq!(info_arr[0x19], 2);
        assert_eq!(u16::from_le_bytes(info_arr[0x1a..0x1c].try_into().unwrap()), 12);
        assert_eq!(u16::from_le_bytes(info_arr[0x1c..0x1e].try_into().unwrap()), 4);
        assert_eq!(u16::from_le_bytes(info_arr[0x1e..0x20].try_into().unwrap()), 3);

        // 3. 4 KiB narrow-mip (coarsest-first), Cat D (512x512 BC7), bit59=1 cubemap, & 3D volume stream_alloc_info_pc_v2
        let d_4k_bc1 = PcTexDesc {
            dimension: PcTexDim::Tex2d,
            width: 64,
            height: 64,
            depth_or_array: 1,
            mips: 7,
            format: 71,
            samples: 1,
        };
        // 64x64 m=7 BC1 coarsest-first: tail(mips 3..6)=4K + mip2(4K) + mip1(4K) + mip0(4K) = 16,384 B
        assert_eq!(stream_alloc_info_pc_v2(&d_4k_bc1, false).unwrap(), (16384, 4096));
        // Standard non-.ttpf linear layout still returns 12,288 B
        assert_eq!(stream_alloc_info_pc_linear_standard(&d_4k_bc1).unwrap(), (12288, 4096));

        let d_cat_d = PcTexDesc {
            dimension: PcTexDim::Tex2d,
            width: 512,
            height: 512,
            depth_or_array: 1,
            mips: 8,
            format: 98,
            samples: 1,
        };
        // 512x512 m=8 BC7 Cat D: 8K + 16K + 64K + 256K = 352,256 B
        assert_eq!(stream_alloc_info_pc_v2(&d_cat_d, false).unwrap(), (352_256, 65536));

        let d_b59_lv1 = PcTexDesc {
            dimension: PcTexDim::Tex2d,
            width: 64,
            height: 64,
            depth_or_array: 6,
            mips: 7,
            format: 98,
            samples: 1,
        };
        // bit59=1 cubemap 64x64x6 m=7 BC7: min_span=57,344 -> pc_v2_bit59_lut_ceil = 65,536 (lut[11])
        assert_eq!(stream_alloc_info_pc_v2(&d_b59_lv1, false).unwrap(), (65536, 4096));

        let d_3d = PcTexDesc {
            dimension: PcTexDim::Tex3d,
            width: 32,
            height: 64,
            depth_or_array: 32,
            mips: 1,
            format: 10,
            samples: 1,
        };
        let lay_3d = cached_pc_v2_4kb_coarsest(&d_3d).unwrap();
        assert_eq!(
            stream_alloc_info_pc_v2(&d_3d, false).unwrap(),
            (lay_3d.total_bytes as u32, 65536)
        );

        // 4. Fail-closed boundary rejections (ZERO silent clamping!)
        let d_too_many_slots = PcTexDesc {
            dimension: PcTexDim::Tex2d,
            width: 16384,
            height: 16384,
            depth_or_array: 1,
            mips: 12,
            format: 98,
            samples: 1,
        };
        assert!(matches!(
            build_sparse_tiling_info_pc_v2(&d_too_many_slots),
            Err(LayoutReject::TooManySlots { slots_needed: 8, max_slots: 6 })
        ));
        let d_mip_ovf = PcTexDesc {
            dimension: PcTexDim::Tex2d,
            width: 16384,
            height: 16384,
            depth_or_array: 1,
            mips: 1,
            format: 98,
            samples: 1,
        };
        assert!(matches!(
            build_sparse_tiling_info_pc_v2(&d_mip_ovf),
            Err(LayoutReject::MipPagesOverflow { mip: 0, mip_pages: 4096 })
        ));
        let d_slice_ovf = PcTexDesc {
            dimension: PcTexDim::Tex2d,
            width: 16384,
            height: 15360,
            depth_or_array: 1,
            mips: 2,
            format: 98,
            samples: 1,
        };
        assert!(matches!(
            build_sparse_tiling_info_pc_v2(&d_slice_ovf),
            Err(LayoutReject::SliceTilesOverflow { slice_tiles: 4800 })
        ));
    }

    #[test]
    fn r53_native_seven_texture_direct_single_memcpy_staging_zero_repack() {
        // Synthesize a full 7-texture PC Native v2 .ttpf covering all 7 texture categories,
        // open via shared pc_v2_layout, read every level, and stage directly with ZERO row repacking!
        struct Spec {
            dim: PcTexDim,
            w: u32,
            h: u32,
            d: u32,
            m0: u32,
            m1: u32,
            fmt: u32,
            is_64kb: bool,
            bit59: bool,
            is_cat_d: bool,
        }
        let specs = [
            // 0: 4KB Cat C BC1 narrow mips (<256B/row)
            Spec { dim: PcTexDim::Tex2d, w: 64, h: 64, d: 1, m0: 7, m1: 0, fmt: 71, is_64kb: false, bit59: false, is_cat_d: false },
            // 1: 4KB Cat C uncompressed RGBA8 spanning >=256B wide & <256B narrow mips
            Spec { dim: PcTexDim::Tex2d, w: 128, h: 32, d: 1, m0: 6, m1: 0, fmt: 28, is_64kb: false, bit59: false, is_cat_d: false },
            // 2: 64KB single sparse BC1 with std + tail
            Spec { dim: PcTexDim::Tex2d, w: 1024, h: 1024, d: 1, m0: 6, m1: 3, fmt: 71, is_64kb: true, bit59: false, is_cat_d: false },
            // 3: 64KB non-square sparse BC7
            Spec { dim: PcTexDim::Tex2d, w: 512, h: 256, d: 1, m0: 6, m1: 2, fmt: 98, is_64kb: true, bit59: false, is_cat_d: false },
            // 4: 64KB 3-slice array BC1 (m1=1 merges std1+tail)
            Spec { dim: PcTexDim::Tex2d, w: 512, h: 512, d: 3, m0: 7, m1: 1, fmt: 71, is_64kb: true, bit59: false, is_cat_d: false },
            // 5: 4KB Cat B bit59=1 3-level cubemap BC7
            Spec { dim: PcTexDim::Tex2d, w: 64, h: 64, d: 6, m0: 5, m1: 2, fmt: 98, is_64kb: false, bit59: true, is_cat_d: false },
            // 6: 4KB Cat C 3D volume RGBA16F
            Spec { dim: PcTexDim::Tex3d, w: 32, h: 16, d: 8, m0: 3, m1: 0, fmt: 10, is_64kb: false, bit59: false, is_cat_d: false },
            // 7: 4KB Cat D bit59=0 has_lut=1 4-level streaming BC7 (512x512 m0=5 m1=3)
            Spec { dim: PcTexDim::Tex2d, w: 512, h: 512, d: 1, m0: 5, m1: 3, fmt: 98, is_64kb: false, bit59: false, is_cat_d: true },
        ];

        let lut = PC_V2_GLOBAL_LUT32;
        let hdr_len = 4096u64;
        let mut cur_u = hdr_len;
        let mut descs = Vec::new();
        let mut chunk_slices: Vec<(u64, Vec<u8>)> = Vec::new();

        for (ti, s) in specs.iter().enumerate() {
            let desc = PcTexDesc {
                dimension: s.dim,
                width: s.w,
                height: s.h,
                depth_or_array: s.d,
                mips: s.m0 + s.m1,
                format: s.fmt,
                samples: 1,
            };
            let mut lo = make_etpf_lo(s.dim, s.w, s.h, s.d, s.m0, s.m1, s.fmt, s.is_64kb, s.bit59);
            let mut hi = cur_u / 4096;
            let payload: Vec<u8>;
            let spans: Vec<(usize, usize)>;

            if s.is_64kb {
                let disk = compute_pc_v2_sparse_disk_layout(&desc, lo).unwrap();
                let mut sm = vec![0u8; disk.total_bytes];
                for sl in 0..disk.slices {
                    for m in 0..disk.mips {
                        let fp = disk.linear.slice0_sub(m);
                        let base = (sl as usize) * disk.slice_bytes + disk.mip_off_in_slice[m as usize];
                        let sp = (fp.row_pitch as usize) * (fp.num_rows as usize);
                        for z in 0..fp.fp_depth {
                            for y in 0..fp.num_rows {
                                let row = synth_row(ti, 0, sl, m, z, y, fp.row_size_bytes as usize);
                                let off = base + (z as usize) * sp + (y as usize) * (fp.row_pitch as usize);
                                sm[off..off + row.len()].copy_from_slice(&row);
                            }
                        }
                    }
                }
                payload = scatter_sparse_slice_major_to_disk(&disk, &sm).unwrap();
                spans = sparse_level_chunk_spans(&disk).unwrap();
            } else if s.bit59 {
                let entry_cnt = (s.m1 + u32::from(s.m0 > 0)) as usize;
                let mut buf = Vec::new();
                let mut lv_spans = Vec::new();
                let mut rel = 0usize;
                for k in 0..entry_cnt {
                    let mip_shift = (entry_cnt - 1 - k) as u32;
                    let sh_fp = compute_pc_copyable_footprints(
                        s.dim,
                        (s.w >> mip_shift).max(1),
                        (s.h >> mip_shift).max(1),
                        s.d,
                        desc.mips - mip_shift,
                        s.fmt,
                    )
                    .unwrap();
                    let min_span = align_pc_v2_4kb_span(sh_fp.total_bytes);
                    let (idx, lv_len) = pc_v2_bit59_lut_ceil(min_span).unwrap();
                    hi |= ((idx as u64) & 0x1F) << (21 + 5 * k);
                    let mut lv_buf = vec![0u8; lv_len];
                    for fp in &sh_fp.subs {
                        let sp = (fp.row_pitch as usize) * (fp.num_rows as usize);
                        for z in 0..fp.fp_depth {
                            for y in 0..fp.num_rows {
                                let row = synth_row(ti, k, fp.slice, fp.mip, z, y, fp.row_size_bytes as usize);
                                let off = (fp.offset as usize) + (z as usize) * sp + (y as usize) * (fp.row_pitch as usize);
                                lv_buf[off..off + row.len()].copy_from_slice(&row);
                            }
                        }
                    }
                    buf.extend_from_slice(&lv_buf);
                    lv_spans.push((rel, lv_len));
                    rel += lv_len;
                }
                payload = buf;
                spans = lv_spans;
            } else {
                let lay = compute_pc_v2_4kb_coarsest_layout(&desc).unwrap();
                let mut buf = vec![0u8; lay.total_bytes];
                for (m, fp) in lay.linear.subs.iter().enumerate() {
                    let sp = (fp.row_pitch as usize) * (fp.num_rows as usize);
                    for z in 0..fp.fp_depth {
                        for y in 0..fp.num_rows {
                            let row = synth_row(ti, 0, fp.slice, fp.mip, z, y, fp.row_size_bytes as usize);
                            let off = lay.mip_off[m] + (z as usize) * sp + (y as usize) * (fp.row_pitch as usize);
                            buf[off..off + row.len()].copy_from_slice(&row);
                        }
                    }
                }
                payload = buf;
                if s.is_cat_d {
                    let (lvs, hi_bits) = plan_pc_v2_4kb_streaming_levels(&lay, lo, &lut).unwrap();
                    let (v2_lo, hi_base_off) = compute_pc_v2_4kb_pool1_meta(lay.total_bytes, lo, lvs.len());
                    lo = v2_lo;
                    hi |= hi_bits | hi_base_off;
                    spans = lvs.into_iter().map(|lv| (lv.rel_off, lv.disk_len)).collect();
                } else {
                    spans = vec![(0, lay.total_bytes)];
                }
            }

            for (ro, rl) in spans {
                chunk_slices.push((cur_u + ro as u64, payload[ro..ro + rl].to_vec()));
            }
            descs.push((lo, hi));
            cur_u += payload.len() as u64;
        }

        let path = temp_path("seven_tex_stage");
        write_pc_v2_ttpf_archive_with_level(&path, &descs, &lut, &chunk_slices, hdr_len, cur_u, 1)
            .unwrap();
        let mut f = File::open(&path).unwrap();
        let parsed = open_and_validate_pc_v2_ttpf_handle(&mut f).unwrap();
        assert_eq!(parsed.etpf_descs.len(), 8);

        let mut total_subs_verified = 0usize;
        for (ti, &(lo, hi)) in parsed.etpf_descs.iter().enumerate() {
            let (desc, is_64kb, bit59, u_off) = decode_etpf_desc_pure(lo, hi).unwrap();
            if is_64kb {
                let disk = compute_pc_v2_sparse_disk_layout(&desc, lo).unwrap();
                let tr = read_v2_range_from_handle(&mut f, &parsed.chunks, u_off, disk.total_bytes)
                    .unwrap();
                let sm = gather_pc_v2_sparse_disk_to_slice_major(&disk, &tr.data).unwrap();

                // Stage all subresources into a placed upload buffer with 1 contiguous memcpy per subresource!
                let mut stage_cursor = 0u64;
                let mut items = Vec::new();
                for sl in 0..disk.slices {
                    for m in 0..disk.mips {
                        let fp = disk.linear.slice0_sub(m);
                        items.push(SparsePcV2CopyItem {
                            slice: sl,
                            mip: m,
                            target: PlacedStagingTarget {
                                sub: sl * disk.mips + m,
                                dst_offset: stage_cursor,
                                row_pitch: fp.row_pitch,
                                num_rows: fp.num_rows,
                                row_size_bytes: fp.row_size_bytes,
                            },
                            mip_avail: fp.sub_exact_bytes as usize,
                        });
                        stage_cursor = (stage_cursor + fp.sub_exact_bytes + 511) & !511;
                    }
                }
                let mut staging = vec![0u8; stage_cursor as usize];
                let st = unsafe {
                    stage_pc_v2_sparse_slice_major_direct(
                        &disk,
                        sm.as_ptr(),
                        &items,
                        staging.as_mut_ptr(),
                    )
                }
                .unwrap();
                assert_eq!(st.row_repack_calls, 0);
                assert_eq!(st.subs_staged, items.len());
                assert_eq!(st.memcpy_calls, items.len());

                for item in &items {
                    let fp = disk.linear.slice0_sub(item.mip);
                    let sp = (fp.row_pitch as usize) * (fp.num_rows as usize);
                    for z in 0..fp.fp_depth {
                        for y in 0..fp.num_rows {
                            let off = (item.target.dst_offset as usize)
                                + (z as usize) * sp
                                + (y as usize) * (fp.row_pitch as usize);
                            let got = &staging[off..off + fp.row_size_bytes as usize];
                            let exp = synth_row(ti, 0, item.slice, item.mip, z, y, fp.row_size_bytes as usize);
                            assert_eq!(got, exp.as_slice(), "sparse tex[{ti}] s={} m={} z={z} y={y}", item.slice, item.mip);
                        }
                    }
                    total_subs_verified += 1;
                }

                // Fail-closed check: mismatched live RowPitch must be rejected (ZERO row-by-row repacking!)
                let mut bad_items = items.clone();
                bad_items[0].target.row_pitch += 256;
                assert!(matches!(
                    unsafe {
                        stage_pc_v2_sparse_slice_major_direct(
                            &disk,
                            sm.as_ptr(),
                            &bad_items,
                            staging.as_mut_ptr(),
                        )
                    },
                    Err(LayoutReject::LiveFootprintMismatch { .. })
                ));
            } else if bit59 {
                let (levels, _) = compute_pc_v2_bit59_levels(&desc, lo, hi, &parsed.pc_lut32).unwrap();
                for lv in &levels {
                    let tr = read_v2_range_from_handle(
                        &mut f,
                        &parsed.chunks,
                        u_off + lv.rel_off as u64,
                        lv.disk_len,
                    )
                    .unwrap();
                    let targets = build_targets_from_linear(&lv.linear);
                    let mut staging = vec![0u8; lv.linear.total_bytes as usize];
                    let st = unsafe {
                        stage_pc_v2_linear_direct(
                            &lv.linear,
                            tr.data.as_ptr(),
                            tr.data.len(),
                            &targets,
                            lv.linear.total_bytes,
                            0,
                            lv.linear.mips,
                            staging.as_mut_ptr(),
                        )
                    }
                    .unwrap();
                    assert_eq!(st.row_repack_calls, 0);
                    assert_eq!(st.memcpy_calls, 1, "unshifted bit59 level must use 1 single memcpy");
                    for fp in &lv.linear.subs {
                        let sp = (fp.row_pitch as usize) * (fp.num_rows as usize);
                        for z in 0..fp.fp_depth {
                            for y in 0..fp.num_rows {
                                let off = (fp.offset as usize) + (z as usize) * sp + (y as usize) * (fp.row_pitch as usize);
                                let got = &staging[off..off + fp.row_size_bytes as usize];
                                let exp = synth_row(ti, lv.level_idx, fp.slice, fp.mip, z, y, fp.row_size_bytes as usize);
                                assert_eq!(got, exp.as_slice());
                            }
                        }
                        total_subs_verified += 1;
                    }
                }
            } else {
                let lay = cached_pc_v2_4kb_coarsest(&desc).unwrap();
                let tr = read_v2_range_from_handle(&mut f, &parsed.chunks, u_off, lay.total_bytes)
                    .unwrap();
                let targets = build_targets_from_linear(&lay.linear);
                let mut staging = vec![0u8; lay.linear.total_bytes as usize];
                let st = unsafe {
                    stage_pc_v2_4kb_coarsest_direct(
                        &lay,
                        tr.data.as_ptr(),
                        tr.data.len(),
                        &targets,
                        lay.linear.total_bytes,
                        0,
                        lay.mips,
                        staging.as_mut_ptr(),
                    )
                }
                .unwrap();
                assert_eq!(st.row_repack_calls, 0);
                assert_eq!(st.memcpy_calls, lay.mips as usize);
                for fp in &lay.linear.subs {
                    let sp = (fp.row_pitch as usize) * (fp.num_rows as usize);
                    for z in 0..fp.fp_depth {
                        for y in 0..fp.num_rows {
                            let off = (fp.offset as usize) + (z as usize) * sp + (y as usize) * (fp.row_pitch as usize);
                            let got = &staging[off..off + fp.row_size_bytes as usize];
                            let exp = synth_row(ti, 0, fp.slice, fp.mip, z, y, fp.row_size_bytes as usize);
                            assert_eq!(got, exp.as_slice(), "4KB tex[{ti}] s={} m={} z={z} y={y}", fp.slice, fp.mip);
                        }
                    }
                    total_subs_verified += 1;
                }

                // Test incremental streaming LOD promotion on Cat D tex[7] (`512x512 BC7 m=8`: fm=3 -> 2 -> 1 -> 0)
                // reading ONLY `[0 .. resident_bytes(fm))` per step (strictly matching RAGE 0x043c4850!)
                if ti == 7 {
                    let cat_d_lvs = compute_pc_v2_4kb_streaming_levels(&lay, lo, hi, &parsed.pc_lut32).unwrap();
                    assert_eq!(cat_d_lvs.len(), 4);
                    for fm in [3u32, 2, 1, 0] {
                        let res_len = lay.resident_bytes(fm);
                        let part_tr = read_v2_range_from_handle(&mut f, &parsed.chunks, u_off, res_len)
                            .unwrap();
                        let sh_mips = desc.mips - fm;
                        let sh_linear = compute_pc_copyable_footprints(
                            desc.dimension,
                            (desc.width >> fm).max(1),
                            (desc.height >> fm).max(1),
                            desc.depth_or_array,
                            sh_mips,
                            desc.format,
                        )
                        .unwrap();
                        let sh_targets = build_targets_from_linear(&sh_linear);
                        let mut sh_staging = vec![0u8; sh_linear.total_bytes as usize];
                        let sh_st = unsafe {
                            stage_pc_v2_4kb_coarsest_direct(
                                &lay,
                                part_tr.data.as_ptr(),
                                part_tr.data.len(),
                                &sh_targets,
                                sh_linear.total_bytes,
                                fm,
                                sh_mips,
                                sh_staging.as_mut_ptr(),
                            )
                        }
                        .unwrap();
                        assert_eq!(sh_st.row_repack_calls, 0);
                        assert_eq!(sh_st.memcpy_calls, sh_mips as usize);
                        for local_m in 0..sh_mips {
                            let dfp = &sh_linear.subs[local_m as usize];
                            for y in 0..dfp.num_rows {
                                let off = (dfp.offset as usize) + (y as usize) * (dfp.row_pitch as usize);
                                let got = &sh_staging[off..off + dfp.row_size_bytes as usize];
                                let exp = synth_row(7, 0, 0, fm + local_m, 0, y, dfp.row_size_bytes as usize);
                                assert_eq!(got, exp.as_slice(), "Cat D fm={fm} m={}", fm + local_m);
                            }
                        }
                    }
                }
            }
        }
        // 7 + 6 + 9 + 8 + 24 + (5+6+7)*6 + 3 + 8 = 173 subresources verified byte-for-byte with 0 row repacking
        assert_eq!(total_subs_verified, 173);

        // Divergent GPU live_std < canon_std check: disk layout invariant across packed_tiles=1/2/4!
        let d_div = PcTexDesc {
            dimension: PcTexDim::Tex2d,
            width: 2048,
            height: 2048,
            depth_or_array: 1,
            mips: 10,
            format: 71,
            samples: 1,
        };
        let disk_div = cached_pc_v2_sparse(&d_div).unwrap();
        let (tw, th, td) = disk_div.tile_shape;
        for packed_t in [1u32, 2, 4] {
            let live = LiveGpuTiling {
                reserved_ok: true,
                num_tiles_total: 32 + 8 + 2 + packed_t,
                num_std_mips: 3,
                num_packed_mips: 7,
                packed_tiles: packed_t,
                start_tile_packed: 42,
                tile_w: tw,
                tile_h: th,
                tile_d: td,
                std_w_tiles: vec![4, 2, 1],
                std_h_tiles: vec![8, 4, 2],
                std_d_tiles: vec![1, 1, 1],
                std_start_tile: vec![0, 32, 40],
            };
            let rep = validate_live_gpu_compat(&disk_div, &live).unwrap();
            assert_eq!(rep.relation, LiveVsCanonRelation::LiveLtCanon);
            assert_eq!(rep.extra_hw_tail_mips, 3..4);
            // Disk layout never altered by live packed_tiles!
            assert_eq!(disk_div.pc_packed_pages_64k, 1);
            assert_eq!(disk_div.pc_slice_pages_64k, 44);
        }

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn r53_native_pc_v2_default_query_stream_alloc_and_bit59_shifted_cubemap() {
        // Construct a raw 14-byte RAGE sga::ImageDesc for a PC Native v2 .ttpf 64KB sparse 512x512 m=8 BC1
        let mut desc_sparse = [0u8; 16];
        desc_sparse[0..2].copy_from_slice(&512u16.to_le_bytes());
        desc_sparse[2..4].copy_from_slice(&512u16.to_le_bytes());
        desc_sparse[4..6].copy_from_slice(&1u16.to_le_bytes());
        desc_sparse[6] = 1; // 2D
        desc_sparse[7] = 71; // BC1
        desc_sparse[8] = 0x0a; // SW_64KB_D
        desc_sparse[9] = 0;
        desc_sparse[0x0a] = 8; // mips
        desc_sparse[0x0c] = 0x50; // flags_0c: 0x40 (ttpf) | 0x10 (sparse 64KB)

        // Default `image::query_sparse_tiling` now routes directly through pure PC Native v2 (ZERO tex_layout!)
        let mut out_default = [0u8; 32];
        let ok = crate::image::query_sparse_tiling(desc_sparse.as_ptr(), out_default.as_mut_ptr());
        assert_eq!(ok, 1, "default PC v2 query_sparse_tiling must succeed");
        let mut out_v2 = [0u8; 32];
        unsafe { query_sparse_tiling_pc_v2_raw(desc_sparse.as_ptr(), out_v2.as_mut_ptr()) }
            .expect("PC v2 sparse tiling info must succeed");
        assert_eq!(out_default, out_v2);
        assert_eq!(out_v2[0x18], 8);
        assert_eq!(out_v2[0x19], 2);
        assert_eq!(u16::from_le_bytes(out_v2[0x1a..0x1c].try_into().unwrap()), 4);

        // Default `image::tex_stream_alloc_info` on 4KB .ttpf returns exact PC Native v2 aligned span
        let mut desc_4k = [0u8; 16];
        desc_4k[0..2].copy_from_slice(&64u16.to_le_bytes());
        desc_4k[2..4].copy_from_slice(&64u16.to_le_bytes());
        desc_4k[4..6].copy_from_slice(&1u16.to_le_bytes());
        desc_4k[6] = 1;
        desc_4k[7] = 71;
        desc_4k[8] = 0x05;
        desc_4k[0x0a] = 7;
        desc_4k[0x0c] = 0x40; // .ttpf 4KB
        let mut sz = 0u32;
        let mut align = 0u32;
        let swz = crate::image::tex_stream_alloc_info(desc_4k.as_ptr(), 8, &mut sz, &mut align);
        assert_eq!(swz, 0x05);
        assert_eq!(sz, 16384);
        assert_eq!(align, 4096);

        // Default `image::tex_stream_alloc_info` on 64KB sparse .ttpf returns exact PC v2 sparse total bytes
        let mut sp_sz = 0u32;
        let mut sp_align = 0u32;
        let sp_swz = crate::image::tex_stream_alloc_info(desc_sparse.as_ptr(), 8, &mut sp_sz, &mut sp_align);
        assert_eq!(sp_swz, 0x0a);
        assert_eq!(sp_sz, 4 * 65536);
        assert_eq!(sp_align, 65536);

        // Shifted `bit59=1` cubemap staging (`mip_shift = 1`: 128x128x6 m=8 BC7 -> 64x64x6 m=7 BC7 at offset 0)
        // Must use shifted `sh_lin` at `mip_shift=0` (single contiguous memcpy, 0 row repacking, lut[11]=65536 span)!
        let sh_desc = PcTexDesc {
            dimension: PcTexDim::Tex2d,
            width: 64,
            height: 64,
            depth_or_array: 6,
            mips: 7,
            format: 98, // BC7
            samples: 1,
        };
        let sh_lin = cached_pc_v2_linear(&sh_desc).unwrap();
        let min_span = align_pc_v2_4kb_span(sh_lin.total_bytes);
        let (lut_idx, disk_len) = pc_v2_bit59_lut_ceil(min_span).unwrap();
        assert_eq!((lut_idx, disk_len), (11, 65_536), "64x64x6 m=7 BC7 shifted cubemap must map to lut[11]=65536");
        let mut src = vec![0u8; disk_len];
        for (i, b) in src[..sh_lin.total_bytes as usize].iter_mut().enumerate() {
            *b = ((i * 31 + 17) & 0xFF) as u8;
        }
        let targets: Vec<PlacedStagingTarget> = sh_lin
            .subs
            .iter()
            .enumerate()
            .map(|(i, fp)| PlacedStagingTarget {
                sub: i as u32,
                dst_offset: fp.offset,
                row_pitch: fp.row_pitch,
                num_rows: fp.num_rows,
                row_size_bytes: fp.row_size_bytes,
            })
            .collect();
        let mut staging = vec![0u8; sh_lin.total_bytes as usize];
        let st = unsafe {
            stage_pc_v2_linear_direct(
                &sh_lin,
                src.as_ptr(),
                disk_len,
                &targets,
                sh_lin.total_bytes,
                0,
                sh_desc.mips,
                staging.as_mut_ptr(),
            )
        }
        .expect("shifted bit59 cubemap single-memcpy staging must succeed");
        assert_eq!(st.memcpy_calls, 1);
        assert_eq!(st.row_repack_calls, 0);
        assert_eq!(staging, src[..sh_lin.total_bytes as usize]);
    }
}
