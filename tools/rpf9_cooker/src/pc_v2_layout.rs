//! Pure, deterministic, adapter-independent PC Native v2 `.ttpf` disk layout,
//! strict fail-closed archive/layout validation, and incremental disk-paged streaming tracker.
//!
//! Shared single source of truth used by `tools/rpf9_cooker` (production offline v2 cooker & verifier),
//! `tools/r209_audit` (`audit-all` & `sample-v2`), `runtime/platform`, `runtime/native`, and offline unit tests.
//!
//! Hard architectural invariants:
//! 1. ZERO `addrlib` / `tex_layout` dependency (100% self-contained pure PC POD types `PcTexDim`/`PcTexDesc`).
//! 2. ZERO `ID3D12Device` / live GPU `GetResourceTiling` feedback into ANY disk field:
//!    - RowPitch / NumRows / RowSize / Subresource Offset: pure D3D12 256B row pitch + 512B placement spec.
//!    - Standard 64 KiB tile shape `(tile_w, tile_h, tile_d)`: pure D3D12 Standard Swizzle 64 KiB spec table.
//!    - Canonical std/packed mip split: pure `mw >= tile_w || mh >= tile_h || md >= tile_d` (NO silent clamping).
//!    - Disk packed tail pages (`pc_packed_pages_64k`): `pc_packed_linear_bytes.div_ceil(65536)` — NEVER reads GPU `packed_tiles`.
//!    - Disk standard mip pages: `max(wt * ht * dt, sub_exact_bytes.div_ceil(65536))`.
//!    - Live GPU `GetResourceTiling` ONLY governs VRAM residency (`CreateReservedResource` + `UpdateTileMappings`).
//! 3. Fail-closed on EVERY unsupported, out-of-bounds, overlapping, gapped, mismatched, truncated, or legacy (`0x50`/`0x00`) input.

use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::Path;

/// Pure PC texture dimension (ZERO `addrlib` / `tex_layout` / D3D12 dependency).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PcTexDim {
    Tex1d,
    Tex2d,
    Tex3d,
}

/// Pure PC texture descriptor (ZERO Xbox swizzle field, ZERO `addrlib` / `tex_layout` dependency).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcTexDesc {
    pub dimension: PcTexDim,
    pub width: u32,
    pub height: u32,
    pub depth_or_array: u32,
    pub mips: u32,
    pub format: u32,
    pub samples: u32,
}

pub const RDS5_MAGIC: &[u8; 4] = b"RDS5";
pub const ETPF_MAGIC: &[u8; 4] = b"ETPF";
/// Legacy v1 PC-linear marker (`0x50` = `'P'`, Xbox page-table layout).
pub const ETPF_LEGACY_V1_MARKER: u8 = 0x50;
/// PC Native D3D12 v2 marker (`0x52` = `'R'`, pure PC layout + `G6T2 v2`).
pub const ETPF_PC_NATIVE_V2_MARKER: u8 = 0x52;
pub const G6T2_MAGIC: &[u8; 4] = b"G6T2";
pub const G6T2_VERSION: u32 = 2;
pub const G6T2_FLAGS_PC_V2: u32 = 1;
/// Phase 3 (Scheme A-3): Bit 1 (`0x2`) in `G6T2.flags` indicates that `codec4=8` RDS5 texture
/// chunks in this `.ttpf v2` archive may be Zstd-compressed (`28 B5 2F FD` magic, mathematically
/// disjoint from RFC 1950 zlib since `(0x28 * 256 + 0xB5) % 31 == 5 != 0`). Chunk 0 (`ETPF`+`G6T2`)
/// remains uncompressed (`codec4=0`). Legacy `flags == 1` packs strictly allow zlib only.
pub const G6T2_FLAGS_PC_V2_ZSTD: u32 = 2;
pub const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

#[inline]
pub const fn is_valid_g6t2_flags(flags: u32) -> bool {
    (flags & G6T2_FLAGS_PC_V2) != 0 && (flags & !(G6T2_FLAGS_PC_V2 | G6T2_FLAGS_PC_V2_ZSTD)) == 0
}
/// Exact byte size of the `G6T2 v2` metadata block (16B header + 32 x u32 `pc_lut32`).
pub const G6T2_BLOCK_LEN: usize = 16 + 32 * 4;

/// Byte offset of the 144-byte `G6T2 v2` metadata block inside uncompressed chunk 0.
/// Placed at the tail `[c0_uncomp_len - G6T2_BLOCK_LEN .. c0_uncomp_len)` so RAGE's
/// original ETPF chunk-0 metadata (64-bit texture hash & name tables immediately following
/// `16 + tex_count * 16`) is preserved byte-for-byte with zero offset shift.
#[inline]
pub fn g6t2_block_offset(c0_uncomp_len: usize, tex_count: usize) -> Option<usize> {
    let desc_end = 16usize.checked_add(tex_count.checked_mul(16)?)?;
    let g6_off = c0_uncomp_len.checked_sub(G6T2_BLOCK_LEN)?;
    (g6_off >= desc_end).then_some(g6_off)
}

/// Exact 32-entry retail Xbox streaming-level byte-size LUT at RVA `0x065352f0` (`0x051fb9b5`).
/// Slots `29..32` are unused zero slots on Xbox.
pub const TTPF_4KB_LEVEL_SIZE_LUT: [usize; 32] = [
    0, 4096, 8192, 12288, 16384, 20480, 24576, 28672, 32768, 45056, 49152, 65536, 98304, 131072,
    196608, 262144, 524288, 1048576, 2097152, 4194304, 90112, 73728, 327680, 393216, 589824,
    786432, 1114112, 1572864, 2162688, 0, 0, 0,
];

/// Global PC Native v2 32-entry streaming-level byte-size LUT shared identically by
/// `snap.exe` (`.rdata 0x065352f0`, patched by `pe_relinker`) and every `.ttpf` `G6T2::pc_lut32`.
/// - Slots `0..29`: identical to retail Xbox `TTPF_4KB_LEVEL_SIZE_LUT[0..29]` (every entry `>= 0x18001`
///   is strictly 64 KiB aligned, used by Cat B `bit59=1` cubemaps via `pc_v2_bit59_lut_ceil`).
/// - Slots `29..32`: `[36864, 61440, 126976]` (`36 KiB`, `60 KiB`, `124 KiB`) providing exact matches
///   for all 267,300 Cat D `bit59=0 has_lut=1` 4 KiB coarsest-first streaming textures across all 57 packs.
pub const PC_V2_GLOBAL_LUT32: [usize; 32] = [
    0, 4096, 8192, 12288, 16384, 20480, 24576, 28672, 32768, 45056, 49152, 65536, 98304, 131072,
    196608, 262144, 524288, 1048576, 2097152, 4194304, 90112, 73728, 327680, 393216, 589824,
    786432, 1114112, 1572864, 2162688, 36864, 61440, 126976,
];

/// Bitmask of the four 5-bit LUT indices inside ETPF `hi` (bits `21..51`, matching `0x051fb993`).
pub const ETPF_HI_LUT_MASK: u64 = 0x0007_FFFF_FFE0_0000;

/// Bitmask of `lo[56..59]` (`small_pool_max_level`: levels `1..=sw` use non-virtual small/linear
/// allocator `0x04fd2840`; levels `sw+1..=n_levels` use 64 KiB `Pool1_alloc` at `0x0221b9e0`).
pub const ETPF_LO_SMALL_POOL_LV_MASK: u64 = 0x0700_0000_0000_0000;

/// Bitmask of `hi[53..57]` (Pool1 4 KiB base slack offset `[entry + 0x30] = ((hi >> 41) & 0xF000)`,
/// added to 64 KiB `pool_base` at `0x00122e6e`, `0x00122f57`, `0x043c4c89` so `ext_ptr + total_bytes`
/// lands cleanly on `pool_base + align_up_64k(total_bytes)`).
pub const ETPF_HI_BASE_OFF_4K_MASK: u64 = 0x01E0_0000_0000_0000;

/// Exact threshold (`0x18001` = 96 KiB + 1B) in `0x051fb96b` (`cmp r8d, 0x18001; cmovb eax, r8d`)
/// above which `[entry + 0x2c]` is rounded up to 64 KiB for `Pool1_alloc` (`0x0221ba07: shr rax, 16`).
pub const RAGE_POOL1_MIN_BYTES: usize = 0x18001;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rds5Chunk {
    pub file_off: u64,
    pub comp_span: usize,
    pub comp_exact: usize,
    pub codec4: u8, // 0=raw, 1/3/4/5/6/7=BCPack BCn, 8=zlib
    pub uncomp_off: u64,
    pub uncomp_len: usize,
}

fn zstd_decompress_exact_v2(src: &[u8], expected_len: usize) -> Result<Vec<u8>, V2RejectReason> {
    let mut out = vec![0u8; expected_len];
    let got = zstd_safe::decompress(&mut out, src).map_err(|_| V2RejectReason::ShortRead)?;
    if got != expected_len {
        return Err(V2RejectReason::ShortRead);
    }
    Ok(out)
}

fn zlib_decompress_exact_v2(src: &[u8], expected_len: usize) -> Result<Vec<u8>, V2RejectReason> {
    let mut out = vec![0u8; expected_len];
    let config = zlib_rs::InflateConfig { window_bits: 15 };
    let (slice, rc) = zlib_rs::decompress_slice(&mut out, src, config);
    if rc != zlib_rs::ReturnCode::Ok {
        return Err(V2RejectReason::ShortRead);
    }
    let got = slice.len();
    if got != expected_len {
        return Err(V2RejectReason::ShortRead);
    }
    out.truncate(got);
    Ok(out)
}

fn zlib_compress_v2(src: &[u8], level: i32) -> Result<Vec<u8>, String> {
    let bound = zlib_rs::compress_bound(src.len());
    let mut out = vec![0u8; bound];
    let config = zlib_rs::DeflateConfig {
        level,
        window_bits: 15,
        ..zlib_rs::DeflateConfig::new(level)
    };
    let (slice, rc) = zlib_rs::compress_slice(&mut out, src, config);
    if rc != zlib_rs::ReturnCode::Ok {
        return Err(format!("zlib deflate failed: {rc:?}"));
    }
    let len = slice.len();
    out.truncate(len);
    Ok(out)
}

/// Compresses one PC Native v2 RDS5 chunk identically to `write_pc_v2_ttpf_archive_with_level`:
/// returns `(8, compressed)` if strictly smaller than `src`, else `(0, src.to_vec())`.
#[allow(dead_code)]
pub fn zlib_compress_v2_chunk(src: &[u8], level: i32) -> Result<(u8, Vec<u8>), String> {
    let comp = zlib_compress_v2(src, level)?;
    if comp.len() < src.len() {
        Ok((8, comp))
    } else {
        Ok((0, src.to_vec()))
    }
}

/// Compresses one PC Native v2 RDS5 chunk with Zstd (reusing thread-local `CCtx`):
/// returns `(8, compressed)` if strictly smaller than `src`, else `(0, src.to_vec())`.
/// The Zstd frame header starts with `ZSTD_MAGIC` (`28 B5 2F FD`), guaranteed disjoint from RFC 1950 zlib.
#[allow(dead_code)]
pub fn zstd_compress_v2_chunk(src: &[u8], level: i32) -> Result<(u8, Vec<u8>), String> {
    std::thread_local! {
        static TL_ZSTD_CCTX: std::cell::RefCell<zstd_safe::CCtx<'static>> =
            std::cell::RefCell::new(zstd_safe::CCtx::create());
    }
    let bound = zstd_safe::compress_bound(src.len());
    let mut out = vec![0u8; bound];
    let n = TL_ZSTD_CCTX.with(|cell| {
        let mut cctx = cell.borrow_mut();
        cctx.compress(&mut out, src, level)
            .map_err(|code| format!("zstd compress failed: {}", zstd_safe::get_error_name(code)))
    })?;
    out.truncate(n);
    if out.len() < src.len() {
        Ok((8, out))
    } else {
        Ok((0, src.to_vec()))
    }
}

#[allow(dead_code)]
pub fn compress_v2_chunk(src: &[u8], use_zstd: bool, level: i32) -> Result<(u8, Vec<u8>), String> {
    if use_zstd {
        zstd_compress_v2_chunk(src, level)
    } else {
        zlib_compress_v2_chunk(src, level)
    }
}

