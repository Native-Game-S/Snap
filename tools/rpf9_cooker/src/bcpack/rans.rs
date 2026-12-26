// Adapted from bcpack-rs by Ahmet Dedeler (https://github.com/Ahmet-Dedeler/bcpack-rs)
// SPDX-License-Identifier: MIT OR Apache-2.0
// Per-lane rANS state machine ported from Microsoft silicon-rans (mdu_minirans.v, MIT).
// Keep this header and credit bcpack-rs and Microsoft silicon-rans in THIRD_PARTY_NOTICES.

//! Multi-lane MDU rANS entropy decoder (12- and 16-lane lockstep feeder).

use super::rans_tables::{BASE_TABLE, FREQ_TABLE, RF_TABLE, RN_TABLE, RS_TABLE};
use std::fmt;
use std::sync::OnceLock;

/// rANS lower bound (`MDU_RANS_LOWER_LIMIT`).
pub(crate) const L: u32 = 1 << 24;
/// Maximum bytes served by the shared feeder per clock (`MDU_RANS_FEED_WINDOW`).
pub(crate) const FEED_WINDOW: usize = 8;
/// Maximum parallel lanes supported.
pub(crate) const MAX_LANES: usize = 16;

#[inline(always)]
pub(crate) fn is_legal_end_state(x: u32) -> bool {
    x == L || x == (L >> 8) || x == (L >> 16)
}

/// One static MDU rANS model (`eab` = alphabet bits - 1, `q` = model 0..15).
#[derive(Clone, Debug)]
pub(crate) struct Model {
    pub(crate) eab: u8,
    base: [u16; 10],
    freq: [u16; 10],
    rf: [u32; 10],
    rs: [u8; 10],
    rn: [u16; 10],
    nseg: u8,
    thr: [u32; 10],
    decode: OnceLock<DecodeTable>,
}

/// Flat 64 KiB low-byte symbol table + 2 KiB packed `(freq, cf)` table.
#[derive(Clone, Debug)]
struct DecodeTable {
    sym_lo: Box<[u8; 65536]>,
    params: Box<[u32; 512]>,
    bit8_thr: u32,
}

impl DecodeTable {
    fn build(m: &Model) -> Self {
        let mut sym_lo: Box<[u8; 65536]> = vec![0u8; 65536]
            .into_boxed_slice()
            .try_into()
            .expect("65536 bytes");
        let mut params = Box::new([0u32; 512]);
        for s in 0..(1u32 << (m.eab + 1)) {
            let (f, cf) = m.forward(s as u16);
            params[s as usize] = (f << 16) | cf;
            let end = (cf + f).min(65536);
            sym_lo[cf as usize..end as usize].fill(s as u8);
        }
        sym_lo[0] = m.inverse_exact(0) as u8;
        Self {
            sym_lo,
            params,
            bit8_thr: m.thr[9],
        }
    }

    #[inline(always)]
    fn entry(&self, cf: u16) -> (u16, u32, u32) {
        let lo = self.sym_lo[cf as usize] as u16;
        let sym = lo | (((u32::from(cf) >= self.bit8_thr) as u16) << 8);
        let fc = self.params[sym as usize];
        (sym, fc >> 16, fc & 0xFFFF)
    }
}

impl Model {
    fn build(eab: usize, q: usize) -> Self {
        let mut thr = [0x10000u32; 10];
        for k in 1..eab + 2 {
            thr[k] = BASE_TABLE[eab][q][k] as u32;
        }
        Self {
            eab: eab as u8,
            base: BASE_TABLE[eab][q],
            freq: FREQ_TABLE[eab][q],
            rf: RF_TABLE[eab][q],
            rs: RS_TABLE[eab][q],
            rn: RN_TABLE[eab][q],
            nseg: (eab + 2) as u8,
            thr,
            decode: OnceLock::new(),
        }
    }

    #[inline]
    fn decode_table(&self) -> &DecodeTable {
        self.decode.get_or_init(|| DecodeTable::build(self))
    }

