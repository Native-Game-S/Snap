// Adapted from bcpack-rs by Ahmet Dedeler (https://github.com/Ahmet-Dedeler/bcpack-rs)
// SPDX-License-Identifier: MIT OR Apache-2.0
// BC6H reconstruction adapted from gta6x by HolyRoses (MIT) and bcdec by Sergii Kudlai (MIT/Unlicense).
// Keep this header and credit bcpack-rs, gta6x, and bcdec in THIRD_PARTY_NOTICES.

//! BCPack BC6H block reconstruction from 16 rANS lanes.

use super::bc6h_layout::{BITS, OPS, PARTITIONS, PREFIX};
use super::format::{self, Mode};
use super::presets::{BC6H_ENDPOINTS_LE, BC6H_INDICES_I8};
use super::rans::DecodeError;

#[derive(Clone, Copy, Default)]
pub(crate) struct State {
    pub(crate) endpoints: [[u16; 4]; 3],
    pub(crate) indices: [i16; 16],
}

pub(crate) struct Bc6hTables {
    endpoints: Box<[[[u16; 4]; 3]; 256]>,
    indices: Box<[[i16; 16]; 256]>,
}

impl Bc6hTables {
    pub(crate) fn builtin() -> Self {
        let mut endpoints = Box::new([[[0u16; 4]; 3]; 256]);
        for (slot, row) in endpoints.iter_mut().enumerate() {
            let base = slot * 24;
            for c in 0..3 {
                for e in 0..4 {
                    let o = base + (c * 4 + e) * 2;
                    row[c][e] = u16::from_le_bytes([BC6H_ENDPOINTS_LE[o], BC6H_ENDPOINTS_LE[o + 1]]);
                }
            }
        }
        let mut indices = Box::new([[0i16; 16]; 256]);
        for (slot, row) in indices.iter_mut().enumerate() {
            let base = slot * 16;
            for p in 0..16 {
                row[p] = (BC6H_INDICES_I8[base + p] as i8) as i16;
            }
        }
        Self { endpoints, indices }
    }
}

#[inline(always)]
fn merge_u16(a: u16, b: u16) -> u16 {
    let mut v = 0u16;
    for i in 0..8 {
        v |= (((a >> i) & 1) << (2 * i)) | (((b >> i) & 1) << (2 * i + 1));
    }
    v
}

#[inline(always)]
fn unzig(v: u16) -> i32 {
    ((v >> 1) as i32) ^ -((v & 1) as i32)
}

#[inline(always)]
fn predictor_add(prior: u16, delta: i32, shift: u8) -> u16 {
    prior.wrapping_add((delta << shift) as u16) & (u16::MAX << shift)
}

pub(crate) fn pack(mode: u8, partition: u8, state: &State) -> Result<[u8; 16], DecodeError> {
    if mode >= 14 || partition >= 32 || (mode >= 10 && partition != 0) {
        return Err(DecodeError::Invalid("invalid BC6H mode/partition".into()));
    }
    let m = mode as usize;
    let mut fields = [[0u16; 4]; 3];
    for (c, row) in fields.iter_mut().enumerate() {
        for (e, val) in row.iter_mut().enumerate() {
            *val = (state.endpoints[c][e] ^ 0x8000) >> (16 - BITS[if e == 0 { 0 } else { c + 1 }][m]);
        }
    }
    let mut word = PREFIX[m] as u128;
    let mut at = if m < 2 { 2 } else { 5 };
    for &[ch, e, _, bits, shift] in OPS[m] {
        let val = if ch == 3 {
            partition as u16
        } else {
            fields[ch as usize][e as usize] >> shift
        };
        word |= ((val as u128) & ((1u128 << bits) - 1)) << at;
        at += bits as usize;
    }
    let width = if m >= 10 { 4 } else { 3 };
    for (p, &val) in state.indices.iter().enumerate() {
        if !(-8..=7).contains(&val) {
            return Err(DecodeError::Invalid("BC6H predictor index out of range".into()));
        }
        let anchor = if m >= 10 {
            p == 0
        } else {
            (PARTITIONS[partition as usize][p] & 128) != 0
        };
        let bits = width - usize::from(anchor);
        let code = ((val >> (4 - width)) + (1 << (width - 1))) as u16;
        word |= ((code as u128) & ((1u128 << bits) - 1)) << at;
        at += bits;
    }
    debug_assert_eq!(at, 128);
    Ok(word.to_le_bytes())
}

