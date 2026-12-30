//! Offline full-resolution Specular Reflections (`gi = 3`) IR rewrites inside `gfx10_dxil`:
//!
//! 1. **Fix #1 (Root Cause A — `CS_SpatialFilter_Std` `b5b78caf` & `CS_SpatialFilter` `c2e2f346`)**:
//!    RAGE's SpatialFilter body already computes full-res tile coordinates (`s6 = 2`, 4 sub-tiles
//!    per 16×16 tile, filter radius `ceil(full_w / sr_w) = 1`, `u32` store at `(v0, v1)`), but
//!    hardcodes two half-res assumptions:
//!    - `SR_Mask` fetch uses `textureGather(SR_Mask, (v0+0.5)/sr_w, (v1+0.5)/sr_h, ch=1)` (2×2
//!      bilinear footprint), which shifts full-res pixels into neighbor masks.
//!    - `u31` (`0x0876e310[0]`) writes 4 scattered pixels at `(2*v0+{0,1}, 2*v1+{0,1})`, leaving
//!      75% of the full-res output unaddressed/overflowing past screen bounds.
//!
//!    When `sr_width == full_width` (`is_full_res`, threadgroup-uniform from the SR CBuf):
//!    - Branch around `textureGather` to load exact single-pixel `textureLoad(SR_Mask, (v0, v1)).g`
//!      and broadcast to all 4 mask lanes `(m, m, m, m)`.
//!    - Skip the 3 offset `u31` stores `(2*v0, 2*v1+1)`, `(2*v0+1, 2*v1+1)`, `(2*v0+1, 2*v1)`.
//!    - Redirect the `(2*v0, 2*v1)` store coordinate to `(v0, v1)`.
//!    When `sr_width < full_width` (`gi = 0..2`), execution is 100% bit-for-bit unchanged.

//! 2. **Fix #2 (Root Cause B — `CS_TemporalResolve*` LDS 8×8 -> 12×12)**:
//!    All 5 `cmp64` SR TemporalResolve shaders (`2b53ca68`, `751492ca`, `cdbeec94`, `1b0e5892`,
//!    `ddbf5bcd`) hardcode an `8×8 = 64` sample LDS neighborhood cache (`pos` = 64 dwords,
//!    `ycocg` = 192 dwords at byte offset `256/260/264` or `260/264/268` with counter at `lds[0]`).
//!    At `gi = 3` (`s46 = 1`), an `8×8` tile plus 2-pixel 5×5 halo requires `(8 + 4) × (8 + 4) =
//!    12 × 12 = 144` samples (`x, y ∈ [0..11]`), causing `x >= 8` or `y >= 8` to overflow the 64-entry
//!    `8×8` table into `ycocg` / out-of-bounds LDS.
//!
//!    Offline rewrite expands the LDS cache to `12 × 12 = 144` entries (`@lds` widened to `577`
//!    dwords = 2,308 B before lowering):
//!    - Preload loop `i = tid; i < 64; i += 64` -> `i < 144` (`i >= 80` exit test after `+64`),
//!      `x = i % 12` (`urem`), `y = i / 12` (`udiv`).
//!    - All LDS 2D index strides `(x << 3) + y` -> `(x * 12) + y` (traced strictly from `@lds` GEPs).
//!    - All `ycocg` byte offsets `{256,260,264}` / `{260,264,268}` -> `+320` (`{576,580,584}` /
//!      `{580,584,588}`), matching `(144 - 64) * 4 = 320` bytes of extra `pos` storage.
//!    At `gi = 2` (`s46 = 2`), `[0..7] × [0..7]` is an exact subset of `[0..11] × [0..11]`, so
//!    `gi = 2` output is 100% bit-for-bit identical.

use std::cell::Cell;
use std::collections::{BTreeSet, HashSet};

use super::bitcode::{Attr, Bin, Cast, Module, Op, Term, V, pred};
use super::shader::Shader;
use crate::ShaderError;

/// Orthogonal offline full-res Specular Reflections (`gi = 3`) IR rewrite rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrFullResRule {
    #[default]
    None,
    /// `b5b78caf` (`CS_SpatialFilter_Std`) & `c2e2f346` (`CS_SpatialFilter`).
    SpatialFilterFullRes,
    /// `2b53ca68`, `751492ca`, `cdbeec94`, `1b0e5892`, `ddbf5bcd` (`CS_TemporalResolve*`).
    TemporalResolveLds12x12,
}

thread_local! {
    static ACTIVE_SR_RULE: Cell<SrFullResRule> = const { Cell::new(SrFullResRule::None) };
}

/// Runs `f` with `rule` active on the current thread (restores previous rule on return).
pub fn with_sr_fullres_rule<R>(rule: SrFullResRule, f: impl FnOnce() -> R) -> R {
    let prev = ACTIVE_SR_RULE.replace(rule);
    let out = f();
    ACTIVE_SR_RULE.set(prev);
    out
}

pub(crate) fn current_sr_fullres_rule() -> SrFullResRule {
    ACTIVE_SR_RULE.get()
}

/// Minimum `@lds` size in dwords required before lowering for the active `SrFullResRule`.
pub(crate) fn min_lds_dwords() -> u32 {
    match ACTIVE_SR_RULE.get() {
        SrFullResRule::TemporalResolveLds12x12 => 577,
        SrFullResRule::None | SrFullResRule::SpatialFilterFullRes => 0,
    }
}

/// Applies the active `SrFullResRule` after `lower_ir` / `lower_lane_pairs_ir` and `apply_ei_fold`.
pub(crate) fn apply_sr_fullres(
    s: &mut Shader,
    rule: SrFullResRule,
    lane_pair: bool,
) -> Result<(), ShaderError> {
    if rule == SrFullResRule::None {
        return Ok(());
    }
    let passes = super::shader_opt() & super::bitcode::opt::MODULE;
    if passes != 0 {
        s.m.optimise(passes);
    }
    let scale = if lane_pair { 2 } else { 1 };
    match rule {
        SrFullResRule::None => Ok(()),
        SrFullResRule::SpatialFilterFullRes => rewrite_spatial_filter_fullres(s, scale),
        SrFullResRule::TemporalResolveLds12x12 => rewrite_temporal_resolve_lds_12x12(s, scale),
    }
}

fn call_dxop(m: &Module, inst_id: u32) -> Option<(u32, &[V])> {
    let Op::Call(fn_id, ref args) = m.insts().get(inst_id as usize)?.op else {
        return None;
    };
    let name = &m.funcs().get(fn_id as usize)?.name;
    if !name.starts_with("dx.op.") {
        return None;
    }
    let code = m.int_value(*args.first()?)? as u32;
    Some((code, args.as_slice()))
}

fn find_inst_pos(m: &Module, inst_id: u32) -> Option<(usize, usize)> {
    for (b, blk) in m.blocks().iter().enumerate() {
        if let Some(pos) = blk.body.iter().position(|&id| id == inst_id) {
            return Some((b, pos));
        }
    }
    None
}

