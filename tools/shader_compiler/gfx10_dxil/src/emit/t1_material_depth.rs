//! Offline SM 6.6 Pixel Shader conversion & UAV-store stripping for R2-07 / OI-009 T1
//! (`[0x08d41f58]` Material-ID Classification Depth buffer, `D24_UNORM_S8_UINT`).
//!
//! Full DXIL + x86_64 dataflow audit (Round 41 / P1 G-02):
//! - Exactly TWO compute shaders in the entire game write `T1_DEPTH_UAV` (`[0x08d41f68]`):
//!   1. Pass 1A `tiled_lighting:CS_GenerateMaterialMasks` (`e006fc6e5e9cd5ed601132d81d76bfc2`,
//!      2 `textureStore.f32` to `LOCAL + 64` in W64, 4 in W32 lane-pairs).
//!   2. Pass 1B `tiled_lighting:CS_MaterialTilesInitial` (`6086e1067597ff986789dcc0d2b73a0c`,
//!      4 `textureStore.f32` to `LOCAL + 160` in W64, 8 in W32 lane-pairs).
//! - Backward dataflow cones of ALL 6 stores have **0 LDS, 0 barriers, 0 atomics, 0 cross-lane
//!   wave dependencies** — purely per-pixel functions of read-only GBuffer/shadow/light/material
//!   tables already live in `HEAP0` at Pass 1B exit (`0x035da54f`).
//! - Zero consumers read `T1_DEPTH` (DSV or SRV) between Pass 1A (`0x015b5555`) and Pass 1B
//!   (`0x015b5826`); only `T1_STENCIL_SRV` (`[0x08d41f78]`) is read, which already lives on the
//!   independent native `R8_UINT` `T1_STENCIL_RT`.
//!
//! Therefore:
//! 1. Strip the `T1_DEPTH_UAV` stores offline from `CS_GenerateMaterialMasks` (`LOCAL + 64`) and
//!    `CS_MaterialTilesInitial` (`LOCAL + 160`) in both Wave64 & Wave32 packs.
//! 2. Emit offline SM 6.6 `PS_T1MaterialDepth` (`T1_PS_MATERIAL_DEPTH_KEY`, `dxil.dll`-validated),
//!    packed into `G6PR` alongside `PS_DepthUpscale`, outputting the exact combined Pass 1A + 1B
//!    `SV_Depth` directly into pure native `D24_UNORM_S8_UINT` `[0x08d41f58]` DSV (`DepthFunc=ALWAYS`,
//!    `DepthWriteMask=ALL`, `DepthClipEnable=FALSE`) with zero `DSV|UAV`, zero `DepthCompanion`,
//!    zero `DepthUavBlitter`, zero samplers, and zero descriptor-heap switches.
//!
//! Root ABI (`b0, space0`, 4×32-bit root constants; 0 static samplers):
//! - `b0[0]`: Pass 1B `cb0[0]` (Global descriptor table byte offset in `HEAP0`)
//! - `b0[1]`: Pass 1B `cb0[1]` (Pass 1B Local descriptor table byte offset in `HEAP0`)
//! - `b0[2..3]`: reserved (`0`)

use std::cell::Cell;
use std::collections::HashSet;

use super::bitcode::{Attr, Bin, Cast, Module, Op, Term, V, pred};
use super::container::SigElement;
use super::shader::Shader;
use super::{HostShader, UserData};
use crate::ShaderError;
use crate::native::{HwStage, RootType};

/// Pass 1A compute shader (`tiled_lighting:CS_GenerateMaterialMasks_*`).
pub const T1_CS_GEN_MAT_MASKS_KEY: [u8; 16] = [
    0xe0, 0x06, 0xfc, 0x6e, 0x5e, 0x9c, 0xd5, 0xed, 0x60, 0x11, 0x32, 0xd8, 0x1d, 0x76, 0xbf, 0xc2,
];

/// Pass 1B compute shader (`tiled_lighting:CS_MaterialTilesInitial_*`).
pub const T1_CS_MAT_TILES_INIT_KEY: [u8; 16] = [
    0x60, 0x86, 0xe1, 0x06, 0x75, 0x97, 0xff, 0x98, 0x67, 0x89, 0xdc, 0xc0, 0xd2, 0xb7, 0x3a, 0x0c,
];

/// Deterministic G6DX pack key for the offline-converted native PC Pixel Shader
/// (`PS_T1MaterialDepth`: `"t1ps"` + first 12 bytes of `T1_CS_MAT_TILES_INIT_KEY`).
pub const T1_PS_MATERIAL_DEPTH_KEY: [u8; 16] = [
    0x74, 0x31, 0x70, 0x73, 0x60, 0x86, 0xe1, 0x06, 0x75, 0x97, 0xff, 0x98, 0x67, 0x89, 0xdc, 0xc0,
];

/// Orthogonal offline T1 depth-UAV store stripping rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum T1StripRule {
    #[default]
    None,
    /// Strip every `dx.op.textureStore.f32` whose handle originates from `LOCAL (cb0[1]) + local_byte_off`,
    /// asserting exact count `expected_stores * (if lane_pair { 2 } else { 1 })`.
    StripLocalUavStores {
        local_byte_off: u32,
        expected_stores: usize,
    },
}

thread_local! {
    static ACTIVE_T1_STRIP_RULE: Cell<T1StripRule> = const { Cell::new(T1StripRule::None) };
}

/// Runs `f` with `rule` active on the current thread (restores previous rule on return).
pub fn with_t1_strip_rule<R>(rule: T1StripRule, f: impl FnOnce() -> R) -> R {
    let prev = ACTIVE_T1_STRIP_RULE.replace(rule);
    let out = f();
    ACTIVE_T1_STRIP_RULE.set(prev);
    out
}

pub(crate) fn current_t1_strip_rule() -> T1StripRule {
    ACTIVE_T1_STRIP_RULE.get()
}

/// Returns `Some(byte_off)` iff `handle` traces back to `LOCAL (extractvalue cb0, 1) + byte_off`.
fn trace_local_uav_byte_off(m: &Module, mut v: V) -> Option<u32> {
    let mut in_slots = true;
    for _ in 0..16 {
        let V::Inst(id) = v else { return None };
        match &m.insts()[id as usize].op {
            Op::Call(fn_id, args) => {
                let name = m.funcs()[*fn_id as usize].name.as_str();
                if name == "dx.op.annotateHandle" || name == "dx.op.createHandleFromHeap" {
                    v = *args.get(1)?;
                } else {
                    return None;
                }
            }
            Op::Select(_, t, f) => {
                v = if m.int_value(*t).is_some() {
                    *f
                } else if m.int_value(*f).is_some() {
                    *t
                } else {
                    return None;
                };
            }
            Op::Bin(Bin::LShr, a, b) if m.int_value(*b) == Some(5) => {
                in_slots = false;
                v = *a;
            }
            Op::Bin(Bin::Add, a, b) => {
                let (base, k) = if let Some(k) = m.int_value(*b) {
                    (*a, k as u32)
                } else if let Some(k) = m.int_value(*a) {
                    (*b, k as u32)
                } else {
                    return None;
                };
                // Confirm `base` is `LOCAL` (`extractvalue cb0_load, 1`), NOT `GLOBAL` (index 0).
                let V::Inst(base_id) = base else { return None };
                let Op::Extract(cb_v, 1) = m.insts()[base_id as usize].op else {
                    return None;
                };
                let V::Inst(cb_id) = cb_v else { return None };
                let Op::Call(cb_fn, cb_args) = &m.insts()[cb_id as usize].op else {
                    return None;
                };
                if m.funcs()[*cb_fn as usize].name != "dx.op.cbufferLoadLegacy.i32" {
                    return None;
                }
                if m.int_value(*cb_args.get(2)?) != Some(0) {
                    return None;
                }
                return Some(if in_slots { k.wrapping_mul(32) } else { k });
            }
            _ => return None,
        }
    }
    None
}

/// Applies `T1StripRule` after `lower_ir` / `lower_lane_pairs_ir` and before `Shader::finish`.
pub(crate) fn apply_t1_strip(
    s: &mut Shader,
    rule: T1StripRule,
    lane_pair: bool,
) -> Result<(), ShaderError> {
    let T1StripRule::StripLocalUavStores {
        local_byte_off,
        expected_stores,
    } = rule
    else {
        return Ok(());
    };
    let passes = super::shader_opt() & super::bitcode::opt::MODULE;
    if passes != 0 {
        s.m.optimise(passes);
    }
    let scale = if lane_pair { 2 } else { 1 };
    let want = expected_stores * scale;

    let mut to_remove: HashSet<u32> = HashSet::new();
    for blk in s.m.blocks() {
        for &inst_id in &blk.body {
            let Op::Call(fn_id, ref args) = s.m.insts()[inst_id as usize].op else {
                continue;
            };
            if s.m.funcs()[fn_id as usize].name != "dx.op.textureStore.f32" {
                continue;
            }
            if args.first().and_then(|&v| s.m.int_value(v)) != Some(67) {
                continue;
            }
            let Some(&handle_v) = args.get(1) else {
                continue;
            };
            if trace_local_uav_byte_off(&s.m, handle_v) == Some(local_byte_off) {
                to_remove.insert(inst_id);
            }
        }
    }

    if to_remove.len() != want {
        return Err(ShaderError::Unsupported {
            offset: 0,
            what: "T1StripLocalUavStores: matched textureStore count mismatch",
        });
    }

    for blk in s.m.blocks_mut() {
        blk.body.retain(|id| !to_remove.contains(id));
    }
    Ok(())
}

// Bitmasks over `mat_id ∈ [0..31]` derived verbatim from the 27-entry LUT in
// `CS_GenerateMaterialMasks` (L255..376) and `CS_MaterialTilesInitial` (L383..503):
//   bit 10 (`1024`):              mat_id ∈ {21, 22}
//   bit 12 (`4096`):              mat_id ∈ {8, 17, 26, 27}
//   bits 12 & 17 (`135168`):      mat_id ∈ {26, 27}
//   bit 4 (`16`):                 mat_id ∈ {5, 27}
const MAT_BIT10_MASK: u32 = (1 << 21) | (1 << 22);
const MAT_BIT12_MASK: u32 = (1 << 8) | (1 << 17) | (1 << 26) | (1 << 27);
const MAT_BOTH_12_17_MASK: u32 = (1 << 26) | (1 << 27);
const MAT_BIT4_MASK: u32 = (1 << 5) | (1 << 27);

