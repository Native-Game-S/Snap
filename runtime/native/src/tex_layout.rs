//! Clean-room AMD GFX10 / RDNA2 texture surface layout calculator.
//!
//! Computes tiled and linear memory layouts (tile block dimensions, mip level
//! offsets, mip-tail packing coordinates, slice stride, total byte size, and
//! base alignment) for Xbox Series (RDNA2 / GFX10.3) texture surfaces used by
//! legacy `0x50` `.ttpf` / `.rpf` descriptors.
//!
//! Derived directly from:
//! - AMD Mesa `src/amd/addrlib` (`gfx10addrlib.{h,cpp}`, `addrlib2.{h,cpp}`),
//!   licensed under the MIT License:
//!   `Copyright (C) 2007-2026 Advanced Micro Devices, Inc. All rights reserved.`
//!   `SPDX-License-Identifier: MIT`
//! - Microsoft DirectX Graphics Infrastructure (`DXGI_FORMAT`) public specification.

use std::fmt;

/// Hardware swizzle mode identifier matching AMD GFX10 `ADDR_SW_*` numbering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Swizzle(pub u32);

#[allow(dead_code)]
impl Swizzle {
    pub const LINEAR: Self = Self(0);
    pub const SW_256B_S: Self = Self(1);
    pub const SW_256B_D: Self = Self(2);
    pub const SW_4KB_S: Self = Self(5);
    pub const SW_4KB_D: Self = Self(6);
    pub const SW_64KB_S: Self = Self(9);
    pub const SW_64KB_D: Self = Self(10);
    pub const SW_64KB_S_T: Self = Self(17);
    pub const SW_64KB_D_T: Self = Self(18);
    pub const SW_4KB_S_X: Self = Self(21);
    pub const SW_4KB_D_X: Self = Self(22);
    pub const SW_4KB_R_X: Self = Self(23);
    pub const SW_64KB_Z_X: Self = Self(24);
    pub const SW_64KB_S_X: Self = Self(25);
    pub const SW_64KB_D_X: Self = Self(26);
    pub const SW_64KB_R_X: Self = Self(27);

    /// Base-2 logarithm of the tile block size in bytes (`0` for linear, `8` for 256B,
    /// `12` for 4 KiB, `16` for 64 KiB), or `None` for reserved/unsupported codes.
    #[inline]
    pub const fn block_log2(self) -> Option<u32> {
        match classify_swizzle(self.0) {
            Some(spec) => Some(spec.block_log2),
            None => None,
        }
    }

    /// Returns `true` when the mode uses pipe/bank XOR swizzling (hardware mode >= 16).
    #[inline]
    pub const fn is_xor(self) -> bool {
        self.0 >= 16
    }
}

/// Texture resource dimensionality.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Dimension {
    Tex1d,
    Tex2d,
    Tex3d,
}

/// Errors produced when computing a surface layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    #[allow(dead_code)]
    Unsupported,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid => f.write_str("invalid GFX10 surface description"),
            Self::Unsupported => f.write_str("unsupported GFX10 swizzle or surface mode"),
        }
    }
}

impl std::error::Error for Error {}

/// Element-space surface parameters fed into GFX10 layout calculation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Desc {
    pub dimension: Dimension,
    pub width: u32,
    pub height: u32,
    pub depth_or_array: u32,
    pub mips: u32,
    pub element_bytes: u32,
    pub samples: u32,
    pub swizzle: Swizzle,
}

/// Placement of a mip level inside a macro-tile's packed mip tail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tail {
    pub offset: u32,
    pub coord: [u32; 2],
}

/// Computed dimensions and placement of a single mip level (in element units).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mip {
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub pitch: u32,
    pub rows: u32,
    pub depth_pitch: u32,
    pub offset: u64,
    pub tail: Option<Tail>,
}

/// Full GFX10 memory layout for one texture plane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    pub desc: Desc,
    pub block: [u32; 3],
    pub thick: bool,
    pub slices: u32,
    pub slice_size: u64,
    pub size: u64,
    pub alignment: u64,
    pub first_tail_mip: u32,
    pub mips: Vec<Mip>,
}

/// Properties of a DXGI format relevant to GFX10 surface layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    /// Bytes per surface element (1, 2, 4, 8, or 16). For BC formats this is the 4x4 block size.
    pub bytes: u32,
    /// Texel block edge length (`4` for BC1..BC7, `1` for uncompressed formats).
    pub block: u32,
    /// Whether the format carries a separate 1-byte-per-element stencil plane.
    pub stencil: bool,
}

/// High-level texel-space texture descriptor (accepts raw `DXGI_FORMAT` values).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TextureDesc {
    pub dimension: Dimension,
    pub width: u32,
    pub height: u32,
    pub depth_or_array: u32,
    pub mips: u32,
    pub format: u32,
    pub samples: u32,
    pub swizzle: Swizzle,
}