    #[inline]
    pub(crate) fn inverse_exact(&self, cf: u16) -> u16 {
        let cf = cf as u32;
        let mut seg = 0usize;
        let mut k = self.nseg as usize - 1;
        while k > 0 {
            if cf >= self.base[k] as u32 {
                seg = k;
                break;
            }
            k -= 1;
        }
        let base_x = if seg == 0 { 0 } else { 1u32 << (seg - 1) };
        let dist = (cf
            .wrapping_sub(self.base[seg] as u32)
            .wrapping_add(self.rn[seg] as u32))
            & 0xFFFF;
        let steps = ((dist.wrapping_mul(self.rf[seg]) >> 15) >> self.rs[seg]) & 0x1FF;
        ((base_x + steps) & 0x1FF) as u16
    }

    #[inline]
    pub(crate) fn forward(&self, sym: u16) -> (u32, u32) {
        let s = sym as u32;
        let seg = (32 - s.leading_zeros()) as usize;
        let st = if seg == 0 { 0 } else { 1u32 << (seg - 1) };
        let fa = self.freq[seg] as u32;
        let cfa = (self.base[seg] as u32).wrapping_add(fa.wrapping_mul(s - st)) & 0xFFFF;
        if cfa == 0 {
            (fa.wrapping_sub(1) & 0xFFFF, 1)
        } else {
            (fa, cfa)
        }
    }
}

static MODELS: OnceLock<Vec<Model>> = OnceLock::new();

pub(crate) fn model(eab: u8, q: u8) -> &'static Model {
    assert!(eab < 9 && q < 16, "rANS model out of range: eab={eab}, q={q}");
    let all = MODELS.get_or_init(|| {
        let mut v = Vec::with_capacity(144);
        for e in 0..9 {
            for q in 0..16 {
                v.push(Model::build(e, q));
            }
        }
        v
    });
    &all[eab as usize * 16 + q as usize]
}

/// Errors produced during BCPack entropy decoding or block reconstruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    BadHeader { lane: usize, eab: u8 },
    NoProgress { consumed: usize },
    CycleLimit,
    IllegalEndState { lanes: Vec<usize> },
    TrailingData { consumed: usize, len: usize },
    Invalid(String),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadHeader { lane, eab } => {
                write!(f, "lane {lane}: fragment header selects alphabet index {eab} (> 8)")
            }
            Self::NoProgress { consumed } => {
                write!(f, "no progress after {consumed} bytes (truncated or invalid BCPack stream)")
            }
            Self::CycleLimit => f.write_str("BCPack rANS cycle limit reached"),
            Self::IllegalEndState { lanes } => {
                write!(f, "lanes {lanes:?} ended in an illegal rANS state")
            }
            Self::TrailingData { consumed, len } => {
                write!(
                    f,
                    "stream ended after {consumed} of {len} bytes with non-zero trailing data"
                )
            }
            Self::Invalid(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for DecodeError {}

const IDLE: u8 = 0;
const HDR0: u8 = 1;
const HDR1: u8 = 2;
const HDR2: u8 = 3;
const PROC: u8 = 4;
const DRAIN: u8 = 5;

/// Decoded lane-major symbol matrix (`symbols[lane * target + i]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LaneOutput {
    pub(crate) target: usize,
    pub(crate) symbols: Vec<u16>,
    pub(crate) consumed: usize,
}

impl LaneOutput {
    #[inline(always)]
    pub(crate) fn lane(&self, i: usize) -> &[u16] {
        &self.symbols[i * self.target..(i + 1) * self.target]
    }
}

#[inline(always)]
fn lane_indices(mut mask: u32) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let i = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        Some(i)
    })
}

#[repr(align(64))]
struct FastLane {
    p1: u32,
    in_rem: u32,
    out_rem: u32,
    out_idx: usize,
    table: &'static DecodeTable,
    final_state: u32,
    ib: u8,
    state: u8,
    ab: u8,
    q: u8,
    eab: u8,
    ib_full: bool,
    sym_full: bool,
    hdr3: bool,
    flush: bool,
    done: bool,
    go: bool,
}

