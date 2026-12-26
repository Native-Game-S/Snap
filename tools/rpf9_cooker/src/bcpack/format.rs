// Adapted from bcpack-rs by Ahmet Dedeler (https://github.com/Ahmet-Dedeler/bcpack-rs)
// SPDX-License-Identifier: MIT OR Apache-2.0
// Keep this header and credit bcpack-rs in THIRD_PARTY_NOTICES.

//! Shared BCPack lane layouts, back-reference helpers, and zigzag residual math.

use super::rans::{self, DecodeError, LaneOutput};

/// Supported BCPack modes (BC2 has no BCPack mode).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Mode {
    Bc1,
    Bc3,
    Bc4,
    Bc5,
    Bc6h,
    Bc7,
}

/// Verilog `alphabet_bits` (symbol width minus one) per lane.
pub(crate) const BC1_ALPHABET_BITS: [u8; 12] = [7, 7, 4, 5, 4, 4, 5, 4, 7, 7, 7, 7];
pub(crate) const BC3_ALPHABET_BITS: [u8; 12] = [3, 3, 7, 5, 5, 5, 5, 4, 5, 4, 7, 7];
pub(crate) const BC4_ALPHABET_BITS: [u8; 12] = [7, 7, 7, 7, 5, 5, 5, 5, 5, 5, 5, 5];
pub(crate) const BC5_ALPHABET_BITS: [u8; 12] = [3, 3, 7, 7, 5, 5, 5, 5, 5, 5, 5, 5];
pub(crate) const BC6H_ALPHABET_BITS: [u8; 16] = [3, 3, 7, 7, 7, 4, 4, 4, 5, 5, 5, 7, 7, 7, 7, 4];
pub(crate) const BC7_ALPHABET_BITS: [u8; 16] = [3, 3, 7, 7, 7, 7, 7, 6, 6, 4, 5, 7, 7, 7, 7, 4];

pub(crate) const DICTIONARY: usize = 255;

impl Mode {
    #[inline]
    pub(crate) const fn block_bytes(self) -> usize {
        match self {
            Mode::Bc1 | Mode::Bc4 => 8,
            _ => 16,
        }
    }

    #[inline]
    pub(crate) const fn symbols_per_block(self) -> usize {
        self.block_bytes() / 8
    }

    #[inline]
    pub(crate) const fn alphabet_bits(self) -> &'static [u8] {
        match self {
            Mode::Bc1 => &BC1_ALPHABET_BITS,
            Mode::Bc3 => &BC3_ALPHABET_BITS,
            Mode::Bc4 => &BC4_ALPHABET_BITS,
            Mode::Bc5 => &BC5_ALPHABET_BITS,
            Mode::Bc6h => &BC6H_ALPHABET_BITS,
            Mode::Bc7 => &BC7_ALPHABET_BITS,
        }
    }

    pub(crate) fn decode_symbols(self, chunk: &[u8], blocks: usize) -> Result<LaneOutput, DecodeError> {
        let target = blocks
            .checked_mul(self.symbols_per_block())
            .ok_or_else(|| DecodeError::Invalid("symbol count overflow".into()))?;
        let lanes = rans::decode_slice(chunk, self.alphabet_bits(), target)?;
        for (lane, &bits) in self.alphabet_bits().iter().enumerate() {
            let limit = 1u16 << (bits + 1);
            if lanes.lane(lane).iter().any(|&symbol| symbol >= limit) {
                return Err(DecodeError::Invalid(format!(
                    "lane {lane}: symbol outside codec alphabet"
                )));
            }
        }
        if self == Mode::Bc7
            && lanes
                .lane(15)
                .iter()
                .skip(1)
                .step_by(2)
                .any(|v| (v & 16) != 0)
        {
            return Err(DecodeError::Invalid(
                "BC7 control has reserved high bit".into(),
            ));
        }
        Ok(lanes)
    }
}

/// Combines two 4-bit symbols into one byte (`even` on even bits, `odd` on odd bits).
#[inline(always)]
pub(crate) fn interleave(even: u16, odd: u16) -> u8 {
    let mut out = 0u8;
    for k in 0..4 {
        out |= (((even >> k) & 1) as u8) << (2 * k);
        out |= (((odd >> k) & 1) as u8) << (2 * k + 1);
    }
    out
}

/// Splits one byte into its even-bit and odd-bit 4-bit nibbles.
#[inline(always)]
pub(crate) fn deinterleave(b: u8) -> (u16, u16) {
    let (mut even, mut odd) = (0u16, 0u16);
    for k in 0..4 {
        even |= (((b >> (2 * k)) & 1) as u16) << k;
        odd |= (((b >> (2 * k + 1)) & 1) as u16) << k;
    }
    (even, odd)
}

/// Zigzag code to signed integer: `0, 1, 2, 3, 4 -> 0, -1, +1, -2, +2`.
#[inline(always)]
pub(crate) fn unzigzag(v: u16) -> i32 {
    let v = v as i32;
    if (v & 1) != 0 {
        -((v + 1) >> 1)
    } else {
        v >> 1
    }
}

/// Zigzag residual as an unsigned value modulo `2^bits`.
#[inline(always)]
pub(crate) fn residual(v: u16, bits: u32) -> u8 {
    (unzigzag(v) & ((1i32 << bits) - 1)) as u8
}

/// Resolves `(endpoint_ref, index_ref)` from lane-0 delta `d` and lane-1 distance `x`.
#[inline(always)]
pub(crate) fn references(d: u8, x: u8) -> (usize, usize) {
    let delta = unzigzag(d as u16);
    (((x as i32 + delta) & 0xFF) as usize, x as usize)
}

/// Target of a back reference for block `i`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Zero,
    Block(usize),
    Dictionary(usize),
}

/// Resolves distance `r` (`0..=255`) at block index `i`.
#[inline(always)]
pub(crate) fn source(i: usize, r: usize) -> Source {
    if r == 0 {
        Source::Zero
    } else if r <= i {
        Source::Block(i - r)
    } else {
        Source::Dictionary(r - i - 1)
    }
}
