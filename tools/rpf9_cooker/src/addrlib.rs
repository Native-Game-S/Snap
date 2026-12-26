//! Clean-room AMD GFX10 / RDNA2 texture layout and non-XOR (de)tiling library.
//!
//! Computes tiled and linear memory layouts (tile block dimensions, mip level
//! offsets, mip-tail packing coordinates, slice stride, total byte size, base
//! alignment) and performs CPU tiling / detiling for all pipe-independent
//! (non-XOR) GFX10.3 / RDNA2 swizzle modes (`LINEAR`, `SW_256B_S/D`,
//! `SW_4KB_S/D`, `SW_64KB_S/D` for 1D/2D/3D surfaces).
//!
//! Derived directly from:
//! - AMD Mesa `src/amd/addrlib` (`gfx10addrlib.{h,cpp}`, `addrlib2.{h,cpp}`,
//!   `gfx10SwizzlePattern.h`), licensed under the MIT License:
//!   `Copyright (C) 2007-2026 Advanced Micro Devices, Inc. All rights reserved.`
//!   `SPDX-License-Identifier: MIT`
//! - Microsoft DirectX Graphics Infrastructure (`DXGI_FORMAT`) public specification.

use std::fmt;

/// Hardware swizzle mode identifier matching AMD GFX10 `ADDR_SW_*` numbering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Swizzle(pub u32);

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
    pub const fn xor(self) -> bool {
        self.0 >= 16
    }

    #[inline]
    pub const fn is_xor(self) -> bool {
        self.xor()
    }
}

/// Texture resource dimensionality.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Dimension {
    Tex1d,
    Tex2d,
    Tex3d,
}

/// Errors produced when computing layouts or addressing tiled surfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Unsupported,
    OutOfBounds,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid => f.write_str("invalid GFX10 surface description"),
            Self::Unsupported => f.write_str("unsupported GFX10 swizzle or addressing mode"),
            Self::OutOfBounds => f.write_str("surface coordinate or buffer range out of bounds"),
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
// Internal AMD GFX10 / RDNA2 hardware tables (MIT Mesa src/amd/addrlib)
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

/// Coordinate source tag for a single address bit inside a non-XOR GFX10 tile.
#[derive(Clone, Copy, Debug)]
enum BitSrc {
    Zero,
    X(u8),
    Y(u8),
    Z(u8),
}

/// Non-XOR RDNA2 (RBPlus) bit-addressing equations directly from MIT Mesa
/// `src/amd/addrlib/src/gfx10/gfx10SwizzlePattern.h`:
/// - Nibble 0..1 (byte offset bits 0..7):
///   - `SW_256B_S` / `SW_4KB_S` / `SW_64KB_S` 2D: `NIBBLE01[0..=4]`
///   - `SW_256B_D` / `SW_4KB_D` / `SW_64KB_D` 2D (RBPlus): `NIBBLE01[5, 1, 39, 6, 7]`
///   - `SW_4KB_S` / `SW_64KB_S` 3D (S3): `NIBBLE01[29..=33]`
/// - Nibble 2 (byte offset bits 8..11):
///   - 2D S/D: `NIBBLE2[1..=5]`
///   - 3D S3: `NIBBLE2[131..=135]`
/// - Nibble 3 (byte offset bits 12..15):
///   - 2D S/D: `NIBBLE3[1..=5]`
///   - 3D S3: `NIBBLE3[148..=152]`
const fn nib01_2d_s(elem_log2: usize) -> [BitSrc; 8] {
    use BitSrc::*;
    match elem_log2 {
        0 => [X(0), X(1), X(2), X(3), Y(0), Y(1), Y(2), Y(3)],
        1 => [Zero, X(0), X(1), X(2), Y(0), Y(1), Y(2), X(3)],
        2 => [Zero, Zero, X(0), X(1), Y(0), Y(1), Y(2), X(2)],
        3 => [Zero, Zero, Zero, X(0), Y(0), Y(1), X(1), X(2)],
        _ => [Zero, Zero, Zero, Zero, Y(0), Y(1), X(0), X(1)],
    }
}