pub const D3D12_ROW_PITCH_ALIGN: u64 = 256;
pub const D3D12_SUBRESOURCE_PLACEMENT_ALIGN: u64 = 512;
pub const PC_SPARSE_TILE_BYTES: usize = 65536;
pub const RAGE_MAX_SPARSE_SLOTS: u32 = 6;
pub const RAGE_MAX_U8_TILES: u32 = 255;
pub const RAGE_MAX_4KB_U16_TILES: u32 = 4095;
pub const RAGE_MAX_TOTAL_TILES: u32 = 65535;
pub const ETPF_MAX_OFFSET_4K: u64 = 0x001F_FFFF;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DxgiFormatSpec {
    /// Bytes per texel (`block_dim == 1`) or per 4x4 block (`block_dim == 4`).
    pub elem_bytes: u32,
    /// 1 for uncompressed formats, 4 for BC1..BC7.
    pub block_dim: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutReject {
    InvalidExtent {
        width: u32,
        height: u32,
        depth_or_array: u32,
        mips: u32,
    },
    UnsupportedFormat(u32),
    UnsupportedSparseDimension(PcTexDim),
    UnsupportedSparse3dBlockCompressed(u32),
    TooManySlots {
        slots_needed: u32,
        max_slots: u32,
    },
    WidthTilesOverflow {
        mip: u32,
        eff_w_tiles: u32,
    },
    HeightTilesOverflow {
        mip: u32,
        h_tiles: u32,
    },
    PackedPagesOverflow {
        packed_pages: u32,
    },
    StartTileOverflow {
        mip: u32,
        start_tile: u32,
    },
    MipPagesOverflow {
        mip: u32,
        mip_pages: u32,
    },
    SliceTilesOverflow {
        slice_tiles: u32,
    },
    TotalTilesOverflow {
        total_tiles: u32,
    },
    M1ExceedsCanonStd {
        m1: u32,
        canon_std: u32,
    },
    InvalidDiskEntryCount {
        entry_count: usize,
        available: usize,
    },
    OverlappingOrGappedDiskEntries {
        detail: String,
    },
    EtpfOffsetOverflow {
        off_4k: u64,
    },
    Bit59InvalidEntryCount(usize),
    Bit59InvalidMipShift {
        mip_shift: u32,
        mips: u32,
    },
    Bit59LutMismatch {
        level_idx: usize,
        lut_idx: usize,
        lut_bytes: usize,
        required_bytes: usize,
    },
    Bit59LutTableFull {
        required_bytes: usize,
    },
    PayloadSizeMismatch {
        expected: usize,
        actual: usize,
    },
    LiveReservedCreateFailed,
    LiveTileShapeMismatch {
        spec: (u32, u32, u32),
        live: (u32, u32, u32),
    },
    LiveFootprintMismatch {
        detail: String,
    },
    LiveTilingInconsistent {
        detail: String,
    },
}

impl fmt::Display for LayoutReject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for LayoutReject {}

/// Pure DXGI color-texture format specification (rejects multi-plane depth-stencil and unsupported formats).
pub fn dxgi_format_spec(dxgi: u32) -> Result<DxgiFormatSpec, LayoutReject> {
    let (elem_bytes, block_dim) = match dxgi {
        1..=4 => (16, 1),
        9..=18 => (8, 1),
        23..=43 | 67 | 87..=93 | 116 | 117 => (4, 1),
        48..=59 | 85 | 86 | 115 => (2, 1),
        60..=65 => (1, 1),
        70..=72 | 79..=81 => (8, 4),
        73..=78 | 82..=84 | 94..=99 => (16, 4),
        _ => return Err(LayoutReject::UnsupportedFormat(dxgi)),
    };
    Ok(DxgiFormatSpec {
        elem_bytes,
        block_dim,
    })
}

/// Pure Microsoft D3D12 Standard 64 KiB Tile Shape table (single-sample, vendor-independent).
///
/// Every returned `(tile_w, tile_h, tile_d)` satisfies
/// `(tile_w / block_dim) * (tile_h / block_dim) * tile_d * elem_bytes == 65536`.
pub fn d3d12_standard_tile_shape(
    dim: PcTexDim,
    format: u32,
) -> Result<(u32, u32, u32), LayoutReject> {
    let spec = dxgi_format_spec(format)?;
    match dim {
        PcTexDim::Tex1d => Err(LayoutReject::UnsupportedSparseDimension(dim)),
        PcTexDim::Tex2d => match (spec.block_dim, spec.elem_bytes) {
            (4, 8) => Ok((512, 256, 1)),  // BC1, BC4
            (4, 16) => Ok((256, 256, 1)), // BC2, BC3, BC5, BC6H, BC7
            (1, 1) => Ok((256, 256, 1)),  // 8 bpp
            (1, 2) => Ok((256, 128, 1)),  // 16 bpp
            (1, 4) => Ok((128, 128, 1)),  // 32 bpp
            (1, 8) => Ok((128, 64, 1)),   // 64 bpp
            (1, 16) => Ok((64, 64, 1)),   // 128 bpp
            _ => Err(LayoutReject::UnsupportedFormat(format)),
        },
        PcTexDim::Tex3d => {
            if spec.block_dim > 1 {
                return Err(LayoutReject::UnsupportedSparse3dBlockCompressed(format));
            }
            match spec.elem_bytes {
                1 => Ok((64, 32, 32)),
                2 => Ok((32, 32, 32)),
                4 => Ok((32, 32, 16)),
                8 => Ok((32, 16, 16)),
                16 => Ok((16, 16, 16)),
                _ => Err(LayoutReject::UnsupportedFormat(format)),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcSubresourceFootprint {
    pub slice: u32,
    pub mip: u32,
    /// 512B-aligned offset within a full multi-subresource `GetCopyableFootprints` buffer.
    pub offset: u64,
    /// D3D12 `D3D12_SUBRESOURCE_FOOTPRINT::Width` (rounded up to 4 for BC).
    pub fp_width: u32,
    /// D3D12 `D3D12_SUBRESOURCE_FOOTPRINT::Height` (rounded up to 4 for BC).
    pub fp_height: u32,
    /// D3D12 `D3D12_SUBRESOURCE_FOOTPRINT::Depth`.
    pub fp_depth: u32,
    /// 256B-aligned row stride in bytes.
    pub row_pitch: u32,
    /// Number of rows (texel rows or 4x4 block rows).
    pub num_rows: u32,
    /// Valid bytes per row (`elems_w * elem_bytes`), strictly excluding trailing row padding.
    pub row_size_bytes: u64,
    /// Exact single-subresource `GetCopyableFootprints` total bytes:
    /// `(num_rows * fp_depth - 1) * row_pitch + row_size_bytes`.
    pub sub_exact_bytes: u64,
    /// Full padded subresource bytes: `row_pitch * num_rows * fp_depth`.
    pub sub_padded_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcLinearFootprints {
    pub dim: PcTexDim,
    pub base_width: u32,
    pub base_height: u32,
    pub base_depth: u32,
    pub slices: u32,
    pub mips: u32,
    pub format: u32,
    pub subs: Vec<PcSubresourceFootprint>,
    pub total_bytes: u64,
}

impl PcLinearFootprints {
    pub fn slice0_sub(&self, mip: u32) -> &PcSubresourceFootprint {
        &self.subs[mip as usize]
    }
}

/// Pure Microsoft D3D12 `GetCopyableFootprints` specification calculator (ZERO GPU calls).
pub fn compute_pc_copyable_footprints(
    dim: PcTexDim,
    width: u32,
    height: u32,
    depth_or_array: u32,
    mips: u32,
    format: u32,
) -> Result<PcLinearFootprints, LayoutReject> {
    let spec = dxgi_format_spec(format)?;
    if width == 0 || height == 0 || depth_or_array == 0 || mips == 0 || mips > 15 {
        return Err(LayoutReject::InvalidExtent {
            width,
            height,
            depth_or_array,
            mips,
        });
    }
    let (base_w, base_h, base_d, slices) = match dim {
        PcTexDim::Tex1d => {
            if spec.block_dim > 1 {
                return Err(LayoutReject::UnsupportedFormat(format));
            }
            (width, 1u32, 1u32, depth_or_array)
        }
        PcTexDim::Tex2d => {
            let bw = if spec.block_dim > 1 {
                (width + 3) & !3
            } else {
                width
            };
            let bh = if spec.block_dim > 1 {
                (height + 3) & !3
            } else {
                height
            };
            (bw, bh, 1u32, depth_or_array)
        }
        PcTexDim::Tex3d => {
            let bw = if spec.block_dim > 1 {
                (width + 3) & !3
            } else {
                width
            };
            let bh = if spec.block_dim > 1 {
                (height + 3) & !3
            } else {
                height
            };
            (bw, bh, depth_or_array, 1u32)
        }
    };
    let max_dim = base_w.max(base_h).max(base_d);
    let max_mips = 32 - max_dim.leading_zeros();
    if mips > max_mips {
        return Err(LayoutReject::InvalidExtent {
            width,
            height,
            depth_or_array,
            mips,
        });
    }

    let total_subs = (slices as usize)
        .checked_mul(mips as usize)
        .ok_or(LayoutReject::InvalidExtent {
            width,
            height,
            depth_or_array,
            mips,
        })?;
    let mut subs = Vec::with_capacity(total_subs);
    let mut cursor = 0u64;
    for s in 0..slices {
        for m in 0..mips {
            if !subs.is_empty() {
                cursor = (cursor + D3D12_SUBRESOURCE_PLACEMENT_ALIGN - 1)
                    & !(D3D12_SUBRESOURCE_PLACEMENT_ALIGN - 1);
            }
            let mw = (base_w >> m).max(1);
            let mh = if dim == PcTexDim::Tex1d {
                1
            } else {
                (base_h >> m).max(1)
            };
            let md = if dim == PcTexDim::Tex3d {
                (base_d >> m).max(1)
            } else {
                1
            };
            let elems_w = mw.div_ceil(spec.block_dim);
            let elems_h = mh.div_ceil(spec.block_dim);
            let fp_width = elems_w * spec.block_dim;
            let fp_height = elems_h * spec.block_dim;
            let fp_depth = md;
            let row_size_bytes = (elems_w as u64) * (spec.elem_bytes as u64);
            let row_pitch = ((row_size_bytes + D3D12_ROW_PITCH_ALIGN - 1)
                & !(D3D12_ROW_PITCH_ALIGN - 1)) as u32;
            let num_rows = elems_h;
            let total_rows = (num_rows as u64) * (fp_depth as u64);
            let sub_exact_bytes = (total_rows - 1) * (row_pitch as u64) + row_size_bytes;
            let sub_padded_bytes = total_rows * (row_pitch as u64);
            let offset = cursor;
            cursor += sub_exact_bytes;
            subs.push(PcSubresourceFootprint {
                slice: s,
                mip: m,
                offset,
                fp_width,
                fp_height,
                fp_depth,
                row_pitch,
                num_rows,
                row_size_bytes,
                sub_exact_bytes,
                sub_padded_bytes,
            });
        }
    }

    Ok(PcLinearFootprints {
        dim,
        base_width: base_w,
        base_height: base_h,
        base_depth: base_d,
        slices,
        mips,
        format,
        subs,
        total_bytes: cursor,
    })
}

/// Aligns a PC v2 4 KiB non-sparse texture (or bit59 level) byte length matching RAGE `0x051fb95c`:
/// 4 KiB aligned, upgrading to 64 KiB alignment at `>= 0x18001` bytes.
pub fn align_pc_v2_4kb_span(copyable_total_bytes: u64) -> usize {
    let mut sz = (copyable_total_bytes.max(4096) + 4095) & !4095;
    if sz >= 0x18001 {
        sz = (sz + 65535) & !65535;
    }
    sz as usize
}

/// One canonical streaming slot inside a 64 KiB sparse slice on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskSlotRange {
    /// `0..canon_num_std` for standard mips (finest=0..coarsest=canon_num_std-1);
    /// `canon_num_std` for packed tail (if `canon_num_packed > 0`).
    pub slot_idx: usize,
    /// Byte offset inside one slice (64 KiB aligned; tail is always at `0`).
    pub off_in_slice: usize,
    /// Byte size per slice (exact multiple of 64 KiB).
    pub bytes_per_slice: usize,
    /// Inclusive first mip stored in this slot.
    pub mip_start: u32,
    /// Exclusive end mip stored in this slot (`mip_start + 1` for std, `mips` for tail).
    pub mip_end: u32,
}

/// One RAGE `level-entry-major` streaming entry on disk for multi-slice 64 KiB arrays
/// (exact match to RAGE `0x051fbbd4..0x051fbcdb` + `0x043c4850`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArrayDiskEntry {
    /// `0` = finest entry, `len - 1` = coarsest entry (`off_in_slice == 0`).
    pub entry_idx: usize,
    /// Slice-local byte offset (`64 KiB` aligned).
    pub off_in_slice: usize,
    /// Bytes per slice in this entry (`64 KiB` aligned).
    pub part_bytes_per_slice: usize,
    /// Relative byte offset from texture `u_off` on disk (`off_in_slice * slices`).
    pub disk_rel_off: usize,
    /// Total contiguous bytes across all slices on disk (`part_bytes_per_slice * slices`).
    pub disk_total_bytes: usize,
    /// Inclusive first mip covered by this entry.
    pub mip_start: u32,
    /// Exclusive end mip covered by this entry.
    pub mip_end: u32,
}

/// Complete, pure, adapter-independent PC Native v2 64 KiB sparse disk layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcV2SparseDiskLayout {
    pub dim: PcTexDim,
    pub width: u32,
    pub height: u32,
    pub depth_or_array: u32,
    pub slices: u32,
    pub mips: u32,
    pub format: u32,
    pub tile_shape: (u32, u32, u32),
    pub linear: PcLinearFootprints,
    pub canon_num_std: u32,
    pub canon_num_packed: u32,
    pub canon_std_w_tiles: Vec<u32>,
    pub canon_std_h_tiles: Vec<u32>,
    pub canon_std_d_tiles: Vec<u32>,
    pub pc_packed_linear_bytes: u64,
    pub pc_packed_pages_64k: u32,
    pub pc_std_mip_pages_64k: Vec<u32>,
    pub pc_slice_pages_64k: u32,
    pub pc_total_pages_64k: u32,
    pub slice_bytes: usize,
    pub total_bytes: usize,
    pub tail_bytes: usize,
    /// Byte offset inside each slice for mip `m in 0..mips`.
    pub mip_off_in_slice: Vec<usize>,
    /// Canonical disk slots: `0..canon_num_std` plus optional tail slot at index `canon_num_std`.
    pub canon_slots: Vec<DiskSlotRange>,
    /// RAGE `level-entry-major` disk entries (partitioning `[0..slice_bytes)` with zero overlap/gap).
    pub disk_entries: Vec<ArrayDiskEntry>,
    pub slots_needed: u32,
    pub max_w_tiles: u32,
    pub max_h_tiles: u32,
    pub max_start_tile: u32,
    pub max_mip_pages: u32,
    pub std_mip_exceeds_tile_grid: bool,
}

/// Validates that `(off_in_slice, part_bytes)` entries partition `[0..slice_bytes)` with zero overlaps and zero gaps.
pub fn validate_disjoint_full_coverage(
    entries: &[(usize, usize)],
    slice_bytes: usize,
) -> Result<(), LayoutReject> {
    if entries.is_empty() {
        return Err(LayoutReject::OverlappingOrGappedDiskEntries {
            detail: "empty entry list".to_string(),
        });
    }
    let mut sorted: Vec<(usize, usize)> = entries.to_vec();
    sorted.sort_by_key(|&(off, _)| off);
    let mut cursor = 0usize;
    for (i, &(off, len)) in sorted.iter().enumerate() {
        if len == 0 {
            return Err(LayoutReject::OverlappingOrGappedDiskEntries {
                detail: format!("entry[{i}] has zero length at off={off}"),
            });
        }
        if off < cursor {
            return Err(LayoutReject::OverlappingOrGappedDiskEntries {
                detail: format!("overlap at entry[{i}]: off={off} < prev_end={cursor}"),
            });
        }
        if off > cursor {
            return Err(LayoutReject::OverlappingOrGappedDiskEntries {
                detail: format!("gap at entry[{i}]: off={off} > prev_end={cursor}"),
            });
        }
        cursor = off
            .checked_add(len)
            .ok_or_else(|| LayoutReject::OverlappingOrGappedDiskEntries {
                detail: format!("entry[{i}] integer overflow off={off} len={len}"),
            })?;
    }
    if cursor != slice_bytes {
        return Err(LayoutReject::OverlappingOrGappedDiskEntries {
            detail: format!("coverage end {cursor} != slice_bytes {slice_bytes}"),
        });
    }
    Ok(())
}

/// Computes the canonical, adapter-independent PC Native v2 64 KiB sparse disk layout
/// using the canonical `(m0 = canon_packed, m1 = canon_std)` split (no ETPF `lo` merge).
/// Used by runtime `SparseTilingInfo` (`0x003441f0`) and slice-major staging paths.
pub fn compute_pc_v2_sparse_canonical_layout(
    desc: &PcTexDesc,
) -> Result<PcV2SparseDiskLayout, LayoutReject> {
    compute_pc_v2_sparse_disk_layout_inner(desc, None)
}

/// Computes the canonical, adapter-independent PC Native v2 64 KiB sparse disk layout.
///
/// Takes ZERO GPU/device parameters. Rejects ANY boundary violation or unsupported shape
/// explicitly (no silent clamping, zero-filling, or legacy fallback).
pub fn compute_pc_v2_sparse_disk_layout(
    desc: &PcTexDesc,
    lo: u64,
) -> Result<PcV2SparseDiskLayout, LayoutReject> {
    let m0 = ((lo >> 28) & 0xF) as u32;
    let m1 = ((lo >> 32) & 0x7) as u32;
    compute_pc_v2_sparse_disk_layout_inner(desc, Some((m0, m1)))
}

fn compute_pc_v2_sparse_disk_layout_inner(
    desc: &PcTexDesc,
    etpf_m0_m1: Option<(u32, u32)>,
) -> Result<PcV2SparseDiskLayout, LayoutReject> {
    let tile_shape = d3d12_standard_tile_shape(desc.dimension, desc.format)?;
    let (tile_w, tile_h, tile_d) = tile_shape;
    let linear = compute_pc_copyable_footprints(
        desc.dimension,
        desc.width,
        desc.height,
        desc.depth_or_array,
        desc.mips,
        desc.format,
    )?;
    let slices = linear.slices;
    let mips = linear.mips;
    let base_w = linear.base_width;
    let base_h = linear.base_height;
    let base_d = linear.base_depth;

    let mut canon_std = 0u32;
    for m in 0..mips {
        let mw = (base_w >> m).max(1);
        let mh = if desc.dimension == PcTexDim::Tex1d {
            1
        } else {
            (base_h >> m).max(1)
        };
        let md = if desc.dimension == PcTexDim::Tex3d {
            (base_d >> m).max(1)
        } else {
            1
        };
        let exceeds_tile = match desc.dimension {
            PcTexDim::Tex1d => mw >= tile_w,
            PcTexDim::Tex2d => mw >= tile_w || mh >= tile_h,
            PcTexDim::Tex3d => mw >= tile_w || mh >= tile_h || md >= tile_d,
        };
        if exceeds_tile {
            canon_std = m + 1;
        } else {
            break;
        }
    }
    let canon_packed = mips - canon_std;
    let slots_needed = canon_std + u32::from(canon_packed > 0);
    if slots_needed > RAGE_MAX_SPARSE_SLOTS {
        return Err(LayoutReject::TooManySlots {
            slots_needed,
            max_slots: RAGE_MAX_SPARSE_SLOTS,
        });
    }

    let mut mip_off_in_slice = vec![0usize; mips as usize];
    let mut tail_cursor = 0u64;
    for m in canon_std..mips {
        tail_cursor = (tail_cursor + D3D12_SUBRESOURCE_PLACEMENT_ALIGN - 1)
            & !(D3D12_SUBRESOURCE_PLACEMENT_ALIGN - 1);
        mip_off_in_slice[m as usize] = tail_cursor as usize;
        tail_cursor += linear.slice0_sub(m).sub_exact_bytes;
    }
    let pc_packed_linear_bytes = if canon_packed > 0 {
        (tail_cursor + D3D12_SUBRESOURCE_PLACEMENT_ALIGN - 1)
            & !(D3D12_SUBRESOURCE_PLACEMENT_ALIGN - 1)
    } else {
        0
    };
    let pc_packed_pages_64k = if canon_packed > 0 {
        let pages = pc_packed_linear_bytes.div_ceil(PC_SPARSE_TILE_BYTES as u64);
        if pages > RAGE_MAX_U8_TILES as u64 {
            return Err(LayoutReject::PackedPagesOverflow {
                packed_pages: pages.min(u32::MAX as u64) as u32,
            });
        }
        pages as u32
    } else {
        0
    };
    let tail_bytes = (pc_packed_pages_64k as usize) * PC_SPARSE_TILE_BYTES;

    let mut canon_std_w_tiles = Vec::with_capacity(canon_std as usize);
    let mut canon_std_h_tiles = Vec::with_capacity(canon_std as usize);
    let mut canon_std_d_tiles = Vec::with_capacity(canon_std as usize);
    let mut pc_std_mip_pages_64k = Vec::with_capacity(canon_std as usize);
    let mut max_w_tiles = 0u32;
    let mut max_h_tiles = 0u32;
    let mut max_mip_pages = 0u32;
    let mut std_mip_exceeds_tile_grid = false;

    for m in 0..canon_std {
        let mw = (base_w >> m).max(1);
        let mh = if desc.dimension == PcTexDim::Tex1d {
            1
        } else {
            (base_h >> m).max(1)
        };
        let md = if desc.dimension == PcTexDim::Tex3d {
            (base_d >> m).max(1)
        } else {
            1
        };
        let wt = mw.div_ceil(tile_w).max(1);
        let ht = mh.div_ceil(tile_h).max(1);
        let dt = md.div_ceil(tile_d).max(1);
        let eff_w = if desc.dimension == PcTexDim::Tex3d && dt > 1 {
            wt * dt
        } else {
            wt
        };
        if eff_w > RAGE_MAX_U8_TILES {
            return Err(LayoutReject::WidthTilesOverflow {
                mip: m,
                eff_w_tiles: eff_w,
            });
        }
        if ht > RAGE_MAX_U8_TILES {
            return Err(LayoutReject::HeightTilesOverflow { mip: m, h_tiles: ht });
        }
        let tile_grid = (wt as u64) * (ht as u64) * (dt as u64);
        let sub_bytes = linear.slice0_sub(m).sub_exact_bytes;
        let pc_need = sub_bytes.div_ceil(PC_SPARSE_TILE_BYTES as u64);
        if pc_need > tile_grid {
            std_mip_exceeds_tile_grid = true;
        }
        let pages = tile_grid.max(pc_need);
        if pages > RAGE_MAX_4KB_U16_TILES as u64 {
            return Err(LayoutReject::MipPagesOverflow {
                mip: m,
                mip_pages: pages.min(u32::MAX as u64) as u32,
            });
        }
        canon_std_w_tiles.push(wt);
        canon_std_h_tiles.push(ht);
        canon_std_d_tiles.push(dt);
        pc_std_mip_pages_64k.push(pages as u32);
        max_w_tiles = max_w_tiles.max(eff_w);
        max_h_tiles = max_h_tiles.max(ht);
        max_mip_pages = max_mip_pages.max(pages as u32);
    }

    // Place standard mips in exact RAGE tail-first order: tail at 0, coarsest..finest above.
    let mut cur_tile = pc_packed_pages_64k as u64;
    let mut max_start_tile = 0u32;
    let mut std_entry_sizes = vec![0usize; canon_std as usize];
    for m in (0..canon_std).rev() {
        if cur_tile > RAGE_MAX_4KB_U16_TILES as u64 {
            return Err(LayoutReject::StartTileOverflow {
                mip: m,
                start_tile: cur_tile.min(u32::MAX as u64) as u32,
            });
        }
        max_start_tile = max_start_tile.max(cur_tile as u32);
        mip_off_in_slice[m as usize] = (cur_tile as usize) * PC_SPARSE_TILE_BYTES;
        let pages = pc_std_mip_pages_64k[m as usize] as u64;
        std_entry_sizes[m as usize] = (pages as usize) * PC_SPARSE_TILE_BYTES;
        cur_tile += pages;
    }
    if cur_tile > RAGE_MAX_4KB_U16_TILES as u64 {
        return Err(LayoutReject::SliceTilesOverflow {
            slice_tiles: cur_tile.min(u32::MAX as u64) as u32,
        });
    }
    let pc_slice_pages_64k = cur_tile as u32;
    let total_pages_u64 = cur_tile * (slices as u64);
    if total_pages_u64 > RAGE_MAX_TOTAL_TILES as u64 {
        return Err(LayoutReject::TotalTilesOverflow {
            total_tiles: total_pages_u64.min(u32::MAX as u64) as u32,
        });
    }
    let pc_total_pages_64k = total_pages_u64 as u32;
    let slice_bytes = (pc_slice_pages_64k as usize) * PC_SPARSE_TILE_BYTES;
    let total_bytes = (pc_total_pages_64k as usize) * PC_SPARSE_TILE_BYTES;

    let mut canon_slots = Vec::with_capacity(slots_needed as usize);
    for m in 0..canon_std {
        canon_slots.push(DiskSlotRange {
            slot_idx: m as usize,
            off_in_slice: mip_off_in_slice[m as usize],
            bytes_per_slice: std_entry_sizes[m as usize],
            mip_start: m,
            mip_end: m + 1,
        });
    }
    if canon_packed > 0 {
        canon_slots.push(DiskSlotRange {
            slot_idx: canon_std as usize,
            off_in_slice: 0,
            bytes_per_slice: tail_bytes,
            mip_start: canon_std,
            mip_end: mips,
        });
    }
    let canon_pairs: Vec<(usize, usize)> = canon_slots
        .iter()
        .map(|s| (s.off_in_slice, s.bytes_per_slice))
        .collect();
    validate_disjoint_full_coverage(&canon_pairs, slice_bytes)?;

    // Build RAGE level-entry table identical to 0x051fbbd4..0x051fbcdb (strictly fail-closed).
    let (m0, m1) = etpf_m0_m1.unwrap_or((canon_packed, canon_std));
    if m1 > canon_std {
        return Err(LayoutReject::M1ExceedsCanonStd { m1, canon_std });
    }
    // Each entry tracks (off_in_slice, part_bytes, mip_start, mip_end)
    let mut raw_entries: Vec<(usize, usize, u32, u32)> = canon_slots
        .iter()
        .map(|s| (s.off_in_slice, s.bytes_per_slice, s.mip_start, s.mip_end))
        .collect();
    let mut cl = canon_std as usize;
    while (m1 as usize) < cl && cl > 0 {
        if cl >= raw_entries.len() {
            cl -= 1;
            continue;
        }
        let dl = cl - 1;
        raw_entries[dl] = (
            raw_entries[cl].0,
            raw_entries[dl].1 + raw_entries[cl].1,
            raw_entries[dl].2,
            raw_entries[cl].3,
        );
        cl = dl;
    }
    let entry_count = (m1 as usize) + usize::from(m0 > 0);
    if entry_count == 0 || entry_count > raw_entries.len() {
        return Err(LayoutReject::InvalidDiskEntryCount {
            entry_count,
            available: raw_entries.len(),
        });
    }
    raw_entries.truncate(entry_count);
    let entry_pairs: Vec<(usize, usize)> = raw_entries.iter().map(|e| (e.0, e.1)).collect();
    validate_disjoint_full_coverage(&entry_pairs, slice_bytes)?;

    let slices_usize = slices as usize;
    let disk_entries: Vec<ArrayDiskEntry> = raw_entries
        .into_iter()
        .enumerate()
        .map(|(entry_idx, (off_in_slice, part_bytes_per_slice, mip_start, mip_end))| {
            ArrayDiskEntry {
                entry_idx,
                off_in_slice,
                part_bytes_per_slice,
                disk_rel_off: off_in_slice * slices_usize,
                disk_total_bytes: part_bytes_per_slice * slices_usize,
                mip_start,
                mip_end,
            }
        })
        .collect();

    Ok(PcV2SparseDiskLayout {
        dim: desc.dimension,
        width: desc.width,
        height: desc.height,
        depth_or_array: desc.depth_or_array,
        slices,
        mips,
        format: desc.format,
        tile_shape,
        linear,
        canon_num_std: canon_std,
        canon_num_packed: canon_packed,
        canon_std_w_tiles,
        canon_std_h_tiles,
        canon_std_d_tiles,
        pc_packed_linear_bytes,
        pc_packed_pages_64k,
        pc_std_mip_pages_64k,
        pc_slice_pages_64k,
        pc_total_pages_64k,
        slice_bytes,
        total_bytes,
        tail_bytes,
        mip_off_in_slice,
        canon_slots,
        disk_entries,
        slots_needed,
        max_w_tiles,
        max_h_tiles,
        max_start_tile,
        max_mip_pages,
        std_mip_exceeds_tile_grid,
    })
}

/// Pure encoder of RAGE's 32-byte `SparseTilingInfo` struct (`0x003441f0` -> `0x051fbbae..0x051fbc51`)
/// directly from `PcV2SparseDiskLayout` (ZERO `tex_layout`, ZERO GPU calls, ZERO silent clamping).
///
/// Binary layout matches `0x003442a6..0x00344382`:
/// - `slots[0..6]` (`+0x00..+0x18`, `u32[6]`):
///   - standard slot `m in 0..canon_num_std`: `(h_tiles << 24) | (eff_w_tiles << 16) | start_tile`
///   - packed tail slot at `canon_num_std` (if `canon_num_packed > 0`): `(1 << 24) | (packed_pages << 16) | 0`
/// - `+0x18` (`u8`): `total_mips` (`canon_num_std + canon_num_packed`)
/// - `+0x19` (`u8`): `canon_num_std`
/// - `+0x1a` (`u16`): `pc_total_pages_64k` (`total_tiles`)
/// - `+0x1c` (`u16`): `pc_slice_pages_64k` (`tiles_per_slice`)
/// - `+0x1e` (`u16`): `slices` (`array_slices`, `1` for 3D)
pub fn encode_pc_v2_sparse_tiling_info_32b(
    layout: &PcV2SparseDiskLayout,
) -> Result<[u8; 32], LayoutReject> {
    if layout.slots_needed > RAGE_MAX_SPARSE_SLOTS {
        return Err(LayoutReject::TooManySlots {
            slots_needed: layout.slots_needed,
            max_slots: RAGE_MAX_SPARSE_SLOTS,
        });
    }
    if layout.pc_slice_pages_64k > RAGE_MAX_4KB_U16_TILES {
        return Err(LayoutReject::SliceTilesOverflow {
            slice_tiles: layout.pc_slice_pages_64k,
        });
    }
    if layout.pc_total_pages_64k > RAGE_MAX_TOTAL_TILES {
        return Err(LayoutReject::TotalTilesOverflow {
            total_tiles: layout.pc_total_pages_64k,
        });
    }
    if layout.pc_packed_pages_64k > RAGE_MAX_U8_TILES {
        return Err(LayoutReject::PackedPagesOverflow {
            packed_pages: layout.pc_packed_pages_64k,
        });
    }
    let mut out = [0u8; 32];
    let total_m = layout.canon_num_std + layout.canon_num_packed;
    out[0x18] = total_m as u8;
    out[0x19] = layout.canon_num_std as u8;
    out[0x1a..0x1c].copy_from_slice(&(layout.pc_total_pages_64k as u16).to_le_bytes());
    out[0x1c..0x1e].copy_from_slice(&(layout.pc_slice_pages_64k as u16).to_le_bytes());
    out[0x1e..0x20].copy_from_slice(&(layout.slices as u16).to_le_bytes());

    let mut sum_std_tiles = 0u32;
    for m in 0..layout.canon_num_std {
        let mi = m as usize;
        let wt = layout.canon_std_w_tiles[mi];
        let ht = layout.canon_std_h_tiles[mi];
        let dt = layout.canon_std_d_tiles[mi];
        let eff_w = if layout.dim == PcTexDim::Tex3d && dt > 1 {
            wt * dt
        } else {
            wt
        };
        if eff_w > RAGE_MAX_U8_TILES {
            return Err(LayoutReject::WidthTilesOverflow {
                mip: m,
                eff_w_tiles: eff_w,
            });
        }
        if ht > RAGE_MAX_U8_TILES {
            return Err(LayoutReject::HeightTilesOverflow { mip: m, h_tiles: ht });
        }
        let expected_pages = layout.pc_std_mip_pages_64k[mi];
        if eff_w.saturating_mul(ht) != expected_pages {
            return Err(LayoutReject::MipPagesOverflow {
                mip: m,
                mip_pages: expected_pages,
            });
        }
        let start_tile = (layout.mip_off_in_slice[mi] / PC_SPARSE_TILE_BYTES) as u32;
        if start_tile > RAGE_MAX_4KB_U16_TILES {
            return Err(LayoutReject::StartTileOverflow { mip: m, start_tile });
        }
        sum_std_tiles = sum_std_tiles.saturating_add(expected_pages);
        let packed = ((ht & 0xFF) << 24) | ((eff_w & 0xFF) << 16) | (start_tile & 0xFFFF);
        out[mi * 4..mi * 4 + 4].copy_from_slice(&packed.to_le_bytes());
    }
    if layout.canon_num_packed > 0 {
        let tail_slot = layout.canon_num_std as usize;
        let packed_t = layout.pc_packed_pages_64k;
        if sum_std_tiles.saturating_add(packed_t) != layout.pc_slice_pages_64k {
            return Err(LayoutReject::SliceTilesOverflow {
                slice_tiles: layout.pc_slice_pages_64k,
            });
        }
        out[tail_slot * 4 + 2] = packed_t as u8;
        out[tail_slot * 4 + 3] = 1;
    } else if sum_std_tiles != layout.pc_slice_pages_64k {
        return Err(LayoutReject::SliceTilesOverflow {
            slice_tiles: layout.pc_slice_pages_64k,
        });
    }
    Ok(out)
}

/// Finds the smallest entry in `PC_V2_GLOBAL_LUT32[1..29]` that is `>= required_bytes`.
///
/// Every entry in `1..29` is 4 KiB aligned AND strictly 64 KiB aligned whenever `>= 0x18001`,
/// ensuring Cat B (`bit59=1`) self-contained multi-LOD cubemaps never need per-pack LUT drift
/// and always satisfy RAGE's 64 KiB alignment invariant.
pub fn pc_v2_bit59_lut_ceil(required_bytes: usize) -> Result<(usize, usize), LayoutReject> {
    if required_bytes == 0 {
        return Err(LayoutReject::Bit59LutTableFull { required_bytes: 0 });
    }
    let mut best: Option<(usize, usize)> = None;
    for (i, &v) in PC_V2_GLOBAL_LUT32.iter().enumerate().take(29).skip(1) {
        if v >= required_bytes && best.map_or(true, |(_, bv)| v < bv) {
            best = Some((i, v));
        }
    }
    best.ok_or(LayoutReject::Bit59LutTableFull { required_bytes })
}

/// Finds the exact slot `1..32` in `pc_lut32` matching `required_bytes` (never uses slot 0).
pub fn pc_v2_exact_lut_index(
    pc_lut32: &[usize; 32],
    required_bytes: usize,
) -> Result<usize, LayoutReject> {
    if required_bytes == 0 {
        return Err(LayoutReject::Bit59LutTableFull { required_bytes: 0 });
    }
    pc_lut32
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, v)| **v == required_bytes)
        .map(|(i, _)| i)
        .ok_or(LayoutReject::Bit59LutTableFull { required_bytes })
}

/// Pure PC v2 `bit59=1` multi-LOD 4 KiB level layout (strictly validates LUT32 against PC footprints).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcV2Bit59Level {
    pub level_idx: usize,
    pub mip_shift: u32,
    pub lut_idx: usize,
    pub rel_off: usize,
    pub disk_len: usize,
    pub desc: PcTexDesc,
    pub linear: PcLinearFootprints,
}

