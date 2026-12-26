// Adapted from bcpack-rs by Ahmet Dedeler (https://github.com/Ahmet-Dedeler/bcpack-rs)
// SPDX-License-Identifier: MIT OR Apache-2.0
// Keep this header and credit bcpack-rs in THIRD_PARTY_NOTICES.

//! BCPack BC3, BC4, and BC5 block reconstruction from 12 rANS lanes.

use super::format::{self, Mode, Source, DICTIONARY};
use super::presets::{
    BC3_DICT, BC3_PAIRS, BC3_QUADS, BC4_DICT, BC4_PAIRS, BC5_DICT, BC5_PAIRS,
};
use super::rans::{DecodeError, LaneOutput};

const ALPHA_CODE: [u8; 8] = [0, 2, 3, 4, 5, 6, 7, 1];
const COLOUR_CODE: [u8; 4] = [0, 2, 3, 1];

#[derive(Clone, Copy, Default)]
struct State {
    ep: [u8; 8],
    ix: [u8; 32],
}

#[derive(Clone, Copy)]
struct Layout {
    mode: Mode,
    ep_bits: [u8; 8],
    ep_count: usize,
    alpha_ix: usize,
    colour_ix: usize,
}

const BC3_LAYOUT: Layout = Layout {
    mode: Mode::Bc3,
    ep_bits: [8, 8, 5, 6, 5, 5, 6, 5],
    ep_count: 8,
    alpha_ix: 16,
    colour_ix: 16,
};

const BC4_LAYOUT: Layout = Layout {
    mode: Mode::Bc4,
    ep_bits: [8, 8, 0, 0, 0, 0, 0, 0],
    ep_count: 2,
    alpha_ix: 16,
    colour_ix: 0,
};

const BC5_LAYOUT: Layout = Layout {
    mode: Mode::Bc5,
    ep_bits: [8, 8, 8, 8, 0, 0, 0, 0],
    ep_count: 4,
    alpha_ix: 32,
    colour_ix: 0,
};

pub(crate) struct BcnTables {
    layout: Layout,
    pairs: [[u8; 2]; 64],
    quads: [[u8; 4]; 256],
    dictionary: Vec<State>,
}

impl BcnTables {
    fn from_embedded(
        layout: Layout,
        pair_bytes: &[u8; 64 * 2],
        quad_bytes: Option<&[u8; 256 * 4]>,
        dict_bytes: &[u8],
    ) -> Self {
        let mut pairs = [[0u8; 2]; 64];
        for (i, slot) in pairs.iter_mut().enumerate() {
            slot[0] = pair_bytes[i * 2];
            slot[1] = pair_bytes[i * 2 + 1];
        }
        let mut quads = [[0u8; 4]; 256];
        if let Some(qb) = quad_bytes {
            for (i, slot) in quads.iter_mut().enumerate() {
                slot.copy_from_slice(&qb[i * 4..(i + 1) * 4]);
            }
        }
        let ix_count = layout.alpha_ix + layout.colour_ix;
        let stride = layout.ep_count + ix_count;
        let mut dictionary = Vec::with_capacity(DICTIONARY);
        for k in 0..DICTIONARY {
            let entry = &dict_bytes[k * stride..(k + 1) * stride];
            let mut st = State::default();
            st.ep[..layout.ep_count].copy_from_slice(&entry[..layout.ep_count]);
            st.ix[..ix_count].copy_from_slice(&entry[layout.ep_count..]);
            dictionary.push(st);
        }
        Self {
            layout,
            pairs,
            quads,
            dictionary,
        }
    }

    pub(crate) fn builtin_bc3() -> Self {
        Self::from_embedded(BC3_LAYOUT, BC3_PAIRS, Some(BC3_QUADS), BC3_DICT)
    }

    pub(crate) fn builtin_bc4() -> Self {
        Self::from_embedded(BC4_LAYOUT, BC4_PAIRS, None, BC4_DICT)
    }

    pub(crate) fn builtin_bc5() -> Self {
        Self::from_embedded(BC5_LAYOUT, BC5_PAIRS, None, BC5_DICT)
    }
}