// Exact IEEE-754 single-precision bit patterns verified round-trip against DXIL dumps:
const F32_ZERO: u32 = 0x0000_0000;
const F32_NEG_ZERO: u32 = 0x8000_0000;
const F32_ONE: u32 = 0x3F80_0000;
const F32_255: u32 = 0x437F_0000;
const F32_WET_BASE: u32 = 0x3F01_0101; // f64 0x3FE0202020000000
const F32_ENV_HI: u32 = 0x3F7F_BE77;   // f64 0x3FEFF7CEE0000000 (~0.999)
const F32_ENV_LO: u32 = 0x3A83_126F;   // f64 0x3F50624DE0000000 (~0.001)
const F32_EPS_1E4: u32 = 0x38D1_B717;  // f64 0x3F1A36E2E0000000 (~1e-4)
const F32_WET_03: u32 = 0x3E99_999A;   // f64 0x3FD3333340000000 (~0.3)
const F32_INV_65535: u32 = 0x3780_0080; // f64 0x3EF0001000000000 (1.0 / 65535.0)

fn heap_slot(s: &mut Shader, b: usize, base: V, byte_off: u32) -> V {
    let addr = if byte_off == 0 {
        base
    } else {
        let k = s.m.i32(byte_off);
        s.m.bin(b, Bin::Add, base, k)
    };
    let five = s.m.i32(5);
    s.m.bin(b, Bin::LShr, addr, five)
}

fn raw_buf_load(s: &mut Shader, b: usize, base: V, tbl_off: u32, byte_off: V, mask: u8) -> V {
    let slot = heap_slot(s, b, base, tbl_off);
    let h = s.heap_handle(b, slot, false, false, (11, 0));
    let undef_i32 = s.m.undef(s.t.i32);
    let mask_v = s.m.i8(mask);
    let align4 = s.m.i32(4);
    s.op(
        b,
        "rawBufferLoad.f32",
        Attr::ReadOnly,
        s.t.res_ret,
        139,
        &[h, byte_off, undef_i32, mask_v, align4],
    )
}

fn raw_load_f32(s: &mut Shader, b: usize, base: V, tbl_off: u32, byte_off: u32) -> V {
    let off = s.m.i32(byte_off);
    let r = raw_buf_load(s, b, base, tbl_off, off, 1);
    s.m.extract(b, r, 0)
}

fn raw_load_i32(s: &mut Shader, b: usize, base: V, tbl_off: u32, byte_off: u32) -> V {
    let f = raw_load_f32(s, b, base, tbl_off, byte_off);
    s.m.cast(b, Cast::Bitcast, f, s.t.i32)
}

fn raw_load_2_f32(s: &mut Shader, b: usize, base: V, tbl_off: u32, byte_off: u32) -> (V, V) {
    let off = s.m.i32(byte_off);
    let r = raw_buf_load(s, b, base, tbl_off, off, 3);
    (s.m.extract(b, r, 0), s.m.extract(b, r, 1))
}

fn cbv_load_row(s: &mut Shader, b: usize, base: V, tbl_off: u32, row: V) -> V {
    let slot = heap_slot(s, b, base, tbl_off);
    let h = s.heap_handle(b, slot, false, false, (13, 0x1_0000));
    s.op(
        b,
        "cbufferLoadLegacy.i32",
        Attr::ReadOnly,
        s.t.cbuf_ret,
        59,
        &[h, row],
    )
}

fn cbv_load_i32(s: &mut Shader, b: usize, base: V, tbl_off: u32, byte_off: u32) -> V {
    debug_assert_eq!(byte_off & 3, 0);
    let row = s.m.i32(byte_off >> 4);
    let r = cbv_load_row(s, b, base, tbl_off, row);
    s.m.extract(b, r, (byte_off >> 2) & 3)
}

fn cbv_load_f32(s: &mut Shader, b: usize, base: V, tbl_off: u32, byte_off: u32) -> V {
    let i = cbv_load_i32(s, b, base, tbl_off, byte_off);
    s.m.cast(b, Cast::Bitcast, i, s.t.f32)
}

fn tex2d_load_ch(s: &mut Shader, b: usize, base: V, tbl_off: u32, cx: V, cy: V, ch: u32) -> V {
    let slot = heap_slot(s, b, base, tbl_off);
    let h = s.heap_handle(b, slot, false, false, (2, 1033));
    let zero_i32 = s.m.i32(0);
    let undef_i32 = s.m.undef(s.t.i32);
    let r = s.op(
        b,
        "textureLoad.f32",
        Attr::ReadOnly,
        s.t.res_ret,
        66,
        &[h, zero_i32, cx, cy, undef_i32, undef_i32, undef_i32, undef_i32],
    );
    s.m.extract(b, r, ch)
}

fn typed_buf_load_i32(s: &mut Shader, b: usize, base: V, tbl_off: u32, idx: V) -> V {
    let slot = heap_slot(s, b, base, tbl_off);
    let h = s.heap_handle(b, slot, false, false, (10, 1033));
    let undef_i32 = s.m.undef(s.t.i32);
    let r = s.op(
        b,
        "bufferLoad.f32",
        Attr::ReadOnly,
        s.t.res_ret,
        68,
        &[h, idx, undef_i32],
    );
    let f = s.m.extract(b, r, 0);
    s.m.cast(b, Cast::Bitcast, f, s.t.i32)
}

fn bit_in_mask(s: &mut Shader, b: usize, mask: u32, idx: V) -> V {
    let m = s.m.i32(mask);
    let sh = s.m.bin(b, Bin::LShr, m, idx);
    let one = s.m.i32(1);
    let bit = s.m.bin(b, Bin::And, sh, one);
    let zero = s.m.i32(0);
    s.m.cmp(b, pred::NE, bit, zero)
}