pub fn compute_pc_v2_bit59_levels(
    desc: &PcTexDesc,
    lo: u64,
    hi: u64,
    pc_lut32: &[usize; 32],
) -> Result<(Vec<PcV2Bit59Level>, usize), LayoutReject> {
    let m0 = ((lo >> 28) & 0xF) as u32;
    let m1 = ((lo >> 32) & 0x7) as u32;
    let entry_count = (m1 + u32::from(m0 > 0)) as usize;
    if !(1..=4).contains(&entry_count) {
        return Err(LayoutReject::Bit59InvalidEntryCount(entry_count));
    }
    let mut levels = Vec::with_capacity(entry_count);
    let mut rel_off = 0usize;
    for k in 0..entry_count {
        let lut_idx = ((hi >> (21 + 5 * k)) & 0x1F) as usize;
        let lut_bytes = pc_lut32[lut_idx];
        let mip_shift = (entry_count - 1 - k) as u32;
        if mip_shift >= desc.mips {
            return Err(LayoutReject::Bit59InvalidMipShift {
                mip_shift,
                mips: desc.mips,
            });
        }
        let sh_desc = PcTexDesc {
            dimension: desc.dimension,
            width: (desc.width >> mip_shift).max(1),
            height: (desc.height >> mip_shift).max(1),
            depth_or_array: desc.depth_or_array,
            mips: desc.mips - mip_shift,
            format: desc.format,
            samples: 1,
        };
        let linear = compute_pc_copyable_footprints(
            sh_desc.dimension,
            sh_desc.width,
            sh_desc.height,
            sh_desc.depth_or_array,
            sh_desc.mips,
            sh_desc.format,
        )?;
        let required_bytes = align_pc_v2_4kb_span(linear.total_bytes);
        let (_exp_idx, exp_lut_bytes) = pc_v2_bit59_lut_ceil(required_bytes)?;
        if lut_bytes == 0 || lut_bytes != exp_lut_bytes {
            return Err(LayoutReject::Bit59LutMismatch {
                level_idx: k,
                lut_idx,
                lut_bytes,
                required_bytes: exp_lut_bytes,
            });
        }
        levels.push(PcV2Bit59Level {
            level_idx: k,
            mip_shift,
            lut_idx,
            rel_off,
            disk_len: lut_bytes,
            desc: sh_desc,
            linear,
        });
        rel_off += lut_bytes;
    }
    Ok((levels, rel_off))
}

/// Pure, `(m0, m1)`-independent coarsest-to-finest PC Native v2 layout for ALL single-slice
/// 4 KiB `bit59=0` `.ttpf` textures (both Cat C single-level and Cat D multi-level streaming).
///
/// Layout invariants (ZERO Xbox/addrlib rules, ZERO GPU queries, ZERO `(m0, m1)` runtime dependency):
/// - Tail mips `3..mips` (when `mips > 3`): packed sequentially at `offset = 0` with standard D3D12
///   `256B RowPitch + 512B` subresource placement, followed by `4 KiB` alignment (`tail_bytes`).
/// - Top mips `m` in `(0..mips.min(3)).rev()` (`mip 2`, `mip 1`, `mip 0`): each placed at a
///   `4 KiB`-aligned offset with exact D3D12 `256B RowPitch`, padded up to `4 KiB`.
/// - Because every Cat D streaming split (`m1 in {1, 3}`) cuts ONLY at `mip 2`, `mip 1`, or `mip 0`,
///   every streaming level `k = 0..entry_count` is an EXACT `4 KiB`-aligned contiguous range starting
///   at `0`, and `total_bytes == sum(level_bytes)` identically for both Cat C and Cat D!
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcV2FourKbCoarsestLayout {
    pub dim: PcTexDim,
    pub width: u32,
    pub height: u32,
    pub depth_or_array: u32,
    pub mips: u32,
    pub format: u32,
    /// Standard D3D12 `GetCopyableFootprints` per-mip metadata (`subs[m]` holds mip `m` pitch/rows/exact).
    pub linear: PcLinearFootprints,
    /// Exact byte offset of each mip `0..mips` inside the coarsest-first 4 KiB `.ttpf` buffer.
    pub mip_off: Vec<usize>,
    /// 4 KiB-aligned byte length of the coarsest tail block (`mips 3..mips`; `0` if `mips <= 3`).
    pub tail_bytes: usize,
    /// Total 4 KiB-aligned disk & Pool1 virtual buffer size (`== sum(Cat D LUT levels)`).
    pub total_bytes: usize,
}

impl PcV2FourKbCoarsestLayout {
    /// Exact committed byte span `[0 .. resident_bytes(first_mip))` guaranteed to contain all
    /// mips `first_mip..mips` in coarsest-first order.
    pub fn resident_bytes(&self, first_mip: u32) -> usize {
        if self.mips == 0 || first_mip == 0 {
            return self.total_bytes;
        }
        let fm = first_mip.min(self.mips.saturating_sub(1));
        match fm {
            1 => self.mip_off[0],
            2 => self.mip_off[1],
            _ => self.tail_bytes,
        }
    }
}

pub fn compute_pc_v2_4kb_coarsest_layout(
    desc: &PcTexDesc,
) -> Result<PcV2FourKbCoarsestLayout, LayoutReject> {
    let slices = if desc.dimension == PcTexDim::Tex3d {
        1
    } else {
        desc.depth_or_array
    };
    if slices != 1 || desc.mips == 0 {
        return Err(LayoutReject::InvalidExtent {
            width: desc.width,
            height: desc.height,
            depth_or_array: desc.depth_or_array,
            mips: desc.mips,
        });
    }
    let linear = compute_pc_copyable_footprints(
        desc.dimension,
        desc.width,
        desc.height,
        desc.depth_or_array,
        desc.mips,
        desc.format,
    )?;
    let mips = desc.mips as usize;
    let mut mip_off = vec![0usize; mips];
    let mut cursor = 0usize;
    if mips > 3 {
        for m in 3..mips {
            if cursor != 0 {
                cursor = (cursor + (D3D12_SUBRESOURCE_PLACEMENT_ALIGN as usize - 1))
                    & !(D3D12_SUBRESOURCE_PLACEMENT_ALIGN as usize - 1);
            }
            mip_off[m] = cursor;
            cursor = cursor.saturating_add(linear.subs[m].sub_exact_bytes as usize);
        }
        cursor = align_pc_v2_4kb_span(cursor as u64);
    }
    let tail_bytes = cursor;
    let top_count = mips.min(3);
    for m in (0..top_count).rev() {
        mip_off[m] = cursor;
        cursor = cursor.saturating_add(align_pc_v2_4kb_span(linear.subs[m].sub_exact_bytes));
    }
    Ok(PcV2FourKbCoarsestLayout {
        dim: desc.dimension,
        width: desc.width,
        height: desc.height,
        depth_or_array: desc.depth_or_array,
        mips: desc.mips,
        format: desc.format,
        linear,
        mip_off,
        tail_bytes,
        total_bytes: cursor,
    })
}

/// One streaming level of a Cat D (`4 KiB bit59=0 has_lut=1`) texture inside `PcV2FourKbCoarsestLayout`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcV2FourKbStreamLevel {
    pub level_idx: usize,
    pub lut_idx: usize,
    pub rel_off: usize,
    pub disk_len: usize,
    pub mip_start: u32,
    pub mip_end: u32,
}

/// Plans Cat D streaming levels and computes the exact `hi` LUT bits `[21..41]` using `pc_lut32`.
pub fn plan_pc_v2_4kb_streaming_levels(
    layout: &PcV2FourKbCoarsestLayout,
    lo: u64,
    pc_lut32: &[usize; 32],
) -> Result<(Vec<PcV2FourKbStreamLevel>, u64), LayoutReject> {
    let m0 = ((lo >> 28) & 0xF) as u32;
    let m1 = ((lo >> 32) & 0x7) as u32;
    if m0 + m1 != layout.mips || m1 > 3 {
        return Err(LayoutReject::InvalidExtent {
            width: layout.width,
            height: layout.height,
            depth_or_array: layout.depth_or_array,
            mips: m0 + m1,
        });
    }
    let entry_count = (m1 + u32::from(m0 > 0)) as usize;
    if !(1..=4).contains(&entry_count) {
        return Err(LayoutReject::Bit59InvalidEntryCount(entry_count));
    }
    let mut bounds = Vec::with_capacity(entry_count + 1);
    bounds.push(0usize);
    for k in 1..entry_count {
        let mi = entry_count - 1 - k;
        bounds.push(layout.mip_off[mi]);
    }
    bounds.push(layout.total_bytes);

    let mut levels = Vec::with_capacity(entry_count);
    let mut hi_lut_bits = 0u64;
    for k in 0..entry_count {
        let rel_off = bounds[k];
        let end_off = bounds[k + 1];
        if end_off <= rel_off || rel_off % 4096 != 0 || (end_off - rel_off) % 4096 != 0 {
            return Err(LayoutReject::OverlappingOrGappedDiskEntries {
                detail: format!(
                    "4kb stream level[{k}] invalid bounds [{rel_off:#x}..{end_off:#x})"
                ),
            });
        }
        let disk_len = end_off - rel_off;
        let lut_idx = pc_v2_exact_lut_index(pc_lut32, disk_len)?;
        hi_lut_bits |= ((lut_idx as u64) & 0x1F) << (21 + 5 * k);
        let (mip_start, mip_end) = if k == 0 && m0 > 0 {
            (m1, layout.mips)
        } else {
            let mi = (entry_count - 1 - k) as u32;
            (mi, mi + 1)
        };
        levels.push(PcV2FourKbStreamLevel {
            level_idx: k,
            lut_idx,
            rel_off,
            disk_len,
            mip_start,
            mip_end,
        });
    }
    Ok((levels, hi_lut_bits))
}

/// Computes exact PC Native v2 `lo[56..59]` (`small_pool_max_level`) and `hi[53..57]`
/// (Pool1 4 KiB base slack offset `[entry + 0x30]`) for a Cat D (`bit59=0 has_lut=1`) 4 KiB texture.
///
/// Exact `snap.exe` invariants (`0x051fb8c0`, `0x051fb96b`, `0x0221ba07`, `0x043c49df`, `0x043c4e4d`):
/// 1. If `total_bytes < 0x18001` (<= 96 KiB), `[entry + 0x2c]` is NOT rounded to 64 KiB, so entering
///    64 KiB `Pool1_alloc` (`0x0221ba07: shr rax, 16`) would under-allocate! Raise `sw = n_levels`
///    so all streaming levels stay in the non-virtual small allocator (`0x04fd2840`) and set `hi[53..57] = 0`.
/// 2. If `total_bytes >= 0x18001` and `sw < n_levels`, Pool1 allocates `alloc_sz = align_up_64k(total_bytes)`
///    and sets `ext_ptr = pool_base + hi[53..57] * 4096`. Setting `hi[53..57] = (alloc_sz - total_bytes) >> 12`
///    aligns the end of the finest mip to `pool_base + alloc_sz` and keeps every reachable Pool1
///    `vmem_commit_pages` (`0x043c49df`) and `vmem_decommit` (`0x043c4e4d`) strictly in-bounds.
/// 3. If `sw >= n_levels`, Pool1 is never entered; `hi[53..57] = 0`.
pub fn compute_pc_v2_4kb_pool1_meta(total_bytes: usize, orig_lo: u64, n_levels: usize) -> (u64, u64) {
    let orig_sw = ((orig_lo >> 56) & 0x7) as usize;
    let new_sw = if total_bytes < RAGE_POOL1_MIN_BYTES && orig_sw < n_levels {
        n_levels
    } else {
        orig_sw
    };
    let v2_lo = (orig_lo & !ETPF_LO_SMALL_POOL_LV_MASK) | (((new_sw as u64) & 0x7) << 56);
    let base_off_4k: u64 = if new_sw < n_levels {
        let alloc_sz = (total_bytes + 0xFFFF) & !0xFFFF;
        (((alloc_sz - total_bytes) >> 12) & 0xF) as u64
    } else {
        0
    };
    (v2_lo, base_off_4k << 53)
}

/// Validates a cooked Cat D (`4 KiB bit59=0 has_lut=1`) descriptor's `hi` LUT bits `[21..41]`,
/// `lo[56..59]` (`small_pool_max_level`), `hi[53..57]` (Pool1 base slack), and every reachable
/// Pool1 `vmem_commit_pages` / `vmem_decommit` page transition strictly against `PcV2FourKbCoarsestLayout`.
pub fn compute_pc_v2_4kb_streaming_levels(
    layout: &PcV2FourKbCoarsestLayout,
    lo: u64,
    hi: u64,
    pc_lut32: &[usize; 32],
) -> Result<Vec<PcV2FourKbStreamLevel>, LayoutReject> {
    let (planned, _) = plan_pc_v2_4kb_streaming_levels(layout, lo, pc_lut32)?;
    let mut out = Vec::with_capacity(planned.len());
    for lv in planned {
        let lut_idx = ((hi >> (21 + 5 * lv.level_idx)) & 0x1F) as usize;
        let lut_bytes = pc_lut32[lut_idx];
        if lut_bytes == 0 || lut_bytes != lv.disk_len {
            return Err(LayoutReject::Bit59LutMismatch {
                level_idx: lv.level_idx,
                lut_idx,
                lut_bytes,
                required_bytes: lv.disk_len,
            });
        }
        out.push(PcV2FourKbStreamLevel { lut_idx, ..lv });
    }
    let n_lv = out.len();
    let sw = ((lo >> 56) & 0x7) as usize;
    let base_off_4k = ((hi >> 53) & 0xF) as usize;
    let tot = layout.total_bytes;
    if sw < n_lv {
        if tot < RAGE_POOL1_MIN_BYTES {
            return Err(LayoutReject::OverlappingOrGappedDiskEntries {
                detail: format!(
                    "Cat D Pool1 under-min size: tot={tot:#x} < {RAGE_POOL1_MIN_BYTES:#x} with sw={sw} < n_lv={n_lv}"
                ),
            });
        }
        let alloc_sz = (tot + 0xFFFF) & !0xFFFF;
        let exp_off_4k = ((alloc_sz - tot) >> 12) & 0xF;
        if base_off_4k != exp_off_4k {
            return Err(LayoutReject::OverlappingOrGappedDiskEntries {
                detail: format!(
                    "Cat D Pool1 hi[53..57] mismatch: got={base_off_4k} ({:#x}) exp={exp_off_4k} ({:#x}) for tot={tot:#x}",
                    base_off_4k << 12,
                    exp_off_4k << 12
                ),
            });
        }
        let base_off = base_off_4k << 12;
        if base_off + tot != alloc_sz {
            return Err(LayoutReject::OverlappingOrGappedDiskEntries {
                detail: format!(
                    "Cat D Pool1 bounds mismatch: base_off={base_off:#x} + tot={tot:#x} != alloc_sz={alloc_sz:#x}"
                ),
            });
        }
        // Fail-closed proof of every reachable Pool1 commit (`0x043c49df`) and decommit (`0x043c4e4d`)!
        for edi in (sw + 1)..=n_lv {
            for ebp_raw in 0..edi {
                let s = if ebp_raw <= sw { 0 } else { ebp_raw };
                let e = edi - 1;
                let start_off = out[s].rel_off;
                let read_bytes = (out[e].rel_off + out[e].disk_len) - start_off;
                let commit_base = (base_off + start_off) & !0xFFFF;
                let commit_len = (read_bytes + 0xFFFF) & !0xFFFF;
                if commit_base + commit_len < base_off + start_off + read_bytes
                    || base_off + start_off + read_bytes > alloc_sz
                {
                    return Err(LayoutReject::OverlappingOrGappedDiskEntries {
                        detail: format!(
                            "Cat D Pool1 commit under-coverage: s={s} e={e} base_off={base_off:#x} start={start_off:#x} len={read_bytes:#x} commit=[{commit_base:#x}..+{commit_len:#x})"
                        ),
                    });
                }
            }
        }
        for old_lv in (sw + 1)..=n_lv {
            for new_lv in (sw + 1)..old_lv {
                let start_off = out[new_lv].rel_off;
                let dec_start = (start_off + 0xFFFF) & !0xFFFF;
                if dec_start < base_off + start_off {
                    return Err(LayoutReject::OverlappingOrGappedDiskEntries {
                        detail: format!(
                            "Cat D Pool1 decommit overlaps live level: new_lv={new_lv} base_off={base_off:#x} start={start_off:#x} dec_start={dec_start:#x}"
                        ),
                    });
                }
            }
        }
    } else if base_off_4k != 0 {
        return Err(LayoutReject::OverlappingOrGappedDiskEntries {
            detail: format!(
                "Cat D non-Pool1 (sw={sw} >= n_lv={n_lv}) has non-zero hi[53..57]={base_off_4k}"
            ),
        });
    }
    Ok(out)
}