impl FastLane {
    #[inline(always)]
    fn plain_next(&self, draining: bool) -> bool {
        !((self.in_rem < 2 && self.p1 < L) || (draining && self.p1 == L))
    }

    #[inline(always)]
    fn need_byte(&self) -> bool {
        !self.ib_full
            && match self.state {
                HDR0 | HDR1 | HDR2 => true,
                PROC => self.in_rem > 0,
                _ => false,
            }
    }
}

pub(crate) fn decode_lanes_fast(
    data: &[u8],
    alphabet_bits: &[u8],
    target: usize,
) -> Result<LaneOutput, DecodeError> {
    let n = alphabet_bits.len();
    if n == 0 || n > MAX_LANES {
        return Err(DecodeError::Invalid(format!(
            "lane count {n} not in 1..={MAX_LANES}"
        )));
    }
    if let Some((i, &ab)) = alphabet_bits.iter().enumerate().find(|&(_, &ab)| ab > 8) {
        return Err(DecodeError::Invalid(format!(
            "lane {i}: alphabet_bits {ab} not in 0..=8"
        )));
    }
    if target == 0 || target > u32::MAX as usize / 2 {
        return Err(DecodeError::Invalid(format!("bad symbol count {target}")));
    }
    let total_cap = n
        .checked_mul(target)
        .filter(|&c| {
            c.checked_mul(std::mem::size_of::<u16>())
                .is_some_and(|b| b <= isize::MAX as usize)
        })
        .ok_or_else(|| {
            DecodeError::Invalid(format!("symbol buffer size overflow ({n} x {target})"))
        })?;
    if data.is_empty() {
        return Err(DecodeError::NoProgress { consumed: 0 });
    }
    let mut symbols = Vec::new();
    symbols
        .try_reserve_exact(total_cap)
        .map_err(|_| DecodeError::Invalid(format!("cannot allocate {total_cap} symbols")))?;
    symbols.resize(total_cap, 0u16);

    let t0 = model(0, 0).decode_table();
    let mut lanes: [FastLane; MAX_LANES] = std::array::from_fn(|i| FastLane {
        p1: 0,
        in_rem: 0,
        out_rem: 0,
        out_idx: if i < n { i * target } else { 0 },
        table: t0,
        final_state: 0,
        ib: 0,
        state: IDLE,
        ab: alphabet_bits.get(i).copied().unwrap_or(0),
        q: 0,
        eab: 0,
        ib_full: false,
        sym_full: false,
        hdr3: false,
        flush: false,
        done: false,
        go: true,
    });
    let lanes = &mut lanes[..n];
    let len = data.len();
    let mut slots: u32 = 0;
    let mut pos: usize = 0;
    let mut cycle: u64 = 0;
    let max_cycles: u64 = 64u64
        .saturating_mul(
            (n as u64)
                .saturating_mul(target as u64)
                .saturating_add(len as u64),
        )
        .saturating_add(1000);
    let mut last_change: u64 = 0;

    let mut state_sum = 0u32;
    let mut pending = (1u32 << n) - 1;
    let mut proc_mask = 0u32;
    let mut drain_mask = 0u32;
    let mut needs = 0u32;
    let mut full = 0u32;

    while cycle < max_cycles {
        if pending != 0 && ((proc_mask | drain_mask) & pending) == pending {
            let mut min_rem = u32::MAX;
            for i in lane_indices(pending) {
                let ln = &lanes[i];
                min_rem = min_rem.min(if ln.plain_next(((drain_mask >> i) & 1) != 0) {
                    ln.out_rem
                } else {
                    0
                });
            }
            let avail_feeds = (len - pos) / FEED_WINDOW;
            let burst = (min_rem.saturating_sub(1) as usize)
                .min(avail_feeds)
                .min((max_cycles - cycle) as usize);
            if burst > 0 {
                let mut stop = false;
                for _ in 0..burst {
                    let blocked = full & slots;
                    let mut requests = needs & !blocked;
                    let win = &data[pos..pos + FEED_WINDOW];
                    let mut fed = 0usize;
                    while requests != 0 && fed < FEED_WINDOW {
                        let i = requests.trailing_zeros() as usize;
                        requests &= requests - 1;
                        lanes[i].ib = win[fed];
                        fed += 1;
                    }
                    pos += fed;
                    let stalled = blocked | requests;
                    let run = pending & !stalled;
                    let pushes = full & run;
                    slots |= pushes;
                    needs &= stalled;
                    full &= stalled;
                    for i in lane_indices(run) {
                        let ln = &mut lanes[i];
                        let take = ln.p1 < L;
                        let x = if take {
                            ln.in_rem -= 1;
                            needs |= 1u32 << i;
                            (ln.p1 << 8) | (ln.ib as u32)
                        } else {
                            ln.p1
                        };
                        if x > L {
                            let (sym, freq, cf) = ln.table.entry(x as u16);
                            symbols[ln.out_idx] = sym;
                            ln.out_idx += 1;
                            ln.out_rem -= 1;
                            ln.p1 = freq
                                .wrapping_mul(x >> 16)
                                .wrapping_add(x & 0xFFFF)
                                .wrapping_sub(cf);
                            full |= 1u32 << i;
                        } else {
                            ln.p1 = x;
                        }
                        stop |= !ln.plain_next(((drain_mask >> i) & 1) != 0);
                    }
                    if (slots & pending) == pending {
                        slots = 0;
                    }
                    cycle += 1;
                    if fed != 0 || pushes != 0 {
                        last_change = cycle;
                    } else if cycle - last_change > 64 {
                        return Err(DecodeError::NoProgress { consumed: pos });
                    }
                    if stop {
                        break;
                    }
                }
                for i in lane_indices(pending) {
                    let bit = 1u32 << i;
                    if (proc_mask & bit) != 0 {
                        lanes[i].ib_full = (needs & bit) == 0;
                    }
                    lanes[i].sym_full = (full & bit) != 0;
                }
                continue;
            }
        }

        let pos_before = pos;
        let prev_state_sum = state_sum;
        let blocked = full & slots;
        let mut requests = needs & !blocked;
        let end = (pos + FEED_WINDOW).min(len);
        while requests != 0 && pos < end {
            let i = requests.trailing_zeros() as usize;
            requests &= requests - 1;
            lanes[i].ib = data[pos];
            lanes[i].ib_full = true;
            pos += 1;
        }
        let stalled = blocked | requests;
        let pushes = full & !stalled;
        slots |= pushes;
        needs &= stalled;
        full &= stalled;

        for i in lane_indices(pending & !stalled) {
            let ln = &mut lanes[i];
            let old_state = ln.state;
            match old_state {
                PROC => {
                    let take = ln.p1 < L;
                    let x = decode_step(ln, take, &mut symbols);
                    full |= (ln.sym_full as u32) << i;
                    if ln.in_rem != 0 {
                        needs |= (take as u32) << i;
                        continue;
                    }
                    transition(i, ln, x)?;
                    proc_mask &= !(1u32 << i);
                    if ln.state == DRAIN {
                        drain_mask |= 1u32 << i;
                    }
                }
                DRAIN => {
                    let x = decode_step(ln, false, &mut symbols);
                    full |= (ln.sym_full as u32) << i;
                    if x > L {
                        continue;
                    }
                    transition(i, ln, x)?;
                    drain_mask &= !(1u32 << i);
                }
                _ => {
                    ln.sym_full = false;
                    fast_phase1_hdr(i, ln, target as u32)?;
                    if ln.state == PROC {
                        proc_mask |= 1u32 << i;
                    }
                }
            }
            state_sum = state_sum - (old_state as u32) + (ln.state as u32);
            if ln.done && !ln.sym_full {
                pending &= !(1u32 << i);
            }
            needs |= (ln.need_byte() as u32) << i;
        }
        if (slots & pending) == pending {
            slots = 0;
        }
        cycle += 1;
        if pending == 0 {
            let bad: Vec<usize> = (0..n)
                .filter(|&i| !is_legal_end_state(lanes[i].final_state))
                .collect();
            if !bad.is_empty() {
                return Err(DecodeError::IllegalEndState { lanes: bad });
            }
            return Ok(LaneOutput {
                target,
                symbols,
                consumed: pos,
            });
        }
        if cycle == 1 || pos != pos_before || pushes != 0 || state_sum != prev_state_sum {
            last_change = cycle;
        } else if cycle - last_change > 64 {
            return Err(DecodeError::NoProgress { consumed: pos });
        }
    }
    Err(DecodeError::CycleLimit)
}