pub(crate) fn decode_into(src: &[u8], dst: &mut [u8], tables: &Bc6hTables) -> Result<(), DecodeError> {
    if dst.is_empty() || (dst.len() % 16) != 0 {
        return Err(DecodeError::Invalid(
            "BC6H output must be a positive multiple of 16 bytes".into(),
        ));
    }
    let blocks = dst.len() / 16;
    let lanes = Mode::Bc6h.decode_symbols(src, blocks)?;
    let mut ring = [State::default(); 256];

    for i in 0..blocks {
        let at = 2 * i;
        let code = lanes.lane(15)[at] | (lanes.lane(15)[at + 1] << 5);
        let mode = (code & 31) as u8;
        let part = (code >> 5) as u8;
        if mode >= 14 || part >= 32 || (mode >= 10 && part != 0) {
            return Err(DecodeError::Invalid(format!(
                "BC6H undefined control {code} at block {i}"
            )));
        }
        let ix_raw = format::interleave(lanes.lane(1)[at], lanes.lane(1)[at + 1]);
        let delta_raw = format::interleave(lanes.lane(0)[at], lanes.lane(0)[at + 1]);
        let (ep, ix) = format::references(delta_raw, ix_raw);

        let predictor = if ep != 0 && ep <= i {
            ring[(i - ep) & 255].endpoints
        } else {
            tables.endpoints[ep.saturating_sub(i)]
        };
        let prior = if ix != 0 && ix <= i {
            ring[(i - ix) & 255].indices
        } else {
            tables.indices[ix.saturating_sub(i)]
        };

        let mut state = State::default();
        let m = mode as usize;
        for (c, row) in state.endpoints.iter_mut().enumerate() {
            let sh0 = 16 - BITS[0][m];
            let sh1 = 16 - BITS[c + 1][m];
            let delta = [
                unzig(merge_u16(lanes.lane(2 + c)[at], lanes.lane(2 + c)[at + 1])),
                unzig(merge_u16(lanes.lane(5 + c)[at], lanes.lane(5 + c)[at + 1])),
                unzig(lanes.lane(8 + c)[at]),
                unzig(lanes.lane(8 + c)[at + 1]),
            ];
            for (e, v) in row.iter_mut().enumerate() {
                let sh = if e == 0 { sh0 } else { sh1 };
                *v = predictor_add(predictor[c][e], delta[e], sh);
            }
            if mode >= 10 {
                row[2] = (((row[0] as i16 as i32) >> sh0) << sh1) as u16;
                row[3] = row[1];
            }
        }

        let width = if mode >= 10 { 4 } else { 3 };
        for y in 0..4 {
            for half in 0..2 {
                let val = lanes.lane(11 + y)[at + half] as u8;
                let (e0, o0) = format::deinterleave(val);
                let parts = if y < 3 { [o0, e0] } else { [e0, o0] };
                for (k, &pv) in parts.iter().enumerate() {
                    let p = 4 * y + 2 * half + k;
                    let v = (prior[p] >> (4 - width)) as i32 + unzig(pv);
                    let wrap = ((v + (1 << (width - 1))) & ((1 << width) - 1)) - (1 << (width - 1));
                    state.indices[p] = (wrap << (4 - width)) as i16;
                }
            }
        }

        let blk = pack(mode, part, &state)?;
        dst[i * 16..(i + 1) * 16].copy_from_slice(&blk);
        ring[i & 255] = state;
    }
    Ok(())
}