/// Allocates or reuses a slot in the 32-entry `G6T2::pc_lut32` table (never uses slot 0).
#[allow(dead_code)]
pub fn alloc_pc_v2_lut_slot(
    pc_lut32: &mut [usize; 32],
    required_bytes: usize,
) -> Result<usize, LayoutReject> {
    if required_bytes == 0 {
        return Err(LayoutReject::Bit59LutTableFull { required_bytes: 0 });
    }
    if let Some(pos) = pc_lut32
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, v)| **v == required_bytes)
        .map(|(i, _)| i)
    {
        return Ok(pos);
    }
    if let Some(pos) = pc_lut32
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, v)| **v == 0)
        .map(|(i, _)| i)
    {
        pc_lut32[pos] = required_bytes;
        return Ok(pos);
    }
    Err(LayoutReject::Bit59LutTableFull { required_bytes })
}

/// Returns streaming-aligned `(rel_off, byte_len)` spans sorted ascending for RDS5 chunk splitting
/// of a PC Native v2 64 KiB sparse texture:
/// - Multi-slice arrays (`slices > 1`): RAGE `0x043c4af2..0x043c4b56` issues one RDS5 read of
///   `e.bytes_per_slice` per `(disk_entry, slice)`, and `0x04ffd669` traps (`int3`) if a
///   compressed RDS5 chunk spans more than the requested read length (`r14 < r8`). Therefore each
///   `(disk_entry, slice)` MUST be its own RDS5 chunk boundary.
/// - Single-slice (`slices == 1`): RAGE `0x043c4a47..0x043c4a7f` reads whole `canon_slots` /
///   merged `disk_entries`, so `canon_slots` boundaries satisfy `r14 >= r8` for every read.
pub fn sparse_level_chunk_spans(disk: &PcV2SparseDiskLayout) -> Result<Vec<(usize, usize)>, LayoutReject> {
    let mut spans: Vec<(usize, usize)> = if disk.slices > 1 {
        let slices = disk.slices as usize;
        let mut out = Vec::with_capacity(disk.disk_entries.len().saturating_mul(slices));
        for e in &disk.disk_entries {
            for s in 0..slices {
                out.push((
                    e.disk_rel_off + s * e.part_bytes_per_slice,
                    e.part_bytes_per_slice,
                ));
            }
        }
        out
    } else {
        disk.canon_slots
            .iter()
            .map(|s| (s.off_in_slice, s.bytes_per_slice))
            .collect()
    };
    spans.sort_by_key(|&(off, _)| off);
    validate_disjoint_full_coverage(&spans, disk.total_bytes)?;
    Ok(spans)
}

/// Pure scatter of slice-major PC linear sparse buffer into `level-entry-major` PC v2 disk order
/// (identity for `slices == 1`).
pub fn scatter_sparse_slice_major_to_disk(
    layout: &PcV2SparseDiskLayout,
    slice_major: &[u8],
) -> Result<Vec<u8>, LayoutReject> {
    if slice_major.len() != layout.total_bytes {
        return Err(LayoutReject::PayloadSizeMismatch {
            expected: layout.total_bytes,
            actual: slice_major.len(),
        });
    }
    if layout.slices == 1 {
        return Ok(slice_major.to_vec());
    }
    let mut disk = vec![0u8; layout.total_bytes];
    let slices = layout.slices as usize;
    for ent in &layout.disk_entries {
        for s in 0..slices {
            let doff = ent.disk_rel_off + s * ent.part_bytes_per_slice;
            let moff = s * layout.slice_bytes + ent.off_in_slice;
            disk[doff..doff + ent.part_bytes_per_slice]
                .copy_from_slice(&slice_major[moff..moff + ent.part_bytes_per_slice]);
        }
    }
    Ok(disk)
}

/// Pure description of a live adapter's `GetResourceTiling` result (used ONLY for VRAM residency & compatibility check).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveGpuTiling {
    pub reserved_ok: bool,
    pub num_tiles_total: u32,
    pub num_std_mips: u32,
    pub num_packed_mips: u32,
    pub packed_tiles: u32,
    pub start_tile_packed: u32,
    pub tile_w: u32,
    pub tile_h: u32,
    pub tile_d: u32,
    pub std_w_tiles: Vec<u32>,
    pub std_h_tiles: Vec<u32>,
    pub std_d_tiles: Vec<u32>,
    pub std_start_tile: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveVsCanonRelation {
    /// Hardware packed tail covers MORE mips than disk packed tail (e.g. RX 9070 `2048x2048 m=10 BC1`: live=3, canon=4).
    LiveLtCanon,
    /// Hardware standard/packed mip split equals canonical PC v2 disk split.
    LiveEqCanon,
    /// Hardware has MORE standard mips than disk (e.g. WARP `live_packed=0`, `live_std=mips`).
    LiveGtCanon,
}

impl LiveVsCanonRelation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LiveLtCanon => "live_lt_canon",
            Self::LiveEqCanon => "live_eq_canon",
            Self::LiveGtCanon => "live_gt_canon",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveGpuCompatReport {
    pub relation: LiveVsCanonRelation,
    pub live_std: u32,
    pub canon_std: u32,
    pub live_packed: u32,
    pub canon_packed: u32,
    pub live_packed_tiles: u32,
    pub disk_packed_pages_64k: u32,
    /// Mips present in hardware packed tail (`live_std..canon_std`) that live in separate disk standard slots.
    pub extra_hw_tail_mips: Range<u32>,
    pub raw_d3d_matches_canon: bool,
}

/// Validates live GPU `GetResourceTiling` against the immutable canonical PC v2 disk layout.
///
/// Notice `&PcV2SparseDiskLayout` is strictly immutable: live adapter results can NEVER modify disk layout!
pub fn validate_live_gpu_compat(
    disk: &PcV2SparseDiskLayout,
    live: &LiveGpuTiling,
) -> Result<LiveGpuCompatReport, LayoutReject> {
    if !live.reserved_ok {
        return Err(LayoutReject::LiveReservedCreateFailed);
    }
    let live_shape = (live.tile_w, live.tile_h, live.tile_d);
    if live_shape != disk.tile_shape {
        return Err(LayoutReject::LiveTileShapeMismatch {
            spec: disk.tile_shape,
            live: live_shape,
        });
    }
    if live.num_std_mips.saturating_add(live.num_packed_mips) != disk.mips {
        return Err(LayoutReject::LiveTilingInconsistent {
            detail: format!(
                "live num_std({}) + num_packed({}) != mips({})",
                live.num_std_mips, live.num_packed_mips, disk.mips
            ),
        });
    }
    if live.std_w_tiles.len() != live.num_std_mips as usize
        || live.std_h_tiles.len() != live.num_std_mips as usize
        || live.std_d_tiles.len() != live.num_std_mips as usize
    {
        return Err(LayoutReject::LiveTilingInconsistent {
            detail: format!(
                "std tile vec len ({}/{}/{}) != num_std_mips ({})",
                live.std_w_tiles.len(),
                live.std_h_tiles.len(),
                live.std_d_tiles.len(),
                live.num_std_mips
            ),
        });
    }
    if live.num_packed_mips > 0 && live.packed_tiles == 0 {
        return Err(LayoutReject::LiveTilingInconsistent {
            detail: format!(
                "live num_packed_mips={} but packed_tiles=0",
                live.num_packed_mips
            ),
        });
    }
    let common_std = live.num_std_mips.min(disk.canon_num_std) as usize;
    for m in 0..common_std {
        if live.std_w_tiles[m] != disk.canon_std_w_tiles[m]
            || live.std_h_tiles[m] != disk.canon_std_h_tiles[m]
            || live.std_d_tiles[m] != disk.canon_std_d_tiles[m]
        {
            return Err(LayoutReject::LiveTilingInconsistent {
                detail: format!(
                    "std mip[{m}] tile grid mismatch: live=({},{},{}) vs spec=({},{},{})",
                    live.std_w_tiles[m],
                    live.std_h_tiles[m],
                    live.std_d_tiles[m],
                    disk.canon_std_w_tiles[m],
                    disk.canon_std_h_tiles[m],
                    disk.canon_std_d_tiles[m],
                ),
            });
        }
    }
    let (relation, extra_hw_tail_mips) = if live.num_std_mips < disk.canon_num_std {
        (
            LiveVsCanonRelation::LiveLtCanon,
            live.num_std_mips..disk.canon_num_std,
        )
    } else if live.num_std_mips == disk.canon_num_std {
        (LiveVsCanonRelation::LiveEqCanon, 0..0)
    } else {
        (LiveVsCanonRelation::LiveGtCanon, 0..0)
    };
    let raw_d3d_matches_canon = live.num_std_mips == disk.canon_num_std
        && live.num_packed_mips == disk.canon_num_packed
        && (disk.canon_num_packed == 0 || live.packed_tiles == disk.pc_packed_pages_64k)
        && live.num_tiles_total == disk.pc_slice_pages_64k;

    Ok(LiveGpuCompatReport {
        relation,
        live_std: live.num_std_mips,
        canon_std: disk.canon_num_std,
        live_packed: live.num_packed_mips,
        canon_packed: disk.canon_num_packed,
        live_packed_tiles: live.packed_tiles,
        disk_packed_pages_64k: disk.pc_packed_pages_64k,
        extra_hw_tail_mips,
        raw_d3d_matches_canon,
    })
}

/// Cross-checks live D3D12 `GetCopyableFootprints` values against pure deterministic `PcLinearFootprints`.
pub fn validate_live_copyable_footprints(
    spec: &PcLinearFootprints,
    live_sub_offsets: &[u64],
    live_row_pitches: &[u32],
    live_num_rows: &[u32],
    live_row_sizes: &[u64],
    live_total_bytes: u64,
) -> Result<(), LayoutReject> {
    let n = spec.subs.len();
    if live_sub_offsets.len() != n
        || live_row_pitches.len() != n
        || live_num_rows.len() != n
        || live_row_sizes.len() != n
    {
        return Err(LayoutReject::LiveFootprintMismatch {
            detail: format!("subresource count mismatch: spec={n}"),
        });
    }
    if live_total_bytes != spec.total_bytes {
        return Err(LayoutReject::LiveFootprintMismatch {
            detail: format!(
                "total_bytes mismatch: spec={} vs live={live_total_bytes}",
                spec.total_bytes
            ),
        });
    }
    for (i, sub) in spec.subs.iter().enumerate() {
        if live_sub_offsets[i] != sub.offset
            || live_row_pitches[i] != sub.row_pitch
            || live_num_rows[i] != sub.num_rows
            || live_row_sizes[i] != sub.row_size_bytes
        {
            return Err(LayoutReject::LiveFootprintMismatch {
                detail: format!(
                    "sub[{i}] (s={} m={}) mismatch: spec=(off={},rp={},nr={},rsz={}) vs live=(off={},rp={},nr={},rsz={})",
                    sub.slice,
                    sub.mip,
                    sub.offset,
                    sub.row_pitch,
                    sub.num_rows,
                    sub.row_size_bytes,
                    live_sub_offsets[i],
                    live_row_pitches[i],
                    live_num_rows[i],
                    live_row_sizes[i],
                ),
            });
        }
    }
    Ok(())
}

/// Pure ETPF descriptor decoder (ZERO `addrlib::Texture`).
pub fn decode_etpf_desc_pure(lo: u64, hi: u64) -> Result<(PcTexDesc, bool, bool, u64), LayoutReject> {
    let width = ((lo & 0x3FFF) as u32) + 1;
    let height = (((lo >> 14) & 0x3FFF) as u32) + 1;
    let m0 = ((lo >> 28) & 0xF) as u32;
    let m1 = ((lo >> 32) & 0x7) as u32;
    let mips = m0 + m1;
    if mips == 0 {
        return Err(LayoutReject::InvalidExtent {
            width,
            height,
            depth_or_array: 1,
            mips: 0,
        });
    }
    let format = ((lo >> 35) & 0x7F) as u32;
    let depth_or_array = (((lo >> 42) & 0x7FF) as u32) + 1;
    let dim_bits = ((lo >> 53) & 0x3) as u8;
    let is_64kb_d = ((lo >> 56) & 0x7) == 0 && (hi & 0x0018_0000_0000_0000) == 0;
    let bit59 = ((lo >> 59) & 1) != 0 && (hi & 0x0007_FFFF_FFE0_0000) != 0;
    let dimension = match dim_bits {
        0 => PcTexDim::Tex1d,
        1 | 2 => PcTexDim::Tex2d,
        3 => PcTexDim::Tex3d,
        _ => unreachable!(),
    };
    let u_off = (hi & ETPF_MAX_OFFSET_4K) * 4096;
    Ok((
        PcTexDesc {
            dimension,
            width,
            height,
            depth_or_array,
            mips,
            format,
            samples: 1,
        },
        is_64kb_d,
        bit59,
        u_off,
    ))
}

/// Strictly fail-closed rejection reasons for PC Native v2 `.ttpf` archives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum V2RejectReason {
    BadRds5Magic,
    BadChunkBounds,
    ShortRead,
    BadEtpfMagic,
    RawXboxMarker0x00,
    LegacyV1Marker0x50,
    UnknownMarker(u8),
    MissingOrBadG6T2,
    UnsupportedG6T2Version(u32),
    DescriptorOutOfBounds,
    OverlappingTextureRanges,
    UncoveredOrGappedTextureRanges,
    Bit59LutMismatch,
    InvalidLayout(LayoutReject),
}

impl fmt::Display for V2RejectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for V2RejectReason {}

#[derive(Debug, Clone)]
pub struct ParsedV2Pack {
    pub file_len: u64,
    pub uncomp_total: u64,
    pub chunks: Vec<Rds5Chunk>,
    pub etpf_descs: Vec<(u64, u64)>,
    pub tex_uncomp_spans: Vec<(u64, u64)>,
    pub pc_lut32: [usize; 32],
    /// True iff `G6T2.flags` sets `G6T2_FLAGS_PC_V2_ZSTD` (`flags == 3`), permitting Zstd chunks under `codec4=8`.
    pub allows_zstd: bool,
}

/// Lightweight `.ttpf` ETPF version marker probe on an already-open file handle.
///
/// Returns:
/// - `Ok(Some(0x50))` if both `trailer16` and chunk 0 report legacy v1 `0x50` (and chunk 0 is not `G6T2`),
/// - `Ok(Some(0x52))` if either `trailer16` or chunk 0 reports PC Native v2 `0x52` (or carries `G6T2`),
/// - `Ok(Some(marker))` for raw `0x00` or unknown marker,
/// - `Ok(None)` if the file is not an RDS5/ETPF container.
pub fn probe_ttpf_marker_from_handle(f: &mut File) -> Result<Option<u8>, V2RejectReason> {
    let file_len = f
        .metadata()
        .map_err(|_| V2RejectReason::BadChunkBounds)?
        .len();
    if file_len < 32 {
        return Ok(None);
    }
    f.seek(SeekFrom::Start(0))
        .map_err(|_| V2RejectReason::BadChunkBounds)?;
    let mut hdr = [0u8; 16];
    f.read_exact(&mut hdr)
        .map_err(|_| V2RejectReason::BadChunkBounds)?;
    if &hdr[0..4] != RDS5_MAGIC {
        return Ok(None);
    }
    let cnt = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
    let uncomp_total = u64::from_le_bytes(hdr[8..16].try_into().unwrap()) & ((1u64 << 40) - 1);
    if cnt < 2 || uncomp_total == 0 {
        return Err(V2RejectReason::BadChunkBounds);
    }
    let idx_area_bytes = 16u64
        .checked_add((cnt as u64).checked_mul(8).ok_or(V2RejectReason::BadChunkBounds)?)
        .and_then(|v| v.checked_add(16))
        .ok_or(V2RejectReason::BadChunkBounds)?;
    if idx_area_bytes > file_len {
        return Err(V2RejectReason::BadChunkBounds);
    }
    let mut first_two = [0u8; 16];
    f.read_exact(&mut first_two)
        .map_err(|_| V2RejectReason::BadChunkBounds)?;
    let q0 = u64::from_le_bytes(first_two[0..8].try_into().unwrap());
    let q1 = u64::from_le_bytes(first_two[8..16].try_into().unwrap());
    f.seek(SeekFrom::Start(16 + (cnt as u64) * 8))
        .map_err(|_| V2RejectReason::BadChunkBounds)?;
    let mut trailer16 = [0u8; 16];
    f.read_exact(&mut trailer16)
        .map_err(|_| V2RejectReason::BadChunkBounds)?;
    let tr_marker = if &trailer16[0..4] == ETPF_MAGIC {
        Some(trailer16[7])
    } else {
        None
    };
    if tr_marker == Some(ETPF_PC_NATIVE_V2_MARKER) {
        return Ok(Some(ETPF_PC_NATIVE_V2_MARKER));
    }
    let file_off = (q0 & 0x03FF_FFFF) * 256;
    let next_off = (q1 & 0x03FF_FFFF) * 256;
    let codec4 = ((q0 >> 26) & 0xF) as u8;
    let u0 = ((q0 >> 30) & 0x3F_FFFF) * 4096;
    let u1 = if cnt == 2 {
        uncomp_total
    } else {
        ((q1 >> 30) & 0x3F_FFFF) * 4096
    };
    let pad = ((q0 >> 52) & 0xFFF) as usize;
    if file_off >= idx_area_bytes && next_off > file_off && next_off <= file_len && u1 > u0 {
        let comp_span = (next_off - file_off) as usize;
        if pad <= comp_span && (codec4 == 0 || codec4 == 8) {
            let c0 = Rds5Chunk {
                file_off,
                comp_span,
                comp_exact: comp_span - pad,
                codec4,
                uncomp_off: u0,
                uncomp_len: (u1 - u0) as usize,
            };
            let mut raw0 = vec![0u8; c0.comp_span];
            if f.seek(SeekFrom::Start(c0.file_off)).is_ok() && f.read_exact(&mut raw0).is_ok() {
                if let Ok(etpf_hdr) = decompress_v2_chunk_strict(&raw0, &c0, false) {
                    if etpf_hdr.len() >= 16 && &etpf_hdr[0..4] == ETPF_MAGIC {
                        let c0_marker = etpf_hdr[7];
                        if c0_marker == ETPF_PC_NATIVE_V2_MARKER {
                            return Ok(Some(ETPF_PC_NATIVE_V2_MARKER));
                        }
                        let tex_count =
                            u32::from_le_bytes(etpf_hdr[8..12].try_into().unwrap()) as usize;
                        if let Some(g6_off) = g6t2_block_offset(etpf_hdr.len(), tex_count) {
                            if &etpf_hdr[g6_off..g6_off + 4] == G6T2_MAGIC {
                                return Ok(Some(ETPF_PC_NATIVE_V2_MARKER));
                            }
                        }
                        return Ok(Some(c0_marker));
                    }
                }
            }
        }
    }
    Ok(tr_marker)
}