fn remap_phi_block(m: &mut Module, from_blk: usize, to_blk: usize) {
    let n_insts = m.insts().len();
    for id in 0..n_insts {
        if let Op::Phi(ref mut inc) = m.insts_mut()[id].op {
            for (_, blk) in inc.iter_mut() {
                if *blk == from_blk {
                    *blk = to_blk;
                }
            }
        }
    }
}

fn replace_all_uses(m: &mut Module, old: V, new: V) {
    let n_insts = m.insts().len();
    for id in 0..n_insts {
        m.remap_inst_operands(id as u32, |v| if v == old { new } else { v });
    }
    for blk in m.blocks_mut() {
        if let Some(Term::CondBr(ref mut c, _, _)) = blk.term {
            if *c == old {
                *c = new;
            }
        }
    }
}

/// Checks if `v` is `f32(0.5)` (`0x3f00_0000`).
fn is_f32_half(m: &Module, v: V) -> bool {
    m.float_bits(v) == Some(0x3f00_0000)
}

/// Peels guard `Select`, `Bitcast`, or single-non-const `Phi` wrappers to find `uitofp(px)`
/// inside a `textureGather` UV expression `fmul(inv_dim, fadd(0.5, uitofp(coord)))`.
fn find_uitofp_under_fadd_half(m: &Module, v: V, depth: u8) -> Option<V> {
    if depth == 0 {
        return None;
    }
    let V::Inst(id) = v else { return None };
    match m.insts().get(id as usize)?.op {
        Op::Cast(Cast::UiToFp | Cast::SiToFp, orig_i32) => Some(orig_i32),
        Op::Cast(Cast::Bitcast, inner) => find_uitofp_under_fadd_half(m, inner, depth - 1),
        Op::Select(_, t, f) => find_uitofp_under_fadd_half(m, t, depth - 1)
            .or_else(|| find_uitofp_under_fadd_half(m, f, depth - 1)),
        _ => None,
    }
}

fn find_fadd_half_coord(m: &Module, v: V, depth: u8) -> Option<V> {
    if depth == 0 {
        return None;
    }
    let V::Inst(id) = v else { return None };
    match m.insts().get(id as usize)?.op {
        Op::Bin(Bin::Add, x, y) | Op::BinStrict(Bin::Add, x, y) => {
            if is_f32_half(m, x) {
                find_uitofp_under_fadd_half(m, y, 6)
            } else if is_f32_half(m, y) {
                find_uitofp_under_fadd_half(m, x, 6)
            } else {
                None
            }
        }
        Op::Cast(Cast::Bitcast, inner) => find_fadd_half_coord(m, inner, depth - 1),
        Op::Select(_, t, f) => find_fadd_half_coord(m, t, depth - 1)
            .or_else(|| find_fadd_half_coord(m, f, depth - 1)),
        _ => None,
    }
}

/// Traces a `textureGather` UV coordinate `fmul(inv_dim, fadd(0.5, uitofp(coord)))` (possibly
/// wrapped by Wave32 `without_early_outs` `Select` guards / `Bitcast`s) back to the integer pixel
/// coordinate `coord` (`v0` or `v1`).
fn trace_gather_pixel_coord(m: &Module, uv: V) -> Option<V> {
    fn rec(m: &Module, v: V, depth: u8) -> Option<V> {
        if depth == 0 {
            return None;
        }
        let V::Inst(id) = v else { return None };
        match m.insts().get(id as usize)?.op {
            Op::Bin(Bin::Mul, a, b) | Op::BinStrict(Bin::Mul, a, b) => {
                find_fadd_half_coord(m, a, 6).or_else(|| find_fadd_half_coord(m, b, 6))
            }
            Op::Cast(Cast::Bitcast, inner) => rec(m, inner, depth - 1),
            Op::Select(_, t, f) => rec(m, t, depth - 1).or_else(|| rec(m, f, depth - 1)),
            _ => None,
        }
    }
    rec(m, uv, 8)
}

/// Decodes a half-res doubled store coordinate into `(base_coord, has_plus_one)`:
/// - `shl %c, 1` -> `Some((%c, false))`
/// - `or (shl %c, 1), 1` or `add (shl %c, 1), 1` -> `Some((%c, true))`
/// Peels Wave32 guard `Select` / `Bitcast` wrappers if present.
fn decode_2x_coord(m: &Module, v: V) -> Option<(V, bool)> {
    fn decode_shl1(m: &Module, v: V, depth: u8) -> Option<V> {
        if depth == 0 {
            return None;
        }
        let V::Inst(id) = v else { return None };
        match m.insts().get(id as usize)?.op {
            Op::Bin(Bin::Shl, base, k) if m.int_value(k) == Some(1) => Some(base),
            Op::Cast(Cast::Bitcast, inner) => decode_shl1(m, inner, depth - 1),
            Op::Select(_, t, f) => decode_shl1(m, t, depth - 1)
                .or_else(|| decode_shl1(m, f, depth - 1)),
            _ => None,
        }
    }
    fn rec(m: &Module, v: V, depth: u8) -> Option<(V, bool)> {
        if depth == 0 {
            return None;
        }
        let V::Inst(id) = v else { return None };
        match m.insts().get(id as usize)?.op {
            Op::Bin(Bin::Shl, base, k) if m.int_value(k) == Some(1) => Some((base, false)),
            Op::Bin(Bin::Or | Bin::Add, a, b) => {
                let other = if m.int_value(b) == Some(1) {
                    Some(a)
                } else if m.int_value(a) == Some(1) {
                    Some(b)
                } else {
                    None
                }?;
                decode_shl1(m, other, 6).map(|base| (base, true))
            }
            Op::Cast(Cast::Bitcast, inner) => rec(m, inner, depth - 1),
            Op::Select(_, t, f) => rec(m, t, depth - 1).or_else(|| rec(m, f, depth - 1)),
            _ => None,
        }
    }
    rec(m, v, 8)
}

