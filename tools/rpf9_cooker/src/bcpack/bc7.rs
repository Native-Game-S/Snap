// Adapted from bcpack-rs by Ahmet Dedeler (https://github.com/Ahmet-Dedeler/bcpack-rs)
// SPDX-License-Identifier: MIT OR Apache-2.0
// Keep this header and credit bcpack-rs in THIRD_PARTY_NOTICES.

//! BCPack BC7 block reconstruction from 16 rANS lanes.

use super::format::{self, Mode, Source, DICTIONARY};
use super::presets::{BC7_CONTROLS, BC7_DICT};
use super::rans::{DecodeError, LaneOutput};

const SUBSETS: [u8; 8] = [3, 2, 3, 2, 1, 1, 1, 2];
const CHANNEL_BITS: [[u8; 4]; 8] = [
    [4, 4, 4, 0],
    [6, 6, 6, 0],
    [5, 5, 5, 0],
    [7, 7, 7, 0],
    [5, 5, 5, 6],
    [7, 7, 7, 8],
    [7, 7, 7, 7],
    [5, 5, 5, 5],
];
const INDEX_BITS: [[u8; 2]; 8] = [
    [3, 0],
    [3, 0],
    [2, 0],
    [2, 0],
    [3, 2],
    [2, 2],
    [4, 0],
    [2, 0],
];
const PARTITION_BITS: [u8; 8] = [4, 6, 6, 6, 0, 0, 0, 6];
const ANCHOR_2: [u8; 64] = [
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 2, 8, 2, 2, 8, 8, 15, 2, 8,
    2, 2, 8, 8, 2, 2, 15, 15, 6, 8, 2, 8, 15, 15, 2, 8, 2, 2, 2, 15, 15, 6, 6, 2, 6, 8, 15, 15, 2,
    2, 15, 15, 15, 15, 15, 2, 2, 15,
];
const ANCHOR_3A: [u8; 64] = [
    3, 3, 15, 15, 8, 3, 15, 15, 8, 8, 6, 6, 6, 5, 3, 3, 3, 3, 8, 15, 3, 3, 6, 10, 5, 8, 8, 6, 8, 5,
    15, 15, 8, 15, 3, 5, 6, 10, 8, 15, 15, 3, 15, 5, 15, 15, 15, 15, 3, 15, 5, 5, 5, 8, 5, 10, 5,
    10, 8, 13, 15, 12, 3, 3,
];
const ANCHOR_3B: [u8; 64] = [
    15, 8, 8, 3, 15, 15, 3, 8, 15, 15, 15, 15, 15, 15, 15, 8, 15, 8, 15, 3, 15, 8, 15, 8, 3, 15, 6,
    10, 15, 15, 10, 8, 15, 3, 15, 10, 10, 8, 9, 10, 6, 15, 8, 15, 3, 6, 6, 8, 15, 3, 15, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 3, 15, 15, 8,
];
const INDEX_LANES: [[usize; 4]; 2] = [[11, 12, 13, 14], [6, 7, 8, 10]];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Control {
    pub(crate) mode: u8,
    pub(crate) partition: u8,
    pub(crate) rotation: u8,
    pub(crate) index_selection: u8,
}

impl Control {
    #[inline(always)]
    pub(crate) fn subsets(self) -> usize {
        SUBSETS[self.mode as usize] as usize
    }

    #[inline(always)]
    fn has_pbits(self) -> bool {
        matches!(self.mode, 0 | 1 | 3 | 6 | 7)
    }

    #[inline(always)]
    fn precision(self) -> [u8; 4] {
        let mut p = CHANNEL_BITS[self.mode as usize];
        if self.rotation != 0 {
            p.swap(3, self.rotation as usize - 1);
        } else if self.has_pbits() {
            p[0] += 1;
        }
        p
    }

    #[inline(always)]
    fn index_bits(self) -> [u8; 2] {
        INDEX_BITS[self.mode as usize]
    }