/// One plane of a multi-plane texture (color/depth plane 0, optional stencil plane 1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plane {
    pub offset: u64,
    pub stencil: bool,
    pub layout: Layout,
}

/// Complete multi-plane texture layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Texture {
    pub planes: Vec<Plane>,
    pub size: u64,
    pub alignment: u64,
}

// =============================================================================
// Internal AMD GFX10 hardware tables (MIT Mesa src/amd/addrlib)
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SwizzleKind {
    Linear,
    Standard,
    Display,
    RtOpt,
    DepthZ,
}

#[derive(Clone, Copy, Debug)]
struct SwizzleSpec {
    block_log2: u32,
    kind: SwizzleKind,
    allow_3d: bool,
}

#[inline]
const fn classify_swizzle(code: u32) -> Option<SwizzleSpec> {
    use SwizzleKind::*;
    match code {
        0 => Some(SwizzleSpec { block_log2: 0, kind: Linear, allow_3d: true }),
        1 => Some(SwizzleSpec { block_log2: 8, kind: Standard, allow_3d: false }),
        2 => Some(SwizzleSpec { block_log2: 8, kind: Display, allow_3d: false }),
        5 => Some(SwizzleSpec { block_log2: 12, kind: Standard, allow_3d: true }),
        6 => Some(SwizzleSpec { block_log2: 12, kind: Display, allow_3d: false }),
        9 => Some(SwizzleSpec { block_log2: 16, kind: Standard, allow_3d: true }),
        10 => Some(SwizzleSpec { block_log2: 16, kind: Display, allow_3d: false }),
        17 => Some(SwizzleSpec { block_log2: 16, kind: Standard, allow_3d: true }),
        18 => Some(SwizzleSpec { block_log2: 16, kind: Display, allow_3d: false }),
        21 => Some(SwizzleSpec { block_log2: 12, kind: Standard, allow_3d: true }),
        22 => Some(SwizzleSpec { block_log2: 12, kind: Display, allow_3d: false }),
        23 => Some(SwizzleSpec { block_log2: 12, kind: RtOpt, allow_3d: false }),
        24 => Some(SwizzleSpec { block_log2: 16, kind: DepthZ, allow_3d: true }),
        25 => Some(SwizzleSpec { block_log2: 16, kind: Standard, allow_3d: true }),
        26 => Some(SwizzleSpec { block_log2: 16, kind: Display, allow_3d: true }),
        27 => Some(SwizzleSpec { block_log2: 16, kind: RtOpt, allow_3d: true }),
        _ => None,
    }
}

/// 256-byte 2D micro-block dimensions `[w, h]` indexed by `log2(element_bytes)` (0..=4).
const MICRO_256B_2D: [[u32; 2]; 5] = [
    [16, 16], // 1 BPE
    [16, 8],  // 2 BPE
    [8, 8],   // 4 BPE
    [8, 4],   // 8 BPE
    [4, 4],   // 16 BPE
];

/// 256-byte 3D micro-block dimensions `[w, h, d]` indexed by `log2(element_bytes)` (0..=4).
const MICRO_256B_3D: [[u32; 3]; 5] = [
    [8, 4, 8], // 1 BPE
    [4, 4, 8], // 2 BPE
    [4, 4, 4], // 4 BPE
    [4, 2, 4], // 8 BPE
    [2, 2, 4], // 16 BPE
];

/// 1 KiB 3D base block dimensions `[w, h, d]` indexed by `log2(element_bytes)` (0..=4).
const BASE_1KB_3D: [[u32; 3]; 5] = [
    [16, 8, 8], // 1 BPE
    [8, 8, 8],  // 2 BPE
    [8, 8, 4],  // 4 BPE
    [8, 4, 4],  // 8 BPE
    [4, 4, 4],  // 16 BPE
];

#[inline]
const fn align_up_u32(val: u32, align: u32) -> u32 {
    let rem = val % align;
    if rem == 0 { val } else { val + (align - rem) }
}

#[inline]
const fn align_up_u64(val: u64, align: u64) -> u64 {
    let mask = align - 1;
    (val + mask) & !mask
}

/// Ceiling right-shift matching AMD addrlib `ShiftCeil` (`GetMipSize`).
#[inline]
const fn shift_ceil(val: u32, shift: u32) -> u32 {
    if shift >= 32 {
        return 1;
    }
    let shifted = val >> shift;
    let mask = (1u32 << shift) - 1;
    let rounded = shifted + if (val & mask) != 0 { 1 } else { 0 };
    if rounded == 0 { 1 } else { rounded }
}

#[inline]
const fn logical_mip_dim(base: u32, level: u32) -> u32 {
    if level >= 32 {
        1
    } else {
        let v = base >> level;
        if v == 0 { 1 } else { v }
    }
}