/// Builds the SM 6.6 `PS_T1MaterialDepth` container outputting `SV_Depth` directly into
/// T1's native `D24_UNORM_S8_UINT` DSV (`[0x08d41f58]`), combining Pass 1A (`CS_GenerateMaterialMasks`)
/// and Pass 1B (`CS_MaterialTilesInitial`) bit-for-bit with zero samplers and zero LDS.
pub fn build_t1_material_depth_ps() -> HostShader {
    let mut s = Shader::new(true);
    s.user_data = 4;
    s.samplers = 0;
    s.cmp_samplers = 0;

    // Input: SV_Position (row 0, xy used: pixel center = (x + 0.5, y + 0.5)).
    s.inputs.push(SigElement {
        name: "SV_Position".into(),
        index: 0,
        kind: 3,   // Position
        comp: 9,   // f32
        interp: 4, // NoPerspective
        row: Some(0),
        col: 0,
        cols: 4,
        usage: 0x3, // .xy
        half: false,
    });

    // Output: SV_Depth (no row, single f32 scalar).
    s.outputs.push(SigElement {
        name: "SV_Depth".into(),
        index: 0,
        kind: 17, // Depth
        comp: 9,  // f32
        interp: 0,
        row: None,
        col: 0,
        cols: 1,
        usage: 0x1,
        half: false,
    });

    // Pre-allocate all basic blocks up front for clean SSA wiring.
    let b_entry = s.entry;
    let b_cull_load = s.m.new_block();
    let b_after_cull = s.m.new_block();
    let b_out_sky = s.m.new_block();
    let b_mat = s.m.new_block();
    let b_env_b = s.m.new_block();
    let b_after_env = s.m.new_block();
    let b_bit12 = s.m.new_block();
    let b_sss_check = s.m.new_block();
    let b_tile_check = s.m.new_block();
    let b_gsimp_a = s.m.new_block();
    let b_gsimp_140 = s.m.new_block();
    let b_gsimp_300 = s.m.new_block();
    let b_gsimp_b = s.m.new_block();
    let b_gsimp_buf = s.m.new_block();
    let b_finalize = s.m.new_block();
    let b_out_1b = s.m.new_block();
    let b_out_1a = s.m.new_block();
    let b_out_1a_mat = s.m.new_block();

    // Common constants.
    let c_zero_i32 = s.m.i32(0);
    let c_one_i32 = s.m.i32(1);
    let c_two_i32 = s.m.i32(2);
    let c_four_i32 = s.m.i32(4);
    let c_five_i32 = s.m.i32(5);
    let c_fifteen_i32 = s.m.i32(15);
    let c_sixteen_i32 = s.m.i32(16);
    let c_thirty_i32 = s.m.i32(30);
    let c_thirtyone_i32 = s.m.i32(31);
    let c_sixty_i32 = s.m.i32(60);
    let c_ninety_i32 = s.m.i32(90);
    let c_ff_i32 = s.m.i32(255);
    let c_neg1_i32 = s.m.i32(u32::MAX);
    let c_abs_mask = s.m.i32(0x7FFF_FFFF);
    let c_inf_bits = s.m.i32(0x7F80_0000);
    let c_even_mask = s.m.i32(0xFFFF_FFFE);
    let c_zero_i8 = s.m.i8(0);
    let c_one_i8 = s.m.i8(1);
    let c_true = s.m.bool(true);
    let c_false = s.m.bool(false);
    let c_fzero = s.m.f32(F32_ZERO);
    let c_fnegzero = s.m.f32(F32_NEG_ZERO);
    let c_fone = s.m.f32(F32_ONE);
    let c_f255 = s.m.f32(F32_255);
    let c_fwet_base = s.m.f32(F32_WET_BASE);
    let c_fenv_hi = s.m.f32(F32_ENV_HI);
    let c_fenv_lo = s.m.f32(F32_ENV_LO);
    let c_feps_1e4 = s.m.f32(F32_EPS_1E4);
    let c_fwet_03 = s.m.f32(F32_WET_03);
    let c_finv_65535 = s.m.f32(F32_INV_65535);
    let undef_i32 = s.m.undef(s.t.i32);

    // -------------------------------------------------------------------------
    // b_entry: read root constants (g_off, l_off), pixel (x, y), and cull_en.
    // -------------------------------------------------------------------------
    let ud = s.user_data_handle();
    let cb = s.op(
        b_entry,
        "cbufferLoadLegacy.i32",
        Attr::ReadOnly,
        s.t.cbuf_ret,
        59,
        &[ud, c_zero_i32],
    );
    let g_off = s.m.extract(b_entry, cb, 0);
    let l_off = s.m.extract(b_entry, cb, 1);

    let pos_x = s.op(
        b_entry,
        "loadInput.f32",
        Attr::ReadNone,
        s.t.f32,
        4,
        &[c_zero_i32, c_zero_i32, c_zero_i8, undef_i32],
    );
    let pos_y = s.op(
        b_entry,
        "loadInput.f32",
        Attr::ReadNone,
        s.t.f32,
        4,
        &[c_zero_i32, c_zero_i32, c_one_i8, undef_i32],
    );
    let x = s.m.cast(b_entry, Cast::FpToUi, pos_x, s.t.i32);
    let y = s.m.cast(b_entry, Cast::FpToUi, pos_y, s.t.i32);
    let tile_x16 = s.m.bin(b_entry, Bin::LShr, x, c_four_i32);
    let tile_y16 = s.m.bin(b_entry, Bin::LShr, y, c_four_i32);

    let cull_en = cbv_load_i32(&mut s, b_entry, g_off, 5664, 2520);
    let cull_en_nz = s.m.cmp(b_entry, pred::NE, cull_en, c_zero_i32);
    s.m.terminate(b_entry, Term::CondBr(cull_en_nz, b_cull_load, b_after_cull));

    // -------------------------------------------------------------------------
    // b_cull_load: load 16x16 tile cull mask (`GLOBAL + 1664`).
    // -------------------------------------------------------------------------
    let cull_f = tex2d_load_ch(&mut s, b_cull_load, g_off, 1664, tile_x16, tile_y16, 0);
    let cull_i = s.m.cast(b_cull_load, Cast::Bitcast, cull_f, s.t.i32);
    let cull_hit = s.m.cmp(b_cull_load, pred::NE, cull_i, c_zero_i32);
    s.m.terminate(b_cull_load, Term::Br(b_after_cull));

    // -------------------------------------------------------------------------
    // b_after_cull: exact Pass 1A (`GLOBAL+3520`) & Pass 1B (`GLOBAL+3968`) sky checks.
    // -------------------------------------------------------------------------
    let cull_mask = s.m.phi(b_after_cull, s.t.i1);
    s.m.set_phi(cull_mask, vec![(c_false, b_entry), (cull_hit, b_cull_load)]);

    let depth_a = tex2d_load_ch(&mut s, b_after_cull, g_off, 3520, x, y, 0);
    let depth_b_raw = tex2d_load_ch(&mut s, b_after_cull, g_off, 3968, x, y, 0);
    let depth_b_bits = s.m.cast(b_after_cull, Cast::Bitcast, depth_b_raw, s.t.i32);
    let depth_b_abs_bits = s.m.bin(b_after_cull, Bin::And, depth_b_bits, c_abs_mask);
    let depth_b_abs = s.m.cast(b_after_cull, Cast::Bitcast, depth_b_abs_bits, s.t.f32);

    let depth_a_zero = s.m.cmp(b_after_cull, pred::OEQ, c_fzero, depth_a);
    let depth_b_skip = s.m.cmp(b_after_cull, pred::UGE, c_fzero, depth_b_abs);
    let is_sky_1a = s.m.bin(b_after_cull, Bin::Or, cull_mask, depth_a_zero);
    let skip_1b = s.m.bin(b_after_cull, Bin::Or, cull_mask, depth_b_skip);
    let both_sky = s.m.bin(b_after_cull, Bin::And, is_sky_1a, skip_1b);
    s.m.terminate(b_after_cull, Term::CondBr(both_sky, b_out_sky, b_mat));

    // -------------------------------------------------------------------------
    // b_out_sky: sky/culled pixel -> `SV_Depth = 1.0f`.
    // -------------------------------------------------------------------------
    s.op(
        b_out_sky,
        "storeOutput.f32",
        Attr::NoUnwind,
        s.t.void,
        5,
        &[c_zero_i32, c_zero_i32, c_zero_i8, c_fone],
    );
    s.m.terminate(b_out_sky, Term::Ret);

    // -------------------------------------------------------------------------
    // b_mat: material ID, LUT bit flags, wetness saturation, shadow bit, env_a.
    // -------------------------------------------------------------------------
    let gb0_a = tex2d_load_ch(&mut s, b_mat, g_off, 2336, x, y, 3);
    let gb0_255 = s.m.bin(b_mat, Bin::Mul, c_f255, gb0_a);
    let gb0_u = s.m.cast(b_mat, Cast::FpToUi, gb0_255, s.t.i32);
    let mat_id = s.m.bin(b_mat, Bin::And, gb0_u, c_thirtyone_i32);

    let bit10 = bit_in_mask(&mut s, b_mat, MAT_BIT10_MASK, mat_id);
    let bit12 = bit_in_mask(&mut s, b_mat, MAT_BIT12_MASK, mat_id);
    let bit4 = bit_in_mask(&mut s, b_mat, MAT_BIT4_MASK, mat_id);
    let has_135168 = bit_in_mask(&mut s, b_mat, MAT_BOTH_12_17_MASK, mat_id);

    let gb1_a = tex2d_load_ch(&mut s, b_mat, g_off, 3488, x, y, 3);
    let inv_gb1 = s.m.bin(b_mat, Bin::Sub, c_fone, gb1_a);
    let h16_word = raw_load_i32(&mut s, b_mat, g_off, 704, 504);
    let h16_hi = s.m.bin(b_mat, Bin::LShr, h16_word, c_sixteen_i32);
    let h16_f = s.op(b_mat, "legacyF16ToF32", Attr::ReadNone, s.t.f32, 131, &[h16_hi]);
    let neg_h16 = s.m.bin(b_mat, Bin::Sub, c_fnegzero, h16_f);
    let wet_denom = s.op(
        b_mat,
        "tertiary.f32",
        Attr::ReadNone,
        s.t.f32,
        46,
        &[c_fwet_base, c_fone, neg_h16],
    );
    let wet_rcp = s.m.fdiv_arcp(b_mat, c_fone, wet_denom);
    let wet_rcp_bits = s.m.cast(b_mat, Cast::Bitcast, wet_rcp, s.t.i32);
    let wet_rcp_abs = s.m.bin(b_mat, Bin::And, wet_rcp_bits, c_abs_mask);
    let wet_is_inf = s.m.cmp(b_mat, pred::EQ, wet_rcp_abs, c_inf_bits);
    let wet_rcp_fix_bits = s.m.select(b_mat, wet_is_inf, wet_rcp_abs, wet_rcp_bits);
    let wet_rcp_fix = s.m.cast(b_mat, Cast::Bitcast, wet_rcp_fix_bits, s.t.f32);
    let wet_prod = s.m.bin(b_mat, Bin::Mul, wet_rcp_fix, inv_gb1);
    let wet_sat = s.op(b_mat, "unary.f32", Attr::ReadNone, s.t.f32, 7, &[wet_prod]);
    let wet_gt0 = s.m.cmp(b_mat, pred::OLT, c_fzero, wet_sat);

    // Shadow bitmask (`GLOBAL+768[900..904]` + `GLOBAL+1952`).
    let (ws_f, hs_f) = raw_load_2_f32(&mut s, b_mat, g_off, 768, 900);
    let ws = s.m.cast(b_mat, Cast::Bitcast, ws_f, s.t.i32);
    let hs = s.m.cast(b_mat, Cast::Bitcast, hs_f, s.t.i32);
    let ws_m1 = s.m.bin(b_mat, Bin::Add, ws, c_neg1_i32);
    let hs_m1 = s.m.bin(b_mat, Bin::Add, hs, c_neg1_i32);
    let sx_lt = s.m.cmp(b_mat, pred::IULT, ws_m1, x);
    let sx = s.m.select(b_mat, sx_lt, ws_m1, x);
    let sy_lt = s.m.cmp(b_mat, pred::IULT, hs_m1, tile_y16);
    let sy = s.m.select(b_mat, sy_lt, hs_m1, tile_y16);
    let sm_f = tex2d_load_ch(&mut s, b_mat, g_off, 1952, sx, sy, 0);
    let sm_i = s.m.cast(b_mat, Cast::Bitcast, sm_f, s.t.i32);
    let y_lo15 = s.m.bin(b_mat, Bin::And, y, c_fifteen_i32);
    let y_bit = s.m.bin(b_mat, Bin::Shl, c_one_i32, y_lo15);
    let sm_masked = s.m.bin(b_mat, Bin::And, sm_i, y_bit);
    let shadow_bit = s.m.cmp(b_mat, pred::NE, sm_masked, c_zero_i32);

    let f1608 = raw_load_f32(&mut s, b_mat, g_off, 768, 1608);
    let env_a = s.m.cmp(b_mat, pred::OGT, c_fenv_hi, f1608);
    s.m.terminate(b_mat, Term::CondBr(env_a, b_after_env, b_env_b));

    // -------------------------------------------------------------------------
    // b_env_b: second env threshold (`GLOBAL+768[1612]`).
    // -------------------------------------------------------------------------
    let f1612 = raw_load_f32(&mut s, b_env_b, g_off, 768, 1612);
    let env_b = s.m.cmp(b_env_b, pred::OLT, c_fenv_lo, f1612);
    s.m.terminate(b_env_b, Term::Br(b_after_env));

    // -------------------------------------------------------------------------
    // b_after_env: variant_offset ∈ {0, 30, 60, 90} & fast path for non-bit12.
    // -------------------------------------------------------------------------
    let env_flag = s.m.phi(b_after_env, s.t.i1);
    s.m.set_phi(env_flag, vec![(c_true, b_mat), (env_b, b_env_b)]);

    let wet_or_b10 = s.m.bin(b_after_env, Bin::Or, bit10, wet_gt0);
    let v_90_or_0 = s.m.select(b_after_env, env_flag, c_ninety_i32, c_zero_i32);
    let v_non_sh = s.m.select(b_after_env, wet_or_b10, c_thirty_i32, v_90_or_0);
    let variant_offset = s.m.select(b_after_env, shadow_bit, c_sixty_i32, v_non_sh);

    let not_skip_1b = s.m.bin(b_after_env, Bin::Xor, skip_1b, c_true);
    let not_env = s.m.bin(b_after_env, Bin::Xor, env_flag, c_true);
    let fast_simplify = s.m.bin(b_after_env, Bin::And, not_skip_1b, env_flag);
    let active_no_env = s.m.bin(b_after_env, Bin::And, not_skip_1b, not_env);
    let need_bit12 = s.m.bin(b_after_env, Bin::And, active_no_env, bit12);
    s.m.terminate(b_after_env, Term::CondBr(need_bit12, b_bit12, b_finalize));

    // -------------------------------------------------------------------------
    // b_bit12: linear depth range check (materials {8, 17, 26, 27} when !env_flag).
    // -------------------------------------------------------------------------
    let (c0, c1) = raw_load_2_f32(&mut s, b_bit12, l_off, 32, 52);
    let (w_f, h_f) = raw_load_2_f32(&mut s, b_bit12, l_off, 32, 68);
    let s84 = cbv_load_f32(&mut s, b_bit12, l_off, 384, 84);
    let num = s.m.bin(b_bit12, Bin::Mul, c1, c0);
    let diff = s.m.bin(b_bit12, Bin::Sub, c1, c0);
    let lin_t = s.op(
        b_bit12,
        "tertiary.f32",
        Attr::ReadNone,
        s.t.f32,
        46,
        &[diff, depth_b_abs, c0],
    );
    let h_lin_t = s.m.bin(b_bit12, Bin::Mul, h_f, lin_t);
    let lin_denom = s.m.bin(b_bit12, Bin::Mul, s84, h_lin_t);
    let lin_rcp = s.m.fdiv_arcp(b_bit12, c_fone, lin_denom);
    let num_is_zero = s.m.cmp(b_bit12, pred::OEQ, num, c_fzero);
    let lin_prod = s.m.bin(b_bit12, Bin::Mul, num, lin_rcp);
    let lin_depth = s.m.select(b_bit12, num_is_zero, c_fzero, lin_prod);

    let d_min = raw_load_f32(&mut s, b_bit12, g_off, 768, 1640);
    let d_max = raw_load_f32(&mut s, b_bit12, g_off, 768, 1648);
    let ge_min = s.m.cmp(b_bit12, pred::OLE, d_min, lin_depth);
    let le_max = s.m.cmp(b_bit12, pred::OGE, d_max, lin_depth);
    let in_range = s.m.bin(b_bit12, Bin::And, ge_min, le_max);
    let out_of_range = s.m.bin(b_bit12, Bin::Xor, in_range, c_true);
    let do_sss = s.m.bin(b_bit12, Bin::And, in_range, has_135168);
    s.m.terminate(b_bit12, Term::CondBr(do_sss, b_sss_check, b_finalize));

    // -------------------------------------------------------------------------
    // b_sss_check: materials {26, 27} in depth range -> profile lookup (`GLOBAL+5792`).
    // -------------------------------------------------------------------------
    let gb2_a = tex2d_load_ch(&mut s, b_sss_check, g_off, 3008, x, y, 3);
    let gb2_255 = s.m.bin(b_sss_check, Bin::Mul, c_f255, gb2_a);
    let p_raw = s.m.cast(b_sss_check, Cast::FpToUi, gb2_255, s.t.i32);
    let p_lo15 = s.m.bin(b_sss_check, Bin::And, p_raw, c_fifteen_i32);
    let p_idx = s.m.select(b_sss_check, bit4, p_lo15, p_raw);
    let p_x2 = s.m.bin(b_sss_check, Bin::Shl, p_idx, c_one_i32);
    let p_x3 = s.m.bin(b_sss_check, Bin::Add, p_x2, p_idx);
    let p_p2 = s.m.bin(b_sss_check, Bin::Add, p_x3, c_two_i32);
    let prof_ret = cbv_load_row(&mut s, b_sss_check, g_off, 5792, p_p2);
    let prof_i = s.m.extract(b_sss_check, prof_ret, 1);
    let is_prof_1 = s.m.cmp(b_sss_check, pred::EQ, prof_i, c_one_i32);
    let wet_gt_03 = s.m.cmp(b_sss_check, pred::OLT, c_fwet_03, wet_sat);
    let wet_prof = s.m.bin(b_sss_check, Bin::And, wet_gt_03, is_prof_1);
    let early_true = s.m.bin(b_sss_check, Bin::Or, shadow_bit, wet_prof);
    s.m.terminate(b_sss_check, Term::CondBr(early_true, b_finalize, b_tile_check));

    // -------------------------------------------------------------------------
    // b_tile_check: `LOCAL+64` tile mask at `((x & ~1) / tile_sz, (y & ~1) / tile_sz)`.
    // -------------------------------------------------------------------------
    let tile_sz = raw_load_i32(&mut s, b_tile_check, g_off, 768, 1304);
    let tile_sz_zero = s.m.cmp(b_tile_check, pred::EQ, tile_sz, c_zero_i32);
    let tile_sz_safe = s.m.select(b_tile_check, tile_sz_zero, c_one_i32, tile_sz);
    let quad_x = s.m.bin(b_tile_check, Bin::And, x, c_even_mask);
    let quad_y = s.m.bin(b_tile_check, Bin::And, y, c_even_mask);
    let qx = s.m.bin(b_tile_check, Bin::UDiv, quad_x, tile_sz_safe);
    let qy = s.m.bin(b_tile_check, Bin::UDiv, quad_y, tile_sz_safe);
    let tile_f = tex2d_load_ch(&mut s, b_tile_check, l_off, 64, qx, qy, 0);
    let tile_i = s.m.cast(b_tile_check, Cast::Bitcast, tile_f, s.t.i32);
    let tile_eq0 = s.m.cmp(b_tile_check, pred::EQ, tile_i, c_zero_i32);
    let is_tile_0 = s.m.bin(b_tile_check, Bin::Or, tile_sz_zero, tile_eq0);
    s.m.terminate(b_tile_check, Term::CondBr(is_tile_0, b_gsimp_a, b_finalize));

    // -------------------------------------------------------------------------
    // b_gsimp_a / 140 / 300 / b / buf: `global_simplify_en` (`%206` in Pass 1B).
    // -------------------------------------------------------------------------
    let f1624 = raw_load_f32(&mut s, b_gsimp_a, g_off, 768, 1624);
    let c_1624 = s.m.cmp(b_gsimp_a, pred::OEQ, f1624, c_fone);
    s.m.terminate(b_gsimp_a, Term::CondBr(c_1624, b_gsimp_b, b_gsimp_140));

    let f140 = cbv_load_f32(&mut s, b_gsimp_140, l_off, 352, 140);
    let i140 = s.m.cast(b_gsimp_140, Cast::FpToSi, f140, s.t.i32);
    let c_140 = s.m.cmp(b_gsimp_140, pred::EQ, i140, c_zero_i32);
    s.m.terminate(b_gsimp_140, Term::CondBr(c_140, b_gsimp_b, b_gsimp_300));

    let off300 = s.m.i32(300);
    let r300 = raw_buf_load(&mut s, b_gsimp_300, l_off, 0, off300, 15);
    let v300_0 = s.m.extract(b_gsimp_300, r300, 0);
    let v300_1 = s.m.extract(b_gsimp_300, r300, 1);
    let v300_2 = s.m.extract(b_gsimp_300, r300, 2);
    let v300_3 = s.m.extract(b_gsimp_300, r300, 3);
    let m01 = s.op(b_gsimp_300, "binary.f32", Attr::ReadNone, s.t.f32, 35, &[v300_0, v300_1]);
    let m012 = s.op(b_gsimp_300, "binary.f32", Attr::ReadNone, s.t.f32, 35, &[m01, v300_2]);
    let m_all = s.op(b_gsimp_300, "binary.f32", Attr::ReadNone, s.t.f32, 35, &[v300_3, m012]);
    let c_300 = s.m.cmp(b_gsimp_300, pred::OGT, c_feps_1e4, m_all);
    s.m.terminate(b_gsimp_300, Term::Br(b_gsimp_b));

    let cond_a = s.m.phi(b_gsimp_b, s.t.i1);
    s.m.set_phi(
        cond_a,
        vec![
            (c_true, b_gsimp_a),
            (c_true, b_gsimp_140),
            (c_300, b_gsimp_300),
        ],
    );
    let v280 = cbv_load_i32(&mut s, b_gsimp_b, l_off, 416, 280);
    let v280_bit0 = s.m.bin(b_gsimp_b, Bin::And, v280, c_one_i32);
    let v280_nz = s.m.cmp(b_gsimp_b, pred::NE, v280_bit0, c_zero_i32);
    let not_cond_a = s.m.bin(b_gsimp_b, Bin::Xor, cond_a, c_true);
    let need_buf = s.m.bin(b_gsimp_b, Bin::And, not_cond_a, v280_nz);
    s.m.terminate(b_gsimp_b, Term::CondBr(need_buf, b_gsimp_buf, b_finalize));

    let w_u = s.m.cast(b_gsimp_buf, Cast::FpToUi, w_f, s.t.i32);
    let h_u = s.m.cast(b_gsimp_buf, Cast::FpToUi, h_f, s.t.i32);
    let w_p15 = s.m.bin(b_gsimp_buf, Bin::Add, w_u, c_fifteen_i32);
    let h_p15 = s.m.bin(b_gsimp_buf, Bin::Add, h_u, c_fifteen_i32);
    let tx = s.m.bin(b_gsimp_buf, Bin::LShr, w_p15, c_four_i32);
    let ty = s.m.bin(b_gsimp_buf, Bin::LShr, h_p15, c_four_i32);
    let row_off = s.m.bin(b_gsimp_buf, Bin::Mul, tx, tile_y16);
    let plane_sz = s.m.bin(b_gsimp_buf, Bin::Mul, ty, tx);
    let plane2 = s.m.bin(b_gsimp_buf, Bin::Shl, plane_sz, c_one_i32);
    let idx0 = s.m.bin(b_gsimp_buf, Bin::Add, row_off, tile_x16);
    let idx = s.m.bin(b_gsimp_buf, Bin::Add, idx0, plane2);
    let buf_val = typed_buf_load_i32(&mut s, b_gsimp_buf, g_off, 128, idx);
    let buf_bit0 = s.m.bin(b_gsimp_buf, Bin::And, buf_val, c_one_i32);
    let buf_zero = s.m.cmp(b_gsimp_buf, pred::EQ, buf_bit0, c_zero_i32);
    s.m.terminate(b_gsimp_buf, Term::Br(b_finalize));

    // -------------------------------------------------------------------------
    // b_finalize: dispatch Pass 1B overwrite vs Pass 1A original depth.
    // -------------------------------------------------------------------------
    let simplify_flag = s.m.phi(b_finalize, s.t.i1);
    s.m.set_phi(
        simplify_flag,
        vec![
            (fast_simplify, b_after_env),
            (out_of_range, b_bit12),
            (c_true, b_sss_check),
            (c_false, b_tile_check),
            (cond_a, b_gsimp_b),
            (buf_zero, b_gsimp_buf),
        ],
    );
    s.m.terminate(b_finalize, Term::CondBr(simplify_flag, b_out_1b, b_out_1a));

    // -------------------------------------------------------------------------
    // b_out_1b: Pass 1B simplified material depth `(variant_offset + (bit4 ? 5 : 0)) / 65535.0`.
    // -------------------------------------------------------------------------
    let simp_mat = s.m.select(b_out_1b, bit4, c_five_i32, c_zero_i32);
    let id_1b = s.m.bin(b_out_1b, Bin::Add, variant_offset, simp_mat);
    let id_1b_f = s.m.cast(b_out_1b, Cast::UiToFp, id_1b, s.t.f32);
    let z_1b = s.m.bin(b_out_1b, Bin::Mul, c_finv_65535, id_1b_f);
    s.op(
        b_out_1b,
        "storeOutput.f32",
        Attr::NoUnwind,
        s.t.void,
        5,
        &[c_zero_i32, c_zero_i32, c_zero_i8, z_1b],
    );
    s.m.terminate(b_out_1b, Term::Ret);

    // -------------------------------------------------------------------------
    // b_out_1a / b_out_1a_mat: Pass 1A sky (`1.0`) or `((variant_en ? mat_id+variant_offset : mat_id) & 255) / 65535.0`.
    // -------------------------------------------------------------------------
    s.m.terminate(b_out_1a, Term::CondBr(is_sky_1a, b_out_sky, b_out_1a_mat));

    let v5696 = cbv_load_i32(&mut s, b_out_1a_mat, g_off, 5696, 60);
    let var_bit = s.m.bin(b_out_1a_mat, Bin::And, v5696, c_two_i32);
    let var_en = s.m.cmp(b_out_1a_mat, pred::NE, var_bit, c_zero_i32);
    let mat_plus_var = s.m.bin(b_out_1a_mat, Bin::Add, mat_id, variant_offset);
    let id_1a_raw = s.m.select(b_out_1a_mat, var_en, mat_plus_var, mat_id);
    let id_1a = s.m.bin(b_out_1a_mat, Bin::And, id_1a_raw, c_ff_i32);
    let id_1a_f = s.m.cast(b_out_1a_mat, Cast::UiToFp, id_1a, s.t.f32);
    let z_1a = s.m.bin(b_out_1a_mat, Bin::Mul, c_finv_65535, id_1a_f);
    s.op(
        b_out_1a_mat,
        "storeOutput.f32",
        Attr::NoUnwind,
        s.t.void,
        5,
        &[c_zero_i32, c_zero_i32, c_zero_i8, z_1a],
    );
    s.m.terminate(b_out_1a_mat, Term::Ret);

    let dxil = s.finish();
    let user_data = (0..4)
        .map(|i| UserData {
            index: i,
            slot: 0,
            root: RootType::Constants,
            dword: i,
        })
        .collect();

    HostShader {
        stage: HwStage::Ps,
        dxil,
        user_data,
        samplers: Vec::new(),
        static_samplers: Vec::new(),
        root_cbvs: Vec::new(),
        root_srvs: Vec::new(),
        root_uavs: Vec::new(),
        root_indexed_views: Vec::new(),
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::emit::validator::Validator;

    #[test]
    fn t1_material_depth_ps_validates_with_dxil() {
        let mut hs = build_t1_material_depth_ps();
        assert_eq!(hs.stage, HwStage::Ps);
        assert_eq!(hs.user_data_dwords(), 4);
        assert!(hs.static_samplers.is_empty());
        assert!(hs.root_cbvs.is_empty());
        assert!(hs.root_srvs.is_empty());
        assert!(hs.root_uavs.is_empty());
        let mut v = Validator::load(Validator::default_path().as_deref())
            .expect("dxil.dll must be available to validate PS_T1MaterialDepth");
        v.validate(&mut hs.dxil)
            .expect("PS_T1MaterialDepth must pass Windows SDK dxil.dll validation");
    }

    #[test]
    fn mat_flag_bitmasks_match_27_entry_lut_exhaustively() {
        let lut: [u32; 32] = [
            0, 1, 4, 2, 64, 16, 128, 8, 4096, 512, 16384, 32768, 98304, 5, 32769, 98305, 3, 4097,
            12, 44, 10, 1058, 1570, 576, 32832, 33280, 135168, 135184, 262144, 8224, 0, 0,
        ];
        for (m, &flags) in lut.iter().enumerate() {
            assert_eq!(
                ((MAT_BIT10_MASK >> m) & 1) != 0,
                (flags & 1024) != 0,
                "bit10 mismatch for mat_id={m}"
            );
            assert_eq!(
                ((MAT_BIT12_MASK >> m) & 1) != 0,
                (flags & 4096) != 0,
                "bit12 mismatch for mat_id={m}"
            );
            assert_eq!(
                ((MAT_BOTH_12_17_MASK >> m) & 1) != 0,
                (flags & 135168) == 135168,
                "both_12_17 mismatch for mat_id={m}"
            );
            assert_eq!(
                ((MAT_BIT4_MASK >> m) & 1) != 0,
                (flags & 16) != 0,
                "bit4 mismatch for mat_id={m}"
            );
        }
    }

    /// Emits a minimal SM 6.6 fullscreen triangle VS (`SV_VertexID -> SV_Position`) matching
    /// `runtime/native/src/internal_shaders.rs::VS_DEPTH_BLIT`.
    fn build_fullscreen_vs() -> Vec<u8> {
        let mut s = Shader::new(false);
        s.inputs.push(SigElement {
            name: "SV_VertexID".into(),
            index: 0,
            kind: 1,
            comp: 5,
            interp: 0,
            row: Some(0),
            col: 0,
            cols: 1,
            usage: 0x1,
            half: false,
        });
        s.outputs.push(SigElement {
            name: "SV_Position".into(),
            index: 0,
            kind: 3,
            comp: 9,
            interp: 4,
            row: Some(0),
            col: 0,
            cols: 4,
            usage: 0xF,
            half: false,
        });
        let b = s.entry;
        let zero_i32 = s.m.i32(0);
        let one_i32 = s.m.i32(1);
        let two_i32 = s.m.i32(2);
        let zero_i8 = s.m.i8(0);
        let undef_i32 = s.m.undef(s.t.i32);
        let vid = s.op(
            b,
            "loadInput.i32",
            Attr::ReadNone,
            s.t.i32,
            4,
            &[zero_i32, zero_i32, zero_i8, undef_i32],
        );
        // x = (vid == 1) ? 3.0 : -1.0; y = (vid == 2) ? -3.0 : 1.0
        let is1 = s.m.cmp(b, pred::EQ, vid, one_i32);
        let is2 = s.m.cmp(b, pred::EQ, vid, two_i32);
        let f_pos3 = s.m.f32(3.0f32.to_bits());
        let f_neg1 = s.m.f32((-1.0f32).to_bits());
        let f_neg3 = s.m.f32((-3.0f32).to_bits());
        let f_pos1 = s.m.f32(1.0f32.to_bits());
        let px = s.m.select(b, is1, f_pos3, f_neg1);
        let py = s.m.select(b, is2, f_neg3, f_pos1);
        let pz = s.m.f32(0.0f32.to_bits());
        let pw = f_pos1;
        for (col, val) in [(0u8, px), (1, py), (2, pz), (3, pw)] {
            let col_i8 = s.m.i8(col);
            s.op(
                b,
                "storeOutput.f32",
                Attr::NoUnwind,
                s.t.void,
                5,
                &[zero_i32, zero_i32, col_i8, val],
            );
        }
        s.m.terminate(b, Term::Ret);
        let mut dxil = s.finish();
        let mut v = Validator::load(Validator::default_path().as_deref()).unwrap();
        v.validate(&mut dxil).expect("fullscreen VS validation");
        dxil
    }

    #[derive(Clone, Copy)]
    struct RefInputs {
        cull_en: u32,
        cull_val: u32,
        depth_a: f32,
        depth_b: f32,
        mat_id: u32,
        gb1_a: f32,
        h16_bits: u16,
        shadow_bit: bool,
        f1608: f32,
        f1612: f32,
        c0: f32,
        c1: f32,
        h_f: f32,
        s84: f32,
        d_min: f32,
        d_max: f32,
        p_raw: u32,
        prof_val: u32,
        tile_sz: u32,
        tile_val: u32,
        f1624: f32,
        f140: f32,
        v300: [f32; 4],
        v280: u32,
        buf128_val: u32,
        var_en: bool,
    }

    /// Exact Pass 1A + Pass 1B combined reference model (returns exact D24_UNORM integer value).
    fn ref_expected_d24(i: &RefInputs) -> u32 {
        let cull_mask = i.cull_en != 0 && i.cull_val != 0;
        let is_sky_1a = cull_mask || i.depth_a == 0.0;
        let depth_b_abs = i.depth_b.abs();
        let skip_1b = cull_mask || !(depth_b_abs > 0.0);
        if is_sky_1a && skip_1b {
            return 0x00FF_FFFF;
        }
        let m = i.mat_id & 31;
        let bit10 = ((MAT_BIT10_MASK >> m) & 1) != 0;
        let bit12 = ((MAT_BIT12_MASK >> m) & 1) != 0;
        let bit4 = ((MAT_BIT4_MASK >> m) & 1) != 0;
        let has_135168 = ((MAT_BOTH_12_17_MASK >> m) & 1) != 0;

        let h16_f = half_to_f32(i.h16_bits);
        let wet_denom = f32::from_bits(F32_WET_BASE) - h16_f;
        let wet_sat = ((1.0 - i.gb1_a) / wet_denom).clamp(0.0, 1.0);
        let wet_gt0 = wet_sat > 0.0;
        let env_flag = (i.f1608 < f32::from_bits(F32_ENV_HI))
            || (i.f1612 > f32::from_bits(F32_ENV_LO));
        let variant_offset = if i.shadow_bit {
            60
        } else if bit10 || wet_gt0 {
            30
        } else if env_flag {
            90
        } else {
            0
        };

        let simplify = if skip_1b {
            false
        } else if env_flag {
            true
        } else if !bit12 {
            false
        } else {
            let num = i.c1 * i.c0;
            let lin_t = (i.c1 - i.c0) * depth_b_abs + i.c0;
            let lin_depth = if num == 0.0 {
                0.0
            } else {
                num / (i.s84 * i.h_f * lin_t)
            };
            let in_range = lin_depth >= i.d_min && lin_depth <= i.d_max;
            if !in_range {
                true
            } else if !has_135168 {
                false
            } else if i.shadow_bit || (wet_sat > f32::from_bits(F32_WET_03) && i.prof_val == 1) {
                true
            } else {
                let is_tile_0 = i.tile_sz == 0 || i.tile_val == 0;
                if !is_tile_0 {
                    false
                } else {
                    let cond_a = (i.f1624 == 1.0)
                        || ((i.f140 as i32) == 0)
                        || (i.v300[0].max(i.v300[1]).max(i.v300[2]).max(i.v300[3])
                            < f32::from_bits(F32_EPS_1E4));
                    if cond_a {
                        true
                    } else if (i.v280 & 1) != 0 {
                        (i.buf128_val & 1) == 0
                    } else {
                        false
                    }
                }
            }
        };

        if simplify {
            let id = variant_offset + if bit4 { 5 } else { 0 };
            (((id as f32) * f32::from_bits(F32_INV_65535)) * 16_777_215.0_f32).round() as u32
        } else if is_sky_1a {
            0x00FF_FFFF
        } else {
            let id = (if i.var_en { m + variant_offset } else { m }) & 255;
            (((id as f32) * f32::from_bits(F32_INV_65535)) * 16_777_215.0_f32).round() as u32
        }
    }

    fn half_to_f32(h: u16) -> f32 {
        let sign = ((h >> 15) & 1) as u32;
        let exp = ((h >> 10) & 0x1f) as u32;
        let mant = (h & 0x3ff) as u32;
        let bits = if exp == 0 {
            if mant == 0 {
                sign << 31
            } else {
                let mut m = mant;
                let mut e = 127 - 14;
                while (m & 0x400) == 0 {
                    m <<= 1;
                    e -= 1;
                }
                (sign << 31) | (e << 23) | ((m & 0x3ff) << 13)
            }
        } else if exp == 31 {
            (sign << 31) | (0xff << 23) | (mant << 13)
        } else {
            (sign << 31) | ((exp + 112) << 23) | (mant << 13)
        };
        f32::from_bits(bits)
    }

    /// Real D3D12 WARP GPU execution + readback test of `PS_T1MaterialDepth`:
    /// draws a fullscreen triangle into a native `D24_UNORM_S8_UINT` DSV across 22 scenarios
    /// covering every Pass 1A + Pass 1B branch and asserts 100% bit-exact D24_UNORM depth output.
    #[test]
    fn t1_material_depth_ps_warp_pixel_exact() {
        use windows::Win32::Foundation::{FALSE, RECT, TRUE};
        use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::*;

        let host = super::super::host::Host::new(true).expect("WARP SM 6.6 device");
        let dev = &host.device;

        let vs_dxil = build_fullscreen_vs();
        let mut ps = build_t1_material_depth_ps();
        let mut val = Validator::load(Validator::default_path().as_deref()).unwrap();
        val.validate(&mut ps.dxil).expect("PS_T1MaterialDepth validate");

        // Root signature identical to runtime `T1MaterialDepthPipe`: 4x32-bit root constants, 0 samplers.
        let root_param = D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                    Num32BitValues: 4,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        };
        let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: 1,
            pParameters: &root_param,
            NumStaticSamplers: 0,
            pStaticSamplers: std::ptr::null(),
            Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED,
        };
        let root_sig: ID3D12RootSignature = unsafe {
            let mut blob = None;
            D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1_0, &mut blob, None)
                .expect("serialize RS");
            let blob = blob.unwrap();
            let bytes = std::slice::from_raw_parts(
                blob.GetBufferPointer().cast::<u8>(),
                blob.GetBufferSize(),
            );
            dev.CreateRootSignature(0, bytes).expect("CreateRootSignature")
        };

        let pso_desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(root_sig.clone())),
            VS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: vs_dxil.as_ptr().cast(),
                BytecodeLength: vs_dxil.len(),
            },
            PS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: ps.dxil.as_ptr().cast(),
                BytecodeLength: ps.dxil.len(),
            },
            BlendState: D3D12_BLEND_DESC {
                AlphaToCoverageEnable: FALSE,
                IndependentBlendEnable: FALSE,
                RenderTarget: [D3D12_RENDER_TARGET_BLEND_DESC::default(); 8],
            },
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                FrontCounterClockwise: FALSE,
                DepthClipEnable: FALSE,
                ..Default::default()
            },
            DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
                DepthEnable: TRUE,
                DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
                DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
                StencilEnable: FALSE,
                ..Default::default()
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 0,
            DSVFormat: DXGI_FORMAT_D24_UNORM_S8_UINT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let dump_iq = || -> Vec<String> {
            use windows::core::Interface;
            let mut msgs = Vec::new();
            if let Ok(iq) = dev.cast::<ID3D12InfoQueue>() {
                unsafe {
                    for i in 0..iq.GetNumStoredMessages() {
                        let mut len = 0usize;
                        let _ = iq.GetMessage(i, None, &mut len);
                        let mut buf = vec![0u64; len.div_ceil(8)];
                        let ptr = buf.as_mut_ptr().cast::<D3D12_MESSAGE>();
                        if iq.GetMessage(i, Some(ptr), &mut len).is_ok() {
                            let m = &*ptr;
                            let bytes = std::slice::from_raw_parts(
                                m.pDescription,
                                m.DescriptionByteLength.saturating_sub(1),
                            );
                            msgs.push(format!("[sev={}] {}", m.Severity.0, String::from_utf8_lossy(bytes)));
                        }
                    }
                    iq.ClearStoredMessages();
                }
            }
            msgs
        };

        let pso: ID3D12PipelineState = unsafe {
            let r = dev.CreateGraphicsPipelineState(&pso_desc);
            let mut rs_drop = pso_desc.pRootSignature;
            std::mem::ManuallyDrop::drop(&mut rs_drop);
            r.unwrap_or_else(|e| {
                let msgs = dump_iq();
                panic!("CreateGraphicsPipelineState failed: {e:?}\nInfoQueue:\n{}", msgs.join("\n"))
            })
        };

        // Command queue + allocator + list + fence.
        let queue: ID3D12CommandQueue = unsafe {
            dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
            .unwrap()
        };
        let alloc: ID3D12CommandAllocator =
            unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap() };
        let cl: ID3D12GraphicsCommandList = unsafe {
            dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
                .unwrap()
        };
        unsafe { cl.Close().unwrap() };
        let fence: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap() };
        let mut fence_val = 0u64;

        // Heaps: CBV/SRV/UAV (512 slots, shader-visible) + DSV (1 slot).
        let srv_heap: ID3D12DescriptorHeap = unsafe {
            dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 512,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap()
        };
        let srv_inc =
            unsafe { dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) };
        let srv_base = unsafe { srv_heap.GetCPUDescriptorHandleForHeapStart().ptr };
        let srv_handle = |slot: u32| D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: srv_base + (slot as usize) * (srv_inc as usize),
        };

        let dsv_heap: ID3D12DescriptorHeap = unsafe {
            dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_DSV,
                NumDescriptors: 1,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            })
            .unwrap()
        };
        let dsv_h = unsafe { dsv_heap.GetCPUDescriptorHandleForHeapStart() };

        // Target 16x16 D24_UNORM_S8_UINT DSV (`R24G8_TYPELESS`) + readback buffer.
        const W: u32 = 16;
        const H: u32 = 16;
        let default_hp = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let upload_hp = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let readback_hp = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };

        let dsv_tex: ID3D12Resource = unsafe {
            let mut r = None;
            dev.CreateCommittedResource(
                &default_hp,
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: W as u64,
                    Height: H,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_R24G8_TYPELESS,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
                    Alignment: 0,
                },
                D3D12_RESOURCE_STATE_DEPTH_WRITE,
                None,
                &mut r,
            )
            .unwrap();
            r.unwrap()
        };
        unsafe {
            dev.CreateDepthStencilView(
                &dsv_tex,
                Some(&D3D12_DEPTH_STENCIL_VIEW_DESC {
                    Format: DXGI_FORMAT_D24_UNORM_S8_UINT,
                    ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2D,
                    Flags: D3D12_DSV_FLAG_NONE,
                    Anonymous: D3D12_DEPTH_STENCIL_VIEW_DESC_0 {
                        Texture2D: D3D12_TEX2D_DSV { MipSlice: 0 },
                    },
                }),
                dsv_h,
            );
        }

        let make_buf = |hp: &D3D12_HEAP_PROPERTIES, size: u64, state: D3D12_RESOURCE_STATES| {
            let mut r: Option<ID3D12Resource> = None;
            unsafe {
                dev.CreateCommittedResource(
                    hp,
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: size,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        Format: DXGI_FORMAT_UNKNOWN,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        Flags: D3D12_RESOURCE_FLAG_NONE,
                        Alignment: 0,
                    },
                    state,
                    None,
                    &mut r,
                )
                .unwrap();
            }
            r.unwrap()
        };
        let make_tex2d = |w: u32, h: u32, fmt: DXGI_FORMAT| -> ID3D12Resource {
            let mut r: Option<ID3D12Resource> = None;
            unsafe {
                dev.CreateCommittedResource(
                    &default_hp,
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                        Width: w as u64,
                        Height: h,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        Format: fmt,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                        Flags: D3D12_RESOURCE_FLAG_NONE,
                        Alignment: 0,
                    },
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut r,
                )
                .unwrap();
            }
            r.unwrap()
        };

        // Helper to create 1-texel or WxH upload-initialized texture & bind SRV.
        let rb_buf = make_buf(&readback_hp, 16384, D3D12_RESOURCE_STATE_COPY_DEST);

        // Non-zero descriptor table bases to exercise `g_off` & `l_off` offsetting.
        const G_SLOT: u32 = 16;
        const L_SLOT: u32 = 300;
        const G_OFF: u32 = G_SLOT * 32;
        const L_OFF: u32 = L_SLOT * 32;

        // Allocate persistent raw upload buffers for all CBV/raw SRV slots (reused each scenario).
        let buf_g704 = make_buf(&upload_hp, 4096, D3D12_RESOURCE_STATE_GENERIC_READ);
        let buf_g768 = make_buf(&upload_hp, 4096, D3D12_RESOURCE_STATE_GENERIC_READ);
        let buf_g5664 = make_buf(&upload_hp, 4096, D3D12_RESOURCE_STATE_GENERIC_READ);
        let buf_g5696 = make_buf(&upload_hp, 4096, D3D12_RESOURCE_STATE_GENERIC_READ);
        let buf_g5792 = make_buf(&upload_hp, 4096, D3D12_RESOURCE_STATE_GENERIC_READ);
        let buf_g128 = make_buf(&upload_hp, 4096, D3D12_RESOURCE_STATE_GENERIC_READ);
        let buf_l0 = make_buf(&upload_hp, 4096, D3D12_RESOURCE_STATE_GENERIC_READ);
        let buf_l32 = make_buf(&upload_hp, 4096, D3D12_RESOURCE_STATE_GENERIC_READ);
        let buf_l352 = make_buf(&upload_hp, 4096, D3D12_RESOURCE_STATE_GENERIC_READ);
        let buf_l384 = make_buf(&upload_hp, 4096, D3D12_RESOURCE_STATE_GENERIC_READ);
        let buf_l416 = make_buf(&upload_hp, 4096, D3D12_RESOURCE_STATE_GENERIC_READ);

        let bind_raw_srv = |slot: u32, buf: &ID3D12Resource, bytes: u32| unsafe {
            dev.CreateShaderResourceView(
                buf,
                Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV {
                            FirstElement: 0,
                            NumElements: bytes / 4,
                            StructureByteStride: 0,
                            Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                        },
                    },
                }),
                srv_handle(slot),
            );
        };
        let bind_cbv = |slot: u32, buf: &ID3D12Resource, bytes: u32| unsafe {
            dev.CreateConstantBufferView(
                Some(&D3D12_CONSTANT_BUFFER_VIEW_DESC {
                    BufferLocation: buf.GetGPUVirtualAddress(),
                    SizeInBytes: (bytes + 255) & !255,
                }),
                srv_handle(slot),
            );
        };
        for &(slot, buf) in &[
            (G_SLOT + 704 / 32, &buf_g704),
            (G_SLOT + 768 / 32, &buf_g768),
            (L_SLOT + 0 / 32, &buf_l0),
            (L_SLOT + 32 / 32, &buf_l32),
        ] {
            bind_raw_srv(slot, buf, 4096);
        }
        for &(slot, buf) in &[
            (G_SLOT + 5664 / 32, &buf_g5664),
            (G_SLOT + 5696 / 32, &buf_g5696),
            (G_SLOT + 5792 / 32, &buf_g5792),
            (L_SLOT + 352 / 32, &buf_l352),
            (L_SLOT + 384 / 32, &buf_l384),
            (L_SLOT + 416 / 32, &buf_l416),
        ] {
            bind_cbv(slot, buf, 4096);
        }
        // Typed buffer SRV for GLOBAL+128 (`R32_FLOAT` raw-bit-loaded via `bufferLoad.f32`).
        unsafe {
            dev.CreateShaderResourceView(
                &buf_g128,
                Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_FLOAT,
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV {
                            FirstElement: 0,
                            NumElements: 1024,
                            StructureByteStride: 0,
                            Flags: D3D12_BUFFER_SRV_FLAG_NONE,
                        },
                    },
                }),
                srv_handle(G_SLOT + 128 / 32),
            );
        }

        // Textures: cull(1x1 R32_FLOAT), depth_a(16x16 R32_FLOAT), depth_b(16x16 R32_FLOAT),
        // gb0(16x16 R32G32B32A32_FLOAT), gb1(16x16 R32G32B32A32_FLOAT),
        // gb2(16x16 R32G32B32A32_FLOAT), shadow(16x1 R32_FLOAT), tile(16x16 R32_FLOAT).
        let tex_cull = make_tex2d(1, 1, DXGI_FORMAT_R32_FLOAT);
        let tex_depth_a = make_tex2d(W, H, DXGI_FORMAT_R32_FLOAT);
        let tex_depth_b = make_tex2d(W, H, DXGI_FORMAT_R32_FLOAT);
        let tex_gb0 = make_tex2d(W, H, DXGI_FORMAT_R32G32B32A32_FLOAT);
        let tex_gb1 = make_tex2d(W, H, DXGI_FORMAT_R32G32B32A32_FLOAT);
        let tex_gb2 = make_tex2d(W, H, DXGI_FORMAT_R32G32B32A32_FLOAT);
        let tex_shadow = make_tex2d(W, 1, DXGI_FORMAT_R32_FLOAT);
        let tex_tile = make_tex2d(W, H, DXGI_FORMAT_R32_FLOAT);

        let bind_tex2d_srv = |slot: u32, tex: &ID3D12Resource, fmt: DXGI_FORMAT| unsafe {
            dev.CreateShaderResourceView(
                tex,
                Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: fmt,
                    ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D12_TEX2D_SRV {
                            MipLevels: 1,
                            ..Default::default()
                        },
                    },
                }),
                srv_handle(slot),
            );
        };
        bind_tex2d_srv(G_SLOT + 1664 / 32, &tex_cull, DXGI_FORMAT_R32_FLOAT);
        bind_tex2d_srv(G_SLOT + 3520 / 32, &tex_depth_a, DXGI_FORMAT_R32_FLOAT);
        bind_tex2d_srv(G_SLOT + 3968 / 32, &tex_depth_b, DXGI_FORMAT_R32_FLOAT);
        bind_tex2d_srv(G_SLOT + 2336 / 32, &tex_gb0, DXGI_FORMAT_R32G32B32A32_FLOAT);
        bind_tex2d_srv(G_SLOT + 3488 / 32, &tex_gb1, DXGI_FORMAT_R32G32B32A32_FLOAT);
        bind_tex2d_srv(G_SLOT + 3008 / 32, &tex_gb2, DXGI_FORMAT_R32G32B32A32_FLOAT);
        bind_tex2d_srv(G_SLOT + 1952 / 32, &tex_shadow, DXGI_FORMAT_R32_FLOAT);
        bind_tex2d_srv(L_SLOT + 64 / 32, &tex_tile, DXGI_FORMAT_R32_FLOAT);

        let up_tex = make_buf(&upload_hp, 256 * 1024, D3D12_RESOURCE_STATE_GENERIC_READ);

        let base_case = RefInputs {
            cull_en: 0,
            cull_val: 0,
            depth_a: 0.5,
            depth_b: 0.5,
            mat_id: 3,
            gb1_a: 1.0,      // inv_gb1 = 0 -> wet_sat = 0
            h16_bits: 0x0000, // 0.0 -> wet_denom = 0.99609375
            shadow_bit: false,
            f1608: 1.0,       // >= ENV_HI -> env_a false
            f1612: 0.0,       // <= ENV_LO -> env_b false
            c0: 0.1,
            c1: 100.0,
            h_f: 1.0,
            s84: 1.0,
            d_min: 0.05,
            d_max: 5.0,       // lin_depth at depth_b=0.5 is ~0.2 -> in range
            p_raw: 18,
            prof_val: 0,
            tile_sz: 8,
            tile_val: 0x3F80_0000, // non-zero f32 bit pattern (1.0f)
            f1624: 0.0,
            f140: 2.0,
            v300: [0.5, 0.0, 0.0, 0.0],
            v280: 0,
            buf128_val: 0x3F80_0001, // bit 0 = 1 (normal float, no denorm flush)
            var_en: true,
        };

        let scenarios: Vec<(&str, RefInputs)> = vec![
            ("sky_both_zero", RefInputs { depth_a: 0.0, depth_b: 0.0, ..base_case }),
            ("cull_masked", RefInputs { cull_en: 1, cull_val: 0x3F80_0000, ..base_case }),
            ("cull_disabled", RefInputs { cull_en: 0, cull_val: 0x3F80_0000, ..base_case }),
            ("std_mat3_var_on", base_case),
            ("std_mat3_var_off", RefInputs { var_en: false, ..base_case }),
            ("std_mat3_wet", RefInputs { gb1_a: 0.5, ..base_case }),
            ("bit10_mat21_dry", RefInputs { mat_id: 21, ..base_case }),
            ("shadow_mat3", RefInputs { shadow_bit: true, ..base_case }),
            ("env_a_mat3_var_off", RefInputs { f1608: 0.0, var_en: false, ..base_case }),
            ("env_a_bit4_mat5", RefInputs { f1608: 0.0, mat_id: 5, var_en: false, ..base_case }),
            ("env_b_bit4_mat27_sh", RefInputs { f1612: 0.5, mat_id: 27, shadow_bit: true, ..base_case }),
            ("bit12_mat8_in_range", RefInputs { mat_id: 8, ..base_case }),
            ("bit12_mat8_too_near", RefInputs { mat_id: 8, d_min: 1.0, d_max: 5.0, ..base_case }),
            ("bit12_mat17_too_far", RefInputs { mat_id: 17, d_min: 0.01, d_max: 0.1, ..base_case }),
            ("sss_mat26_shadow", RefInputs { mat_id: 26, shadow_bit: true, ..base_case }),
            ("sss_mat26_wet_prof1", RefInputs { mat_id: 26, gb1_a: 0.4, prof_val: 1, ..base_case }),
            ("sss_mat27_wet_prof1_masked", RefInputs { mat_id: 27, gb1_a: 0.4, prof_val: 1, ..base_case }),
            ("sss_mat26_wet_low_prof1", RefInputs { mat_id: 26, gb1_a: 0.85, prof_val: 1, ..base_case }),
            ("sss_mat26_tile0_f1624", RefInputs { mat_id: 26, tile_val: 0, f1624: 1.0, ..base_case }),
            ("sss_mat26_tile0_i140", RefInputs { mat_id: 26, tile_val: 0, f140: 0.0, ..base_case }),
            ("sss_mat26_tile0_v300", RefInputs { mat_id: 26, tile_val: 0, v300: [0.0; 4], ..base_case }),
            ("sss_mat26_tile0_buf128_bit0_0", RefInputs { mat_id: 26, tile_val: 0, v280: 1, buf128_val: 0x3F80_0000, ..base_case }),
            ("sss_mat26_tile0_buf128_bit0_1", RefInputs { mat_id: 26, tile_val: 0, v280: 1, buf128_val: 0x3F80_0001, ..base_case }),
            ("sss_mat26_tilesz0_f1624", RefInputs { mat_id: 26, tile_sz: 0, f1624: 1.0, ..base_case }),
            ("asym_sky1a_nosimp", RefInputs { depth_a: 0.0, depth_b: 0.5, ..base_case }),
            ("asym_sky1a_env_simp", RefInputs { depth_a: 0.0, depth_b: 0.5, f1608: 0.0, ..base_case }),
        ];

        let mut tex_in_srv = false;
        let write_u32 = |buf: &ID3D12Resource, off: usize, val: u32| unsafe {
            let mut p = std::ptr::null_mut();
            buf.Map(0, None, Some(&mut p)).unwrap();
            *(p as *mut u8).add(off).cast::<u32>() = val;
            buf.Unmap(0, None);
        };
        let zero_buf = |buf: &ID3D12Resource, len: usize| unsafe {
            let mut p = std::ptr::null_mut();
            buf.Map(0, None, Some(&mut p)).unwrap();
            std::ptr::write_bytes(p as *mut u8, 0, len);
            buf.Unmap(0, None);
        };

        for (name, sc) in &scenarios {
            for b in [
                &buf_g704, &buf_g768, &buf_g5664, &buf_g5696, &buf_g5792, &buf_g128, &buf_l0,
                &buf_l32, &buf_l352, &buf_l384, &buf_l416,
            ] {
                zero_buf(b, 4096);
            }
            write_u32(&buf_g5664, 2520, sc.cull_en);
            write_u32(&buf_g5696, 60, if sc.var_en { 2 } else { 0 });
            write_u32(&buf_g704, 504, (sc.h16_bits as u32) << 16);
            write_u32(&buf_g768, 900, W);
            write_u32(&buf_g768, 904, 1);
            write_u32(&buf_g768, 1304, sc.tile_sz);
            write_u32(&buf_g768, 1608, sc.f1608.to_bits());
            write_u32(&buf_g768, 1612, sc.f1612.to_bits());
            write_u32(&buf_g768, 1624, sc.f1624.to_bits());
            write_u32(&buf_g768, 1640, sc.d_min.to_bits());
            write_u32(&buf_g768, 1648, sc.d_max.to_bits());
            // Profile table `GLOBAL+5792`: populate ONLY the expected masked/unmasked index to verify `bit4` masking!
            let eff_p_idx = if ((MAT_BIT4_MASK >> (sc.mat_id & 31)) & 1) != 0 {
                sc.p_raw & 15
            } else {
                sc.p_raw
            };
            let p_boff = ((eff_p_idx * 3 + 2) << 4) + 4;
            write_u32(&buf_g5792, p_boff as usize, sc.prof_val);
            // `GLOBAL+128` tile index for 16x16 framebuffer (tx=1, ty=1, plane_sz=1 -> idx = 0 + 0 + 2 = 2).
            write_u32(&buf_g128, 2 * 4, sc.buf128_val);

            write_u32(&buf_l32, 52, sc.c0.to_bits());
            write_u32(&buf_l32, 56, sc.c1.to_bits());
            write_u32(&buf_l32, 68, (W as f32).to_bits());
            write_u32(&buf_l32, 72, sc.h_f.to_bits());
            write_u32(&buf_l384, 84, sc.s84.to_bits());
            write_u32(&buf_l352, 140, sc.f140.to_bits());
            for (k, &vf) in sc.v300.iter().enumerate() {
                write_u32(&buf_l0, 300 + k * 4, vf.to_bits());
            }
            write_u32(&buf_l416, 280, sc.v280);

            // Stage texture payloads into `up_tex` at 256-byte row pitch.
            let mut up_ptr = std::ptr::null_mut();
            unsafe { up_tex.Map(0, None, Some(&mut up_ptr)).unwrap() };
            let up_slice = unsafe { std::slice::from_raw_parts_mut(up_ptr as *mut u8, 256 * 1024) };
            let mut off = 0usize;
            fn stage_r32(up_slice: &mut [u8], off: &mut usize, w: u32, h: u32, val_bits: u32) -> usize {
                *off = (*off + 511) & !511;
                let base = *off;
                for y in 0..h as usize {
                    for x in 0..w as usize {
                        let p = base + y * 256 + x * 4;
                        up_slice[p..p + 4].copy_from_slice(&val_bits.to_le_bytes());
                    }
                }
                *off += (h as usize) * 256;
                base
            }
            fn stage_rgba32f(up_slice: &mut [u8], off: &mut usize, w: u32, h: u32, a: f32) -> usize {
                *off = (*off + 511) & !511;
                let base = *off;
                let ab = a.to_le_bytes();
                for y in 0..h as usize {
                    for x in 0..w as usize {
                        let p = base + y * 256 + x * 16;
                        up_slice[p..p + 12].fill(0);
                        up_slice[p + 12..p + 16].copy_from_slice(&ab);
                    }
                }
                *off += (h as usize) * 256;
                base
            }

            let off_cull = stage_r32(up_slice, &mut off, 1, 1, sc.cull_val);
            let off_da = stage_r32(up_slice, &mut off, W, H, sc.depth_a.to_bits());
            let off_db = stage_r32(up_slice, &mut off, W, H, sc.depth_b.to_bits());
            let off_gb0 = stage_rgba32f(up_slice, &mut off, W, H, (sc.mat_id as f32 + 0.1) / 255.0);
            let off_gb1 = stage_rgba32f(up_slice, &mut off, W, H, sc.gb1_a);
            let off_gb2 = stage_rgba32f(up_slice, &mut off, W, H, (sc.p_raw as f32 + 0.1) / 255.0);
            // Set all 16 vertical bits when `shadow_bit` is true (`0x3F80_FFFF` has low 16 bits = 0xFFFF and normal exponent).
            let sh_bits = if sc.shadow_bit { 0x3F80_FFFFu32 } else { 0x3F80_0000u32 };
            let off_sh = stage_r32(up_slice, &mut off, W, 1, sh_bits);
            let off_tile = stage_r32(up_slice, &mut off, W, H, sc.tile_val);
            unsafe { up_tex.Unmap(0, None) };

            unsafe {
                alloc.Reset().unwrap();
                cl.Reset(&alloc, None).unwrap();

                let all_tex: [(&ID3D12Resource, u32, u32, DXGI_FORMAT, usize); 8] = [
                    (&tex_cull, 1, 1, DXGI_FORMAT_R32_FLOAT, off_cull),
                    (&tex_depth_a, W, H, DXGI_FORMAT_R32_FLOAT, off_da),
                    (&tex_depth_b, W, H, DXGI_FORMAT_R32_FLOAT, off_db),
                    (&tex_gb0, W, H, DXGI_FORMAT_R32G32B32A32_FLOAT, off_gb0),
                    (&tex_gb1, W, H, DXGI_FORMAT_R32G32B32A32_FLOAT, off_gb1),
                    (&tex_gb2, W, H, DXGI_FORMAT_R32G32B32A32_FLOAT, off_gb2),
                    (&tex_shadow, W, 1, DXGI_FORMAT_R32_FLOAT, off_sh),
                    (&tex_tile, W, H, DXGI_FORMAT_R32_FLOAT, off_tile),
                ];

                if tex_in_srv {
                    let bars: Vec<D3D12_RESOURCE_BARRIER> = all_tex
                        .iter()
                        .map(|(r, ..)| D3D12_RESOURCE_BARRIER {
                            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                Transition: std::mem::ManuallyDrop::new(
                                    D3D12_RESOURCE_TRANSITION_BARRIER {
                                        pResource: std::mem::ManuallyDrop::new(Some((*r).clone())),
                                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                        StateBefore: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                                        StateAfter: D3D12_RESOURCE_STATE_COPY_DEST,
                                    },
                                ),
                            },
                        })
                        .collect();
                    cl.ResourceBarrier(&bars);
                    for mut b in bars {
                        std::mem::ManuallyDrop::drop(&mut (*b.Anonymous.Transition).pResource);
                    }
                }

                for &(res, tw, th, fmt, uoff) in &all_tex {
                    let dst = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::ManuallyDrop::new(Some(res.clone())),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                    };
                    let src = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::ManuallyDrop::new(Some(up_tex.clone())),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                                Offset: uoff as u64,
                                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                    Format: fmt,
                                    Width: tw,
                                    Height: th,
                                    Depth: 1,
                                    RowPitch: 256,
                                },
                            },
                        },
                    };
                    cl.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
                    let mut d_drop = dst.pResource;
                    let mut s_drop = src.pResource;
                    std::mem::ManuallyDrop::drop(&mut d_drop);
                    std::mem::ManuallyDrop::drop(&mut s_drop);
                }

                let to_srv: Vec<D3D12_RESOURCE_BARRIER> = all_tex
                    .iter()
                    .map(|(r, ..)| D3D12_RESOURCE_BARRIER {
                        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                        Anonymous: D3D12_RESOURCE_BARRIER_0 {
                            Transition: std::mem::ManuallyDrop::new(
                                D3D12_RESOURCE_TRANSITION_BARRIER {
                                    pResource: std::mem::ManuallyDrop::new(Some((*r).clone())),
                                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                    StateBefore: D3D12_RESOURCE_STATE_COPY_DEST,
                                    StateAfter: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                                },
                            ),
                        },
                    })
                    .collect();
                cl.ResourceBarrier(&to_srv);
                for mut b in to_srv {
                    std::mem::ManuallyDrop::drop(&mut (*b.Anonymous.Transition).pResource);
                }
                tex_in_srv = true;

                // Clear DSV to distinctive sentinel `0.42f` so any unwritten pixel fails immediately.
                cl.ClearDepthStencilView(dsv_h, D3D12_CLEAR_FLAG_DEPTH, 0.42, 0, None);
                cl.SetDescriptorHeaps(&[Some(srv_heap.clone())]);
                cl.SetGraphicsRootSignature(&root_sig);
                cl.SetPipelineState(&pso);
                let c0 = [G_OFF, L_OFF, 0u32, 0u32];
                cl.SetGraphicsRoot32BitConstants(0, 4, c0.as_ptr().cast(), 0);
                cl.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                cl.RSSetViewports(&[D3D12_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: W as f32,
                    Height: H as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]);
                cl.RSSetScissorRects(&[RECT {
                    left: 0,
                    top: 0,
                    right: W as i32,
                    bottom: H as i32,
                }]);
                cl.OMSetRenderTargets(0, None, false, Some(&dsv_h));
                cl.DrawInstanced(3, 1, 0, 0);
                cl.OMSetRenderTargets(0, None, false, None);

                let to_copy = D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                            pResource: std::mem::ManuallyDrop::new(Some(dsv_tex.clone())),
                            Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                            StateBefore: D3D12_RESOURCE_STATE_DEPTH_WRITE,
                            StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                        }),
                    },
                };
                cl.ResourceBarrier(&[to_copy]);

                let mut ds_fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
                dev.GetCopyableFootprints(
                    &dsv_tex.GetDesc(),
                    0,
                    1,
                    0,
                    Some(&mut ds_fp),
                    None,
                    None,
                    None,
                );
                let dst_rb = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::ManuallyDrop::new(Some(rb_buf.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: ds_fp,
                    },
                };
                let src_ds = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::ManuallyDrop::new(Some(dsv_tex.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                cl.CopyTextureRegion(&dst_rb, 0, 0, 0, &src_ds, None);
                let mut d_drop = dst_rb.pResource;
                let mut s_drop = src_ds.pResource;
                std::mem::ManuallyDrop::drop(&mut d_drop);
                std::mem::ManuallyDrop::drop(&mut s_drop);

                let to_dw = D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                            pResource: std::mem::ManuallyDrop::new(Some(dsv_tex.clone())),
                            Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                            StateBefore: D3D12_RESOURCE_STATE_COPY_SOURCE,
                            StateAfter: D3D12_RESOURCE_STATE_DEPTH_WRITE,
                        }),
                    },
                };
                cl.ResourceBarrier(&[to_dw]);
                cl.Close().unwrap_or_else(|e| {
                    let msgs = dump_iq();
                    panic!("cl.Close() failed in `{name}`: {e:?}\nInfoQueue:\n{}", msgs.join("\n"));
                });

                let lists = [Some(cl.clone().into())];
                queue.ExecuteCommandLists(&lists);
                fence_val += 1;
                queue.Signal(&fence, fence_val).unwrap();
                while fence.GetCompletedValue() < fence_val {
                    std::thread::yield_now();
                }

                let mut rb_ptr = std::ptr::null_mut();
                rb_buf.Map(0, None, Some(&mut rb_ptr)).unwrap();
                let exp = ref_expected_d24(sc);
                let pitch = ds_fp.Footprint.RowPitch as usize;
                for y in 0..H as usize {
                    for x in 0..W as usize {
                        let raw = *(rb_ptr as *const u8).add(y * pitch + x * 4).cast::<u32>();
                        let got = raw & 0x00FF_FFFF;
                        assert_eq!(
                            got, exp,
                            "scenario `{name}` pixel ({x},{y}): got D24={got:#08x} ({:.6}), expected {exp:#08x} ({:.6})",
                            got as f64 / 16777215.0,
                            exp as f64 / 16777215.0,
                        );
                    }
                }
                rb_buf.Unmap(0, None);
            }
        }
        let iq_msgs = dump_iq();
        let errors: Vec<&String> = iq_msgs
            .iter()
            .filter(|m| m.starts_with("[sev=0]") || m.starts_with("[sev=1]"))
            .collect();
        assert!(
            errors.is_empty(),
            "D3D12 Debug Layer reported {} errors/corruptions:\n{}",
            errors.len(),
            errors.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n")
        );
    }
}