#[cold]
fn fast_phase1_hdr(i: usize, ln: &mut FastLane, target: u32) -> Result<(), DecodeError> {
    match ln.state {
        IDLE => {
            if ln.go {
                ln.go = false;
                ln.state = HDR0;
                ln.out_rem = target;
                ln.p1 = 0;
            }
        }
        HDR0 => {
            if ln.ib_full {
                let b = ln.ib;
                ln.ib_full = false;
                ln.in_rem = 0;
                ln.state = HDR1;
                ln.q = b & 15;
                ln.hdr3 = (b & 0x20) != 0;
                ln.flush = (b & 0x10) != 0;
                let e = (ln.ab as i32 - (b >> 6) as i32) & 15;
                ln.eab = if e < 10 { e as u8 } else { 9 };
                if ln.eab > 8 {
                    return Err(DecodeError::BadHeader {
                        lane: i,
                        eab: ln.eab,
                    });
                }
            }
        }
        HDR1 => {
            if ln.ib_full {
                ln.ib_full = false;
                ln.table = model(ln.eab, ln.q).decode_table();
                if ln.hdr3 {
                    ln.in_rem = ln.ib as u32;
                    ln.state = HDR2;
                } else {
                    ln.in_rem = (ln.ib as u32) + 1;
                    ln.state = PROC;
                }
            }
        }
        HDR2 => {
            if ln.ib_full {
                ln.ib_full = false;
                ln.in_rem = (((ln.ib as u32) << 8) | (ln.in_rem & 0xFF)) + 257;
                ln.state = PROC;
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

#[inline(always)]
fn decode_step(ln: &mut FastLane, take: bool, symbols: &mut [u16]) -> u32 {
    let x = if take {
        (ln.p1 << 8) | (ln.ib as u32)
    } else {
        ln.p1
    };
    ln.ib_full &= !take;
    ln.in_rem -= take as u32;
    ln.sym_full = x > L && ln.out_rem != 0;
    ln.p1 = x;
    if ln.sym_full {
        let (sym, freq, cf) = ln.table.entry(x as u16);
        symbols[ln.out_idx] = sym;
        ln.out_idx += 1;
        ln.out_rem -= 1;
        ln.p1 = freq
            .wrapping_mul(x >> 16)
            .wrapping_add(x & 0xFFFF)
            .wrapping_sub(cf);
    }
    x
}

#[cold]
fn transition(i: usize, ln: &mut FastLane, x: u32) -> Result<(), DecodeError> {
    if ln.state == DRAIN && ln.flush && x <= L && !is_legal_end_state(x) {
        return Err(DecodeError::IllegalEndState { lanes: vec![i] });
    }
    if ln.out_rem == 0 {
        ln.done = true;
        ln.state = IDLE;
        ln.final_state = ln.p1;
    } else if ln.state == PROC && x != L {
        ln.state = DRAIN;
    } else {
        ln.state = HDR0;
        if ln.flush {
            ln.p1 = 0;
        }
    }
    Ok(())
}

pub(crate) fn decode_slice(
    data: &[u8],
    alphabet_bits: &[u8],
    target: usize,
) -> Result<LaneOutput, DecodeError> {
    let out = decode_lanes_fast(data, alphabet_bits, target)?;
    if data[out.consumed..].iter().any(|&b| b != 0) {
        return Err(DecodeError::TrailingData {
            consumed: out.consumed,
            len: data.len(),
        });
    }
    Ok(out)
}