/// Computes tile block dimensions `[w, h, d]` in elements per AMD `addrlib2.cpp`.
const fn compute_block_dims(
    block_log2: u32,
    elem_log2: u32,
    samples_log2: u32,
    is_thick: bool,
) -> [u32; 3] {
    if is_thick {
        let extra = block_log2 - 10; // relative to 1 KiB base
        let avg = extra / 3;
        let rem = extra % 3;
        let base = BASE_1KB_3D[elem_log2 as usize];
        let w = base[0] << avg;
        let h = base[1] << (avg + (rem / 2));
        let d = base[2] << (avg + if rem != 0 { 1 } else { 0 });
        [w, h, d]
    } else {
        let elem_count_log2 = block_log2 - elem_log2 - samples_log2;
        let prefer_width = ((samples_log2 & 1) == 0) || ((block_log2 & 1) != 0);
        let w_log2 = (elem_count_log2 + if prefer_width { 1 } else { 0 }) / 2;
        let h_log2 = elem_count_log2 - w_log2;
        [1u32 << w_log2, 1u32 << h_log2, 1]
    }
}

/// Maximum dimensions of the first mip level eligible to enter the packed mip tail
/// (`addrlib2.cpp::GetMipTailDim`).
const fn compute_mip_tail_bounds(block: [u32; 3], block_log2: u32, is_thick: bool) -> [u32; 3] {
    if is_thick {
        match block_log2 % 3 {
            0 => [block[0], block[1] >> 1, block[2]],
            1 => [block[0] >> 1, block[1], block[2]],
            _ => [block[0], block[1], block[2] >> 1],
        }
    } else {
        [block[0] >> 1, block[1], block[2]]
    }
}

/// Maximum number of mip levels that can fit inside a single macro-tile mip tail
/// (`gfx10addrlib.cpp::GetMaxNumMipsInTail`).
const fn max_tail_mips(block_log2: u32, is_thick: bool) -> u32 {
    let eff = if is_thick {
        block_log2 - (block_log2 - 8) / 3
    } else {
        block_log2
    };
    if eff <= 11 {
        1 + (1u32 << (eff - 9))
    } else {
        eff - 4
    }
}

/// Decodes the 2D micro-block origin `(x, y)` inside the mip tail from the tail byte offset
/// (`gfx10addrlib.cpp:4010-4049`).
const fn decode_tail_coords(
    mip_offset: u32,
    block_log2: u32,
    elem_log2: u32,
    is_thick: bool,
) -> [u32; 2] {
    let mut tx = ((mip_offset >> 9) & 1)
        | ((mip_offset >> 10) & 2)
        | ((mip_offset >> 11) & 4)
        | ((mip_offset >> 12) & 8)
        | ((mip_offset >> 13) & 16)
        | ((mip_offset >> 14) & 32);
    let mut ty = ((mip_offset >> 8) & 1)
        | ((mip_offset >> 9) & 2)
        | ((mip_offset >> 10) & 4)
        | ((mip_offset >> 11) & 8)
        | ((mip_offset >> 12) & 16)
        | ((mip_offset >> 13) & 32);

    if (block_log2 & 1) != 0 {
        let prev_x = tx;
        tx = ty;
        ty = prev_x;
        if (elem_log2 & 1) != 0 {
            ty = (ty << 1) | (tx & 1);
            tx >>= 1;
        }
    }

    if is_thick {
        let micro = MICRO_256B_3D[elem_log2 as usize];
        [tx * micro[0], ty * micro[1]]
    } else {
        let micro = MICRO_256B_2D[elem_log2 as usize];
        [tx * micro[0], ty * micro[1]]
    }
}

impl Layout {
    /// Computes the AMD GFX10 memory layout for a single element-space surface plane.
    pub fn new(desc: &Desc) -> Result<Self, Error> {
        // Basic structural validation.
        if desc.width == 0
            || desc.height == 0
            || desc.depth_or_array == 0
            || desc.mips == 0
            || desc.mips > 16
        {
            return Err(Error::Invalid);
        }
        if !matches!(desc.element_bytes, 1 | 2 | 4 | 8 | 16) {
            return Err(Error::Invalid);
        }
        if !matches!(desc.samples, 1 | 2 | 4 | 8) {
            return Err(Error::Invalid);
        }
        if desc.dimension == Dimension::Tex1d && desc.height != 1 {
            return Err(Error::Invalid);
        }
        if desc.samples > 1 && (desc.dimension != Dimension::Tex2d || desc.mips > 1) {
            return Err(Error::Invalid);
        }

        let spec = classify_swizzle(desc.swizzle.0).ok_or(Error::Invalid)?;
        if desc.dimension == Dimension::Tex3d && !spec.allow_3d {
            return Err(Error::Invalid);
        }
        if desc.samples > 1 && spec.block_log2 < 12 {
            return Err(Error::Invalid);
        }

        let elem_log2 = desc.element_bytes.trailing_zeros();
        let samples_log2 = desc.samples.trailing_zeros();
        let is_3d = desc.dimension == Dimension::Tex3d;

        let is_z_swizzle = matches!(spec.kind, SwizzleKind::DepthZ);
        match spec.kind {
            SwizzleKind::Linear => Ok(Self::plan_linear(desc, is_3d)),
            _ if spec.block_log2 == 8 => Ok(Self::plan_micro_256b(desc, elem_log2)),
            _ => {
                // GFX10 thick 3D applies to Standard and Display 3D swizzle modes;
                // Render-target (R_X) and Depth (Z_X) remain thin slices even for Tex3d.
                let is_thick = is_3d && matches!(spec.kind, SwizzleKind::Standard | SwizzleKind::Display);
                Ok(Self::plan_macro_tiled(
                    desc,
                    spec.block_log2,
                    elem_log2,
                    samples_log2,
                    is_thick,
                    is_3d,
                    is_z_swizzle,
                ))
            }
        }
    }