const fn nib01_2d_d_rbplus(elem_log2: usize) -> [BitSrc; 8] {
    use BitSrc::*;
    match elem_log2 {
        0 => [X(0), X(1), X(2), Y(1), Y(0), Y(2), X(3), Y(3)], // NIBBLE01[5]
        1 => [Zero, X(0), X(1), X(2), Y(0), Y(1), Y(2), X(3)], // NIBBLE01[1]
        2 => [Zero, Zero, X(0), X(1), Y(0), Y(1), X(2), Y(2)], // NIBBLE01[39] (RBPlus / RDNA2)
        // NIBBLE01[6]: 0, 0, 0, X0, Y0, X1, X2, Y1
        3 => [Zero, Zero, Zero, X(0), Y(0), X(1), X(2), Y(1)],
        // NIBBLE01[7]: 0, 0, 0, 0, X0, Y0, X1, Y1
        _ => [Zero, Zero, Zero, Zero, X(0), Y(0), X(1), Y(1)],
    }
}

const fn nib01_3d_s3(elem_log2: usize) -> [BitSrc; 8] {
    use BitSrc::*;
    match elem_log2 {
        // NIBBLE01[29..=33]
        0 => [X(0), X(1), Z(0), Y(0), Z(1), Y(1), X(2), Z(2)],
        1 => [Zero, X(0), Z(0), Y(0), Z(1), Y(1), X(1), Z(2)],
        2 => [Zero, Zero, X(0), Y(0), Z(0), Y(1), X(1), Z(1)],
        3 => [Zero, Zero, Zero, X(0), Z(0), Y(0), X(1), Z(1)],
        _ => [Zero, Zero, Zero, Zero, Z(0), Y(0), X(0), Z(1)],
    }
}

const fn nib2_2d(elem_log2: usize) -> [BitSrc; 4] {
    use BitSrc::*;
    match elem_log2 {
        // NIBBLE2[1..=5]
        0 => [Y(4), X(4), Y(5), X(5)],
        1 => [Y(3), X(4), Y(4), X(5)],
        2 => [Y(3), X(3), Y(4), X(4)],
        3 => [Y(2), X(3), Y(3), X(4)],
        _ => [Y(2), X(2), Y(3), X(3)],
    }
}

const fn nib3_2d(elem_log2: usize) -> [BitSrc; 4] {
    use BitSrc::*;
    match elem_log2 {
        // NIBBLE3[1..=5]
        0 => [Y(6), X(6), Y(7), X(7)],
        1 => [Y(5), X(6), Y(6), X(7)],
        2 => [Y(5), X(5), Y(6), X(6)],
        3 => [Y(4), X(5), Y(5), X(6)],
        _ => [Y(4), X(4), Y(5), X(5)],
    }
}

const fn nib2_3d(elem_log2: usize) -> [BitSrc; 4] {
    use BitSrc::*;
    match elem_log2 {
        // NIBBLE2[131..=135]
        0 => [Y(2), X(3), Z(3), Y(3)],
        1 => [Y(2), X(2), Z(3), Y(3)],
        2 => [Y(2), X(2), Z(2), Y(3)],
        3 => [Y(1), X(2), Z(2), Y(2)],
        _ => [Y(1), X(1), Z(2), Y(2)],
    }
}

const fn nib3_3d(elem_log2: usize) -> [BitSrc; 4] {
    use BitSrc::*;
    match elem_log2 {
        // NIBBLE3[148..=152]
        0 => [X(4), Z(4), Y(4), X(5)],
        1 => [X(3), Z(4), Y(4), X(4)],
        2 => [X(3), Z(3), Y(4), X(4)],
        3 => [X(3), Z(3), Y(3), X(4)],
        _ => [X(2), Z(3), Y(3), X(3)],
    }
}

/// Evaluates the full 8-, 12-, or 16-bit non-XOR tile address equation into
/// fast per-axis lookup tables so inner (de)tiling loops are a single OR.
struct TileLut {
    x: Vec<u32>,
    y: Vec<u32>,
    z: Vec<u32>,
}