/// Opens and strictly validates a PC Native v2 `.ttpf` archive from an already-open `File` handle
/// (ZERO TOCTOU, ZERO fallback to legacy `0x50` or Xbox `0x00`!).
pub fn open_and_validate_pc_v2_ttpf_handle(f: &mut File) -> Result<ParsedV2Pack, V2RejectReason> {
    let file_len = f
        .metadata()
        .map_err(|_| V2RejectReason::BadChunkBounds)?
        .len();
    if file_len < 32 {
        return Err(V2RejectReason::BadChunkBounds);
    }
    f.seek(SeekFrom::Start(0))
        .map_err(|_| V2RejectReason::BadChunkBounds)?;
    let mut hdr = [0u8; 16];
    f.read_exact(&mut hdr)
        .map_err(|_| V2RejectReason::BadChunkBounds)?;
    if &hdr[0..4] != RDS5_MAGIC {
        return Err(V2RejectReason::BadRds5Magic);
    }
    let cnt = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
    let uncomp_total = u64::from_le_bytes(hdr[8..16].try_into().unwrap()) & ((1u64 << 40) - 1);
    if cnt < 2 || uncomp_total == 0 || uncomp_total % 4096 != 0 {
        return Err(V2RejectReason::BadChunkBounds);
    }
    let idx_area_bytes = 16u64
        .checked_add((cnt as u64).checked_mul(8).ok_or(V2RejectReason::BadChunkBounds)?)
        .and_then(|v| v.checked_add(16))
        .ok_or(V2RejectReason::BadChunkBounds)?;
    let expected_c0_file_off = (idx_area_bytes + 255) & !255;
    if expected_c0_file_off > file_len {
        return Err(V2RejectReason::BadChunkBounds);
    }
    let mut idx_raw = vec![0u8; cnt * 8 + 16];
    f.read_exact(&mut idx_raw)
        .map_err(|_| V2RejectReason::BadChunkBounds)?;
    let mut idx = Vec::with_capacity(cnt);
    for i in 0..cnt {
        idx.push(u64::from_le_bytes(
            idx_raw[i * 8..(i + 1) * 8].try_into().unwrap(),
        ));
    }
    let trailer16 = &idx_raw[cnt * 8..cnt * 8 + 16];
    if &trailer16[0..4] == ETPF_MAGIC {
        match trailer16[7] {
            0x00 => return Err(V2RejectReason::RawXboxMarker0x00),
            ETPF_LEGACY_V1_MARKER => return Err(V2RejectReason::LegacyV1Marker0x50),
            ETPF_PC_NATIVE_V2_MARKER => {}
            other => return Err(V2RejectReason::UnknownMarker(other)),
        }
    }

    let mut chunks = Vec::with_capacity(cnt - 1);
    let mut expected_u_off = 0u64;
    for i in 0..cnt - 1 {
        let q0 = idx[i];
        let q1 = idx[i + 1];
        let file_off = (q0 & 0x03FF_FFFF) * 256;
        let next_off = (q1 & 0x03FF_FFFF) * 256;
        let codec4 = ((q0 >> 26) & 0xF) as u8;
        let u0 = ((q0 >> 30) & 0x3F_FFFF) * 4096;
        let u1 = if i + 1 == cnt - 1 {
            uncomp_total
        } else {
            ((q1 >> 30) & 0x3F_FFFF) * 4096
        };
        let pad = ((q0 >> 52) & 0xFFF) as usize;
        if (i == 0 && file_off != expected_c0_file_off)
            || file_off < expected_c0_file_off
            || next_off <= file_off
            || next_off > file_len
            || u0 != expected_u_off
            || u1 <= u0
            || u1 > uncomp_total
            || (u1 - u0) % 4096 != 0
        {
            return Err(V2RejectReason::BadChunkBounds);
        }
        let comp_span = (next_off - file_off) as usize;
        if pad > comp_span {
            return Err(V2RejectReason::BadChunkBounds);
        }
        // PC Native v2 allows ONLY codec4 == 0 (raw) or 8 (zlib); NO Xbox BCPack!
        if codec4 != 0 && codec4 != 8 {
            return Err(V2RejectReason::BadChunkBounds);
        }
        let uncomp_len = (u1 - u0) as usize;
        if codec4 == 0 && comp_span - pad < uncomp_len {
            return Err(V2RejectReason::BadChunkBounds);
        }
        chunks.push(Rds5Chunk {
            file_off,
            comp_span,
            comp_exact: comp_span - pad,
            codec4,
            uncomp_off: u0,
            uncomp_len,
        });
        expected_u_off = u1;
    }
    if expected_u_off != uncomp_total {
        return Err(V2RejectReason::BadChunkBounds);
    }
    let final_file_end = chunks
        .last()
        .map(|c| c.file_off + c.comp_span as u64)
        .unwrap_or(0);
    if final_file_end != file_len {
        return Err(V2RejectReason::BadChunkBounds);
    }
    let sentinel_u = ((idx[cnt - 1] >> 30) & 0x3F_FFFF) * 4096;
    if sentinel_u != uncomp_total {
        return Err(V2RejectReason::BadChunkBounds);
    }

    // Read & validate chunk 0 ETPF header + G6T2 v2 block
    let c0 = chunks[0];
    let mut raw0 = vec![0u8; c0.comp_span];
    f.seek(SeekFrom::Start(c0.file_off))
        .map_err(|_| V2RejectReason::BadChunkBounds)?;
    f.read_exact(&mut raw0)
        .map_err(|_| V2RejectReason::BadChunkBounds)?;
    let etpf_hdr = decompress_v2_chunk_strict(&raw0, &c0, false)?;
    if etpf_hdr.len() < 16 || &etpf_hdr[0..4] != ETPF_MAGIC {
        return Err(V2RejectReason::BadEtpfMagic);
    }
    match etpf_hdr[7] {
        0x00 => return Err(V2RejectReason::RawXboxMarker0x00),
        ETPF_LEGACY_V1_MARKER => return Err(V2RejectReason::LegacyV1Marker0x50),
        ETPF_PC_NATIVE_V2_MARKER => {}
        other => return Err(V2RejectReason::UnknownMarker(other)),
    }
    if trailer16 != &etpf_hdr[0..16] {
        return Err(V2RejectReason::BadEtpfMagic);
    }
    let tex_count = u32::from_le_bytes(etpf_hdr[8..12].try_into().unwrap()) as usize;
    let g6_off = g6t2_block_offset(etpf_hdr.len(), tex_count)
        .ok_or(V2RejectReason::MissingOrBadG6T2)?;
    let g6 = &etpf_hdr[g6_off..g6_off + G6T2_BLOCK_LEN];
    if &g6[0..4] != G6T2_MAGIC {
        return Err(V2RejectReason::MissingOrBadG6T2);
    }
    let g6_ver = u32::from_le_bytes(g6[4..8].try_into().unwrap());
    if g6_ver != 2 {
        return Err(V2RejectReason::UnsupportedG6T2Version(g6_ver));
    }
    let g6_tex_cnt = u32::from_le_bytes(g6[8..12].try_into().unwrap()) as usize;
    let g6_flags = u32::from_le_bytes(g6[12..16].try_into().unwrap());
    if g6_tex_cnt != tex_count || !is_valid_g6t2_flags(g6_flags) {
        return Err(V2RejectReason::MissingOrBadG6T2);
    }
    let allows_zstd = (g6_flags & G6T2_FLAGS_PC_V2_ZSTD) != 0;
    let mut pc_lut32 = [0usize; 32];
    for i in 0..32 {
        pc_lut32[i] = u32::from_le_bytes(g6[16 + i * 4..20 + i * 4].try_into().unwrap()) as usize;
    }
    if pc_lut32 != PC_V2_GLOBAL_LUT32 {
        return Err(V2RejectReason::Bit59LutMismatch);
    }

    let mut etpf_descs = Vec::with_capacity(tex_count);
    let mut tex_uncomp_spans = Vec::with_capacity(tex_count);
    for t in 0..tex_count {
        let o = 16 + t * 16;
        let lo = u64::from_le_bytes(etpf_hdr[o..o + 8].try_into().unwrap());
        let hi = u64::from_le_bytes(etpf_hdr[o + 8..o + 16].try_into().unwrap());
        let (desc, is_64kb_d, bit59, u_off) =
            decode_etpf_desc_pure(lo, hi).map_err(V2RejectReason::InvalidLayout)?;
        if u_off < c0.uncomp_len as u64 || u_off >= uncomp_total || u_off % 4096 != 0 {
            return Err(V2RejectReason::DescriptorOutOfBounds);
        }
        let span_bytes: u64 = if is_64kb_d {
            if (hi & ETPF_HI_BASE_OFF_4K_MASK) != 0 {
                return Err(V2RejectReason::InvalidLayout(
                    LayoutReject::OverlappingOrGappedDiskEntries {
                        detail: format!("64KB sparse tex[{t}] has non-zero hi[53..57]"),
                    },
                ));
            }
            let sp =
                compute_pc_v2_sparse_disk_layout(&desc, lo).map_err(V2RejectReason::InvalidLayout)?;
            sp.total_bytes as u64
        } else if bit59 {
            if (hi & ETPF_HI_BASE_OFF_4K_MASK) != 0 {
                return Err(V2RejectReason::InvalidLayout(
                    LayoutReject::OverlappingOrGappedDiskEntries {
                        detail: format!("bit59 tex[{t}] has non-zero hi[53..57]"),
                    },
                ));
            }
            let (_, tot_len) = compute_pc_v2_bit59_levels(&desc, lo, hi, &pc_lut32).map_err(|e| {
                if matches!(e, LayoutReject::Bit59LutMismatch { .. }) {
                    V2RejectReason::Bit59LutMismatch
                } else {
                    V2RejectReason::InvalidLayout(e)
                }
            })?;
            tot_len as u64
        } else {
            let layout = compute_pc_v2_4kb_coarsest_layout(&desc)
                .map_err(V2RejectReason::InvalidLayout)?;
            if (hi & ETPF_HI_LUT_MASK) != 0 {
                let _ = compute_pc_v2_4kb_streaming_levels(&layout, lo, hi, &pc_lut32).map_err(
                    |e| {
                        if matches!(e, LayoutReject::Bit59LutMismatch { .. }) {
                            V2RejectReason::Bit59LutMismatch
                        } else {
                            V2RejectReason::InvalidLayout(e)
                        }
                    },
                )?;
            } else if (hi & ETPF_HI_BASE_OFF_4K_MASK) != 0 {
                return Err(V2RejectReason::InvalidLayout(
                    LayoutReject::OverlappingOrGappedDiskEntries {
                        detail: format!("Cat C 4KB tex[{t}] has non-zero hi[53..57]"),
                    },
                ));
            }
            layout.total_bytes as u64
        };
        let u_end = u_off
            .checked_add(span_bytes)
            .ok_or(V2RejectReason::DescriptorOutOfBounds)?;
        if span_bytes == 0 || span_bytes % 4096 != 0 || u_end > uncomp_total {
            return Err(V2RejectReason::DescriptorOutOfBounds);
        }
        etpf_descs.push((lo, hi));
        tex_uncomp_spans.push((u_off, u_end));
    }

    // Explicitly reject any overlapping OR gapped/uncovered texture byte ranges in `[c0.uncomp_len .. uncomp_total)`.
    let mut sorted_spans = tex_uncomp_spans.clone();
    sorted_spans.sort_by_key(|&(s, _)| s);
    for w in sorted_spans.windows(2) {
        if w[1].0 < w[0].1 {
            return Err(V2RejectReason::OverlappingTextureRanges);
        }
    }
    let data_start = c0.uncomp_len as u64;
    if sorted_spans.is_empty() {
        if data_start != uncomp_total {
            return Err(V2RejectReason::UncoveredOrGappedTextureRanges);
        }
    } else {
        if sorted_spans[0].0 != data_start {
            return Err(V2RejectReason::UncoveredOrGappedTextureRanges);
        }
        for w in sorted_spans.windows(2) {
            if w[1].0 != w[0].1 {
                return Err(V2RejectReason::UncoveredOrGappedTextureRanges);
            }
        }
        if sorted_spans.last().unwrap().1 != uncomp_total {
            return Err(V2RejectReason::UncoveredOrGappedTextureRanges);
        }
    }

    Ok(ParsedV2Pack {
        file_len,
        uncomp_total,
        chunks,
        etpf_descs,
        tex_uncomp_spans,
        pc_lut32,
        allows_zstd,
    })
}

/// Opens and strictly validates a PC Native v2 `.ttpf` archive by path (delegates to
/// `open_and_validate_pc_v2_ttpf_handle`, ZERO fallback to legacy `0x50` or Xbox `0x00`!).
pub fn open_and_validate_pc_v2_ttpf(path: &Path) -> Result<ParsedV2Pack, V2RejectReason> {
    let mut f = File::open(path).map_err(|_| V2RejectReason::BadChunkBounds)?;
    open_and_validate_pc_v2_ttpf_handle(&mut f)
}

/// Strictly verifies every RDS5 chunk payload (zlib/raw exact decompression) on an open handle.
pub fn validate_v2_rds5_all_chunks_handle(
    f: &mut File,
    pack: &ParsedV2Pack,
) -> Result<(), V2RejectReason> {
    for c in &pack.chunks {
        let mut raw = vec![0u8; c.comp_span];
        f.seek(SeekFrom::Start(c.file_off))
            .map_err(|_| V2RejectReason::ShortRead)?;
        f.read_exact(&mut raw)
            .map_err(|_| V2RejectReason::ShortRead)?;
        let _ = decompress_v2_chunk_strict(&raw, c, pack.allows_zstd)?;
    }
    Ok(())
}

fn decompress_v2_chunk_strict(
    raw: &[u8],
    ch: &Rds5Chunk,
    allows_zstd: bool,
) -> Result<Vec<u8>, V2RejectReason> {
    if raw.len() < ch.comp_exact {
        return Err(V2RejectReason::ShortRead);
    }
    let payload = &raw[..ch.comp_exact];
    match ch.codec4 {
        0 => {
            if payload.len() < ch.uncomp_len {
                return Err(V2RejectReason::ShortRead);
            }
            Ok(payload[..ch.uncomp_len].to_vec())
        }
        8 => {
            if allows_zstd && payload.len() >= 4 && payload[0..4] == ZSTD_MAGIC {
                zstd_decompress_exact_v2(payload, ch.uncomp_len)
            } else {
                zlib_decompress_exact_v2(payload, ch.uncomp_len)
            }
        }
        _ => Err(V2RejectReason::BadChunkBounds),
    }
}

/// Trace result of a single incremental disk range read from a PC Native v2 `.ttpf` archive.
///
/// Captures application-initiated `File::open` + `seek` + `read_exact` I/O on the `.ttpf` archive
/// (note: proves application-initiated file reads; does not claim to bypass OS page cache).
#[derive(Debug, Clone)]
pub struct DiskReadTrace {
    pub req_start: u64,
    pub req_end: u64,
    pub rds5_chunk_indices: Vec<usize>,
    pub rds5_chunk_uncomp_ranges: Vec<(u64, u64)>,
    pub file_read_ranges: Vec<(u64, u64)>,
    pub file_bytes_read: usize,
    pub decompressed_chunk_bytes: usize,
    pub data: Vec<u8>,
}

/// Strictly reads `[u_start .. u_start + u_len)` from an already-open PC v2 `.ttpf` handle,
/// honoring `pack.allows_zstd` fail-closed (rejects Zstd magic in legacy `flags==1` packs).
pub fn read_v2_range_from_pack_handle(
    f: &mut File,
    pack: &ParsedV2Pack,
    u_start: u64,
    u_len: usize,
) -> Result<DiskReadTrace, V2RejectReason> {
    read_v2_range_from_handle_ex(f, &pack.chunks, pack.allows_zstd, u_start, u_len)
}

/// Reads ONLY the requested `[u_start .. u_start + u_len)` range from an already-open PC v2 `.ttpf`
/// file handle, decompressing only the intersecting RDS5 chunks and failing closed on short/truncated reads.
pub fn read_v2_range_from_handle(
    f: &mut File,
    chunks: &[Rds5Chunk],
    u_start: u64,
    u_len: usize,
) -> Result<DiskReadTrace, V2RejectReason> {
    read_v2_range_from_handle_ex(f, chunks, true, u_start, u_len)
}

pub fn read_v2_range_from_handle_ex(
    f: &mut File,
    chunks: &[Rds5Chunk],
    allows_zstd: bool,
    u_start: u64,
    u_len: usize,
) -> Result<DiskReadTrace, V2RejectReason> {
    if u_len == 0 {
        return Err(V2RejectReason::ShortRead);
    }
    let u_end = u_start
        .checked_add(u_len as u64)
        .ok_or(V2RejectReason::DescriptorOutOfBounds)?;
    let start_ci =
        chunks[1..].partition_point(|c| c.uncomp_off + c.uncomp_len as u64 <= u_start) + 1;
    let mut out = vec![0u8; u_len];
    let mut covered = 0usize;
    let mut chunk_indices = Vec::new();
    let mut chunk_ranges = Vec::new();
    let mut file_read_ranges = Vec::new();
    let mut file_bytes_read = 0usize;
    let mut decompressed_chunk_bytes = 0usize;

    let mut ci = start_ci;
    while ci < chunks.len() && chunks[ci].uncomp_off < u_end {
        let c = &chunks[ci];
        let mut raw = vec![0u8; c.comp_span];
        f.seek(SeekFrom::Start(c.file_off))
            .map_err(|_| V2RejectReason::ShortRead)?;
        f.read_exact(&mut raw)
            .map_err(|_| V2RejectReason::ShortRead)?;
        file_read_ranges.push((c.file_off, c.file_off + c.comp_span as u64));
        file_bytes_read += c.comp_span;
        let dec = decompress_v2_chunk_strict(&raw, c, allows_zstd)?;
        chunk_indices.push(ci);
        chunk_ranges.push((c.uncomp_off, c.uncomp_off + c.uncomp_len as u64));
        decompressed_chunk_bytes += dec.len();

        let seg_s = u_start.max(c.uncomp_off);
        let seg_e = u_end.min(c.uncomp_off + c.uncomp_len as u64);
        if seg_e > seg_s {
            let dst_off = (seg_s - u_start) as usize;
            let src_off = (seg_s - c.uncomp_off) as usize;
            let n = (seg_e - seg_s) as usize;
            out[dst_off..dst_off + n].copy_from_slice(&dec[src_off..src_off + n]);
            covered += n;
        }
        ci += 1;
    }
    if covered != u_len {
        return Err(V2RejectReason::ShortRead);
    }
    Ok(DiskReadTrace {
        req_start: u_start,
        req_end: u_end,
        rds5_chunk_indices: chunk_indices,
        rds5_chunk_uncomp_ranges: chunk_ranges,
        file_read_ranges,
        file_bytes_read,
        decompressed_chunk_bytes,
        data: out,
    })
}

/// Reads ONLY the requested `[u_start .. u_start + u_len)` range from a PC v2 `.ttpf` file path,
/// decompressing only the intersecting RDS5 chunks and failing closed on short/truncated reads.
pub fn read_v2_range_traced(
    path: &Path,
    chunks: &[Rds5Chunk],
    u_start: u64,
    u_len: usize,
) -> Result<DiskReadTrace, V2RejectReason> {
    let mut f = File::open(path).map_err(|_| V2RejectReason::ShortRead)?;
    read_v2_range_from_handle(&mut f, chunks, u_start, u_len)
}

/// One logged step of incremental disk-paged streaming.
#[derive(Debug, Clone)]
pub struct StreamStepRecord {
    pub step_idx: usize,
    pub action: &'static str,
    pub level_idx: usize,
    pub req_start: u64,
    pub req_end: u64,
    pub rds5_chunk_indices: Vec<usize>,
    pub rds5_chunk_uncomp_ranges: Vec<(u64, u64)>,
    pub file_read_ranges: Vec<(u64, u64)>,
    pub file_bytes_read: usize,
    pub decompressed_chunk_bytes: usize,
    pub cpu_resident_bytes: usize,
    pub resident_levels: Vec<usize>,
    pub resident_mips: Vec<u32>,
    pub readback_subs: usize,
    pub readback_valid_bytes: usize,
}

/// Disk-paged streaming tracker enforcing strict per-level on-demand reads,
/// explicit CPU buffer release on eviction, fresh disk re-reads on reload,
/// and anti-premature-read verification for `live_std < canon_std`.
pub struct PagedDiskStreamTracker {
    /// Absolute disk byte range `(u_start, u_end)` in the `.ttpf` uncompressed stream for each level.
    level_disk_ranges: Vec<(u64, u64)>,
    /// Mip range `mip_start..mip_end` stored in each level.
    level_mip_ranges: Vec<Range<u32>>,
    /// Per-level CPU resident buffer; `None` when not yet read OR after eviction!
    slots: Vec<Option<Vec<u8>>>,
    /// Full audit trail of every disk read / eviction / reload step.
    history: Vec<StreamStepRecord>,
    /// Start index into `history` for the current epoch (allows checking anti-premature-read again after full eviction).
    epoch_start_step: usize,
}

impl PagedDiskStreamTracker {
    pub fn new(level_disk_ranges: Vec<(u64, u64)>, level_mip_ranges: Vec<Range<u32>>) -> Self {
        let n = level_disk_ranges.len();
        assert_eq!(n, level_mip_ranges.len());
        Self {
            level_disk_ranges,
            level_mip_ranges,
            slots: vec![None; n],
            history: Vec::new(),
            epoch_start_step: 0,
        }
    }

    pub fn num_levels(&self) -> usize {
        self.slots.len()
    }

    pub fn level_disk_range(&self, level_idx: usize) -> (u64, u64) {
        self.level_disk_ranges[level_idx]
    }

    pub fn is_resident(&self, level_idx: usize) -> bool {
        self.slots[level_idx].is_some()
    }

    pub fn cpu_resident_bytes(&self) -> usize {
        self.slots
            .iter()
            .filter_map(|o| o.as_ref().map(|v| v.len()))
            .sum()
    }