    fn plan_linear(desc: &Desc, is_3d: bool) -> Self {
        let bpe = desc.element_bytes;
        let pitch_align = 256 / bpe;
        let num_mips = desc.mips as usize;
        let depth_pitch = if is_3d { desc.depth_or_array } else { 1 };
        let mut mips = vec![
            Mip {
                width: 1,
                height: 1,
                depth: 1,
                pitch: pitch_align,
                rows: 1,
                depth_pitch,
                offset: 0,
                tail: None,
            };
            num_mips
        ];

        let mut slice_cursor = 0u64;
        for level in (0..num_mips).rev() {
            let lv = level as u32;
            let hw_w = shift_ceil(desc.width, lv);
            let hw_h = shift_ceil(desc.height, lv);
            let pitch = align_up_u32(hw_w, pitch_align);
            let log_w = logical_mip_dim(desc.width, lv);
            let log_h = if desc.dimension == Dimension::Tex1d {
                1
            } else {
                logical_mip_dim(desc.height, lv)
            };
            let log_d = if is_3d {
                logical_mip_dim(desc.depth_or_array, lv)
            } else {
                1
            };

            mips[level] = Mip {
                width: log_w,
                height: log_h,
                depth: log_d,
                pitch,
                rows: hw_h,
                depth_pitch,
                offset: slice_cursor,
                tail: None,
            };
            slice_cursor += (pitch as u64) * (hw_h as u64) * (bpe as u64);
        }

        let slices = desc.depth_or_array;
        Self {
            desc: *desc,
            block: [pitch_align, 1, 1],
            thick: false,
            slices,
            slice_size: slice_cursor,
            size: slice_cursor * (slices as u64),
            alignment: 256,
            first_tail_mip: desc.mips,
            mips,
        }
    }

    fn plan_micro_256b(desc: &Desc, elem_log2: u32) -> Self {
        let block = compute_block_dims(8, elem_log2, 0, false);
        let bpe = desc.element_bytes as u64;
        let num_mips = desc.mips as usize;
        let mut mips = vec![
            Mip {
                width: 1,
                height: 1,
                depth: 1,
                pitch: block[0],
                rows: block[1],
                depth_pitch: 1,
                offset: 0,
                tail: None,
            };
            num_mips
        ];

        let mut slice_cursor = 0u64;
        for level in (0..num_mips).rev() {
            let lv = level as u32;
            let hw_w = shift_ceil(desc.width, lv);
            let hw_h = shift_ceil(desc.height, lv);
            let pitch = align_up_u32(hw_w, block[0]);
            let rows = align_up_u32(hw_h, block[1]);
            mips[level] = Mip {
                width: logical_mip_dim(desc.width, lv),
                height: if desc.dimension == Dimension::Tex1d {
                    1
                } else {
                    logical_mip_dim(desc.height, lv)
                },
                depth: 1,
                pitch,
                rows,
                depth_pitch: 1,
                offset: slice_cursor,
                tail: None,
            };
            slice_cursor += (pitch as u64) * (rows as u64) * bpe;
        }

        let slices = desc.depth_or_array;
        Self {
            desc: *desc,
            block,
            thick: false,
            slices,
            slice_size: slice_cursor,
            size: slice_cursor * (slices as u64),
            alignment: 256,
            first_tail_mip: desc.mips,
            mips,
        }
    }