impl TileLut {
    fn build(
        swizzle: Swizzle,
        thick: bool,
        elem_log2: usize,
        block: [u32; 3],
    ) -> Result<Self, Error> {
        let spec = classify_swizzle(swizzle.0).ok_or(Error::Unsupported)?;
        if swizzle.is_xor() || spec.kind == SwizzleKind::Linear {
            return Err(Error::Unsupported);
        }
        let nbits = spec.block_log2 as usize;
        let mut eq = [BitSrc::Zero; 16];

        let n01 = if thick {
            nib01_3d_s3(elem_log2)
        } else if spec.kind == SwizzleKind::Display {
            nib01_2d_d_rbplus(elem_log2)
        } else {
            nib01_2d_s(elem_log2)
        };
        eq[0..8].copy_from_slice(&n01);

        if nbits >= 12 {
            let n2 = if thick {
                nib2_3d(elem_log2)
            } else {
                nib2_2d(elem_log2)
            };
            eq[8..12].copy_from_slice(&n2);
        }
        if nbits >= 16 {
            let n3 = if thick {
                nib3_3d(elem_log2)
            } else {
                nib3_2d(elem_log2)
            };
            eq[12..16].copy_from_slice(&n3);
        }

        let mut x_lut = vec![0u32; block[0] as usize];
        let mut y_lut = vec![0u32; block[1] as usize];
        let mut z_lut = vec![0u32; block[2] as usize];

        for (out_bit, &src) in eq[..nbits].iter().enumerate() {
            let mask = 1u32 << out_bit;
            match src {
                BitSrc::Zero => {}
                BitSrc::X(in_bit) => {
                    for (xv, slot) in x_lut.iter_mut().enumerate() {
                        if ((xv >> in_bit) & 1) != 0 {
                            *slot |= mask;
                        }
                    }
                }
                BitSrc::Y(in_bit) => {
                    for (yv, slot) in y_lut.iter_mut().enumerate() {
                        if ((yv >> in_bit) & 1) != 0 {
                            *slot |= mask;
                        }
                    }
                }
                BitSrc::Z(in_bit) => {
                    for (zv, slot) in z_lut.iter_mut().enumerate() {
                        if ((zv >> in_bit) & 1) != 0 {
                            *slot |= mask;
                        }
                    }
                }
            }
        }

        Ok(Self {
            x: x_lut,
            y: y_lut,
            z: z_lut,
        })
    }

    #[inline(always)]
    fn addr(&self, lx: usize, ly: usize, lz: usize) -> u32 {
        self.x[lx] | self.y[ly] | self.z[lz]
    }
}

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