/// Locates `(sr_width, full_width)` in entry block `0` by finding the shader's existing
/// `fcmp oeq %sr_w, %full_w` (where `sr_w = extract(rawBufferLoad(cb, 0), 0)` and
/// `full_w = extract(rawBufferLoad(cb, 48), 0)`), and materializes `is_full_res` in block `0`
/// right after the later of the two extracts so it dominates every block in the shader.
fn materialize_is_full_res_in_entry(s: &mut Shader) -> Result<V, ShaderError> {
    let is_cb_load_off = |m: &Module, mut v: V, expected_off: i64| -> bool {
        if let V::Inst(cid) = v
            && let Op::Cast(Cast::Bitcast, inner) = m.insts()[cid as usize].op
        {
            v = inner;
        }
        let V::Inst(ext_id) = v else { return false };
        let Op::Extract(V::Inst(ld_id), col) = m.insts()[ext_id as usize].op else {
            return false;
        };
        match call_dxop(m, ld_id) {
            Some((139, args)) if col == 0 && args.len() >= 3 => {
                m.int_value(args[2]) == Some(expected_off)
            }
            Some((59, args))
                if col == (((expected_off >> 2) & 3) as u32) && args.len() >= 3 =>
            {
                m.int_value(args[2]) == Some(expected_off >> 4)
            }
            _ => false,
        }
    };

    let mut pair: Option<(u32, u32)> = None;
    for blk in s.m.blocks() {
        for &inst_id in &blk.body {
            if let Op::Cmp(pred::OEQ, a, b) = s.m.insts()[inst_id as usize].op {
                if is_cb_load_off(&s.m, a, 0) && is_cb_load_off(&s.m, b, 48) {
                    if let (V::Inst(ai), V::Inst(bi)) = (a, b) {
                        pair = Some((ai, bi));
                        break;
                    }
                } else if is_cb_load_off(&s.m, b, 0) && is_cb_load_off(&s.m, a, 48) {
                    if let (V::Inst(bi), V::Inst(ai)) = (b, a) {
                        pair = Some((bi, ai));
                        break;
                    }
                }
            }
        }
        if pair.is_some() {
            break;
        }
    }

    let Some((sr_w_id, full_w_id)) = pair else {
        return Err(ShaderError::Unsupported {
            offset: 0,
            what: "SrSpatialFilterFullRes: missing fcmp oeq(sr_width[0], full_width[48])",
        });
    };

    let (b_sr, p_sr) = find_inst_pos(&s.m, sr_w_id).ok_or(ShaderError::Unsupported {
        offset: 0,
        what: "SrSpatialFilterFullRes: sr_width extract not in any block",
    })?;
    let (b_full, p_full) = find_inst_pos(&s.m, full_w_id).ok_or(ShaderError::Unsupported {
        offset: 0,
        what: "SrSpatialFilterFullRes: full_width extract not in any block",
    })?;
    if b_sr != b_full {
        return Err(ShaderError::Unsupported {
            offset: 0,
            what: "SrSpatialFilterFullRes: expected sr_width & full_width in the same entry block",
        });
    }
    let insert_after = p_sr.max(p_full) + 1;
    let rest = s.m.blocks_mut()[b_sr].body.split_off(insert_after);
    let is_full_res = s.m.cmp(b_sr, pred::OEQ, V::Inst(sr_w_id), V::Inst(full_w_id));
    s.m.blocks_mut()[b_sr].body.extend(rest);
    Ok(is_full_res)
}