    fn plan_macro_tiled(
        desc: &Desc,
        block_log2: u32,
        elem_log2: u32,
        samples_log2: u32,
        is_thick: bool,
        is_3d: bool,
        is_z_swizzle: bool,
    ) -> Self {
        let block = compute_block_dims(block_log2, elem_log2, samples_log2, is_thick);
        let block_bytes = 1u64 << block_log2;
        let bpe = desc.element_bytes as u64;
        let padded_slices = align_up_u32(desc.depth_or_array, block[2]);
        let macro_slices = if is_thick { padded_slices / block[2] } else { padded_slices };

        if desc.mips == 1 {
            let pitch = align_up_u32(desc.width, block[0]);
            let rows = align_up_u32(desc.height, block[1]);
            let one_slice = (pitch as u64) * (rows as u64) * bpe * (desc.samples as u64);
            let slice_size = if is_thick {
                one_slice * (block[2] as u64)
            } else {
                one_slice
            };
            let mip = Mip {
                width: desc.width,
                height: desc.height,
                depth: if is_3d { desc.depth_or_array } else { 1 },
                pitch,
                rows,
                depth_pitch: if is_3d { padded_slices } else { 1 },
                offset: 0,
                tail: None,
            };
            return Self {
                desc: *desc,
                block,
                thick: is_thick,
                slices: macro_slices,
                slice_size,
                size: slice_size * (macro_slices as u64),
                alignment: block_bytes,
                first_tail_mip: 1,
                mips: vec![mip],
            };
        }

        let tail_bounds = compute_mip_tail_bounds(block, block_log2, is_thick);
        // GFX10/RDNA2 dsMipmapHtileFix (MIT Mesa gfx10addrlib.cpp:3921): for Z-order
        // swizzles with 1B or 2B elements (stencil / 16-bit depth), tighten the tail
        // admission bounds relative to 4B elements while keeping unadjusted tail_bounds
        // as the initial tail pitch/rows.
        let mut admit_bounds = tail_bounds;
        if is_z_swizzle && elem_log2 <= 1 {
            let b_cur = MICRO_256B_2D[elem_log2 as usize];
            let b_4b = MICRO_256B_2D[2];
            admit_bounds[0] /= b_cur[0] / b_4b[0];
            admit_bounds[1] /= b_cur[1] / b_4b[1];
        }
        let tail_cap = max_tail_mips(block_log2, is_thick);
        let mip0_hw_depth = if is_thick { desc.depth_or_array } else { 1 };
        let num_mips = desc.mips as usize;

        let mut first_tail_mip = desc.mips;
        let mut chain_per_slice = 0u64;
        let mut mip_macro_bytes = vec![0u64; num_mips];
        let mut mips = Vec::with_capacity(num_mips);

        // Pass 1: find standard (non-tail) levels and locate first mip entering the tail.
        for level in 0..num_mips {
            let lv = level as u32;
            let hw_w = shift_ceil(desc.width, lv);
            let hw_h = shift_ceil(desc.height, lv);
            let hw_d = if is_thick {
                shift_ceil(mip0_hw_depth, lv)
            } else {
                1
            };

            let log_w = logical_mip_dim(desc.width, lv);
            let log_h = if desc.dimension == Dimension::Tex1d {
                1
            } else {
                logical_mip_dim(desc.height, lv)
            };
            let log_d = if is_3d {
                logical_mip_dim(desc.depth_or_array, lv)
            } else {
                1
            };

            let remaining = desc.mips - lv;
            if hw_w <= admit_bounds[0] && hw_h <= admit_bounds[1] && remaining <= tail_cap {
                first_tail_mip = lv;
                chain_per_slice += block_bytes / (block[2] as u64);
                break;
            }

            let pitch = align_up_u32(hw_w, block[0]);
            let rows = align_up_u32(hw_h, block[1]);
            let depth_pitch = if is_thick {
                align_up_u32(hw_d, block[2])
            } else {
                1
            };
            let plane_bytes = (pitch as u64) * (rows as u64) * bpe;
            mip_macro_bytes[level] = plane_bytes * (block[2] as u64);
            chain_per_slice += plane_bytes;

            mips.push(Mip {
                width: log_w,
                height: log_h,
                depth: log_d,
                pitch,
                rows,
                depth_pitch,
                offset: 0,
                tail: None,
            });
        }

        // Pass 2: assign macro-block offsets for non-tail levels from smallest to largest.
        let mut macro_cursor = if first_tail_mip < desc.mips {
            block_bytes
        } else {
            0
        };
        for level in (0..first_tail_mip as usize).rev() {
            mips[level].offset = macro_cursor;
            macro_cursor += mip_macro_bytes[level];
        }

        // Pass 3: populate tail levels inside macro-block 0.
        if first_tail_mip < desc.mips {
            let mut tail_pitch = tail_bounds[0];
            let mut tail_rows = tail_bounds[1];
            let micro_w = if is_thick {
                MICRO_256B_3D[elem_log2 as usize][0]
            } else {
                MICRO_256B_2D[elem_log2 as usize][0]
            };
            let micro_h = if is_thick {
                MICRO_256B_3D[elem_log2 as usize][1]
            } else {
                MICRO_256B_2D[elem_log2 as usize][1]
            };
            let micro_d = MICRO_256B_3D[elem_log2 as usize][2];

            for level in (first_tail_mip as usize)..num_mips {
                let lv = level as u32;
                let log_w = logical_mip_dim(desc.width, lv);
                let log_h = if desc.dimension == Dimension::Tex1d {
                    1
                } else {
                    logical_mip_dim(desc.height, lv)
                };
                let log_d = if is_3d {
                    logical_mip_dim(desc.depth_or_array, lv)
                } else {
                    1
                };
                let hw_d = if is_thick {
                    shift_ceil(mip0_hw_depth, lv)
                } else {
                    1
                };
                let depth_pitch = if is_thick {
                    align_up_u32(hw_d, micro_d)
                } else {
                    1
                };

                let tail_idx = max_tail_mips(block_log2, is_thick) - 1 - (lv - first_tail_mip);
                let tail_off = if tail_idx > 6 {
                    16u32 << tail_idx
                } else {
                    tail_idx << 8
                };
                let coord = decode_tail_coords(tail_off, block_log2, elem_log2, is_thick);

                mips.push(Mip {
                    width: log_w,
                    height: log_h,
                    depth: log_d,
                    pitch: tail_pitch,
                    rows: tail_rows,
                    depth_pitch,
                    offset: 0,
                    tail: Some(Tail {
                        offset: tail_off,
                        coord,
                    }),
                });

                tail_pitch = (tail_pitch >> 1).max(micro_w);
                tail_rows = (tail_rows >> 1).max(micro_h);
            }
        }

        let slice_size = if is_thick {
            chain_per_slice * (block[2] as u64)
        } else {
            chain_per_slice
        };
        let total_size = chain_per_slice * (padded_slices as u64);

        Self {
            desc: *desc,
            block,
            thick: is_thick,
            slices: macro_slices,
            slice_size,
            size: total_size,
            alignment: block_bytes,
            first_tail_mip,
            mips,
        }
    }
}