    pub fn resident_levels(&self) -> Vec<usize> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(i, o)| o.as_ref().map(|_| i))
            .collect()
    }

    pub fn resident_mips(&self) -> Vec<u32> {
        let mut mips = Vec::new();
        for (i, o) in self.slots.iter().enumerate() {
            if o.is_some() {
                mips.extend(self.level_mip_ranges[i].clone());
            }
        }
        mips.sort_unstable();
        mips.dedup();
        mips
    }

    pub fn level_bytes(&self, level_idx: usize) -> Option<&[u8]> {
        self.slots[level_idx].as_deref()
    }

    pub fn history(&self) -> &[StreamStepRecord] {
        &self.history
    }

    pub fn mark_new_epoch(&mut self) {
        self.epoch_start_step = self.history.len();
    }

    /// Reads ONLY `level_idx`'s exact byte range from `path` on disk and stores it in `slots[level_idx]`.
    /// Requires `slots[level_idx]` to be `None` (prevents silent RAM reuse instead of real disk I/O).
    pub fn load_level_from_disk(
        &mut self,
        action: &'static str,
        level_idx: usize,
        path: &Path,
        chunks: &[Rds5Chunk],
    ) -> Result<usize, String> {
        if self.slots[level_idx].is_some() {
            return Err(format!(
                "level[{level_idx}] is already resident in CPU RAM before {action} (must evict first)"
            ));
        }
        let (u_start, u_end) = self.level_disk_ranges[level_idx];
        let u_len = (u_end - u_start) as usize;
        let trace = read_v2_range_traced(path, chunks, u_start, u_len)
            .map_err(|e| format!("disk read failed for level[{level_idx}] [{u_start}..{u_end}): {e}"))?;
        if trace.req_start != u_start || trace.req_end != u_end || trace.data.len() != u_len {
            return Err(format!(
                "disk read range mismatch for level[{level_idx}]: expected [{u_start}..{u_end}) len={u_len}"
            ));
        }
        self.slots[level_idx] = Some(trace.data);
        let step_idx = self.history.len();
        self.history.push(StreamStepRecord {
            step_idx,
            action,
            level_idx,
            req_start: trace.req_start,
            req_end: trace.req_end,
            rds5_chunk_indices: trace.rds5_chunk_indices,
            rds5_chunk_uncomp_ranges: trace.rds5_chunk_uncomp_ranges,
            file_read_ranges: trace.file_read_ranges,
            file_bytes_read: trace.file_bytes_read,
            decompressed_chunk_bytes: trace.decompressed_chunk_bytes,
            cpu_resident_bytes: self.cpu_resident_bytes(),
            resident_levels: self.resident_levels(),
            resident_mips: self.resident_mips(),
            readback_subs: 0,
            readback_valid_bytes: 0,
        });
        Ok(step_idx)
    }

    /// Explicitly drops and frees the CPU buffer for `level_idx`.
    pub fn evict_level(&mut self, action: &'static str, level_idx: usize) -> Result<usize, String> {
        let before = self.cpu_resident_bytes();
        let dropped = self.slots[level_idx].take().ok_or_else(|| {
            format!("evict_level({level_idx}) called when slot was already empty")
        })?;
        let dropped_len = dropped.len();
        drop(dropped);
        let after = self.cpu_resident_bytes();
        if after + dropped_len != before || self.slots[level_idx].is_some() {
            return Err(format!(
                "CPU eviction accounting mismatch for level[{level_idx}]: before={before}, dropped={dropped_len}, after={after}"
            ));
        }
        let step_idx = self.history.len();
        self.history.push(StreamStepRecord {
            step_idx,
            action,
            level_idx,
            req_start: 0,
            req_end: 0,
            rds5_chunk_indices: Vec::new(),
            rds5_chunk_uncomp_ranges: Vec::new(),
            file_read_ranges: Vec::new(),
            file_bytes_read: 0,
            decompressed_chunk_bytes: 0,
            cpu_resident_bytes: after,
            resident_levels: self.resident_levels(),
            resident_mips: self.resident_mips(),
            readback_subs: 0,
            readback_valid_bytes: 0,
        });
        Ok(step_idx)
    }

    pub fn record_readback(&mut self, step_idx: usize, subs: usize, valid_bytes: usize) {
        if let Some(rec) = self.history.get_mut(step_idx) {
            rec.readback_subs = subs;
            rec.readback_valid_bytes = valid_bytes;
        }
    }

    /// Asserts that `level_idx` has NOT been read, decompressed, or cached in the current epoch.
    ///
    /// Crucial for verifying that when hardware packed tail contains an extra mip (`live_std < canon_std`,
    /// e.g. mip 3 of `2048x2048 m=10 BC1`), loading ONLY the disk tail (`4..10`) never prematurely
    /// accesses mip 3's disk byte range or RDS5 chunks!
    pub fn assert_level_not_accessed_in_epoch(
        &self,
        level_idx: usize,
        require_chunk_disjoint: bool,
    ) -> Result<(), String> {
        if self.slots[level_idx].is_some() {
            return Err(format!(
                "PREMATURE ACCESS: level[{level_idx}] is already resident in CPU cache"
            ));
        }
        let (lv_s, lv_e) = self.level_disk_ranges[level_idx];
        for rec in &self.history[self.epoch_start_step..] {
            if rec.req_end > rec.req_start && rec.req_start < lv_e && lv_s < rec.req_end {
                return Err(format!(
                    "PREMATURE ACCESS: step {} ({}) requested [{}, {}) intersecting unread level[{level_idx}] [{lv_s}, {lv_e})",
                    rec.step_idx, rec.action, rec.req_start, rec.req_end
                ));
            }
            if require_chunk_disjoint {
                for (ci, &(cs, ce)) in rec
                    .rds5_chunk_indices
                    .iter()
                    .zip(rec.rds5_chunk_uncomp_ranges.iter())
                {
                    if cs < lv_e && lv_s < ce {
                        return Err(format!(
                            "PREMATURE CHUNK READ: step {} ({}) read RDS5 chunk[{ci}] [{cs}, {ce}) intersecting unread level[{level_idx}] [{lv_s}, {lv_e})",
                            rec.step_idx, rec.action
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Builds a valid PC Native v2 `.ttpf` archive with level-aligned RDS5 chunks at default zlib level 6.
/// Shared by `r209_audit` and offline unit tests.
pub fn write_pc_v2_ttpf_archive(
    out_path: &Path,
    tex_descs: &[(u64, u64)],
    pc_lut32: &[usize; 32],
    chunk_slices: &[(u64, Vec<u8>)],
    hdr_uncomp_len: u64,
    uncomp_total: u64,
) -> Result<(u64, usize, usize), String> {
    write_pc_v2_ttpf_archive_with_level(
        out_path,
        tex_descs,
        pc_lut32,
        chunk_slices,
        hdr_uncomp_len,
        uncomp_total,
        6,
    )
}

/// Builds a valid PC Native v2 `.ttpf` archive with level-aligned RDS5 chunks and explicit zlib level.
pub fn write_pc_v2_ttpf_archive_with_level(
    out_path: &Path,
    tex_descs: &[(u64, u64)],
    pc_lut32: &[usize; 32],
    chunk_slices: &[(u64, Vec<u8>)],
    hdr_uncomp_len: u64,
    uncomp_total: u64,
    zlib_level: i32,
) -> Result<(u64, usize, usize), String> {
    write_pc_v2_ttpf_archive_with_codec(
        out_path,
        tex_descs,
        pc_lut32,
        chunk_slices,
        hdr_uncomp_len,
        uncomp_total,
        false,
        zlib_level,
    )
}

/// Builds a valid PC Native v2 `.ttpf` archive with explicit codec (`use_zstd=false` -> `flags=1` zlib,
/// `use_zstd=true` -> `flags=3` Zstd).
#[allow(clippy::too_many_arguments)]
pub fn write_pc_v2_ttpf_archive_with_codec(
    out_path: &Path,
    tex_descs: &[(u64, u64)],
    pc_lut32: &[usize; 32],
    chunk_slices: &[(u64, Vec<u8>)],
    hdr_uncomp_len: u64,
    uncomp_total: u64,
    use_zstd: bool,
    level: i32,
) -> Result<(u64, usize, usize), String> {
    use std::io::Write;
    let tex_count = tex_descs.len();
    let g6_off = g6t2_block_offset(hdr_uncomp_len as usize, tex_count)
        .ok_or_else(|| "hdr_uncomp_len too small for ETPF + G6T2".to_string())?;
    let mut etpf_hdr = vec![0u8; hdr_uncomp_len as usize];
    etpf_hdr[0..4].copy_from_slice(ETPF_MAGIC);
    etpf_hdr[4..8].copy_from_slice(&[0x7a, 0x02, 0x00, ETPF_PC_NATIVE_V2_MARKER]);
    etpf_hdr[8..12].copy_from_slice(&(tex_count as u32).to_le_bytes());
    for (i, &(lo, hi)) in tex_descs.iter().enumerate() {
        let o = 16 + i * 16;
        etpf_hdr[o..o + 8].copy_from_slice(&lo.to_le_bytes());
        etpf_hdr[o + 8..o + 16].copy_from_slice(&hi.to_le_bytes());
    }
    let g6_flags = if use_zstd {
        G6T2_FLAGS_PC_V2 | G6T2_FLAGS_PC_V2_ZSTD
    } else {
        G6T2_FLAGS_PC_V2
    };
    etpf_hdr[g6_off..g6_off + 4].copy_from_slice(G6T2_MAGIC);
    etpf_hdr[g6_off + 4..g6_off + 8].copy_from_slice(&G6T2_VERSION.to_le_bytes());
    etpf_hdr[g6_off + 8..g6_off + 12].copy_from_slice(&(tex_count as u32).to_le_bytes());
    etpf_hdr[g6_off + 12..g6_off + 16].copy_from_slice(&g6_flags.to_le_bytes());
    for (i, &sz) in pc_lut32.iter().enumerate() {
        etpf_hdr[g6_off + 16 + i * 4..g6_off + 20 + i * 4]
            .copy_from_slice(&(sz as u32).to_le_bytes());
    }

    let cnt = 1 + chunk_slices.len() + 1;
    let idx_area_end = 16 + cnt * 8 + 16;
    let c0_file_off = ((idx_area_end + 255) & !255) as u64;

    let mut out_f = File::create(out_path).map_err(|e| format!("create {}: {e}", out_path.display()))?;
    out_f
        .write_all(&vec![0u8; c0_file_off as usize])
        .map_err(|e| e.to_string())?;

    let mut new_idx = vec![0u64; cnt];
    let zeros_256 = [0u8; 256];
    let c0_aligned = (etpf_hdr.len() + 255) & !255;
    let c0_pad = c0_aligned - etpf_hdr.len();
    out_f.write_all(&etpf_hdr).map_err(|e| e.to_string())?;
    if c0_pad > 0 {
        out_f
            .write_all(&zeros_256[..c0_pad])
            .map_err(|e| e.to_string())?;
    }
    new_idx[0] = ((c0_file_off / 256) & 0x03FF_FFFF) | (((c0_pad as u64) & 0xFFF) << 52);
    let mut cursor = c0_file_off + c0_aligned as u64;

    for (ci, (u_off, raw_seg)) in chunk_slices.iter().enumerate() {
        let (codec4, comp_bytes) = compress_v2_chunk(raw_seg, use_zstd, level)?;
        let bytes = comp_bytes.as_slice();
        let aligned = (bytes.len() + 255) & !255;
        let pad = aligned - bytes.len();
        out_f.write_all(bytes).map_err(|e| e.to_string())?;
        if pad > 0 {
            out_f
                .write_all(&zeros_256[..pad])
                .map_err(|e| e.to_string())?;
        }
        new_idx[1 + ci] = ((cursor / 256) & 0x03FF_FFFF)
            | (((codec4 as u64) & 0xF) << 26)
            | (((*u_off / 4096) & 0x3F_FFFF) << 30)
            | (((pad as u64) & 0xFFF) << 52);
        cursor += aligned as u64;
    }
    new_idx[cnt - 1] =
        ((cursor / 256) & 0x03FF_FFFF) | (((uncomp_total / 4096) & 0x3F_FFFF) << 30);

    let mut rds5_hdr = [0u8; 16];
    rds5_hdr[0..4].copy_from_slice(RDS5_MAGIC);
    rds5_hdr[4..8].copy_from_slice(&(cnt as u32).to_le_bytes());
    rds5_hdr[8..16].copy_from_slice(&uncomp_total.to_le_bytes());
    out_f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    out_f.write_all(&rds5_hdr).map_err(|e| e.to_string())?;
    for &e in &new_idx {
        out_f.write_all(&e.to_le_bytes()).map_err(|e| e.to_string())?;
    }
    out_f.write_all(&etpf_hdr[0..16]).map_err(|e| e.to_string())?;
    out_f.flush().map_err(|e| e.to_string())?;
    out_f.sync_all().map_err(|e| e.to_string())?;
    Ok((c0_file_off, cnt, g6_off))
}

/// Pure-Rust RFC 6234 SHA-256 streaming hasher (zero extra dependencies, `--offline --locked` safe).
pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Sha256 {
    const H0: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];

    pub fn new() -> Self {
        Self {
            state: Self::H0,
            buf: [0u8; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = data.len().min(need);
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let blk = self.buf;
                Self::compress(&mut self.state, &blk);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let blk: [u8; 64] = data[..64].try_into().unwrap();
            Self::compress(&mut self.state, &blk);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bits;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] {
                *b = 0;
            }
            let blk = self.buf;
            Self::compress(&mut self.state, &blk);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let blk = self.buf;
        Self::compress(&mut self.state, &blk);
        let mut out = [0u8; 32];
        for (i, &w) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
        }
        out
    }
}

pub fn sha256_hex(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(64);
    for &b in digest {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0xF) as usize] as char);
    }
    s
}

/// Standalone streaming SHA-256 integrity helper (reads in 64 KiB chunks; never retains file bytes).
pub fn compute_file_sha256_and_len(path: &Path) -> Result<(u64, String), String> {
    let mut f = File::open(path).map_err(|e| format!("open {} for SHA-256: {e}", path.display()))?;
    let meta_len = f
        .metadata()
        .map_err(|e| format!("stat {}: {e}", path.display()))?
        .len();
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    let mut total = 0u64;
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("read {} for SHA-256: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    if total != meta_len {
        return Err(format!(
            "file length changed while hashing {}: stat={meta_len} read={total}",
            path.display()
        ));
    }
    Ok((total, sha256_hex(&hasher.finalize())))
}

/// Strictly validates that `--reuse-cooked` target exists as a regular file WITHOUT creating or altering it.
pub fn ensure_reuse_cooked_present(path: &Path) -> Result<(u64, String), String> {
    if !path.exists() {
        return Err(format!(
            "--reuse-cooked refused: expected pre-cooked sample archive does not exist at {} (silent recook forbidden)",
            path.display()
        ));
    }
    if !path.is_file() {
        return Err(format!(
            "--reuse-cooked refused: {} is not a regular file",
            path.display()
        ));
    }
    compute_file_sha256_and_len(path)
}

/// Strictly validates an existing `--reuse-cooked` archive against expected PC v2 header/descriptor/LUT metadata.
/// NEVER creates, truncates, or modifies `path` on either success or failure.
pub fn validate_reuse_cooked_matches(
    path: &Path,
    expected_descs: &[(u64, u64)],
    expected_lut32: &[usize; 32],
    expected_uncomp_total: u64,
) -> Result<ParsedV2Pack, String> {
    let _ = ensure_reuse_cooked_present(path)?;
    let parsed = open_and_validate_pc_v2_ttpf(path).map_err(|e| {
        format!(
            "--reuse-cooked rejected invalid/corrupt archive {}: {e} (original file untouched)",
            path.display()
        )
    })?;
    if parsed.etpf_descs.len() != expected_descs.len() {
        return Err(format!(
            "--reuse-cooked descriptor count mismatch in {}: archive={} expected={} (original file untouched)",
            path.display(),
            parsed.etpf_descs.len(),
            expected_descs.len()
        ));
    }
    if parsed.uncomp_total != expected_uncomp_total {
        return Err(format!(
            "--reuse-cooked uncomp_total mismatch in {}: archive={} expected={} (original file untouched)",
            path.display(),
            parsed.uncomp_total,
            expected_uncomp_total
        ));
    }
    if parsed.pc_lut32 != *expected_lut32 {
        return Err(format!(
            "--reuse-cooked pc_lut32 mismatch in {} (original file untouched)",
            path.display()
        ));
    }
    for (i, (&got, &exp)) in parsed
        .etpf_descs
        .iter()
        .zip(expected_descs.iter())
        .enumerate()
    {
        if got != exp {
            return Err(format!(
                "--reuse-cooked descriptor[{i}] mismatch in {}: archive=({:#018x},{:#018x}) expected=({:#018x},{:#018x}) (original file untouched)",
                path.display(),
                got.0,
                got.1,
                exp.0,
                exp.1
            ));
        }
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    type Dimension = PcTexDim;

    static TEST_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_test_path(tag: &str) -> PathBuf {
        let id = TEST_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "r209_audit_unit_{}_{}_{}.ttpf",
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

    fn make_desc(dim: PcTexDim, w: u32, h: u32, d_or_arr: u32, mips: u32, fmt: u32) -> PcTexDesc {
        PcTexDesc {
            dimension: dim,
            width: w,
            height: h,
            depth_or_array: d_or_arr,
            mips,
            format: fmt,
            samples: 1,
        }
    }

    /// Build a simulated `LiveGpuTiling` with arbitrary `live_std` and `packed_tiles`
    /// while preserving spec `tile_shape` and standard mip tile grids.
    fn simulate_live_gpu(
        disk: &PcV2SparseDiskLayout,
        live_std: u32,
        packed_tiles: u32,
    ) -> LiveGpuTiling {
        let (tw, th, td) = disk.tile_shape;
        let mut std_w = Vec::with_capacity(live_std as usize);
        let mut std_h = Vec::with_capacity(live_std as usize);
        let mut std_d = Vec::with_capacity(live_std as usize);
        let mut std_st = Vec::with_capacity(live_std as usize);
        let mut cur = 0u32;
        for m in 0..live_std {
            let mw = (disk.linear.base_width >> m).max(1);
            let mh = (disk.linear.base_height >> m).max(1);
            let md = (disk.linear.base_depth >> m).max(1);
            let wt = mw.div_ceil(tw).max(1);
            let ht = mh.div_ceil(th).max(1);
            let dt = md.div_ceil(td).max(1);
            std_w.push(wt);
            std_h.push(ht);
            std_d.push(dt);
            std_st.push(cur);
            cur += wt * ht * dt;
        }
        let live_packed = disk.mips - live_std;
        let pt = if live_packed > 0 { packed_tiles } else { 0 };
        LiveGpuTiling {
            reserved_ok: true,
            num_tiles_total: cur + pt,
            num_std_mips: live_std,
            num_packed_mips: live_packed,
            packed_tiles: pt,
            start_tile_packed: cur,
            tile_w: tw,
            tile_h: th,
            tile_d: td,
            std_w_tiles: std_w,
            std_h_tiles: std_h,
            std_d_tiles: std_d,
            std_start_tile: std_st,
        }
    }

    /// Deterministic non-zero valid-texel byte pattern keyed by `(slice, mip, row, col)`.
    fn synth_valid_row_bytes(slice: u32, mip: u32, y: u32, row_size: usize) -> Vec<u8> {
        let mut row = vec![0u8; row_size];
        for (x, b) in row.iter_mut().enumerate() {
            let v = (slice.wrapping_mul(73))
                ^ (mip.wrapping_mul(29))
                ^ (y.wrapping_mul(17))
                ^ ((x as u32).wrapping_mul(11))
                ^ 0xA5;
            *b = (v & 0xFF) as u8;
        }
        row
    }

    fn build_synthetic_slice_major_payload(layout: &PcV2SparseDiskLayout) -> Vec<u8> {
        let mut mem = vec![0u8; layout.total_bytes];
        for s in 0..layout.slices {
            for m in 0..layout.mips {
                let sub = layout.linear.slice0_sub(m);
                let base = (s as usize) * layout.slice_bytes + layout.mip_off_in_slice[m as usize];
                let pitch = sub.row_pitch as usize;
                let rs = sub.row_size_bytes as usize;
                for y in 0..sub.num_rows {
                    let row = synth_valid_row_bytes(s, m, y, rs);
                    let dst = base + (y as usize) * pitch;
                    mem[dst..dst + rs].copy_from_slice(&row);
                }
            }
        }
        mem
    }

    fn split_level_chunks(
        base_uncomp_off: u64,
        level_spans: &[(usize, usize)],
        payload: &[u8],
        max_chunk: usize,
    ) -> Vec<(u64, Vec<u8>)> {
        let mut sorted: Vec<(usize, usize)> = level_spans.to_vec();
        sorted.sort_by_key(|&(off, _)| off);
        let mut out = Vec::new();
        for (off, len) in sorted {
            let mut pos = 0usize;
            while pos < len {
                let take = (len - pos).min(max_chunk);
                out.push((
                    base_uncomp_off + (off + pos) as u64,
                    payload[off + pos..off + pos + take].to_vec(),
                ));
                pos += take;
            }
        }
        out
    }

    /// [Simulated-input unit test] Proves that the SAME texture yields byte-identical PC v2 disk
    /// page tables, offsets, tail page counts, and serialized payloads regardless of simulated
    /// GPU `live_std` or `packed_tiles` (1, 2, 4, or WARP packed=0).
    #[test]
    fn disk_layout_and_payload_invariant_across_simulated_gpus() {
        let cases = [
            // 2048x2048 m=10 BC1 (fmt 71): canon_std=4, rx9070 live_std=3
            (make_desc(Dimension::Tex2d, 2048, 2048, 1, 10, 71), 7u32, 3u32),
            // 2048x2048 m=10 BC7_SRGB (fmt 99): canon_std=4, rx9070 live_std=4
            (make_desc(Dimension::Tex2d, 2048, 2048, 1, 10, 99), 6u32, 4u32),
            // 512x512x3 m=8 BC1 (fmt 71) array: canon_std=2, rx9070 live_std=1
            (make_desc(Dimension::Tex2d, 512, 512, 3, 8, 71), 7u32, 1u32),
        ];

        for (desc, m0, m1) in cases {
            let lo = make_etpf_lo(
                desc.dimension,
                desc.width,
                desc.height,
                desc.depth_or_array,
                m0,
                m1,
                desc.format,
                true,
                false,
            );
            let disk_ref = compute_pc_v2_sparse_disk_layout(&desc, lo).expect("valid canonical disk layout");
            let payload_ref = scatter_sparse_slice_major_to_disk(
                &disk_ref,
                &build_synthetic_slice_major_payload(&disk_ref),
            )
            .expect("scatter");

            // Check exact known R45 numbers for 2048x2048 m=10 BC1:
            if desc.width == 2048 && desc.format == 71 {
                assert_eq!(disk_ref.tile_shape, (512, 256, 1));
                assert_eq!(disk_ref.canon_num_std, 4);
                assert_eq!(disk_ref.canon_num_packed, 6);
                assert_eq!(disk_ref.pc_packed_linear_bytes, 16384);
                assert_eq!(disk_ref.pc_packed_pages_64k, 1);
                assert_eq!(disk_ref.pc_slice_pages_64k, 44);
                assert_eq!(disk_ref.linear.total_bytes, 2_801_160);
            }

            // Simulate 5 distinct GPU GetResourceTiling profiles (including packed_tiles = 2 and 4!).
            let profiles = [
                (disk_ref.canon_num_std - 1, 1u32, LiveVsCanonRelation::LiveLtCanon),
                (disk_ref.canon_num_std - 1, 2u32, LiveVsCanonRelation::LiveLtCanon),
                (disk_ref.canon_num_std, 1u32, LiveVsCanonRelation::LiveEqCanon),
                (disk_ref.canon_num_std, 4u32, LiveVsCanonRelation::LiveEqCanon),
                (desc.mips, 0u32, LiveVsCanonRelation::LiveGtCanon),
            ];
            for (live_std, packed_tiles, expected_rel) in profiles {
                let live = simulate_live_gpu(&disk_ref, live_std, packed_tiles);
                let compat = validate_live_gpu_compat(&disk_ref, &live).expect("compat");
                assert_eq!(compat.relation, expected_rel);
                assert_eq!(compat.disk_packed_pages_64k, 1);
                assert_eq!(compat.live_packed_tiles, if desc.mips > live_std { packed_tiles } else { 0 });

                // Recompute canonical layout independently and assert byte-identical equality:
                let disk_again = compute_pc_v2_sparse_disk_layout(&desc, lo).unwrap();
                let payload_again = scatter_sparse_slice_major_to_disk(
                    &disk_again,
                    &build_synthetic_slice_major_payload(&disk_again),
                )
                .unwrap();
                assert_eq!(disk_again, disk_ref);
                assert_eq!(payload_again, payload_ref);
                // Critical Gap-2 check: even when live GPU reports packed_tiles=4, disk tail remains 1 page (64 KiB)!
                assert_eq!(disk_again.pc_packed_pages_64k, 1);
            }
        }
    }

    /// [Simulated-input unit test] Verifies true incremental disk-paged streaming on a divergent
    /// `2048x2048 m=10 BC1` (`live_std=3 < canon_std=4`, simulated RX 9070 tiling):
    /// - Loading ONLY disk tail (mips 4..10) NEVER reads mip 3's disk byte range or RDS5 chunks!
    /// - Promoting mip 3 reads ONLY mip 3's exact 64 KiB range from disk!
    /// - Eviction genuinely drops CPU buffers (`cpu_resident_bytes` decreases, `is_resident == false`),
    ///   and reload re-reads exact bytes fresh from the `.ttpf` archive on disk!
    #[test]
    fn simulated_incremental_paged_streaming_divergent_tail_no_premature_read() {
        let desc = make_desc(Dimension::Tex2d, 2048, 2048, 1, 10, 71);
        let lo = make_etpf_lo(Dimension::Tex2d, 2048, 2048, 1, 7, 3, 71, true, false);
        let disk = compute_pc_v2_sparse_disk_layout(&desc, lo).unwrap();
        let live = simulate_live_gpu(&disk, 3, 1);
        let compat = validate_live_gpu_compat(&disk, &live).unwrap();
        assert_eq!(compat.relation, LiveVsCanonRelation::LiveLtCanon);
        assert_eq!(compat.extra_hw_tail_mips, 3..4);

        let payload = build_synthetic_slice_major_payload(&disk);
        let hdr_len = 4096u64;
        let u_off = hdr_len;
        let hi = u_off / 4096;
        let level_spans: Vec<(usize, usize)> = disk
            .canon_slots
            .iter()
            .map(|s| (s.off_in_slice, s.bytes_per_slice))
            .collect();
        let chunks_in = split_level_chunks(u_off, &level_spans, &payload, 256 * 1024);
        let uncomp_total = u_off + payload.len() as u64;
        let path = temp_test_path("divergent_2k_bc1");
        write_pc_v2_ttpf_archive(
            &path,
            &[(lo, hi)],
            &PC_V2_GLOBAL_LUT32,
            &chunks_in,
            hdr_len,
            uncomp_total,
        )
        .expect("write v2 archive");

        let parsed = open_and_validate_pc_v2_ttpf(&path).expect("validate v2 archive");
        let ranges: Vec<(u64, u64)> = disk
            .canon_slots
            .iter()
            .map(|s| {
                (
                    u_off + s.off_in_slice as u64,
                    u_off + (s.off_in_slice + s.bytes_per_slice) as u64,
                )
            })
            .collect();
        let mip_ranges: Vec<Range<u32>> = disk
            .canon_slots
            .iter()
            .map(|s| s.mip_start..s.mip_end)
            .collect();
        let mut tracker = PagedDiskStreamTracker::new(ranges, mip_ranges);
        assert_eq!(tracker.cpu_resident_bytes(), 0);

        // Step 1: Load ONLY disk tail (slot 4: mips 4..10)
        let tail_slot = disk.canon_num_std as usize;
        let s1 = tracker
            .load_level_from_disk("LOAD_DISK_TAIL", tail_slot, &path, &parsed.chunks)
            .unwrap();
        assert_eq!(tracker.history()[s1].req_start, u_off);
        assert_eq!(tracker.history()[s1].req_end, u_off + 65536);
        assert_eq!(tracker.history()[s1].rds5_chunk_indices.len(), 1);
        assert_eq!(tracker.resident_mips(), vec![4, 5, 6, 7, 8, 9]);
        // CRITICAL ASSERTION: hardware extra tail mip 3 was NOT prematurely accessed!
        for extra_m in compat.extra_hw_tail_mips.clone() {
            tracker
                .assert_level_not_accessed_in_epoch(extra_m as usize, true)
                .expect("mip 3 must NOT be accessed while only disk tail is loaded");
        }
        // Verify valid bytes (excluding RowPitch padding) of mips 4..10 from slot 4's buffer ONLY:
        let tail_buf = tracker.level_bytes(tail_slot).unwrap();
        for m in 4..10u32 {
            let sub = disk.linear.slice0_sub(m);
            let rel_m = disk.mip_off_in_slice[m as usize] - disk.canon_slots[tail_slot].off_in_slice;
            for y in 0..sub.num_rows {
                let got = &tail_buf[rel_m + (y as usize) * (sub.row_pitch as usize)
                    ..rel_m + (y as usize) * (sub.row_pitch as usize) + (sub.row_size_bytes as usize)];
                assert_eq!(got, synth_valid_row_bytes(0, m, y, sub.row_size_bytes as usize).as_slice());
            }
        }

        // Step 2: Promote mip 3 (disk std slot 3, lives inside hardware packed tail on RX 9070!)
        let s2 = tracker
            .load_level_from_disk("PROMOTE_EXTRA_HW_TAIL_MIP", 3, &path, &parsed.chunks)
            .unwrap();
        assert_eq!(tracker.history()[s2].req_start, u_off + 65536);
        assert_eq!(tracker.history()[s2].req_end, u_off + 131072);
        assert_eq!(tracker.resident_mips(), vec![3, 4, 5, 6, 7, 8, 9]);
        assert!(tracker.assert_level_not_accessed_in_epoch(2, true).is_ok());

        // Steps 3..5: Promote slots 2, 1, 0
        for m in [2usize, 1, 0] {
            tracker
                .load_level_from_disk("PROMOTE_STD", m, &path, &parsed.chunks)
                .unwrap();
        }
        assert_eq!(tracker.cpu_resident_bytes(), disk.total_bytes);
        assert_eq!(tracker.resident_mips(), (0..10).collect::<Vec<u32>>());

        // Step 6: Evict mip 0 and mip 1, verify CPU buffers are genuinely dropped!
        tracker.evict_level("DEMOTE_EVICT", 0).unwrap();
        assert!(!tracker.is_resident(0));
        assert_eq!(
            tracker.cpu_resident_bytes(),
            disk.total_bytes - disk.canon_slots[0].bytes_per_slice
        );
        tracker.evict_level("DEMOTE_EVICT", 1).unwrap();
        assert!(!tracker.is_resident(1));
        assert_eq!(tracker.resident_mips(), (2..10).collect::<Vec<u32>>());

        // Step 7: Re-read evicted slots 1 and 0 fresh from `.ttpf` on disk & verify valid bytes!
        for m in [1usize, 0] {
            assert!(!tracker.is_resident(m));
            tracker
                .load_level_from_disk("RELOAD_FROM_DISK", m, &path, &parsed.chunks)
                .unwrap();
            let buf = tracker.level_bytes(m).unwrap();
            let sub = disk.linear.slice0_sub(m as u32);
            for y in 0..sub.num_rows {
                let got = &buf[(y as usize) * (sub.row_pitch as usize)
                    ..(y as usize) * (sub.row_pitch as usize) + (sub.row_size_bytes as usize)];
                assert_eq!(
                    got,
                    synth_valid_row_bytes(0, m as u32, y, sub.row_size_bytes as usize).as_slice()
                );
            }
        }

        // Step 8: Full eviction + new epoch verifying anti-premature-read on reload of disk tail
        for slot in 0..tracker.num_levels() {
            tracker.evict_level("EVICT_ALL", slot).unwrap();
        }
        assert_eq!(tracker.cpu_resident_bytes(), 0);
        tracker.mark_new_epoch();
        tracker
            .load_level_from_disk("RELOAD_TAIL_ONLY", tail_slot, &path, &parsed.chunks)
            .unwrap();
        tracker
            .assert_level_not_accessed_in_epoch(3, true)
            .expect("mip 3 must NOT be accessed during tail-only reload");

        let _ = std::fs::remove_file(&path);
    }

    /// [Simulated-input unit test] Verifies multi-slice array `level-entry-major` slice order,
    /// per-entry disk-paged reading, CPU buffer release on eviction, and fresh disk reload
    /// for divergent `512x512x3 m=8 BC1` (`live_std=1 < canon_std=2`).
    #[test]
    fn simulated_array_slice_order_and_paged_streaming() {
        let desc = make_desc(Dimension::Tex2d, 512, 512, 3, 8, 71);
        let lo = make_etpf_lo(Dimension::Tex2d, 512, 512, 3, 7, 1, 71, true, false);
        let disk = compute_pc_v2_sparse_disk_layout(&desc, lo).unwrap();
        assert_eq!(disk.canon_num_std, 2);
        assert_eq!(disk.pc_slice_pages_64k, 4);
        assert_eq!(disk.pc_total_pages_64k, 12);
        assert_eq!(disk.disk_entries.len(), 2);
        // Entry 0 (mip 0): off_in_slice=128KiB, part=128KiB -> disk [384KiB..768KiB)
        // Entry 1 (mips 1..8): off_in_slice=0, part=128KiB -> disk [0..384KiB)
        assert_eq!(disk.disk_entries[0].off_in_slice, 131072);
        assert_eq!(disk.disk_entries[1].off_in_slice, 0);

        let live = simulate_live_gpu(&disk, 1, 1);
        let compat = validate_live_gpu_compat(&disk, &live).unwrap();
        assert_eq!(compat.relation, LiveVsCanonRelation::LiveLtCanon);

        let slice_major = build_synthetic_slice_major_payload(&disk);
        let disk_payload = scatter_sparse_slice_major_to_disk(&disk, &slice_major).unwrap();
        let hdr_len = 4096u64;
        let u_off = hdr_len;
        let hi = u_off / 4096;
        let entry_spans: Vec<(usize, usize)> = disk
            .disk_entries
            .iter()
            .map(|e| (e.disk_rel_off, e.disk_total_bytes))
            .collect();
        let chunks_in = split_level_chunks(u_off, &entry_spans, &disk_payload, 256 * 1024);
        let path = temp_test_path("divergent_array_512x3_bc1");
        write_pc_v2_ttpf_archive(
            &path,
            &[(lo, hi)],
            &PC_V2_GLOBAL_LUT32,
            &chunks_in,
            hdr_len,
            u_off + disk_payload.len() as u64,
        )
        .unwrap();
        let parsed = open_and_validate_pc_v2_ttpf(&path).unwrap();

        let ranges: Vec<(u64, u64)> = disk
            .disk_entries
            .iter()
            .map(|e| {
                (
                    u_off + e.disk_rel_off as u64,
                    u_off + (e.disk_rel_off + e.disk_total_bytes) as u64,
                )
            })
            .collect();
        let mip_ranges: Vec<Range<u32>> = disk
            .disk_entries
            .iter()
            .map(|e| e.mip_start..e.mip_end)
            .collect();
        let mut tracker = PagedDiskStreamTracker::new(ranges, mip_ranges);

        // Coarsest entry (entry 1: mips 1..8 across all 3 slices)
        tracker
            .load_level_from_disk("ARRAY_LOAD_COARSE", 1, &path, &parsed.chunks)
            .unwrap();
        tracker
            .assert_level_not_accessed_in_epoch(0, true)
            .expect("finest array entry 0 must not be read during coarse load");
        // Verify strict slice ordering (slice 0 != slice 1 != slice 2) inside entry 1:
        let e1 = disk.disk_entries[1];
        let e1_buf = tracker.level_bytes(1).unwrap();
        for s in 0..3u32 {
            let s_base = (s as usize) * e1.part_bytes_per_slice;
            for m in e1.mip_start..e1.mip_end {
                let sub = disk.linear.slice0_sub(m);
                let rel_m = disk.mip_off_in_slice[m as usize] - e1.off_in_slice;
                let row0 = &e1_buf[s_base + rel_m..s_base + rel_m + sub.row_size_bytes as usize];
                assert_eq!(row0, synth_valid_row_bytes(s, m, 0, sub.row_size_bytes as usize).as_slice());
            }
        }

        // Promote entry 0 (mip 0), evict entry 0, reload entry 0 from disk, verify slice order:
        tracker
            .load_level_from_disk("ARRAY_PROMOTE_FINE", 0, &path, &parsed.chunks)
            .unwrap();
        tracker.evict_level("ARRAY_EVICT_FINE", 0).unwrap();
        assert!(!tracker.is_resident(0));
        tracker
            .load_level_from_disk("ARRAY_RELOAD_FINE", 0, &path, &parsed.chunks)
            .unwrap();
        let e0 = disk.disk_entries[0];
        let e0_buf = tracker.level_bytes(0).unwrap();
        for s in 0..3u32 {
            let s_base = (s as usize) * e0.part_bytes_per_slice;
            let sub = disk.linear.slice0_sub(0);
            let row0 = &e0_buf[s_base..s_base + sub.row_size_bytes as usize];
            assert_eq!(row0, synth_valid_row_bytes(s, 0, 0, sub.row_size_bytes as usize).as_slice());
        }

        let _ = std::fs::remove_file(&path);
    }

    /// [Simulated-input unit test] Verifies strict fail-closed rejection on boundary overflows,
    /// unsupported formats/dimensions, overlapping disk entries, and live GPU mismatches
    /// (NO silent clamping, NO zero-filling, NO fallback).
    #[test]
    fn reject_out_of_bounds_and_unsupported_layouts() {
        // 1. slots_needed >= 7 MUST be rejected (NOT silently clamped to 5!)
        // 16384x16384 m=12 BC7 (tile=256x256): mips 0..6 are >=256 -> canon_std=7, canon_packed=5 -> slots_needed=8!
        let d_slots = make_desc(Dimension::Tex2d, 16384, 16384, 1, 12, 98);
        let lo_slots = make_etpf_lo(Dimension::Tex2d, 16384, 16384, 1, 12, 0, 98, true, false);
        assert!(matches!(
            compute_pc_v2_sparse_disk_layout(&d_slots, lo_slots),
            Err(LayoutReject::TooManySlots { slots_needed: 8, max_slots: 6 })
        ));

        // 2. slice_tiles > 4095 (16384x16384 m=1 BC7 -> 64*64 = 4096 tiles > 4095)
        let d_slice = make_desc(Dimension::Tex2d, 16384, 16384, 1, 1, 98);
        let lo_slice = make_etpf_lo(Dimension::Tex2d, 16384, 16384, 1, 1, 0, 98, true, false);
        assert!(matches!(
            compute_pc_v2_sparse_disk_layout(&d_slice, lo_slice),
            Err(LayoutReject::MipPagesOverflow { mip_pages: 4096, .. })
        ));

        // 3. total_tiles > 65535 (2048x2048x1025 m=1 BC7 -> 64 * 1025 = 65600 > 65535)
        let d_tot = make_desc(Dimension::Tex2d, 2048, 2048, 1025, 1, 98);
        let lo_tot = make_etpf_lo(Dimension::Tex2d, 2048, 2048, 1025, 1, 0, 98, true, false);
        assert!(matches!(
            compute_pc_v2_sparse_disk_layout(&d_tot, lo_tot),
            Err(LayoutReject::TotalTilesOverflow { total_tiles: 65600 })
        ));

        // 4. ETPF m1 > canon_num_std (512x512 m=8 BC1 has canon_std=2, set m1=4)
        let d_m1 = make_desc(Dimension::Tex2d, 512, 512, 1, 8, 71);
        let lo_m1 = make_etpf_lo(Dimension::Tex2d, 512, 512, 1, 4, 4, 71, true, false);
        assert!(matches!(
            compute_pc_v2_sparse_disk_layout(&d_m1, lo_m1),
            Err(LayoutReject::M1ExceedsCanonStd { m1: 4, canon_std: 2 })
        ));

        // 5. Unsupported formats & dimensions & zero extent
        assert!(matches!(
            dxgi_format_spec(0),
            Err(LayoutReject::UnsupportedFormat(0))
        ));
        assert!(matches!(
            dxgi_format_spec(20), // D32_FLOAT_S8X24_UINT depth-stencil rejected for color .ttpf
            Err(LayoutReject::UnsupportedFormat(20))
        ));
        assert!(matches!(
            d3d12_standard_tile_shape(Dimension::Tex1d, 28),
            Err(LayoutReject::UnsupportedSparseDimension(Dimension::Tex1d))
        ));
        assert!(matches!(
            d3d12_standard_tile_shape(Dimension::Tex3d, 71),
            Err(LayoutReject::UnsupportedSparse3dBlockCompressed(71))
        ));
        assert!(matches!(
            compute_pc_copyable_footprints(Dimension::Tex2d, 0, 256, 1, 1, 71),
            Err(LayoutReject::InvalidExtent { .. })
        ));

        // 6. Overlapping or gapped disk entries rejected
        assert!(matches!(
            validate_disjoint_full_coverage(&[(0, 65536), (32768, 65536)], 131072),
            Err(LayoutReject::OverlappingOrGappedDiskEntries { .. })
        ));
        assert!(matches!(
            validate_disjoint_full_coverage(&[(0, 65536), (131072, 65536)], 196608),
            Err(LayoutReject::OverlappingOrGappedDiskEntries { .. })
        ));

        // 7. Live GPU tile_shape and GetCopyableFootprints mismatches rejected
        let d_ok = make_desc(Dimension::Tex2d, 2048, 2048, 1, 10, 71);
        let lo_ok = make_etpf_lo(Dimension::Tex2d, 2048, 2048, 1, 7, 3, 71, true, false);
        let disk = compute_pc_v2_sparse_disk_layout(&d_ok, lo_ok).unwrap();
        let mut bad_live = simulate_live_gpu(&disk, 3, 1);
        bad_live.tile_w = 256; // Wrong tile_w for BC1 (spec is 512)!
        assert!(matches!(
            validate_live_gpu_compat(&disk, &bad_live),
            Err(LayoutReject::LiveTileShapeMismatch {
                spec: (512, 256, 1),
                live: (256, 256, 1),
            })
        ));
        let mut live_offs: Vec<u64> = disk.linear.subs.iter().map(|s| s.offset).collect();
        let live_rp: Vec<u32> = disk.linear.subs.iter().map(|s| s.row_pitch).collect();
        let live_nr: Vec<u32> = disk.linear.subs.iter().map(|s| s.num_rows).collect();
        let live_rsz: Vec<u64> = disk.linear.subs.iter().map(|s| s.row_size_bytes).collect();
        assert!(validate_live_copyable_footprints(
            &disk.linear,
            &live_offs,
            &live_rp,
            &live_nr,
            &live_rsz,
            disk.linear.total_bytes,
        )
        .is_ok());
        live_offs[5] += 512;
        assert!(matches!(
            validate_live_copyable_footprints(
                &disk.linear,
                &live_offs,
                &live_rp,
                &live_nr,
                &live_rsz,
                disk.linear.total_bytes,
            ),
            Err(LayoutReject::LiveFootprintMismatch { .. })
        ));
    }

    /// [Simulated-input unit test] Verifies fail-closed archive validation against overlapping
    /// texture ranges, short/truncated reads, bit59 LUT mismatch, legacy `0x50`, raw Xbox `0x00`,
    /// unknown markers, corrupt headers, and illegal BCPack codecs inside v2 archives.
    #[test]
    fn reject_overlapping_short_read_lut_mismatch_and_legacy_packs() {
        // Build a valid 3-texture archive:
        // tex[0]: 64x64 m=5 BC1 (Cat C 4KB coarsest-first)
        // tex[1]: 64x64x6 m=7 BC7 (Cat B bit59=1, 2 levels -> 32768 B [lut 8] + 65536 B [lut 11])
        // tex[2]: 512x512 m=8 BC7 (Cat D bit59=0 has_lut=1, 4 levels -> 8K + 16K + 64K + 256K)
        let lut = PC_V2_GLOBAL_LUT32;
        let lo0 = make_etpf_lo(Dimension::Tex2d, 64, 64, 1, 5, 0, 71, false, false);
        let lo1 = make_etpf_lo(Dimension::Tex2d, 64, 64, 6, 6, 1, 98, false, true);
        let lo2 = make_etpf_lo(Dimension::Tex2d, 512, 512, 1, 5, 3, 98, false, false);
        let hdr_len = 4096u64;
        let u0 = hdr_len;
        let lay0 = compute_pc_v2_4kb_coarsest_layout(&make_desc(Dimension::Tex2d, 64, 64, 1, 5, 71))
            .unwrap();
        let len0 = lay0.total_bytes;
        assert_eq!(len0, 16384);
        let u1 = u0 + len0 as u64;
        let hi0 = u0 / 4096;
        // Level 0 (mip_shift=1: 32x32x6 m=6 BC7 -> 30224 -> ceil = 32768 = lut[8])
        // Level 1 (mip_shift=0: 64x64x6 m=7 BC7 -> 54800 -> ceil = 65536 = lut[11])
        let hi1 = (u1 / 4096) | (8u64 << 21) | (11u64 << 26);
        let (b59_levels, len1) = compute_pc_v2_bit59_levels(
            &make_desc(Dimension::Tex2d, 64, 64, 6, 7, 98),
            lo1,
            hi1,
            &lut,
        )
        .unwrap();
        assert_eq!(b59_levels.len(), 2);
        assert_eq!(len1, 32768 + 65536);

        let u2 = u1 + len1 as u64;
        let lay2 = compute_pc_v2_4kb_coarsest_layout(&make_desc(Dimension::Tex2d, 512, 512, 1, 8, 98))
            .unwrap();
        let (cat_d_lvs, hi2_lut_bits) = plan_pc_v2_4kb_streaming_levels(&lay2, lo2, &lut).unwrap();
        assert_eq!(cat_d_lvs.len(), 4);
        assert_eq!(
            cat_d_lvs.iter().map(|l| l.disk_len).collect::<Vec<_>>(),
            vec![8192, 16384, 65536, 262144]
        );
        let (lo2, hi2_base_off) = compute_pc_v2_4kb_pool1_meta(lay2.total_bytes, lo2, cat_d_lvs.len());
        let hi2 = (u2 / 4096) | hi2_lut_bits | hi2_base_off;
        let checked_d = compute_pc_v2_4kb_streaming_levels(&lay2, lo2, hi2, &lut).unwrap();
        assert_eq!(checked_d, cat_d_lvs);
        assert!(
            compute_pc_v2_4kb_streaming_levels(&lay2, lo2, (u2 / 4096) | hi2_lut_bits, &lut).is_err(),
            "missing hi[53..57] base offset on Pool1 Cat D texture must fail closed"
        );

        let mut chunks_in = vec![
            (u0, vec![0x11u8; len0]),
            (u1, vec![0x22u8; 32768]),
            (u1 + 32768, vec![0x33u8; 65536]),
        ];
        for lv in &cat_d_lvs {
            chunks_in.push((u2 + lv.rel_off as u64, vec![0x44u8; lv.disk_len]));
        }
        let uncomp_total = u2 + lay2.total_bytes as u64;
        let valid_path = temp_test_path("valid_reject_base");
        let (c0_file_off, cnt, g6_off) = write_pc_v2_ttpf_archive(
            &valid_path,
            &[(lo0, hi0), (lo1, hi1), (lo2, hi2)],
            &lut,
            &chunks_in,
            hdr_len,
            uncomp_total,
        )
        .unwrap();
        let parsed = open_and_validate_pc_v2_ttpf(&valid_path).expect("valid base archive");
        assert_eq!(parsed.etpf_descs.len(), 3);

        // Short-read check on range extending past uncomp_total:
        assert_eq!(
            read_v2_range_traced(&valid_path, &parsed.chunks, u2, lay2.total_bytes + 4096).err(),
            Some(V2RejectReason::ShortRead)
        );

        let valid_bytes = std::fs::read(&valid_path).unwrap();
        let c0_off = c0_file_off as usize;
        let tr_off = 16 + cnt * 8;

        let check_mut = |name: &str, mutate: &dyn Fn(&mut Vec<u8>), expected: V2RejectReason| {
            let mut b = valid_bytes.clone();
            mutate(&mut b);
            let p = temp_test_path(name);
            std::fs::write(&p, &b).unwrap();
            let got = open_and_validate_pc_v2_ttpf(&p).err();
            let _ = std::fs::remove_file(&p);
            assert_eq!(got, Some(expected), "case={name}");
        };

        // 1. Legacy 0x50 marker rejected (ZERO fallback)
        check_mut(
            "legacy_0x50",
            &|b| {
                b[tr_off + 7] = ETPF_LEGACY_V1_MARKER;
                b[c0_off + 7] = ETPF_LEGACY_V1_MARKER;
            },
            V2RejectReason::LegacyV1Marker0x50,
        );
        // 2. Raw Xbox 0x00 marker rejected
        check_mut(
            "raw_xbox_0x00",
            &|b| {
                b[tr_off + 7] = 0x00;
                b[c0_off + 7] = 0x00;
            },
            V2RejectReason::RawXboxMarker0x00,
        );
        // 3. Unknown marker rejected
        check_mut(
            "unknown_marker_0x51",
            &|b| {
                b[tr_off + 7] = 0x51;
                b[c0_off + 7] = 0x51;
            },
            V2RejectReason::UnknownMarker(0x51),
        );
        // 4. Overlapping texture ranges rejected (point tex[1] back to tex[0]'s u_off!)
        check_mut(
            "overlapping_ranges",
            &|b| {
                let o = c0_off + 16 + 16 + 8; // tex[1].hi
                let mut h = u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
                h = (h & !ETPF_MAX_OFFSET_4K) | (u0 / 4096);
                b[o..o + 8].copy_from_slice(&h.to_le_bytes());
            },
            V2RejectReason::OverlappingTextureRanges,
        );
        // 5. Global LUT mismatch (zero out lut[29]!)
        check_mut(
            "global_lut_zero_29",
            &|b| {
                let o = c0_off + g6_off + 16 + 29 * 4;
                b[o..o + 4].copy_from_slice(&0u32.to_le_bytes());
            },
            V2RejectReason::Bit59LutMismatch,
        );
        // 6. Cat D LUT index mismatch (corrupt tex[2] level-0 LUT idx from 2 (8K) -> 1 (4K)!)
        check_mut(
            "cat_d_lut_mismatch",
            &|b| {
                let o = c0_off + 16 + 2 * 16 + 8; // tex[2].hi
                let mut h = u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
                h = (h & !(0x1Fu64 << 21)) | (1u64 << 21);
                b[o..o + 8].copy_from_slice(&h.to_le_bytes());
            },
            V2RejectReason::Bit59LutMismatch,
        );
        // 7. Descriptor OOB rejected
        check_mut(
            "desc_oob",
            &|b| {
                let o = c0_off + 16 + 8; // tex[0].hi
                let mut h = u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
                h = (h & !ETPF_MAX_OFFSET_4K) | ETPF_MAX_OFFSET_4K;
                b[o..o + 8].copy_from_slice(&h.to_le_bytes());
            },
            V2RejectReason::DescriptorOutOfBounds,
        );
        // 8. Truncated archive rejected
        check_mut(
            "truncated_file",
            &|b| b.truncate(b.len() - 16),
            V2RejectReason::BadChunkBounds,
        );
        // 9. Illegal BCPack codec4=1 inside v2 archive rejected
        check_mut(
            "illegal_bcpack_codec",
            &|b| {
                let q1_off = 16 + 8; // idx[1]
                let mut q1 = u64::from_le_bytes(b[q1_off..q1_off + 8].try_into().unwrap());
                q1 = (q1 & !(0xFu64 << 26)) | (1u64 << 26);
                b[q1_off..q1_off + 8].copy_from_slice(&q1.to_le_bytes());
            },
            V2RejectReason::BadChunkBounds,
        );
        // 10. Short/corrupt zlib chunk payload detected on read_v2_range_traced
        let mut corrupt_z = valid_bytes.clone();
        let ch1 = parsed.chunks[1];
        assert_eq!(
            ch1.codec4, 8,
            "expected zlib-compressed chunk 1 for corrupt-zlib short-read test"
        );
        let pos = ch1.file_off as usize;
        corrupt_z[pos] ^= 0xFF;
        corrupt_z[pos + 1] ^= 0xFF;
        let p_z = temp_test_path("corrupt_zlib_chunk");
        std::fs::write(&p_z, &corrupt_z).unwrap();
        assert_eq!(
            read_v2_range_traced(&p_z, &parsed.chunks, u0, len0).err(),
            Some(V2RejectReason::ShortRead)
        );
        let _ = std::fs::remove_file(&p_z);

        let _ = std::fs::remove_file(&valid_path);
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        let mut h_empty = Sha256::new();
        h_empty.update(b"");
        assert_eq!(
            sha256_hex(&h_empty.finalize()),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let mut h_abc = Sha256::new();
        h_abc.update(b"abc");
        assert_eq!(
            sha256_hex(&h_abc.finalize()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let mut h_multi = Sha256::new();
        h_multi.update(b"abcdbcdecdefdefgefghfghighijhijk");
        h_multi.update(b"ijkljklmklmnlmnomnopnopq");
        assert_eq!(
            sha256_hex(&h_multi.finalize()),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    /// Regression test: `--reuse-cooked` on a missing file MUST fail non-zero and MUST NOT create the file.
    #[test]
    fn reuse_cooked_missing_file_fails_without_creating_file() {
        let missing = temp_test_path("reuse_missing_must_not_create");
        let _ = std::fs::remove_file(&missing);
        assert!(!missing.exists());

        let r1 = ensure_reuse_cooked_present(&missing);
        assert!(r1.is_err(), "expected error on missing reuse-cooked archive");
        assert!(
            !missing.exists(),
            "missing file must NOT be created by ensure_reuse_cooked_present"
        );

        let lo0 = make_etpf_lo(Dimension::Tex2d, 64, 64, 1, 5, 0, 71, false, false);
        let r2 = validate_reuse_cooked_matches(&missing, &[(lo0, 1)], &PC_V2_GLOBAL_LUT32, 20480);
        assert!(r2.is_err(), "expected error on missing reuse-cooked archive");
        assert!(
            !missing.exists(),
            "missing file must NOT be created by validate_reuse_cooked_matches"
        );
    }

    /// Regression test: `--reuse-cooked` MUST reject corrupt or mismatched archives WITHOUT modifying the file.
    #[test]
    fn reuse_cooked_corrupt_or_mismatched_file_rejected_without_modifying() {
        let lo0 = make_etpf_lo(Dimension::Tex2d, 64, 64, 1, 5, 0, 71, false, false);
        let hdr_len = 4096u64;
        let u0 = hdr_len;
        let len0 = compute_pc_v2_4kb_coarsest_layout(&make_desc(Dimension::Tex2d, 64, 64, 1, 5, 71))
            .unwrap()
            .total_bytes;
        let hi0 = u0 / 4096;
        let uncomp_total = u0 + len0 as u64;
        let path = temp_test_path("reuse_valid_and_mismatch");
        write_pc_v2_ttpf_archive(
            &path,
            &[(lo0, hi0)],
            &PC_V2_GLOBAL_LUT32,
            &[(u0, vec![0x5Au8; len0])],
            hdr_len,
            uncomp_total,
        )
        .unwrap();
        let (orig_len, orig_sha) = compute_file_sha256_and_len(&path).unwrap();

        // Exact match succeeds and leaves file untouched:
        assert!(
            validate_reuse_cooked_matches(
                &path,
                &[(lo0, hi0)],
                &PC_V2_GLOBAL_LUT32,
                uncomp_total
            )
            .is_ok()
        );
        assert_eq!(compute_file_sha256_and_len(&path).unwrap(), (orig_len, orig_sha.clone()));

        // Descriptor count mismatch rejected without touching file:
        assert!(
            validate_reuse_cooked_matches(
                &path,
                &[(lo0, hi0), (lo0, hi0 + 2)],
                &PC_V2_GLOBAL_LUT32,
                uncomp_total
            )
            .is_err()
        );
        assert_eq!(compute_file_sha256_and_len(&path).unwrap(), (orig_len, orig_sha.clone()));

        // LUT mismatch rejected without touching file:
        let mut alt_lut = PC_V2_GLOBAL_LUT32;
        alt_lut[29] = 57344;
        assert!(
            validate_reuse_cooked_matches(&path, &[(lo0, hi0)], &alt_lut, uncomp_total).is_err()
        );
        assert_eq!(compute_file_sha256_and_len(&path).unwrap(), (orig_len, orig_sha.clone()));

        // Uncompressed total mismatch rejected without touching file:
        assert!(
            validate_reuse_cooked_matches(
                &path,
                &[(lo0, hi0)],
                &PC_V2_GLOBAL_LUT32,
                uncomp_total + 4096
            )
            .is_err()
        );
        assert_eq!(compute_file_sha256_and_len(&path).unwrap(), (orig_len, orig_sha.clone()));

        // Corrupt file on disk rejected without altering the corrupt file:
        let mut corrupt = std::fs::read(&path).unwrap();
        corrupt[0] = b'X';
        std::fs::write(&path, &corrupt).unwrap();
        let (cor_len, cor_sha) = compute_file_sha256_and_len(&path).unwrap();
        assert!(
            validate_reuse_cooked_matches(
                &path,
                &[(lo0, hi0)],
                &PC_V2_GLOBAL_LUT32,
                uncomp_total
            )
            .is_err()
        );
        assert_eq!(compute_file_sha256_and_len(&path).unwrap(), (cor_len, cor_sha));

        let _ = std::fs::remove_file(&path);
    }

    /// Verifies Cat D (`bit59=0 has_lut=1`) coarsest-first 4 KiB streaming layouts across all 3
    /// global extension LUT slots (`[29]=36864, [30]=61440, [31]=126976`), `m0=0` 3-mip textures,
    /// `m1=1` textures, and `m1=3` textures (`ttdb_peds_1_3[2015]` 512x512 BC7).
    #[test]
    fn cat_d_4kb_coarsest_first_all_extension_lut_slots_exact() {
        let cases: &[(&str, u32, u32, u32, u32, u32, &[usize])] = &[
            ("peds_512x512_bc7_m5_m3", 512, 512, 5, 3, 98, &[8192, 16384, 65536, 262144]),
            ("vfx_512x512_bc4_m5_m3_disc4", 512, 512, 5, 3, 80, &[8192, 8192, 32768, 131072]),
            ("interiors_1024x64_bc7_lt96k", 1024, 64, 2, 3, 99, &[4096, 4096, 16384, 65536]),
            ("256x256_bc7_m6_m1", 256, 256, 6, 1, 98, &[24576, 65536]),
            ("1024x1024_bc1_m0_m3", 1024, 1024, 0, 3, 71, &[32768, 131072, 524288]),
            ("64x512_bc1_lut29_36k", 64, 512, 9, 1, 71, &[36864, 32768]),
            ("64x256_r8_lut30_60k", 64, 256, 4, 1, 65, &[61440, 65536]),
            ("128x512_r8_lut31_124k", 128, 512, 5, 1, 65, &[126976, 131072]),
        ];
        for &(name, w, h, m0, m1, fmt, exp_lvs) in cases {
            let desc = make_desc(Dimension::Tex2d, w, h, 1, m0 + m1, fmt);
            let orig_lo = make_etpf_lo(Dimension::Tex2d, w, h, 1, m0, m1, fmt, false, false);
            let lay = compute_pc_v2_4kb_coarsest_layout(&desc).expect(name);
            let (lvs, hi_bits) =
                plan_pc_v2_4kb_streaming_levels(&lay, orig_lo, &PC_V2_GLOBAL_LUT32).expect(name);
            let got: Vec<usize> = lvs.iter().map(|l| l.disk_len).collect();
            assert_eq!(got.as_slice(), exp_lvs, "case={name}");
            let sum: usize = got.iter().sum();
            assert_eq!(sum, lay.total_bytes, "case={name} sum == total_bytes");
            let (v2_lo, hi_base_off) = compute_pc_v2_4kb_pool1_meta(lay.total_bytes, orig_lo, lvs.len());
            let v2_hi = hi_bits | hi_base_off;
            let recheck = compute_pc_v2_4kb_streaming_levels(&lay, v2_lo, v2_hi, &PC_V2_GLOBAL_LUT32)
                .expect(name);
            assert_eq!(recheck, lvs, "case={name} roundtrip");

            // Regression check for Discovery #4 (`ttdb_vfx[909]` 512x512 BC4): stale Xbox hi[53..57]=5
            // MUST be rejected fail-closed while PC v2 hi[53..57]=4 passes!
            if name == "vfx_512x512_bc4_m5_m3_disc4" {
                let sw3_lo = (orig_lo & !ETPF_LO_SMALL_POOL_LV_MASK) | (3u64 << 56);
                let (fixed_lo, fixed_off) = compute_pc_v2_4kb_pool1_meta(lay.total_bytes, sw3_lo, lvs.len());
                assert_eq!((fixed_lo >> 56) & 7, 3);
                assert_eq!((fixed_off >> 53) & 0xF, 4, "0x30000 - 0x2c000 == 0x4000");
                compute_pc_v2_4kb_streaming_levels(&lay, fixed_lo, hi_bits | fixed_off, &PC_V2_GLOBAL_LUT32)
                    .expect("PC v2 hi53=4 must pass");
                let stale_xbox_hi = hi_bits | (5u64 << 53);
                assert!(
                    compute_pc_v2_4kb_streaming_levels(&lay, fixed_lo, stale_xbox_hi, &PC_V2_GLOBAL_LUT32).is_err(),
                    "stale Xbox hi53=5 must be rejected fail-closed"
                );
            }
            // Regression check for `< 0x18001` (`ttdb_interiors_0_3[25]` 1024x64 BC7, tot=0x16000):
            // sw=3 < n_lv=4 MUST be bumped to sw=4 with hi53=0, and unbumped sw=3 rejected fail-closed!
            if name == "interiors_1024x64_bc7_lt96k" {
                let sw3_lo = (orig_lo & !ETPF_LO_SMALL_POOL_LV_MASK) | (3u64 << 56);
                let (fixed_lo, fixed_off) = compute_pc_v2_4kb_pool1_meta(lay.total_bytes, sw3_lo, lvs.len());
                assert_eq!((fixed_lo >> 56) & 7, 4, "tot=0x16000 < 0x18001 must bump sw 3 -> 4");
                assert_eq!(fixed_off, 0);
                compute_pc_v2_4kb_streaming_levels(&lay, fixed_lo, hi_bits, &PC_V2_GLOBAL_LUT32)
                    .expect("bumped sw=4 hi53=0 must pass");
                assert!(
                    compute_pc_v2_4kb_streaming_levels(&lay, sw3_lo, hi_bits | (1u64 << 53), &PC_V2_GLOBAL_LUT32).is_err(),
                    "unbumped sw=3 with tot < 0x18001 must be rejected fail-closed"
                );
            }
            // Verify resident_bytes covers every mip fm..mips strictly
            for fm in 0..(m0 + m1) {
                let res = lay.resident_bytes(fm);
                for m in fm..(m0 + m1) {
                    let end = lay.mip_off[m as usize] + lay.linear.subs[m as usize].sub_exact_bytes as usize;
                    assert!(end <= res, "case={name} fm={fm} m={m} end={end} > res={res}");
                }
            }
        }
    }

    #[test]
    fn phase3_ttpf_v2_zstd_flags3_roundtrip_and_flags1_fail_closed() {
        // Verify Zstd magic is mathematically disjoint from RFC 1950 zlib FCHECK (`% 31 == 0`)
        assert_ne!(((ZSTD_MAGIC[0] as u16) * 256 + (ZSTD_MAGIC[1] as u16)) % 31, 0);
        assert!(is_valid_g6t2_flags(G6T2_FLAGS_PC_V2));
        assert!(is_valid_g6t2_flags(G6T2_FLAGS_PC_V2 | G6T2_FLAGS_PC_V2_ZSTD));
        assert!(!is_valid_g6t2_flags(0));
        assert!(!is_valid_g6t2_flags(G6T2_FLAGS_PC_V2_ZSTD));
        assert!(!is_valid_g6t2_flags(4));
        assert!(!is_valid_g6t2_flags(7));

        let desc = make_desc(Dimension::Tex2d, 128, 128, 1, 1, 71); // BC1 8192B
        let lay = compute_pc_v2_4kb_coarsest_layout(&desc).unwrap();
        let lo = make_etpf_lo(Dimension::Tex2d, 128, 128, 1, 1, 0, 71, false, false);
        let hdr_u = 4096u64;
        let u_off = hdr_u;
        let hi = (u_off / 4096) & 0x001F_FFFF;
        let mut raw = vec![0u8; lay.total_bytes];
        for (i, b) in raw.iter_mut().enumerate() {
            *b = ((i / 17).wrapping_mul(29) ^ (i % 7)) as u8;
        }
        let uncomp_total = hdr_u + lay.total_bytes as u64;
        let dir = std::env::temp_dir().join(format!("gta6_p3_zstd_v2_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p_zstd = dir.join("test_zstd.ttpf");

        let (c0_off, _cnt, g6_off) = write_pc_v2_ttpf_archive_with_codec(
            &p_zstd,
            &[(lo, hi)],
            &PC_V2_GLOBAL_LUT32,
            &[(u_off, raw.clone())],
            hdr_u,
            uncomp_total,
            true,
            15,
        )
        .unwrap();

        let parsed = open_and_validate_pc_v2_ttpf(&p_zstd).expect("zstd flags=3 must validate");
        assert!(parsed.allows_zstd);
        let mut f = File::open(&p_zstd).unwrap();
        validate_v2_rds5_all_chunks_handle(&mut f, &parsed).expect("all zstd chunks valid");
        let tr = read_v2_range_from_pack_handle(&mut f, &parsed, u_off, raw.len()).unwrap();
        assert_eq!(tr.data, raw);

        // Downgrading G6T2.flags from 3 -> 1 on disk while leaving Zstd chunk MUST fail closed!
        let mut tampered = std::fs::read(&p_zstd).unwrap();
        let flags_pos = c0_off as usize + g6_off + 12;
        tampered[flags_pos..flags_pos + 4].copy_from_slice(&G6T2_FLAGS_PC_V2.to_le_bytes());
        let p_bad = dir.join("test_flags1_with_zstd.ttpf");
        std::fs::write(&p_bad, &tampered).unwrap();
        let parsed_bad = open_and_validate_pc_v2_ttpf(&p_bad).unwrap();
        assert!(!parsed_bad.allows_zstd);
        let mut fb = File::open(&p_bad).unwrap();
        assert!(
            validate_v2_rds5_all_chunks_handle(&mut fb, &parsed_bad).is_err(),
            "flags=1 pack containing Zstd chunk MUST fail closed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