/// Rewrites `CS_SpatialFilter_Std` (`b5b78caf`) and `CS_SpatialFilter` (`c2e2f346`) so full-res
/// (`sr_width == full_width`) fetches single-pixel `SR_Mask` via `textureLoad` and writes a single
/// pixel `(v0, v1)` to `u31`, while half-res (`sr_width < full_width`) remains bit-for-bit identical.
pub(crate) fn rewrite_spatial_filter_fullres(
    s: &mut Shader,
    scale: usize,
) -> Result<(), ShaderError> {
    let is_full_res = materialize_is_full_res_in_entry(s)?;

    // -------------------------------------------------------------------------
    // Part 1: Rewrite SR_Mask `textureGather.f32(..., channel=1)` -> branch to
    //         single-pixel `textureLoad.f32(srv, 0, px, py).g` when `is_full_res`.
    // -------------------------------------------------------------------------
    let mut gathers: Vec<(u32, V, V, V)> = Vec::new(); // (gather_id, srv_h, px, py)
    for blk in s.m.blocks() {
        for &inst_id in &blk.body {
            if let Some((73, args)) = call_dxop(&s.m, inst_id)
                && args.len() == 10
                && s.m.int_value(args[9]) == Some(1)
            {
                let Some(px) = trace_gather_pixel_coord(&s.m, args[3]) else {
                    return Err(ShaderError::Unsupported {
                        offset: 0,
                        what: "SrSpatialFilterFullRes: could not trace gather U to px",
                    });
                };
                let Some(py) = trace_gather_pixel_coord(&s.m, args[4]) else {
                    return Err(ShaderError::Unsupported {
                        offset: 0,
                        what: "SrSpatialFilterFullRes: could not trace gather V to py",
                    });
                };
                gathers.push((inst_id, args[1], px, py));
            }
        }
    }
    if gathers.len() != scale {
        return Err(ShaderError::Unsupported {
            offset: 0,
            what: "SrSpatialFilterFullRes: unexpected SR_Mask textureGather(ch=1) count",
        });
    }

    let c0 = s.m.i32(0);
    let iu = s.m.undef(s.t.i32);
    let res_ret = s.t.res_ret;
    let f32t = s.t.f32;

    for (gather_id, srv_h, px, py) in gathers {
        let (pre_blk, pos) = find_inst_pos(&s.m, gather_id).ok_or(ShaderError::Unsupported {
            offset: 0,
            what: "SrSpatialFilterFullRes: gather_id missing from blocks",
        })?;

        // Collect all existing `extractvalue(gather_id, lane)` before rewriting.
        let mut old_extracts: [Vec<u32>; 4] = Default::default();
        for blk in s.m.blocks() {
            for &id in &blk.body {
                if let Op::Extract(V::Inst(src), lane) = s.m.insts()[id as usize].op
                    && src == gather_id
                    && (lane as usize) < 4
                {
                    old_extracts[lane as usize].push(id);
                }
            }
        }

        let full_blk = s.m.new_block();
        let half_blk = s.m.new_block();
        let merge_blk = s.m.new_block();

        // Split `pre_blk` right before `gather_id`; keep `gather_id` inside `half_blk`, and move
        // everything after `gather_id` into `merge_blk`.
        let mut after_gather = s.m.blocks_mut()[pre_blk].body.split_off(pos);
        let popped = after_gather.remove(0);
        debug_assert_eq!(popped, gather_id);
        let orig_term = s.m.blocks_mut()[pre_blk].term.take();
        s.m.blocks_mut()[merge_blk].body = after_gather;
        s.m.blocks_mut()[merge_blk].term = orig_term;
        remap_phi_block(&mut s.m, pre_blk, merge_blk);

        // `pre_blk`: branch on threadgroup-uniform `is_full_res`.
        s.m.terminate(pre_blk, Term::CondBr(is_full_res, full_blk, half_blk));

        // `full_blk`: single-pixel `textureLoad(SR_Mask, mip=0, px, py).g`.
        let ld = s.op(
            full_blk,
            "textureLoad.f32",
            Attr::ReadOnly,
            res_ret,
            66,
            &[srv_h, c0, px, py, iu, iu, iu, iu],
        );
        let m_full = s.m.extract(full_blk, ld, 1);
        s.m.terminate(full_blk, Term::Br(merge_blk));

        // `half_blk`: original `textureGather` + extract 4 lanes.
        s.m.blocks_mut()[half_blk].body.push(gather_id);
        let g0 = s.m.extract(half_blk, V::Inst(gather_id), 0);
        let g1 = s.m.extract(half_blk, V::Inst(gather_id), 1);
        let g2 = s.m.extract(half_blk, V::Inst(gather_id), 2);
        let g3 = s.m.extract(half_blk, V::Inst(gather_id), 3);
        s.m.terminate(half_blk, Term::Br(merge_blk));

        // `merge_blk`: 4 phis merging `(m_full, g_k)` and replacing every old extract use.
        let half_lanes = [g0, g1, g2, g3];
        for lane in 0..4usize {
            let p = s.m.phi(merge_blk, f32t);
            s.m.set_phi(p, vec![(m_full, full_blk), (half_lanes[lane], half_blk)]);
            for &old_id in &old_extracts[lane] {
                replace_all_uses(&mut s.m, V::Inst(old_id), p);
            }
        }
    }

    // -------------------------------------------------------------------------
    // Part 2: Rewrite the 4 `u31` `textureStore.f32` calls per half:
    //   - 3 offset stores `(2x, 2y+1)`, `(2x+1, 2y+1)`, `(2x+1, 2y)`: skip when `is_full_res`.
    //   - 1 base store `(2x, 2y)`: select `(px, py)` when `is_full_res`.
    // -------------------------------------------------------------------------
    let mut offset_stores: Vec<(u32, usize)> = Vec::new(); // (store_id, blk_idx)
    let mut base_stores: Vec<(u32, usize, V, V, V, V)> = Vec::new(); // (store_id, blk, px, py, orig_x, orig_y)

    for (blk_idx, blk) in s.m.blocks().iter().enumerate() {
        for &inst_id in &blk.body {
            if let Some((67, args)) = call_dxop(&s.m, inst_id)
                && args.len() == 10
            {
                let orig_x = args[2];
                let orig_y = args[3];
                if let (Some((px, ox)), Some((py, oy))) =
                    (decode_2x_coord(&s.m, orig_x), decode_2x_coord(&s.m, orig_y))
                {
                    if ox || oy {
                        offset_stores.push((inst_id, blk_idx));
                    } else {
                        base_stores.push((inst_id, blk_idx, px, py, orig_x, orig_y));
                    }
                }
            }
        }
    }

    if offset_stores.len() != 3 * scale || base_stores.len() != scale {
        return Err(ShaderError::Unsupported {
            offset: 0,
            what: "SrSpatialFilterFullRes: expected 3 offset + 1 base 2x textureStore per half",
        });
    }

    // Redirect base store `(2x, 2y)` -> `select(is_full_res, (px, py), (2x, 2y))`.
    for (store_id, _blk_hint, px, py, orig_x, orig_y) in base_stores {
        let (blk_idx, pos) = find_inst_pos(&s.m, store_id).ok_or(ShaderError::Unsupported {
            offset: 0,
            what: "SrSpatialFilterFullRes: base store missing from blocks",
        })?;
        let rest = s.m.blocks_mut()[blk_idx].body.split_off(pos);
        let new_x = s.m.select(blk_idx, is_full_res, px, orig_x);
        let new_y = s.m.select(blk_idx, is_full_res, py, orig_y);
        s.m.blocks_mut()[blk_idx].body.extend(rest);
        if let Op::Call(_, ref mut args) = s.m.insts_mut()[store_id as usize].op {
            args[2] = new_x;
            args[3] = new_y;
        }
    }

    // Guard the 3 offset stores so they never execute when `is_full_res` is true.
    let c_true = s.m.bool(true);
    let mut guarded_blks: BTreeSet<usize> = BTreeSet::new();
    for (store_id, _) in offset_stores {
        let (store_blk, pos) = find_inst_pos(&s.m, store_id).ok_or(ShaderError::Unsupported {
            offset: 0,
            what: "SrSpatialFilterFullRes: offset store missing from blocks",
        })?;
        if guarded_blks.contains(&store_blk) {
            continue;
        }
        // Check if `store_blk` has a unique conditional predecessor jumping into it.
        let mut preds: Vec<usize> = Vec::new();
        for (pb, blk) in s.m.blocks().iter().enumerate() {
            match blk.term {
                Some(Term::Br(t)) if t == store_blk => preds.push(pb),
                Some(Term::CondBr(_, t, f)) if t == store_blk || f == store_blk => preds.push(pb),
                _ => {}
            }
        }
        let fast_guarded = if preds.len() == 1 {
            let pb = preds[0];
            match s.m.blocks()[pb].term {
                Some(Term::CondBr(cond, t, f)) if f == store_blk && t != store_blk => {
                    // Enters `store_blk` when `cond == false` -> skip when `cond || is_full_res`.
                    let new_cond = s.m.bin(pb, Bin::Or, cond, is_full_res);
                    s.m.terminate(pb, Term::CondBr(new_cond, t, f));
                    guarded_blks.insert(store_blk);
                    true
                }
                Some(Term::CondBr(cond, t, f)) if t == store_blk && f != store_blk => {
                    // Enters `store_blk` when `cond == true` -> enter when `cond && !is_full_res`.
                    let not_full = s.m.bin(pb, Bin::Xor, is_full_res, c_true);
                    let new_cond = s.m.bin(pb, Bin::And, cond, not_full);
                    s.m.terminate(pb, Term::CondBr(new_cond, t, f));
                    guarded_blks.insert(store_blk);
                    true
                }
                _ => false,
            }
        } else {
            false
        };

        if !fast_guarded {
            // Fallback for merged blocks (e.g. `without_early_outs`): split around `store_id`.
            let do_blk = s.m.new_block();
            let after_blk = s.m.new_block();
            let mut tail = s.m.blocks_mut()[store_blk].body.split_off(pos);
            let popped = tail.remove(0);
            debug_assert_eq!(popped, store_id);
            let orig_term = s.m.blocks_mut()[store_blk].term.take();
            s.m.blocks_mut()[do_blk].body.push(store_id);
            s.m.terminate(do_blk, Term::Br(after_blk));
            s.m.blocks_mut()[after_blk].body = tail;
            s.m.blocks_mut()[after_blk].term = orig_term;
            remap_phi_block(&mut s.m, store_blk, after_blk);
            s.m.terminate(store_blk, Term::CondBr(is_full_res, after_blk, do_blk));
        }
    }

    Ok(())
}

/// Decodes a `pos` byte offset `shl %idx, 2` (optionally wrapped in `Select` / `Bitcast`).
fn decode_shl2_idx(m: &Module, v: V, depth: u8) -> Option<V> {
    if depth == 0 {
        return None;
    }
    let V::Inst(id) = v else { return None };
    match m.insts().get(id as usize)?.op {
        Op::Bin(Bin::Shl, idx, k) if m.int_value(k) == Some(2) => Some(idx),
        Op::Cast(Cast::Bitcast, inner) => decode_shl2_idx(m, inner, depth - 1),
        Op::Select(_, t, f) => decode_shl2_idx(m, t, depth - 1)
            .or_else(|| decode_shl2_idx(m, f, depth - 1)),
        _ => None,
    }
}