    #[inline(always)]
    fn anchors(self) -> u16 {
        let part = (self.partition as usize) & 63;
        match self.subsets() {
            2 => 1 | (1 << ANCHOR_2[part]),
            3 => 1 | (1 << ANCHOR_3A[part]) | (1 << ANCHOR_3B[part]),
            _ => 1,
        }
    }
}

#[inline(always)]
pub(crate) fn control_code(e: u16, o: u16) -> usize {
    (((o as usize) & 15) << 5) | ((e as usize) & 31)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct State {
    pub(crate) subsets: u8,
    pub(crate) ep: [[u8; 8]; 3],
    pub(crate) ix: [[u8; 16]; 2],
}

pub(crate) struct Bc7Tables {
    pub(crate) control: [Option<Control>; 512],
    dictionary: Vec<State>,
}

impl Bc7Tables {
    pub(crate) fn builtin() -> Self {
        let mut control = [None; 512];
        for row in BC7_CONTROLS.chunks_exact(6) {
            let code = control_code(row[0] as u16, row[1] as u16);
            control[code] = Some(Control {
                mode: row[2],
                partition: row[3],
                rotation: row[4],
                index_selection: row[5],
            });
        }
        let mut dictionary = Vec::with_capacity(DICTIONARY);
        for chunk in BC7_DICT.chunks_exact(57) {
            let mut st = State {
                subsets: chunk[0],
                ..Default::default()
            };
            for r in 0..3 {
                st.ep[r].copy_from_slice(&chunk[1 + r * 8..1 + (r + 1) * 8]);
            }
            st.ix[0].copy_from_slice(&chunk[25..41]);
            st.ix[1].copy_from_slice(&chunk[41..57]);
            dictionary.push(st);
        }
        Self { control, dictionary }
    }
}

#[inline(always)]
fn endpoint_lane(subsets: usize, row: usize, ch: usize) -> Option<usize> {
    match (row, ch) {
        (0, 3) | (1, 3) if subsets == 3 => None,
        (0, c) => Some(2 + c),
        (1, c) => Some(6 + c),
        (2, 0) => Some(10),
        (2, 1) if subsets == 3 => Some(5),
        (2, 2) if subsets == 3 => Some(9),
        _ => None,
    }
}

#[inline(always)]
fn index_pair(sym: u16, row: usize) -> (u16, u16) {
    let (even, odd) = format::deinterleave(sym as u8);
    if row < 3 { (odd, even) } else { (even, odd) }
}

struct BitWriter {
    v: u128,
    at: u32,
}

impl BitWriter {
    #[inline(always)]
    fn put(&mut self, value: u32, n: u32) {
        if n > 0 && self.at < 128 {
            self.v |= ((value as u128) & ((1u128 << n) - 1)) << self.at;
        }
        self.at += n;
    }
}

#[inline(always)]
fn channel_order(rotation: u8) -> [usize; 4] {
    let mut o = [0, 1, 2, 3];
    if rotation != 0 {
        o.swap(3, rotation as usize - 1);
    }
    o
}

pub(crate) fn pack(c: Control, st: &State, out: &mut [u8]) {
    let mode = c.mode as u32;
    let subsets = c.subsets();
    let prec = c.precision();
    let mut w = BitWriter { v: 0, at: 0 };
    w.put(1 << mode, mode + 1);
    w.put(c.partition as u32, PARTITION_BITS[c.mode as usize] as u32);
    if mode == 4 || mode == 5 {
        w.put(c.rotation as u32, 2);
    }
    if mode == 4 {
        w.put(c.index_selection as u32, 1);
    }
    let field = |row: usize, col: usize, p: u8| (st.ep[row][col] >> (8 - p)) as u32;
    for ch in channel_order(c.rotation) {
        let p = prec[ch];
        if p == 0 {
            continue;
        }
        let drop = u32::from(ch == 0 && c.has_pbits());
        for e in 0..2 * subsets {
            w.put(field(e / 2, 2 * ch + (e % 2), p) >> drop, (p as u32) - drop);
        }
    }
    if mode == 1 {
        for row in 0..subsets {
            w.put(field(row, 0, prec[0]) & 1, 1);
        }
    } else if c.has_pbits() {
        for e in 0..2 * subsets {
            w.put(field(e / 2, e % 2, prec[0]) & 1, 1);
        }
    }
    let anchors = c.anchors();
    let bits = c.index_bits();
    let mut write_set = |s: usize| {
        let b = bits[s] as u32;
        for (p, &ix) in st.ix[s].iter().enumerate() {
            let n = b - (((anchors >> p) & 1) as u32);
            w.put((ix >> (4 - b)) as u32, n);
        }
    };
    match mode {
        4 => {
            write_set(1);
            write_set(0);
        }
        5 => {
            write_set(0);
            write_set(1);
        }
        _ => write_set(0),
    }
    out[..16].copy_from_slice(&w.v.to_le_bytes());
}

#[inline(always)]
fn apply(c: Control, lanes: &LaneOutput, i: usize, er: &State, xr: &State) -> State {
    let subsets = c.subsets();
    let prec = c.precision();
    let mut st = State {
        subsets: subsets as u8,
        ..Default::default()
    };
    let common = subsets.min(er.subsets as usize);
    for (ch, &p) in prec.iter().enumerate() {
        if p == 0 {
            continue;
        }
        let shift = 8 - p;
        let mask = (0xFFu16 >> shift) as u8;
        for row in 0..subsets {
            let from = if row < common { row } else { 0 };
            let lane = endpoint_lane(subsets, row, ch);
            for e in 0..2 {
                let col = 2 * ch + e;
                let res = match lane {
                    Some(l) => format::residual(lanes.lane(l)[2 * i + e], p as u32),
                    None => 0,
                };
                let base = er.ep[from][col] >> shift;
                st.ep[row][col] = (base.wrapping_add(res) & mask) << shift;
            }
        }
    }
    let bits = c.index_bits();
    for set in 0..2 {
        let b = bits[set];
        if b == 0 {
            continue;
        }
        let shift = 4 - b;
        let mask = 0xFu8 >> shift;
        for (row, &lane) in INDEX_LANES[set].iter().enumerate() {
            for half in 0..2 {
                let (l, r) = index_pair(lanes.lane(lane)[2 * i + half], row);
                for (h, code) in [l, r].into_iter().enumerate() {
                    let p = 4 * row + 2 * half + h;
                    let res = format::residual(code, b as u32);
                    let base = xr.ix[set][p] >> shift;
                    st.ix[set][p] = (base.wrapping_add(res) & mask) << shift;
                }
            }
        }
    }
    st
}

pub(crate) fn decode_into(src: &[u8], dst: &mut [u8], t: &Bc7Tables) -> Result<(), DecodeError> {
    if dst.is_empty() || (dst.len() % 16) != 0 {
        return Err(DecodeError::Invalid(
            "BC7 output size must contain whole blocks".into(),
        ));
    }
    let blocks = dst.len() / 16;
    let lanes = Mode::Bc7.decode_symbols(src, blocks)?;
    let mut ring = [State::default(); 256];
    let zero = State::default();
    let (l0, l1, l15) = (lanes.lane(0), lanes.lane(1), lanes.lane(15));

    for i in 0..blocks {
        let (er, xr) = format::references(
            format::interleave(l0[2 * i], l0[2 * i + 1]),
            format::interleave(l1[2 * i], l1[2 * i + 1]),
        );
        let code = control_code(l15[2 * i], l15[2 * i + 1]);
        let c = t.control[code].ok_or_else(|| {
            DecodeError::Invalid(format!("BC7 unknown control code {code} at block {i}"))
        })?;
        let e = match format::source(i, er) {
            Source::Zero => &zero,
            Source::Block(j) => &ring[j & 255],
            Source::Dictionary(k) => &t.dictionary[k],
        };
        let x = match format::source(i, xr) {
            Source::Zero => &zero,
            Source::Block(j) => &ring[j & 255],
            Source::Dictionary(k) => &t.dictionary[k],
        };
        let st = apply(c, &lanes, i, e, x);
        pack(c, &st, &mut dst[i * 16..(i + 1) * 16]);
        ring[i & 255] = st;
    }
    Ok(())
}