/// Maps a numeric `DXGI_FORMAT` enum value to its element byte size, block edge length,
/// and stencil-plane flag per Microsoft's DXGI specification.
pub const fn format(dxgi: u32) -> Option<Format> {
    const fn f(bytes: u32, block: u32, stencil: bool) -> Option<Format> {
        Some(Format { bytes, block, stencil })
    }
    match dxgi {
        // 128-bit uncompressed (R32G32B32A32)
        1..=4 => f(16, 1, false),
        // 64-bit uncompressed (R16G16B16A16, R32G32)
        9..=18 => f(8, 1, false),
        // R32G8X24 depth-stencil family (4B depth plane + 1B stencil plane)
        19..=22 => f(4, 1, true),
        // 32-bit uncompressed (R10G10B10A2, R11G11B10, R8G8B8A8, R16G16, R32, D32)
        23..=43 => f(4, 1, false),
        // R24G8 depth-stencil family (4B depth plane + 1B stencil plane)
        44..=47 => f(4, 1, true),
        // 16-bit uncompressed (R8G8, R16, D16)
        48..=59 => f(2, 1, false),
        // 8-bit uncompressed (R8, A8)
        60..=65 => f(1, 1, false),
        // R9G9B9E5_SHAREDEXP
        67 => f(4, 1, false),
        // BC1 (4x4 -> 8 bytes)
        70..=72 => f(8, 4, false),
        // BC2, BC3 (4x4 -> 16 bytes)
        73..=78 => f(16, 4, false),
        // BC4 (4x4 -> 8 bytes)
        79..=81 => f(8, 4, false),
        // BC5 (4x4 -> 16 bytes)
        82..=84 => f(16, 4, false),
        // B5G6R5, B5G5R5A1
        85..=86 => f(2, 1, false),
        // B8G8R8A8, B8G8R8X8, R10G10B10_XR_BIAS, typeless/sRGB variants
        87..=93 => f(4, 1, false),
        // BC6H, BC7 (4x4 -> 16 bytes)
        94..=99 => f(16, 4, false),
        // B4G4R4A4
        115 => f(2, 1, false),
        // D16_UNORM_S8_UINT / Xbox extended depth-stencil (116..117 4B, 118..120 2B+stencil)
        116..=117 => f(4, 1, false),
        118..=120 => f(2, 1, true),
        _ => None,
    }
}

