// Adapted from bcpack-rs by Ahmet Dedeler (https://github.com/Ahmet-Dedeler/bcpack-rs)
// SPDX-License-Identifier: MIT OR Apache-2.0
// Keep this header and credit bcpack-rs in THIRD_PARTY_NOTICES.

//! BCPack BC1 block reconstruction from 12 rANS lanes.

use super::format::{self, Mode};
use super::presets::{BC1_INDEX_HISTORY_LE, BC1_QUAD_CODES, BC1_WINDOW_BYTES};
use super::rans::DecodeError;

const ENDPOINT_WIDTHS: [u32; 6] = [5, 6, 5, 5, 6, 5];
const QUAD_ORIGIN: [(u32, u32); 4] = [(0, 0), (2, 0), (0, 2), (2, 2)];
const GROUP_PIXEL: [(u32, u32); 4] = [(0, 0), (1, 0), (0, 1), (1, 1)];
const CODE_TO_LINE: [u32; 4] = [0, 3, 1, 2];
const LINE_TO_CODE: [u32; 4] = [0, 2, 3, 1];

pub(crate) struct Bc1Tables {
    window: [[u8; 6]; 256],
    index_history: [u32; 256],
    quad_line_masks: [[u32; 256]; 4],
}

impl Bc1Tables {
    pub(crate) fn builtin() -> Self {
        let mut window = [[0u8; 6]; 256];
        for (i, slot) in window.iter_mut().enumerate() {
            slot.copy_from_slice(&BC1_WINDOW_BYTES[i * 6..(i + 1) * 6]);
        }

        let mut index_history = [0u32; 256];
        for (i, slot) in index_history.iter_mut().enumerate() {
            *slot = u32::from_le_bytes(
                BC1_INDEX_HISTORY_LE[i * 4..(i + 1) * 4]
                    .try_into()
                    .unwrap(),
            );
        }

        // Pre-convert each quadrant codebook entry from BC1 codes directly to endpoint-line
        // positions so inner loop avoids `codes_to_lines` per block!
        let mut quad_line_masks = [[0u32; 256]; 4];
        for (q, &(ox, oy)) in QUAD_ORIGIN.iter().enumerate() {
            for s in 0..256 {
                let mut w = 0u32;
                let base = s * 4;
                for (k, &(dx, dy)) in GROUP_PIXEL.iter().enumerate() {
                    let code = (BC1_QUAD_CODES[base + k] & 3) as usize;
                    let line_pos = CODE_TO_LINE[code];
                    w |= line_pos << (2 * (4 * (oy + dy) + ox + dx));
                }
                quad_line_masks[q][s] = w;
            }
        }

        Self {
            window,
            index_history,
            quad_line_masks,
        }
    }
}

#[inline(always)]
fn lines_to_codes(l: u32) -> u32 {
    let mut acc = 0u32;
    let mut p = 0;
    while p < 16 {
        acc |= LINE_TO_CODE[((l >> (2 * p)) & 3) as usize] << (2 * p);
        p += 1;
    }
    acc
}

#[inline(always)]
fn add_lines(a: u32, b: u32) -> u32 {
    // 16 parallel 2-bit modulo-4 additions without carry across 2-bit lanes:
    // low bits: (a ^ b) & 0x5555_5555
    // carry into high bits: ((a & b) & 0x5555_5555) << 1
    // high bits: (a ^ b ^ carry) & 0xAAAA_AAAA
    let carry = ((a & b) & 0x5555_5555) << 1;
    let lo = (a ^ b) & 0x5555_5555;
    let hi = (a ^ b ^ carry) & 0xAAAA_AAAA;
    lo | hi
}

pub(crate) fn decode_into(src: &[u8], dst: &mut [u8], t: &Bc1Tables) -> Result<(), DecodeError> {
    if dst.is_empty() || (dst.len() % 8) != 0 {
        return Err(DecodeError::Invalid(
            "BC1 output size must be a positive multiple of 8 bytes".into(),
        ));
    }
    let blocks = dst.len() / 8;
    let lanes = Mode::Bc1.decode_symbols(src, blocks)?;

    let l0 = lanes.lane(0);
    let l1 = lanes.lane(1);
    let res: [&[u16]; 6] = [
        lanes.lane(2),
        lanes.lane(3),
        lanes.lane(4),
        lanes.lane(5),
        lanes.lane(6),
        lanes.lane(7),
    ];
    let idx: [&[u16]; 4] = [lanes.lane(8), lanes.lane(9), lanes.lane(10), lanes.lane(11)];

    let mut fields = [[0u8; 6]; 256];
    let mut lines = [0u32; 256];

    for i in 0..blocks {
        let (d, x) = format::references(l0[i] as u8, l1[i] as u8);
        let pred = if d == 0 {
            [0u8; 6]
        } else if d <= i {
            fields[(i - d) & 255]
        } else {
            let slot = (i as isize - d as isize).rem_euclid(256) as usize;
            t.window[slot]
        };
        let mut e = [0u8; 6];
        for k in 0..6 {
            let m = (1i32 << ENDPOINT_WIDTHS[k]) - 1;
            e[k] = ((pred[k] as i32 + format::unzigzag(res[k][i])) & m) as u8;
        }
        fields[i & 255] = e;

        let c0 = ((e[0] as u16) << 11) | ((e[1] as u16) << 5) | (e[2] as u16);
        let c1 = ((e[3] as u16) << 11) | ((e[4] as u16) << 5) | (e[5] as u16);

        let residual_line = t.quad_line_masks[0][(idx[0][i] as usize) & 0xFF]
            | t.quad_line_masks[1][(idx[1][i] as usize) & 0xFF]
            | t.quad_line_masks[2][(idx[2][i] as usize) & 0xFF]
            | t.quad_line_masks[3][(idx[3][i] as usize) & 0xFF];

        let ref_line = if x == 0 {
            0
        } else if x <= i {
            lines[(i - x) & 255]
        } else {
            let slot = (i as isize - x as isize).rem_euclid(256) as usize;
            t.index_history[slot]
        };

        let line = add_lines(residual_line, ref_line);
        lines[i & 255] = line;
        let w = lines_to_codes(line);

        let o = &mut dst[i * 8..(i + 1) * 8];
        o[0..2].copy_from_slice(&c0.to_le_bytes());
        o[2..4].copy_from_slice(&c1.to_le_bytes());
        o[4..8].copy_from_slice(&w.to_le_bytes());
    }
    Ok(())
}