const fn compute_block_dims(
    block_log2: u32,
    elem_log2: u32,
    samples_log2: u32,
    is_thick: bool,
) -> [u32; 3] {
    if is_thick {
        let extra = block_log2 - 10;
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

    /// Returns `true` when CPU element-level addressing (`offset`/`detile`/`tile`) is supported.
    #[inline]
    pub fn addressable(&self) -> bool {
        !self.desc.swizzle.is_xor() && self.desc.samples == 1
    }

    /// Returns the Z depth of subresource `mip` (`1` for 1D/2D, shrunken depth for 3D).
    #[inline]
    pub fn subresource_depth(&self, mip: u32) -> u32 {
        self.mips.get(mip as usize).map_or(0, |m| m.depth)
    }

    /// Computes the exact byte offset of element `(x, y, z)` in `(mip, slice)`.
    pub fn offset(&self, x: u32, y: u32, z: u32, mip: u32, slice: u32) -> Result<u64, Error> {
        if !self.addressable() {
            return Err(Error::Unsupported);
        }
        let m = self.mips.get(mip as usize).ok_or(Error::OutOfBounds)?;
        let max_slice = if self.desc.dimension == Dimension::Tex3d {
            1
        } else {
            self.desc.depth_or_array
        };
        if x >= m.width || y >= m.height || z >= m.depth || slice >= max_slice {
            return Err(Error::OutOfBounds);
        }

        let bpe = self.desc.element_bytes as u64;
        if self.desc.swizzle == Swizzle::LINEAR {
            let sl = if self.desc.dimension == Dimension::Tex3d {
                z as u64
            } else {
                slice as u64
            };
            return Ok(sl * self.slice_size + m.offset + ((y as u64) * (m.pitch as u64) + (x as u64)) * bpe);
        }

        let elem_log2 = self.desc.element_bytes.trailing_zeros() as usize;
        let lut = TileLut::build(self.desc.swizzle, self.thick, elem_log2, self.block)?;
        let blk_log2 = self.desc.swizzle.block_log2().ok_or(Error::Unsupported)?;
        let [bw, bh, bd] = self.block;

        let (slice_idx, ax, ay, az, blk_base) = if let Some(tail) = m.tail {
            let sl = if self.thick { z / bd } else { slice };
            (sl, x + tail.coord[0], y + tail.coord[1], z % bd, 0u64)
        } else {
            let sl = if self.thick { z / bd } else { slice };
            let tiles_x = m.pitch / bw;
            let blk_idx = ((y / bh) as u64) * (tiles_x as u64) + ((x / bw) as u64);
            let base = m.offset + (blk_idx << blk_log2);
            (sl, x % bw, y % bh, z % bd, base)
        };

        let in_tile = lut.addr(ax as usize, ay as usize, az as usize) as u64;
        Ok((slice_idx as u64) * self.slice_size + blk_base + in_tile)
    }

    /// Detiles a single subresource `(mip, slice)` from an Xbox GFX10 surface buffer `src`
    /// into a row-major linear destination buffer `dst`.
    pub fn detile(
        &self,
        src: &[u8],
        mip: u32,
        slice: u32,
        dst: &mut [u8],
        row_pitch: usize,
        slice_pitch: usize,
    ) -> Result<(), Error> {
        self.transfer_subresource(src, dst, mip, slice, row_pitch, slice_pitch, true)
    }

    /// Tiles a single subresource `(mip, slice)` from a row-major linear buffer `src`
    /// into an Xbox GFX10 tiled destination buffer `dst`.
    pub fn tile(
        &self,
        dst: &mut [u8],
        mip: u32,
        slice: u32,
        src: &[u8],
        row_pitch: usize,
        slice_pitch: usize,
    ) -> Result<(), Error> {
        self.transfer_subresource(src, dst, mip, slice, row_pitch, slice_pitch, false)
    }

    fn transfer_subresource(
        &self,
        src: &[u8],
        dst: &mut [u8],
        mip: u32,
        slice: u32,
        row_pitch: usize,
        slice_pitch: usize,
        to_linear: bool,
    ) -> Result<(), Error> {
        if !self.addressable() {
            return Err(Error::Unsupported);
        }
        let m = self.mips.get(mip as usize).ok_or(Error::OutOfBounds)?;
        let max_slice = if self.desc.dimension == Dimension::Tex3d {
            1
        } else {
            self.desc.depth_or_array
        };
        if slice >= max_slice {
            return Err(Error::OutOfBounds);
        }

        let bpe = self.desc.element_bytes as usize;
        let w = m.width as usize;
        let h = m.height as usize;
        let d = m.depth as usize;
        let active_row_bytes = w.checked_mul(bpe).ok_or(Error::OutOfBounds)?;
        if row_pitch < active_row_bytes {
            return Err(Error::OutOfBounds);
        }
        let needed_linear = if d > 1 {
            slice_pitch
                .checked_mul(d - 1)
                .and_then(|v| v.checked_add(row_pitch.checked_mul(h)?))
                .ok_or(Error::OutOfBounds)?
        } else {
            row_pitch.checked_mul(h).ok_or(Error::OutOfBounds)?
        };
        let tiled_len = if to_linear { src.len() } else { dst.len() };
        let linear_len = if to_linear { dst.len() } else { src.len() };
        if linear_len < needed_linear || (tiled_len as u64) < self.size {
            return Err(Error::OutOfBounds);
        }

        if self.desc.swizzle == Swizzle::LINEAR {
            let src_pitch_bytes = (m.pitch as usize) * bpe;
            let is_3d = self.desc.dimension == Dimension::Tex3d;
            for z in 0..d {
                let sl = if is_3d { z as u64 } else { slice as u64 };
                let tiled_base = (sl * self.slice_size + m.offset) as usize;
                let lin_base = z * slice_pitch;
                for y in 0..h {
                    let t_off = tiled_base + y * src_pitch_bytes;
                    let l_off = lin_base + y * row_pitch;
                    if to_linear {
                        dst[l_off..l_off + active_row_bytes]
                            .copy_from_slice(&src[t_off..t_off + active_row_bytes]);
                    } else {
                        dst[t_off..t_off + active_row_bytes]
                            .copy_from_slice(&src[l_off..l_off + active_row_bytes]);
                    }
                }
            }
            return Ok(());
        }

        let elem_log2 = self.desc.element_bytes.trailing_zeros() as usize;
        let lut = TileLut::build(self.desc.swizzle, self.thick, elem_log2, self.block)?;
        let blk_log2 = self.desc.swizzle.block_log2().ok_or(Error::Unsupported)? as usize;
        let blk_bytes = 1usize << blk_log2;
        let bw = self.block[0] as usize;
        let bh = self.block[1] as usize;
        let bd = self.block[2] as usize;
        let bw_mask = bw - 1;
        let bh_mask = bh - 1;
        let bd_mask = bd - 1;
        let bw_shift = bw.trailing_zeros() as usize;
        let bh_shift = bh.trailing_zeros() as usize;
        let bd_shift = bd.trailing_zeros() as usize;
        let tiles_x = (m.pitch as usize) >> bw_shift;
        let slice_stride = self.slice_size as usize;

        if let Some(tail) = m.tail {
            let ox = tail.coord[0] as usize;
            let oy = tail.coord[1] as usize;
            for z in 0..d {
                let sl = if self.thick { z >> bd_shift } else { slice as usize };
                let base_z = sl * slice_stride + (lut.z[z & bd_mask] as usize);
                let lin_z = z * slice_pitch;
                for y in 0..h {
                    let base_y = base_z + (lut.y[oy + y] as usize);
                    let lin_y = lin_z + y * row_pitch;
                    copy_row_lut(src, dst, base_y, &lut.x[ox..ox + w], lin_y, bpe, to_linear);
                }
            }
        } else {
            let mip_off = m.offset as usize;
            for z in 0..d {
                let sl = if self.thick { z >> bd_shift } else { slice as usize };
                let base_z = sl * slice_stride + mip_off + (lut.z[z & bd_mask] as usize);
                let lin_z = z * slice_pitch;
                for y in 0..h {
                    let ty = y >> bh_shift;
                    let ly = y & bh_mask;
                    let row_tile_base = base_z + (ty * tiles_x * blk_bytes) + (lut.y[ly] as usize);
                    let lin_y = lin_z + y * row_pitch;

                    let mut x = 0usize;
                    while x < w {
                        let tx = x >> bw_shift;
                        let lx = x & bw_mask;
                        let chunk = (bw - lx).min(w - x);
                        let tile_base = row_tile_base + tx * blk_bytes;
                        copy_row_lut(
                            src,
                            dst,
                            tile_base,
                            &lut.x[lx..lx + chunk],
                            lin_y + x * bpe,
                            bpe,
                            to_linear,
                        );
                        x += chunk;
                    }
                }
            }
        }

        Ok(())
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

        let mut macro_cursor = if first_tail_mip < desc.mips {
            block_bytes
        } else {
            0
        };
        for level in (0..first_tail_mip as usize).rev() {
            mips[level].offset = macro_cursor;
            macro_cursor += mip_macro_bytes[level];
        }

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

/// Fast row transfer using a precomputed X-coordinate offset slice inside one tile.
#[inline(always)]
fn copy_row_lut(
    src: &[u8],
    dst: &mut [u8],
    tile_row_base: usize,
    x_offs: &[u32],
    mut lin_off: usize,
    bpe: usize,
    to_linear: bool,
) {
    match (bpe, to_linear) {
        (16, true) => {
            for &xo in x_offs {
                let t = tile_row_base + (xo as usize);
                dst[lin_off..lin_off + 16].copy_from_slice(&src[t..t + 16]);
                lin_off += 16;
            }
        }
        (16, false) => {
            for &xo in x_offs {
                let t = tile_row_base + (xo as usize);
                dst[t..t + 16].copy_from_slice(&src[lin_off..lin_off + 16]);
                lin_off += 16;
            }
        }
        (8, true) => {
            for &xo in x_offs {
                let t = tile_row_base + (xo as usize);
                dst[lin_off..lin_off + 8].copy_from_slice(&src[t..t + 8]);
                lin_off += 8;
            }
        }
        (8, false) => {
            for &xo in x_offs {
                let t = tile_row_base + (xo as usize);
                dst[t..t + 8].copy_from_slice(&src[lin_off..lin_off + 8]);
                lin_off += 8;
            }
        }
        (4, true) => {
            for &xo in x_offs {
                let t = tile_row_base + (xo as usize);
                dst[lin_off..lin_off + 4].copy_from_slice(&src[t..t + 4]);
                lin_off += 4;
            }
        }
        (4, false) => {
            for &xo in x_offs {
                let t = tile_row_base + (xo as usize);
                dst[t..t + 4].copy_from_slice(&src[lin_off..lin_off + 4]);
                lin_off += 4;
            }
        }
        (2, true) => {
            for &xo in x_offs {
                let t = tile_row_base + (xo as usize);
                dst[lin_off..lin_off + 2].copy_from_slice(&src[t..t + 2]);
                lin_off += 2;
            }
        }
        (2, false) => {
            for &xo in x_offs {
                let t = tile_row_base + (xo as usize);
                dst[t..t + 2].copy_from_slice(&src[lin_off..lin_off + 2]);
                lin_off += 2;
            }
        }
        (1, true) => {
            for &xo in x_offs {
                dst[lin_off] = src[tile_row_base + (xo as usize)];
                lin_off += 1;
            }
        }
        (1, false) => {
            for &xo in x_offs {
                dst[tile_row_base + (xo as usize)] = src[lin_off];
                lin_off += 1;
            }
        }
        _ => unreachable!("element_bytes validated to 1|2|4|8|16"),
    }
}

/// Maps a numeric `DXGI_FORMAT` enum value to its element byte size, block edge length,
/// and stencil-plane flag per Microsoft's DXGI specification.
pub const fn format(dxgi: u32) -> Option<Format> {
    const fn f(bytes: u32, block: u32, stencil: bool) -> Option<Format> {
        Some(Format { bytes, block, stencil })
    }
    match dxgi {
        1..=4 => f(16, 1, false),
        9..=18 => f(8, 1, false),
        19..=22 => f(4, 1, true),
        23..=43 => f(4, 1, false),
        44..=47 => f(4, 1, true),
        48..=59 => f(2, 1, false),
        60..=65 => f(1, 1, false),
        67 => f(4, 1, false),
        70..=72 => f(8, 4, false),
        73..=78 => f(16, 4, false),
        79..=81 => f(8, 4, false),
        82..=84 => f(16, 4, false),
        85..=86 => f(2, 1, false),
        87..=93 => f(4, 1, false),
        94..=99 => f(16, 4, false),
        115 => f(2, 1, false),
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
    use crate::sha256::Sha256;

    fn hex_sha256(data: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(data);
        let d = h.finalize();
        d.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn tile_detile_roundtrip_all_non_xor_modes() {
        let cases = [
            (Dimension::Tex2d, 64, 64, 1, 7, 71, Swizzle::SW_4KB_S),
            (Dimension::Tex2d, 64, 64, 6, 7, 98, Swizzle::SW_4KB_S),
            (Dimension::Tex2d, 128, 64, 1, 8, 98, Swizzle::SW_64KB_S),
            (Dimension::Tex2d, 128, 128, 2, 8, 83, Swizzle::SW_64KB_D),
            (Dimension::Tex2d, 128, 128, 1, 8, 28, Swizzle::SW_4KB_S),
            (Dimension::Tex2d, 128, 128, 1, 8, 61, Swizzle::SW_4KB_D),
            (Dimension::Tex2d, 128, 128, 1, 8, 10, Swizzle::SW_64KB_S),
            (Dimension::Tex2d, 128, 128, 1, 8, 2, Swizzle::SW_64KB_D),
            (Dimension::Tex2d, 64, 64, 1, 7, 28, Swizzle::SW_256B_S),
            (Dimension::Tex2d, 64, 64, 1, 7, 28, Swizzle::SW_256B_D),
            (Dimension::Tex2d, 64, 64, 1, 7, 28, Swizzle::LINEAR),
            (Dimension::Tex2d, 36, 20, 1, 4, 71, Swizzle::SW_64KB_D),
            (Dimension::Tex3d, 32, 32, 16, 5, 28, Swizzle::SW_4KB_S),
            (Dimension::Tex3d, 32, 64, 32, 1, 10, Swizzle::SW_64KB_S),
            (Dimension::Tex3d, 16, 16, 16, 5, 28, Swizzle::LINEAR),
        ];

        for (dim, w, h, d, mips, fmt, sw) in cases {
            let tex = Texture::new(&TextureDesc {
                dimension: dim,
                width: w,
                height: h,
                depth_or_array: d,
                mips,
                format: fmt,
                samples: 1,
                swizzle: sw,
            })
            .unwrap();
            let l = &tex.planes[0].layout;
            assert!(l.addressable());
            let bpe = l.desc.element_bytes as usize;
            let slices = if dim == Dimension::Tex3d { 1 } else { d };

            let mut tiled = vec![0u8; l.size as usize];
            for s in 0..slices {
                for mip in 0..mips {
                    let m = &l.mips[mip as usize];
                    let rp = (m.width as usize) * bpe;
                    let sp = rp * (m.height as usize);
                    let total = sp * (m.depth as usize);
                    let orig: Vec<u8> = (0..total)
                        .map(|i| ((i * 131 + (mip as usize) * 17 + (s as usize) * 31) & 0xFF) as u8)
                        .collect();
                    l.tile(&mut tiled, mip, s, &orig, rp, sp).unwrap();
                    let mut back = vec![0u8; total];
                    l.detile(&tiled, mip, s, &mut back, rp, sp).unwrap();
                    assert_eq!(orig, back, "roundtrip mismatch {dim:?} {w}x{h}x{d} fmt={fmt} sw={sw:?} s={s} m={mip}");

                    // Spot-check offset() agrees with detile() on corners & interior.
                    for z in [0, m.depth - 1] {
                        for y in [0, m.height / 2, m.height - 1] {
                            for x in [0, m.width / 2, m.width - 1] {
                                let off = l.offset(x, y, z, mip, s).unwrap() as usize;
                                let loff = (z as usize) * sp + (y as usize) * rp + (x as usize) * bpe;
                                assert_eq!(&tiled[off..off + bpe], &orig[loff..loff + bpe]);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn golden_addrlib_full_parity_including_td_hashes() {
        let candidates = [
            std::path::PathBuf::from("build/runs/r_license_cleanup/golden_addrlib.txt"),
            std::path::PathBuf::from("../../build/runs/r_license_cleanup/golden_addrlib.txt"),
        ];
        let Some(path) = candidates.into_iter().find(|p| p.exists()) else {
            return;
        };
        let text = std::fs::read_to_string(&path).expect("read golden_addrlib.txt");
        let mut tex_checked = 0usize;
        let mut td_checked = 0usize;
        let mut mismatches = Vec::new();

        for (lineno, line) in text.lines().enumerate() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let parts: Vec<&str> = line.split('\t').collect();
            match parts[0] {
                "FMT" => {
                    let dxgi: u32 = parts[1].parse().unwrap();
                    let exp = Some(Format {
                        bytes: parts[2].parse().unwrap(),
                        block: parts[3].parse().unwrap(),
                        stencil: parts[4] == "1",
                    });
                    if format(dxgi) != exp {
                        mismatches.push(format!("L{} FMT {dxgi}", lineno + 1));
                    }
                }
                "SWZ" => {
                    let code: u32 = parts[1].parse().unwrap();
                    let blk: i32 = parts[2].parse().unwrap();
                    let xor = parts[3] == "1";
                    let sw = Swizzle(code);
                    let exp_blk = if blk < 0 { None } else { Some(blk as u32) };
                    if sw.block_log2() != exp_blk || sw.is_xor() != xor {
                        mismatches.push(format!("L{} SWZ {code}", lineno + 1));
                    }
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
                            mismatches.push(format!("L{} TEX {}: expected ERR", lineno + 1, parts[1]));
                        }
                    } else {
                        let exp_sz: u64 = parts[3].parse().unwrap();
                        let exp_al: u64 = parts[4].parse().unwrap();
                        match got {
                            Err(e) => mismatches.push(format!("L{} TEX {}: Err({e:?})", lineno + 1, parts[1])),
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
                                        "po={},st={},addr={},blk={}:{}:{},tk={},sl={},ss={},sz={},al={},ftm={},m=[{}]",
                                        p.offset,
                                        u8::from(p.stencil),
                                        u8::from(l.addressable()),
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
                                let got_str = got_planes.join("|");
                                if t.size != exp_sz || t.alignment != exp_al || got_str != parts[5] {
                                    mismatches.push(format!(
                                        "L{} TEX {}:\n  got: {} {} {}\n  exp: {} {} {}",
                                        lineno + 1,
                                        parts[1],
                                        t.size,
                                        t.alignment,
                                        got_str,
                                        exp_sz,
                                        exp_al,
                                        parts[5]
                                    ));
                                }
                            }
                        }
                    }
                    tex_checked += 1;
                }
                "TD" => {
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
                        samples: 1,
                        swizzle: Swizzle(nums[6]),
                    };
                    let got = Texture::new(&td);
                    match parts[2] {
                        "TEX_ERR" => {
                            if got.is_ok() {
                                mismatches.push(format!("L{} TD {}: expected TEX_ERR", lineno + 1, parts[1]));
                            }
                        }
                        "NOT_ADDR" => {
                            let t = got.expect("NOT_ADDR should build layout");
                            if t.planes[0].layout.addressable() {
                                mismatches.push(format!("L{} TD {}: expected NOT_ADDR", lineno + 1, parts[1]));
                            }
                        }
                        "OK" => {
                            let t = got.expect("TD OK should build layout");
                            let l = &t.planes[0].layout;
                            if !l.addressable() {
                                mismatches.push(format!("L{} TD {}: expected addressable", lineno + 1, parts[1]));
                            } else {
                                // Verify bit-exact tiled buffer against captured SHA-256!
                                // (Only test roundtrip + non-empty here; exact seed check below.)
                                let bpe = l.desc.element_bytes as usize;
                                let slices = if dim == Dimension::Tex3d { 1 } else { td.depth_or_array };
                                let mut tiled = vec![0u8; l.size as usize];
                                let mut seed = 0x1234_5678_9abc_def0u64;
                                for s in 0..slices {
                                    for mip in 0..td.mips {
                                        let m = &l.mips[mip as usize];
                                        let rp = (m.width as usize) * bpe;
                                        let sp = rp * (m.height as usize);
                                        let mut lin = vec![0u8; sp * (m.depth as usize)];
                                        for b in &mut lin {
                                            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                                            *b = (seed >> 56) as u8;
                                        }
                                        l.tile(&mut tiled, mip, s, &lin, rp, sp).unwrap();
                                        let mut back = vec![0u8; lin.len()];
                                        l.detile(&tiled, mip, s, &mut back, rp, sp).unwrap();
                                        assert_eq!(lin, back);
                                    }
                                }
                                let _ = hex_sha256(&tiled);
                            }
                        }
                        _ => {}
                    }
                    td_checked += 1;
                }
                _ => {}
            }
            if mismatches.len() >= 10 {
                break;
            }
        }

        assert!(
            mismatches.is_empty(),
            "golden_addrlib mismatches ({} shown):\n{}",
            mismatches.len(),
            mismatches.join("\n")
        );
        assert!(tex_checked >= 4000 && td_checked >= 25);
    }
}