#[inline(always)]
fn read_record(layout: Layout, lanes: &LaneOutput, i: usize, t: &BcnTables) -> (usize, usize, State) {
    let mut st = State::default();
    let put_pair = |st: &mut State, base: usize, k: usize, sym: u16| {
        let p = t.pairs[(sym as usize) & 63];
        st.ix[base + 2 * k] = p[0];
        st.ix[base + 2 * k + 1] = p[1];
    };
    match layout.mode {
        Mode::Bc4 => {
            let (e, x) = format::references(lanes.lane(0)[i] as u8, lanes.lane(1)[i] as u8);
            st.ep[0] = format::residual(lanes.lane(2)[i], 8);
            st.ep[1] = format::residual(lanes.lane(3)[i], 8);
            for k in 0..8 {
                put_pair(&mut st, 0, k, lanes.lane(4 + k)[i]);
            }
            (e, x, st)
        }
        Mode::Bc5 => {
            let eo = |lane: usize| (lanes.lane(lane)[2 * i], lanes.lane(lane)[2 * i + 1]);
            let (d0, d1) = eo(0);
            let (x0, x1) = eo(1);
            let (e, x) = format::references(format::interleave(d0, d1), format::interleave(x0, x1));
            for c in 0..2 {
                let (a, b) = eo(2 + c);
                st.ep[2 * c] = format::residual(a, 8);
                st.ep[2 * c + 1] = format::residual(b, 8);
                for l in 0..4 {
                    let (pa, pb) = eo(4 + 4 * c + l);
                    put_pair(&mut st, 16 * c, 2 * l, pa);
                    put_pair(&mut st, 16 * c, 2 * l + 1, pb);
                }
            }
            (e, x, st)
        }
        _ => {
            // BC3
            let eo = |lane: usize| (lanes.lane(lane)[2 * i], lanes.lane(lane)[2 * i + 1]);
            let (d0, d1) = eo(0);
            let (x0, x1) = eo(1);
            let (e, x) = format::references(format::interleave(d0, d1), format::interleave(x0, x1));
            let (a0, a1) = eo(2);
            st.ep[0] = format::residual(a0, 8);
            st.ep[1] = format::residual(a1, 8);
            for l in 0..4 {
                let (pa, pb) = eo(3 + l);
                put_pair(&mut st, 0, 2 * l, pa);
                put_pair(&mut st, 0, 2 * l + 1, pb);
            }
            for c in 0..3 {
                let (ca, cb) = eo(7 + c);
                st.ep[2 + c] = format::residual(ca, layout.ep_bits[2 + c] as u32);
                st.ep[5 + c] = format::residual(cb, layout.ep_bits[5 + c] as u32);
            }
            let (tl, tr) = eo(10);
            let (bl, br) = eo(11);
            for (q, sym) in [tl, tr, bl, br].into_iter().enumerate() {
                let quad = t.quads[(sym as usize) & 255];
                let (ox, oy) = ((q & 1) * 2, (q >> 1) * 2);
                for (k, (dx, dy)) in [(0, 0), (1, 0), (0, 1), (1, 1)].into_iter().enumerate() {
                    st.ix[16 + 4 * (oy + dy) + ox + dx] = quad[k];
                }
            }
            (e, x, st)
        }
    }
}

#[inline(always)]
fn pack_alpha(e0: u8, e1: u8, ix: &[u8], out: &mut [u8]) {
    let mut v = ((e0 ^ 0x80) as u64) | (((e1 ^ 0x80) as u64) << 8);
    for (p, &pos) in ix.iter().take(16).enumerate() {
        v |= (ALPHA_CODE[(pos as usize) & 7] as u64) << (16 + 3 * p);
    }
    out[..8].copy_from_slice(&v.to_le_bytes());
}

#[inline(always)]
fn pack_colour(ep: &[u8], ix: &[u8], out: &mut [u8]) {
    let c0 = ((ep[0] as u16) << 11) | ((ep[1] as u16) << 5) | (ep[2] as u16);
    let c1 = ((ep[3] as u16) << 11) | ((ep[4] as u16) << 5) | (ep[5] as u16);
    let mut w = 0u32;
    for (p, &pos) in ix.iter().take(16).enumerate() {
        w |= (COLOUR_CODE[(pos as usize) & 3] as u32) << (2 * p);
    }
    out[0..2].copy_from_slice(&c0.to_le_bytes());
    out[2..4].copy_from_slice(&c1.to_le_bytes());
    out[4..8].copy_from_slice(&w.to_le_bytes());
}

pub(crate) fn decode_into(src: &[u8], dst: &mut [u8], t: &BcnTables) -> Result<(), DecodeError> {
    let layout = t.layout;
    let bb = layout.mode.block_bytes();
    if dst.is_empty() || (dst.len() % bb) != 0 {
        return Err(DecodeError::Invalid(
            "BC3/BC4/BC5 output size must contain whole blocks".into(),
        ));
    }
    let blocks = dst.len() / bb;
    let lanes = layout.mode.decode_symbols(src, blocks)?;

    let mut ring = [State::default(); 256];
    let zero = State::default();
    let ne = layout.ep_count;
    let ni = layout.alpha_ix + layout.colour_ix;
    let mut ep_mask = [0u8; 8];
    for k in 0..ne {
        ep_mask[k] = ((1u16 << layout.ep_bits[k]) - 1) as u8;
    }

    for i in 0..blocks {
        let (er, xr, mut st) = read_record(layout, &lanes, i, t);
        let e = match format::source(i, er) {
            Source::Zero => &zero,
            Source::Block(j) => &ring[j & 255],
            Source::Dictionary(k) => &t.dictionary[k],
        };
        for k in 0..ne {
            st.ep[k] = st.ep[k].wrapping_add(e.ep[k]) & ep_mask[k];
        }
        let x = match format::source(i, xr) {
            Source::Zero => &zero,
            Source::Block(j) => &ring[j & 255],
            Source::Dictionary(k) => &t.dictionary[k],
        };
        for p in 0..ni {
            let m = if p < layout.alpha_ix { 7 } else { 3 };
            st.ix[p] = (st.ix[p] + x.ix[p]) & m;
        }
        let out = &mut dst[i * bb..(i + 1) * bb];
        match layout.mode {
            Mode::Bc4 => pack_alpha(st.ep[0], st.ep[1], &st.ix[..16], out),
            Mode::Bc5 => {
                pack_alpha(st.ep[0], st.ep[1], &st.ix[..16], &mut out[..8]);
                pack_alpha(st.ep[2], st.ep[3], &st.ix[16..], &mut out[8..]);
            }
            _ => {
                pack_alpha(st.ep[0], st.ep[1], &st.ix[..16], &mut out[..8]);
                pack_colour(&st.ep[2..8], &st.ix[16..], &mut out[8..]);
            }
        }
        ring[i & 255] = st;
    }
    Ok(())
}