impl Texture {
    /// Computes the complete (single- or dual-plane) GFX10 layout for a texel-space texture.
    pub fn new(desc: &TextureDesc) -> Result<Self, Error> {
        if desc.width == 0 || desc.height == 0 || desc.depth_or_array == 0 || desc.mips == 0 {
            return Err(Error::Invalid);
        }
        let fmt = format(desc.format).ok_or(Error::Invalid)?;
        let elem_w = desc.width.div_ceil(fmt.block);
        let elem_h = if desc.dimension == Dimension::Tex1d {
            1
        } else {
            desc.height.div_ceil(fmt.block)
        };

        let mut primary = Layout::new(&Desc {
            dimension: desc.dimension,
            width: elem_w,
            height: elem_h,
            depth_or_array: desc.depth_or_array,
            mips: desc.mips,
            element_bytes: fmt.bytes,
            samples: desc.samples,
            swizzle: desc.swizzle,
        })?;

        // For block-compressed textures, logical mip dimensions in elements are
        // `ceil(max(texel_dim >> mip, 1) / block)` rather than halving mip0's element count.
        if fmt.block > 1 {
            for (i, mip) in primary.mips.iter_mut().enumerate() {
                let lv = i as u32;
                mip.width = logical_mip_dim(desc.width, lv).div_ceil(fmt.block);
                mip.height = if desc.dimension == Dimension::Tex1d {
                    1
                } else {
                    logical_mip_dim(desc.height, lv).div_ceil(fmt.block)
                };
            }
        }

        let mut alignment = primary.alignment;
        let mut cursor = primary.size;
        let mut planes = Vec::with_capacity(if fmt.stencil { 2 } else { 1 });
        planes.push(Plane {
            offset: 0,
            stencil: false,
            layout: primary,
        });

        if fmt.stencil {
            let stencil_layout = Layout::new(&Desc {
                dimension: desc.dimension,
                width: elem_w,
                height: elem_h,
                depth_or_array: desc.depth_or_array,
                mips: desc.mips,
                element_bytes: 1,
                samples: desc.samples,
                swizzle: desc.swizzle,
            })?;
            let plane_off = align_up_u64(cursor, stencil_layout.alignment);
            alignment = alignment.max(stencil_layout.alignment);
            cursor = plane_off + stencil_layout.size;
            planes.push(Plane {
                offset: plane_off,
                stencil: true,
                layout: stencil_layout,
            });
        }

        let total_size = align_up_u64(cursor, alignment);
        Ok(Self {
            planes,
            size: total_size,
            alignment,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dxgi_format_table_spot_checks() {
        assert_eq!(format(28), Some(Format { bytes: 4, block: 1, stencil: false }));
        assert_eq!(format(71), Some(Format { bytes: 8, block: 4, stencil: false }));
        assert_eq!(format(98), Some(Format { bytes: 16, block: 4, stencil: false }));
        assert_eq!(format(20), Some(Format { bytes: 4, block: 1, stencil: true }));
        assert_eq!(format(45), Some(Format { bytes: 4, block: 1, stencil: true }));
        assert_eq!(format(103), None);
    }

    #[test]
    fn swizzle_metadata_basics() {
        assert_eq!(Swizzle::LINEAR.block_log2(), Some(0));
        assert!(!Swizzle::LINEAR.is_xor());
        assert_eq!(Swizzle::SW_4KB_S.block_log2(), Some(12));
        assert!(!Swizzle::SW_4KB_S.is_xor());
        assert_eq!(Swizzle::SW_64KB_D.block_log2(), Some(16));
        assert!(!Swizzle::SW_64KB_D.is_xor());
        assert_eq!(Swizzle::SW_64KB_Z_X.block_log2(), Some(16));
        assert!(Swizzle::SW_64KB_Z_X.is_xor());
        assert_eq!(Swizzle(11).block_log2(), None);
    }

    #[test]
    fn representative_rdna2_layouts() {
        // 2048x2048 BC7 64KB_D 12 mips
        let t = Texture::new(&TextureDesc {
            dimension: Dimension::Tex2d,
            width: 2048,
            height: 2048,
            depth_or_array: 1,
            mips: 12,
            format: 98,
            samples: 1,
            swizzle: Swizzle::SW_64KB_D,
        })
        .unwrap();
        assert_eq!(t.alignment, 65536);
        assert_eq!(t.planes.len(), 1);
        let p0 = &t.planes[0].layout;
        assert_eq!(p0.block, [64, 64, 1]);
        assert_eq!(p0.first_tail_mip, 4);
        assert_eq!(p0.mips[0].width, 512);
        assert_eq!(p0.mips[0].height, 512);
        assert!(p0.mips[3].tail.is_none());
        assert!(p0.mips[4].tail.is_some());

        // 2-plane D24S8 64x64 7 mips SW_64KB_Z_X
        let ds = Texture::new(&TextureDesc {
            dimension: Dimension::Tex2d,
            width: 64,
            height: 64,
            depth_or_array: 1,
            mips: 7,
            format: 45,
            samples: 1,
            swizzle: Swizzle::SW_64KB_Z_X,
        })
        .unwrap();
        assert_eq!(ds.planes.len(), 2);
        assert_eq!(ds.planes[0].offset, 0);
        assert_eq!(ds.planes[1].offset, 65536);
        assert!(ds.planes[1].stencil);
        assert_eq!(ds.size, 131072);
    }

    #[test]
    fn golden_addrlib_oracle_full_parity() {
        let candidates = [
            std::path::PathBuf::from("build/runs/r_license_cleanup/golden_addrlib.txt"),
            std::path::PathBuf::from("../../build/runs/r_license_cleanup/golden_addrlib.txt"),
        ];
        let Some(path) = candidates.into_iter().find(|p| p.exists()) else {
            return;
        };
        let text = std::fs::read_to_string(&path).expect("read golden_addrlib.txt");
        let mut fmt_checked = 0usize;
        let mut swz_checked = 0usize;
        let mut tex_checked = 0usize;
        let mut mismatches = Vec::new();

        for (lineno, line) in text.lines().enumerate() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let parts: Vec<&str> = line.split('\t').collect();
            match parts[0] {
                "FMT" => {
                    let dxgi: u32 = parts[1].parse().unwrap();
                    let bytes: u32 = parts[2].parse().unwrap();
                    let block: u32 = parts[3].parse().unwrap();
                    let stencil = parts[4] == "1";
                    let got = format(dxgi);
                    let exp = Some(Format { bytes, block, stencil });
                    if got != exp {
                        mismatches.push(format!("L{} FMT {dxgi}: got={got:?} exp={exp:?}", lineno + 1));
                    }
                    fmt_checked += 1;
                }
                "SWZ" => {
                    let code: u32 = parts[1].parse().unwrap();
                    let blk: i32 = parts[2].parse().unwrap();
                    let xor = parts[3] == "1";
                    let sw = Swizzle(code);
                    let exp_blk = if blk < 0 { None } else { Some(blk as u32) };
                    if sw.block_log2() != exp_blk || sw.is_xor() != xor {
                        mismatches.push(format!(
                            "L{} SWZ {code}: got=({:?},{}) exp=({exp_blk:?},{xor})",
                            lineno + 1,
                            sw.block_log2(),
                            sw.is_xor()
                        ));
                    }
                    swz_checked += 1;
                }
                "TEX" => {
                    let nums: Vec<u32> = parts[1].split(',').map(|s| s.parse().unwrap()).collect();
                    let dim = match nums[0] {
                        0 => Dimension::Tex1d,
                        1 => Dimension::Tex2d,
                        _ => Dimension::Tex3d,
                    };
                    let td = TextureDesc {
                        dimension: dim,
                        width: nums[1],
                        height: nums[2],
                        depth_or_array: nums[3],
                        mips: nums[4],
                        format: nums[5],
                        samples: nums[6],
                        swizzle: Swizzle(nums[7]),
                    };
                    let got = Texture::new(&td);
                    if parts[2] == "ERR" {
                        if got.is_ok() {
                            mismatches.push(format!("L{} TEX {}: expected ERR, got OK", lineno + 1, parts[1]));
                        }
                    } else {
                        let exp_sz: u64 = parts[3].parse().unwrap();
                        let exp_al: u64 = parts[4].parse().unwrap();
                        match got {
                            Err(e) => mismatches.push(format!("L{} TEX {}: expected OK, got Err({e:?})", lineno + 1, parts[1])),
                            Ok(t) => {
                                let mut got_planes = Vec::new();
                                for p in &t.planes {
                                    let l = &p.layout;
                                    let mips_s: Vec<String> = l
                                        .mips
                                        .iter()
                                        .map(|m| {
                                            let tail_s = match m.tail {
                                                None => "-".to_string(),
                                                Some(tl) => format!("{}:{}:{}", tl.offset, tl.coord[0], tl.coord[1]),
                                            };
                                            format!(
                                                "{},{},{},{},{},{},{},{}",
                                                m.width, m.height, m.depth, m.pitch, m.rows, m.depth_pitch, m.offset, tail_s
                                            )
                                        })
                                        .collect();
                                    got_planes.push(format!(
                                        "po={},st={},blk={}:{}:{},tk={},sl={},ss={},sz={},al={},ftm={},m=[{}]",
                                        p.offset,
                                        u8::from(p.stencil),
                                        l.block[0],
                                        l.block[1],
                                        l.block[2],
                                        u8::from(l.thick),
                                        l.slices,
                                        l.slice_size,
                                        l.size,
                                        l.alignment,
                                        l.first_tail_mip,
                                        mips_s.join(";")
                                    ));
                                }
                                // Strip `addr=0,` / `addr=1,` from expected plane string (tex_layout is layout-only).
                                let exp_planes = parts[5]
                                    .replace(",addr=0,", ",")
                                    .replace(",addr=1,", ",");
                                let got_str = got_planes.join("|");
                                if t.size != exp_sz || t.alignment != exp_al || got_str != exp_planes {
                                    mismatches.push(format!(
                                        "L{} TEX {}:\n  got: {} {} {}\n  exp: {} {} {}",
                                        lineno + 1,
                                        parts[1],
                                        t.size,
                                        t.alignment,
                                        got_str,
                                        exp_sz,
                                        exp_al,
                                        exp_planes
                                    ));
                                }
                            }
                        }
                    }
                    tex_checked += 1;
                }
                _ => {}
            }
            if mismatches.len() >= 15 {
                break;
            }
        }

        assert!(
            mismatches.is_empty(),
            "golden_addrlib mismatches ({} shown):\n{}",
            mismatches.len(),
            mismatches.join("\n")
        );
        assert!(fmt_checked >= 90 && swz_checked >= 36 && tex_checked >= 4000);
    }
}