/// Decodes a `ycocg` byte offset `idx * 12 = add(shl %idx, 3, shl %idx, 2)` (or `mul %idx, 12`,
/// optionally wrapped in `Select` / `Bitcast`).
fn decode_mul12_idx(m: &Module, v: V, depth: u8) -> Option<V> {
    if depth == 0 {
        return None;
    }
    let V::Inst(id) = v else { return None };
    match m.insts().get(id as usize)?.op {
        Op::Bin(Bin::Add, a, b) => {
            let check = |x: V, y: V| -> Option<V> {
                let (V::Inst(xi), V::Inst(yi)) = (x, y) else {
                    return None;
                };
                if let (
                    Op::Bin(Bin::Shl, ix1, k3),
                    Op::Bin(Bin::Shl, ix2, k2),
                ) = (&m.insts()[xi as usize].op, &m.insts()[yi as usize].op)
                    && m.int_value(*k3) == Some(3)
                    && m.int_value(*k2) == Some(2)
                    && ix1 == ix2
                {
                    return Some(*ix1);
                }
                None
            };
            check(a, b).or_else(|| check(b, a))
        }
        Op::Bin(Bin::Mul, a, b) => {
            if m.int_value(b) == Some(12) {
                Some(a)
            } else if m.int_value(a) == Some(12) {
                Some(b)
            } else {
                None
            }
        }
        Op::Cast(Cast::Bitcast, inner) => decode_mul12_idx(m, inner, depth - 1),
        Op::Select(_, t, f) => decode_mul12_idx(m, t, depth - 1)
            .or_else(|| decode_mul12_idx(m, f, depth - 1)),
        _ => None,
    }
}

/// Recursively collects all `shl %x, 3` (`x * 8` row-stride) instruction IDs feeding a 2D LDS index
/// expression `(x << 3) + y` (possibly offset by `+1`/`+2` or routed through `Select`/`Phi`).
fn collect_lds_shl3_strides(
    m: &Module,
    v: V,
    visited: &mut BTreeSet<u32>,
    out_shl3: &mut BTreeSet<u32>,
) {
    let V::Inst(id) = v else { return };
    if !visited.insert(id) {
        return;
    }
    match &m.insts()[id as usize].op {
        Op::Bin(Bin::Shl, _, k) if m.int_value(*k) == Some(3) => {
            out_shl3.insert(id);
        }
        Op::Bin(Bin::Add, a, b) => {
            // Check direct `shl _, 3` operands first; also recurse into `add(const, other_idx)`
            // or `add(shl3, y)` so every row-stride `shl3` is captured without wandering into `y`.
            let (a, b) = (*a, *b);
            let is_shl3 = |op_v: V| -> Option<u32> {
                let V::Inst(oid) = op_v else { return None };
                matches!(m.insts()[oid as usize].op, Op::Bin(Bin::Shl, _, k) if m.int_value(k) == Some(3))
                    .then_some(oid)
            };
            if let Some(sid) = is_shl3(a) {
                out_shl3.insert(sid);
            } else if let Some(sid) = is_shl3(b) {
                out_shl3.insert(sid);
            } else if m.int_value(a).is_some() {
                collect_lds_shl3_strides(m, b, visited, out_shl3);
            } else if m.int_value(b).is_some() {
                collect_lds_shl3_strides(m, a, visited, out_shl3);
            } else {
                // e.g. `add(select/phi, shl3)` or nested `add`
                collect_lds_shl3_strides(m, a, visited, out_shl3);
                collect_lds_shl3_strides(m, b, visited, out_shl3);
            }
        }
        Op::Select(_, t, f) => {
            let (t, f) = (*t, *f);
            collect_lds_shl3_strides(m, t, visited, out_shl3);
            collect_lds_shl3_strides(m, f, visited, out_shl3);
        }
        Op::Phi(inc) => {
            let vals: Vec<V> = inc.iter().map(|&(iv, _)| iv).collect();
            for iv in vals {
                collect_lds_shl3_strides(m, iv, visited, out_shl3);
            }
        }
        _ => {}
    }
}

/// Rewrites `CS_TemporalResolve*` (`2b53ca68`, `751492ca`, `cdbeec94`, `1b0e5892`, `ddbf5bcd`)
/// to widen the hardcoded `8×8 = 64` sample LDS cache to `12×12 = 144` samples (`@lds` `[577 x i32]`),
/// eliminating `gi = 3` (`s46 = 1`) 5×5 neighborhood LDS overflow while keeping `gi = 2` bit-exact.
pub(crate) fn rewrite_temporal_resolve_lds_12x12(
    s: &mut Shader,
    scale: usize,
) -> Result<(), ShaderError> {
    // 1. Verify `@lds` global is present and widened to >= 576 dwords.
    let lds_global = s
        .m
        .globals()
        .iter()
        .enumerate()
        .find(|(_, g)| g.space == 3)
        .map(|(i, _)| i as u32)
        .ok_or(ShaderError::Unsupported {
            offset: 0,
            what: "SrTemporalResolveLds12x12: missing addrspace(3) @lds global",
        })?;
    if s.lds_dwords < 576 {
        return Err(ShaderError::Unsupported {
            offset: 0,
            what: "SrTemporalResolveLds12x12: @lds must be pre-sized to >= 576 dwords",
        });
    }

    // 2. Scan all `@lds` GEPs to classify counter vs `pos` vs `ycocg` accesses.
    let mut has_counter = false;
    let mut non_const_gep_indices: Vec<u32> = Vec::new();
    for blk in s.m.blocks() {
        for &inst_id in &blk.body {
            if let Op::Gep(_, V::Global(g), ref idxs) = s.m.insts()[inst_id as usize].op
                && g == lds_global
                && idxs.len() == 2
            {
                let elem_idx = idxs[1];
                if s.m.int_value(elem_idx) == Some(0) {
                    has_counter = true;
                } else if let V::Inst(idx_id) = elem_idx {
                    non_const_gep_indices.push(idx_id);
                } else {
                    return Err(ShaderError::Unsupported {
                        offset: 0,
                        what: "SrTemporalResolveLds12x12: unexpected constant @lds GEP index != 0",
                    });
                }
            }
        }
    }
    if non_const_gep_indices.is_empty() {
        return Err(ShaderError::Unsupported {
            offset: 0,
            what: "SrTemporalResolveLds12x12: no dynamic @lds GEPs found",
        });
    }

    // Expected `ycocg` byte offsets: `{260, 264, 268}` when `lds[0]` counter exists, else `{256, 260, 264}`.
    let ycocg_offs: [i64; 3] = if has_counter {
        [260, 264, 268]
    } else {
        [256, 260, 264]
    };

    let mut ycocg_add_ids: BTreeSet<(u32, i64, bool)> = BTreeSet::new(); // (add_id, old_off, const_is_rhs)
    let mut idx_roots: Vec<V> = Vec::new();

    for idx_id in non_const_gep_indices {
        let Op::Bin(Bin::LShr, byte_addr, k2) = s.m.insts()[idx_id as usize].op else {
            return Err(ShaderError::Unsupported {
                offset: 0,
                what: "SrTemporalResolveLds12x12: @lds GEP index is not lshr _, 2",
            });
        };
        if s.m.int_value(k2) != Some(2) {
            return Err(ShaderError::Unsupported {
                offset: 0,
                what: "SrTemporalResolveLds12x12: @lds GEP shift is not 2",
            });
        }

        let V::Inst(ba_id) = byte_addr else {
            return Err(ShaderError::Unsupported {
                offset: 0,
                what: "SrTemporalResolveLds12x12: non-instruction @lds byte_addr",
            });
        };

        let mut matched = false;
        if let Op::Bin(Bin::Add, a, b) = s.m.insts()[ba_id as usize].op {
            let (base, off, const_is_rhs) = if let Some(k) = s.m.int_value(b) {
                (Some(a), Some(k), true)
            } else if let Some(k) = s.m.int_value(a) {
                (Some(b), Some(k), false)
            } else {
                (None, None, false)
            };
            if let (Some(base_v), Some(k)) = (base, off) {
                if ycocg_offs.contains(&k) {
                    let Some(idx_v) = decode_mul12_idx(&s.m, base_v, 6) else {
                        return Err(ShaderError::Unsupported {
                            offset: 0,
                            what: "SrTemporalResolveLds12x12: ycocg @lds base is not idx*12",
                        });
                    };
                    ycocg_add_ids.insert((ba_id, k, const_is_rhs));
                    idx_roots.push(idx_v);
                    matched = true;
                } else if has_counter && k == 4 {
                    let Some(idx_v) = decode_shl2_idx(&s.m, base_v, 6) else {
                        return Err(ShaderError::Unsupported {
                            offset: 0,
                            what: "SrTemporalResolveLds12x12: pos @lds(+4) base is not idx*4",
                        });
                    };
                    idx_roots.push(idx_v);
                    matched = true;
                }
            }
        }

        if !matched && !has_counter {
            if let Some(idx_v) = decode_shl2_idx(&s.m, byte_addr, 6) {
                idx_roots.push(idx_v);
                matched = true;
            }
        }

        if !matched {
            return Err(ShaderError::Unsupported {
                offset: 0,
                what: "SrTemporalResolveLds12x12: unrecognized @lds byte address form",
            });
        }
    }

    if ycocg_add_ids.len() < 3 * scale {
        return Err(ShaderError::Unsupported {
            offset: 0,
            what: "SrTemporalResolveLds12x12: too few ycocg @lds byte-offset adds",
        });
    }

    // 3. Collect EVERY `shl %x, 3` (`x * 8` row stride) feeding any `@lds` index.
    let mut visited: BTreeSet<u32> = BTreeSet::new();
    let mut shl3_ids: BTreeSet<u32> = BTreeSet::new();
    for root in idx_roots {
        collect_lds_shl3_strides(&s.m, root, &mut visited, &mut shl3_ids);
    }
    if shl3_ids.len() < 2 * scale {
        return Err(ShaderError::Unsupported {
            offset: 0,
            what: "SrTemporalResolveLds12x12: expected at least preload + consumer shl3 strides",
        });
    }

    // 4. Identify the `scale` preload loop induction phis `%i` from `shl(and(7, %i), 3)`.
    let mut preload_and7_ids: Vec<(u32, u32)> = Vec::new(); // (and7_id, phi_i_id)
    for &sid in &shl3_ids {
        if let Op::Bin(Bin::Shl, V::Inst(x_id), _) = s.m.insts()[sid as usize].op
            && let Op::Bin(Bin::And, a, b) = s.m.insts()[x_id as usize].op
        {
            let cand = if s.m.int_value(a) == Some(7) {
                Some(b)
            } else if s.m.int_value(b) == Some(7) {
                Some(a)
            } else {
                None
            };
            if let Some(V::Inst(phi_id)) = cand
                && matches!(s.m.insts()[phi_id as usize].op, Op::Phi(_))
                && !preload_and7_ids.iter().any(|&(_, pid)| pid == phi_id)
            {
                preload_and7_ids.push((x_id, phi_id));
            }
        }
    }
    if preload_and7_ids.len() != scale {
        return Err(ShaderError::Unsupported {
            offset: 0,
            what: "SrTemporalResolveLds12x12: expected exactly 1 preload loop phi per half",
        });
    }

    // Locate each preload phi's `lshr(%i, 3)`, exit `icmp ugt -64, %i` (or `ult %i, -64`),
    // and optional entry guard `icmp ugt 64, %init_i`.
    let mut preload_lshr3_ids: Vec<(u32, u32)> = Vec::new(); // (lshr_id, phi_i_id)
    let mut exit_cmp_ids: Vec<(u32, u32)> = Vec::new(); // (cmp_id, phi_i_id)
    let mut entry_cmp_ids: Vec<(u32, bool)> = Vec::new(); // (cmp_id, const64_is_lhs)

    let phi_set: BTreeSet<u32> = preload_and7_ids.iter().map(|&(_, p)| p).collect();
    let mut init_vals: HashSet<V> = HashSet::new();
    for &(_, phi_id) in &preload_and7_ids {
        if let Op::Phi(ref inc) = s.m.insts()[phi_id as usize].op {
            for &(v, _) in inc {
                init_vals.insert(v);
            }
        }
    }

    let is_neg64 = |m: &Module, v: V| -> bool {
        matches!(m.int_value(v), Some(-64) | Some(0xffff_ffc0))
    };

    for blk in s.m.blocks() {
        for &inst_id in &blk.body {
            match s.m.insts()[inst_id as usize].op {
                Op::Bin(Bin::LShr, V::Inst(phi_id), k3)
                    if phi_set.contains(&phi_id) && s.m.int_value(k3) == Some(3) =>
                {
                    preload_lshr3_ids.push((inst_id, phi_id));
                }
                Op::Cmp(pred::IUGT, a, V::Inst(phi_id))
                    if phi_set.contains(&phi_id) && is_neg64(&s.m, a) =>
                {
                    exit_cmp_ids.push((inst_id, phi_id));
                }
                Op::Cmp(pred::IULT, V::Inst(phi_id), b)
                    if phi_set.contains(&phi_id) && is_neg64(&s.m, b) =>
                {
                    exit_cmp_ids.push((inst_id, phi_id));
                }
                Op::Cmp(pred::IUGT, a, b)
                    if s.m.int_value(a) == Some(64) && init_vals.contains(&b) =>
                {
                    entry_cmp_ids.push((inst_id, true));
                }
                Op::Cmp(pred::IULT, a, b)
                    if s.m.int_value(b) == Some(64) && init_vals.contains(&a) =>
                {
                    entry_cmp_ids.push((inst_id, false));
                }
                _ => {}
            }
        }
    }

    if preload_lshr3_ids.len() != scale || exit_cmp_ids.len() != scale {
        return Err(ShaderError::Unsupported {
            offset: 0,
            what: "SrTemporalResolveLds12x12: expected 1 lshr(%i,3) and 1 exit icmp(-64,%i) per half",
        });
    }

    // 5. Apply all verified rewrites in-place!
    let c12 = s.m.i32(12);
    let c80 = s.m.i32(80);
    let c144 = s.m.i32(144);

    // 5a. Preload coordinates: `x = i % 12` (URem), `y = i / 12` (UDiv).
    for (and7_id, phi_id) in preload_and7_ids {
        s.m.insts_mut()[and7_id as usize].op = Op::Bin(Bin::URem, V::Inst(phi_id), c12);
    }
    for (lshr3_id, phi_id) in preload_lshr3_ids {
        s.m.insts_mut()[lshr3_id as usize].op = Op::Bin(Bin::UDiv, V::Inst(phi_id), c12);
    }

    // 5b. Preload loop exit test: `(i + 64) >= 144  <=>  i >= 80` (for i in 0..191).
    for (cmp_id, phi_id) in exit_cmp_ids {
        s.m.insts_mut()[cmp_id as usize].op = Op::Cmp(pred::IUGE, V::Inst(phi_id), c80);
    }

    // 5c. Optional preload entry guard `64 > tid` -> `144 > tid`.
    for (cmp_id, const64_is_lhs) in entry_cmp_ids {
        if let Op::Cmp(_, ref mut a, ref mut b) = s.m.insts_mut()[cmp_id as usize].op {
            if const64_is_lhs {
                *a = c144;
            } else {
                *b = c144;
            }
        }
    }

    // 5d. All LDS 2D row strides: `x << 3` -> `x * 12`.
    for sid in shl3_ids {
        if let Op::Bin(Bin::Shl, x, _) = s.m.insts()[sid as usize].op {
            s.m.insts_mut()[sid as usize].op = Op::Bin(Bin::Mul, x, c12);
        }
    }

    // 5e. All `ycocg` byte offsets: `+320` bytes (`(144 - 64) * 4`).
    for (add_id, old_off, const_is_rhs) in ycocg_add_ids {
        let new_c = s.m.i32((old_off + 320) as u32);
        if let Op::Bin(Bin::Add, ref mut a, ref mut b) = s.m.insts_mut()[add_id as usize].op {
            if const_is_rhs {
                *b = new_c;
            } else {
                *a = new_c;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emit::bitcode::opt::ALL;
    use crate::emit::shader::Shader;

    /// Builds a minimal synthetic `CS_SpatialFilter`-like DXIL module matching `b5b78caf`/`c2e2f346`
    /// with `scale` lane-pair halves (1 for Wave64, 2 for Wave32 lane-pair).
    fn build_synthetic_spatial_filter(scale: usize) -> Shader {
        let mut s = Shader::new(false);
        let void = s.t.void;
        let i32t = s.t.i32;
        let f32t = s.t.f32;
        let res_ret = s.t.res_ret;
        let iu = s.m.undef(i32t);
        let fu = s.m.undef(f32t);
        let c0 = s.m.i32(0);
        let c1 = s.m.i32(1);
        let c4 = s.m.i32(4);
        let c48 = s.m.i32(48);
        let mask15 = s.m.i8(15);
        let mask3 = s.m.i8(3);
        let fhalf = s.m.f32(0x3f00_0000); // 0.5f
        let fzero = s.m.f32(0);

        // Bind a synthetic raw CBuf, SR_Mask Texture2D, sampler, and u31 RWTexture2D.
        let cb_h = s.root_srv_handle(0);
        let srv_h = s.root_srv_handle(1);
        let samp_h = s.root_srv_handle(2);
        let u31_h = s.root_srv_handle(3);

        let ld0 = s.op(0, "rawBufferLoad.f32", Attr::ReadOnly, res_ret, 139, &[cb_h, c0, iu, mask15, c4]);
        let sr_w = s.m.extract(0, ld0, 0);
        let inv_sr_w = s.m.extract(0, ld0, 2);
        let inv_sr_h = s.m.extract(0, ld0, 3);
        let ld48 = s.op(0, "rawBufferLoad.f32", Attr::ReadOnly, res_ret, 139, &[cb_h, c48, iu, mask3, c4]);
        let full_w = s.m.extract(0, ld48, 0);

        // Existing shader comparison `sr_w == full_w`.
        let cmp_eq = s.m.cmp(0, pred::OEQ, sr_w, full_w);

        let mut cur_blk = 0usize;
        for half in 0..scale {
            let tid_x = s.op(cur_blk, "threadIdInGroup.i32", Attr::ReadNone, i32t, 95, &[c0]);
            let tid_y = s.op(cur_blk, "threadIdInGroup.i32", Attr::ReadNone, i32t, 95, &[c1]);
            let px = if half == 0 {
                tid_x
            } else {
                let c8 = s.m.i32(8);
                s.m.bin(cur_blk, Bin::Add, tid_x, c8)
            };
            let py = tid_y;
            let px_f = s.m.cast(cur_blk, Cast::UiToFp, px, f32t);
            let py_f = s.m.cast(cur_blk, Cast::UiToFp, py, f32t);
            let u_p = s.m.bin(cur_blk, Bin::Add, fhalf, px_f);
            let v_p = s.m.bin(cur_blk, Bin::Add, fhalf, py_f);
            let u = s.m.bin(cur_blk, Bin::Mul, inv_sr_w, u_p);
            let v = s.m.bin(cur_blk, Bin::Mul, inv_sr_h, v_p);

            let gather = s.op(
                cur_blk,
                "textureGather.f32",
                Attr::ReadOnly,
                res_ret,
                73,
                &[srv_h, samp_h, u, v, fu, fu, c0, c0, c1],
            );
            let g0 = s.m.extract(cur_blk, gather, 0);
            let g1 = s.m.extract(cur_blk, gather, 1);
            let g2 = s.m.extract(cur_blk, gather, 2);
            let g3 = s.m.extract(cur_blk, gather, 3);
            let m0 = s.m.cast(cur_blk, Cast::Bitcast, g0, i32t);
            let m1 = s.m.cast(cur_blk, Cast::Bitcast, g1, i32t);
            let m2 = s.m.cast(cur_blk, Cast::Bitcast, g2, i32t);
            let m3 = s.m.cast(cur_blk, Cast::Bitcast, g3, i32t);

            // Emit 4 guarded 2x stores: (2x,2y+1), (2x+1,2y+1), (2x+1,2y), (2x,2y).
            let masks = [(m0, false, true), (m1, true, true), (m2, true, false), (m3, false, false)];
            for (m_val, ox, oy) in masks {
                let skip = s.m.cmp(cur_blk, pred::EQ, m_val, c0);
                let do_blk = s.m.new_block();
                let next_blk = s.m.new_block();
                s.m.terminate(cur_blk, Term::CondBr(skip, next_blk, do_blk));

                let mut sx = s.m.bin(do_blk, Bin::Shl, px, c1);
                if ox {
                    sx = s.m.bin(do_blk, Bin::Or, sx, c1);
                }
                let mut sy = s.m.bin(do_blk, Bin::Shl, py, c1);
                if oy {
                    sy = s.m.bin(do_blk, Bin::Or, sy, c1);
                }
                let val_f = s.m.select(do_blk, cmp_eq, fhalf, fzero);
                s.op(
                    do_blk,
                    "textureStore.f32",
                    Attr::NoUnwind,
                    void,
                    67,
                    &[u31_h, sx, sy, iu, val_f, val_f, val_f, fzero, mask15],
                );
                s.m.terminate(do_blk, Term::Br(next_blk));
                cur_blk = next_blk;
            }
        }
        s.m.terminate(cur_blk, Term::Ret);
        s
    }

    #[test]
    fn spatial_filter_fullres_rewrites_wave64_and_lane_pair() {
        for scale in [1usize, 2usize] {
            let mut s = build_synthetic_spatial_filter(scale);
            s.m.optimise(ALL);
            rewrite_spatial_filter_fullres(&mut s, scale).expect("rewrite must succeed");
            s.m.optimise(ALL);

            // Verify: `scale` textureLoad(ch=1), `scale` textureGather(ch=1), `4*scale` textureStore,
            // and the `scale` base stores use `Select(is_full_res, px, 2*px)`.
            let mut n_load = 0usize;
            let mut n_gather = 0usize;
            let mut n_base_sel = 0usize;
            let mut n_stores = 0usize;
            for blk in s.m.blocks() {
                for &id in &blk.body {
                    match call_dxop(&s.m, id) {
                        Some((66, _)) => n_load += 1,
                        Some((73, _)) => n_gather += 1,
                        Some((67, args)) => {
                            n_stores += 1;
                            if let (V::Inst(cx), V::Inst(cy)) = (args[2], args[3])
                                && matches!(s.m.insts()[cx as usize].op, Op::Select(_, _, _))
                                && matches!(s.m.insts()[cy as usize].op, Op::Select(_, _, _))
                            {
                                n_base_sel += 1;
                            }
                        }
                        _ => {}
                    }
                }
            }
            assert_eq!(n_load, scale, "scale={scale}: expected {scale} full-res textureLoad");
            assert_eq!(n_gather, scale, "scale={scale}: expected {scale} half-res textureGather");
            assert_eq!(n_stores, 4 * scale, "scale={scale}: expected 4*scale total stores");
            assert_eq!(n_base_sel, scale, "scale={scale}: expected {scale} select-redirected base stores");
        }
    }

    #[test]
    fn temporal_resolve_lds_12x12_rewrites_and_preserves_gi2_indexing() {
        for has_counter in [false, true] {
            let mut s = Shader::new(false);
            s.lds_dwords = 577;
            let i32t = s.t.i32;
            let c0 = s.m.i32(0);
            let c2 = s.m.i32(2);
            let c3 = s.m.i32(3);
            let c4 = s.m.i32(4);
            let c7 = s.m.i32(7);
            let c64 = s.m.i32(64);
            let c_neg64 = s.m.i32((-64i32) as u32);
            let y0 = s.m.i32(if has_counter { 260 } else { 256 });
            let y1 = s.m.i32(if has_counter { 264 } else { 260 });
            let y2 = s.m.i32(if has_counter { 268 } else { 264 });

            let lds = s.lds();
            let tid = s.op(0, "flattenedThreadIdInGroup.i32", Attr::ReadNone, i32t, 96, &[]);
            if has_counter {
                let p0 = s.m.element(0, lds, c0);
                s.m.store(0, p0, c0);
            }
            let loop_blk = s.m.new_block();
            let read_blk = s.m.new_block();
            let ent = s.m.cmp(0, pred::IUGT, c64, tid);
            s.m.terminate(0, Term::CondBr(ent, loop_blk, read_blk));

            let phi_i = s.m.phi(loop_blk, i32t);
            let px = s.m.bin(loop_blk, Bin::And, c7, phi_i);
            let py = s.m.bin(loop_blk, Bin::LShr, phi_i, c3);
            let px8 = s.m.bin(loop_blk, Bin::Shl, px, c3);
            let pidx = s.m.bin(loop_blk, Bin::Add, px8, py);
            let pmul4 = s.m.bin(loop_blk, Bin::Shl, pidx, c2);
            let pmul8 = s.m.bin(loop_blk, Bin::Shl, pidx, c3);
            let pmul12 = s.m.bin(loop_blk, Bin::Add, pmul8, pmul4);
            for off_c in [y0, y1, y2] {
                let ba = s.m.bin(loop_blk, Bin::Add, pmul12, off_c);
                let dw = s.m.bin(loop_blk, Bin::LShr, ba, c2);
                let ptr = s.m.element(loop_blk, lds, dw);
                s.m.store(loop_blk, ptr, phi_i);
            }
            let pos_ba = if has_counter {
                s.m.bin(loop_blk, Bin::Add, pmul4, c4)
            } else {
                pmul4
            };
            let pos_dw = s.m.bin(loop_blk, Bin::LShr, pos_ba, c2);
            let pos_ptr = s.m.element(loop_blk, lds, pos_dw);
            s.m.store(loop_blk, pos_ptr, phi_i);

            let next_i = s.m.bin(loop_blk, Bin::Add, c64, phi_i);
            s.m.set_phi(phi_i, vec![(tid, 0), (next_i, loop_blk)]);
            let done = s.m.cmp(loop_blk, pred::IUGT, c_neg64, phi_i);
            s.m.terminate(loop_blk, Term::CondBr(done, read_blk, loop_blk));

            // Consumer read `(lx << 3) + ly`
            let lx8 = s.m.bin(read_blk, Bin::Shl, tid, c3);
            let cidx = s.m.bin(read_blk, Bin::Add, lx8, tid);
            let cmul4 = s.m.bin(read_blk, Bin::Shl, cidx, c2);
            let cmul8 = s.m.bin(read_blk, Bin::Shl, cidx, c3);
            let cmul12 = s.m.bin(read_blk, Bin::Add, cmul8, cmul4);
            let cba = s.m.bin(read_blk, Bin::Add, cmul12, y0);
            let cdw = s.m.bin(read_blk, Bin::LShr, cba, c2);
            let cptr = s.m.element(read_blk, lds, cdw);
            let _v = s.m.load(read_blk, cptr);
            s.m.terminate(read_blk, Term::Ret);

            rewrite_temporal_resolve_lds_12x12(&mut s, 1).expect("rewrite must succeed");

            let mut saw_urem12 = false;
            let mut saw_udiv12 = false;
            let mut saw_uge80 = false;
            let mut n_mul12 = 0usize;
            let mut n_bumped_ycocg = 0usize;
            let expected_y0 = if has_counter { 580 } else { 576 };
            for blk in s.m.blocks() {
                for &id in &blk.body {
                    match s.m.insts()[id as usize].op {
                        Op::Bin(Bin::URem, _, k) if s.m.int_value(k) == Some(12) => saw_urem12 = true,
                        Op::Bin(Bin::UDiv, _, k) if s.m.int_value(k) == Some(12) => saw_udiv12 = true,
                        Op::Bin(Bin::Mul, _, k) if s.m.int_value(k) == Some(12) => n_mul12 += 1,
                        Op::Cmp(pred::IUGE, _, k) if s.m.int_value(k) == Some(80) => saw_uge80 = true,
                        Op::Bin(Bin::Add, _, k) if s.m.int_value(k) == Some(expected_y0) => n_bumped_ycocg += 1,
                        _ => {}
                    }
                }
            }
            assert!(saw_urem12 && saw_udiv12 && saw_uge80, "has_counter={has_counter}");
            assert_eq!(n_mul12, 2, "expected preload + consumer Mul 12");
            assert_eq!(n_bumped_ycocg, 2, "expected preload + consumer bumped ycocg base");
        }
    }
}
