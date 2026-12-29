//! Build-time EXE patches for `global_illumination_quality = 3` (Full-Resolution RT Specular
//! Reflections, `sr_width == full_width`).
//!
//! 1. **Fix #1 (Root Cause A — `CS_SpatialFilter_Std` / `CS_SpatialFilter` in `0x03597640`)**:
//!    - `0x03597a4a`: Select full-res tile list `[0x0876e710 + r14*16]` (`0x0876e710` Std /
//!      `0x0876e720` Full) when `0x055beff0()` (`is_sr_half_res`) returns `0` (`gi = 3`), and
//!      keep half-res `[r12 + r14*8]` (`0x0876e750` / `0x0876e758`) when `1` (`gi = 0..2`).
//!    - `0x03597c05`: Dispatch `SR_buf_C` (`0x0876e6f8`) at `+0x40 / +0x60` (`4 * tiles`, full-res)
//!      when `is_sr_half_res() == 0`, and keep `+0x00 / +0x20` (`tiles`, half-res) when `1`.

//! 2. **Fix #3 (Secondary 1 — `sr_prepare_frame_constants` `0x0358ebd9..0x0358ec8b` Div-by-Zero)**:
//!    The last 3 linear ramps (`[0x0876e160/64]`, `[0x0876e170/74]`, `[0x0876e180/84]`) lack the
//!    `if (a >= b) a = b + (-1e-5f)` guard present on the first 5 ramps (`0x0358eb26..0x0358eb44`).
//!    At `gi = 3`, `a == b == 1.0f` causes `b - a == 0.0f` -> `vrcpps` + Newton-Raphson produces
//!    `(NaN, NaN)` in `b17[0xD0/0xE0/0xF0]`, breaking `CS_RayBudgeting_Cull_RayBinning`.
//!    Guard all 3 ramps identically using RAGE's own `-1e-5f` constant (`0x05fc6fb0`).

//! 3. **Fix #4 (Secondary 2 — `SR_buf_B + 0x20 / + 0x60` >65,535 Mode A Dual-Slot Folding)**:
//!    At 1440p `gi = 3`, `SR_buf_B + 0x20` (`8 * tiles`) reaches `115,200 > 65,535`. Shift all 4
//!    call sites from `or reg, 0x20` (`+0x20` full-res / `+0x60` half-res) to `or reg, 0x30`
//!    (`+0x30` / `+0x70`, Mode A dual-slot `(ceil(N/4), 4, 1)`), paired with folded consumers.
//!
//! 4. **Fix #5 (Water Reflection Full-Res `0x004d75e5`)**:
//!    Layer 2 (Water) in `0x004d6570` previously fell through to half-res 2×2 upscaler
//!    `CS_TemporalResolve2_Water` (`47601715`) whenever `[0x06b4df59] != 0`, even when `gi = 3`
//!    (`is_sr_half_res() == 0`). Route Layer 2 to RAGE's native 1:1 full-res
//!    `CS_TemporalResolve1_Water` (`eax = 0x0f`, `cdbeec94`, already LDS 12×12 + Mode A folded
//!    `SR_buf_B_1 + 0x10`) when `is_sr_half_res() == 0`, keeping `gi = 0..2` bit-exact.
//!
//! 5. **Fix #6 (Destroy Double-Free Guard `0x0358d4a6` in `0x0358d170`)**:
//!    At SR target creation (`0x01eece61..0x01eece96`), `sr_width >= full_width` aliases
//!    `0x0876e680[i] -> 0x0876e640[i]` and `0x0876e6a0[i] -> 0x0876e660[i]`, but `0x0358d170`
//!    unconditionally frees all four slots. Guard `0x0358d4a6..0x0358d4d1` so aliased slots are
//!    nulled without freeing and freed exactly once by the second pass (`0x0358d4d1..0x0358d508`).

use crate::{FnPatchSpec, PatchAction};
use anyhow::{Result, bail};

const RVA_IS_SR_HALF_RES: u32 = 0x055b_eff0;
const RVA_SR_TILE_FULL_BASE: u32 = 0x0876_e710; // [0x0876e710]=Std, [0x0876e720]=Full (stride 16)
const RVA_SR_BUF_C_PTR: u32 = 0x0876_e6f8;
const RVA_NEG_1E_5: u32 = 0x05fc_6fb0; // f32(-1e-5f) = 0xb727c5ac (used at 0x0358e74d)
const RVA_SR_RAMP2_A: u32 = 0x0876_e170;
const RVA_SR_RAMP2_B: u32 = 0x0876_e174;
const RVA_SR_RAMP3_A: u32 = 0x0876_e180;
const RVA_SR_RAMP3_B: u32 = 0x0876_e184;
const RVA_CONST_0_01: u32 = 0x06b4_dfa0; // f32(0.01f) loaded at 0x0358ec76 for code after 0x0358ec8b
const RVA_WATER_HALF_RES_FLAG: u32 = 0x06b4_df59; // byte flag gating CS_TemporalResolve2_Water vs 1_Water
const RVA_SR_FULL_BUF_0X680: u32 = 0x0876_e680; // full-res SR buffer array aliased into 0x0876e640 under gi=3
const RVA_FREE_SR_VIEW: u32 = 0x01b7_8860; // frees [0x0876e660+i] / [0x0876e6a0+i]
const RVA_FREE_SR_BUF: u32 = 0x04fa_f600; // frees [0x0876e640+i] / [0x0876e680+i]

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gi3FullResSrStub {
    /// `0x03597a4a`: select full-res tile list `[0x0876e710 + r14*16]` when `!is_sr_half_res()`.
    SpatialFilterTileList,
    /// `0x03597c05`: select `SR_buf_C` `+0x40/+0x60` when `!is_sr_half_res()`.
    SpatialFilterDispatch,
    /// `0x0358ebd9`: add `if (a >= b) a = b - 1e-5f` guard to the 3 unguarded SR ramps.
    SrRampGuard,
    /// `0x004d75e5`: route Water (Layer 2) to `CS_TemporalResolve1_Water` (`0x0f`) when `!is_sr_half_res()`.
    WaterTemporalResolveFullRes,
    /// `0x0358d4a6`: skip duplicate frees of aliased `0x0876e660/6a0` and `0x0876e640/680` under `gi=3`.
    SrDestroyAliasGuard,
}

struct Asm {
    base_rva: u32,
    buf: Vec<u8>,
    labels: Vec<Option<usize>>,
    rel32_fixups: Vec<(usize, usize)>,
}

impl Asm {
    fn new(base_rva: u32) -> Self {
        Self {
            base_rva,
            buf: Vec::with_capacity(96),
            labels: Vec::new(),
            rel32_fixups: Vec::new(),
        }
    }
    fn cur_rva(&self) -> u32 {
        self.base_rva + self.buf.len() as u32
    }
    fn new_label(&mut self) -> usize {
        let id = self.labels.len();
        self.labels.push(None);
        id
    }
    fn bind(&mut self, label: usize) {
        assert!(self.labels[label].is_none());
        self.labels[label] = Some(self.buf.len());
    }
    fn emit(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }
    fn emit_rip_rva(&mut self, prefix: &[u8], target_rva: u32) -> Result<()> {
        self.buf.extend_from_slice(prefix);
        let next_rva = self.cur_rva() + 4;
        let disp = i32::try_from(i64::from(target_rva) - i64::from(next_rva))?;
        self.buf.extend_from_slice(&disp.to_le_bytes());
        Ok(())
    }
    fn jmp(&mut self, label: usize) {
        self.buf.push(0xE9);
        let off = self.buf.len();
        self.buf.extend_from_slice(&0i32.to_le_bytes());
        self.rel32_fixups.push((off, label));
    }
    fn jz(&mut self, label: usize) {
        self.buf.extend_from_slice(&[0x0F, 0x84]);
        let off = self.buf.len();
        self.buf.extend_from_slice(&0i32.to_le_bytes());
        self.rel32_fixups.push((off, label));
    }
    fn jnz(&mut self, label: usize) {
        self.buf.extend_from_slice(&[0x0F, 0x85]);
        let off = self.buf.len();
        self.buf.extend_from_slice(&0i32.to_le_bytes());
        self.rel32_fixups.push((off, label));
    }
    fn jb(&mut self, label: usize) {
        self.buf.extend_from_slice(&[0x0F, 0x82]);
        let off = self.buf.len();
        self.buf.extend_from_slice(&0i32.to_le_bytes());
        self.rel32_fixups.push((off, label));
    }
    fn call_rva(&mut self, target_rva: u32) -> Result<()> {
        self.emit_rip_rva(&[0xE8], target_rva)
    }
    fn jmp_rva(&mut self, target_rva: u32) -> Result<()> {
        self.emit_rip_rva(&[0xE9], target_rva)
    }
    fn finish(mut self) -> Result<Vec<u8>> {
        for (off, lbl) in self.rel32_fixups {
            let Some(target) = self.labels[lbl] else {
                bail!("gi3_fullres_sr asm unbound label {lbl}");
            };
            let rel = i32::try_from(target as i64 - (off as i64 + 4))?;
            self.buf[off..off + 4].copy_from_slice(&rel.to_le_bytes());
        }
        Ok(self.buf)
    }
}

pub(crate) const GI3_FULLRES_SR_PATCHES: &[FnPatchSpec] = &[
    // Fix #1a: `0x03597a4a` in `0x03597640` (`CS_SpatialFilter_Std` / `CS_SpatialFilter`):
    // Choose full-res tile list `[0x0876e710 + r14*16]` when `!is_sr_half_res()`, else `[r12 + r14*8]`.
    FnPatchSpec {
        label: "gi3_sr_sf_tilelist_0x3597a4a",
        phase: "GI3-SR",
        rva: 0x0359_7a4a,
        // 0x03597a4a: mov rax, [r12 + r14*8]; mov r15d, edx; shr r15d, 2 (11B -> resume 0x03597a55)
        expected: &[0x4b, 0x8b, 0x04, 0xf4, 0x41, 0x89, 0xd7, 0x41, 0xc1, 0xef, 0x02],
        action: PatchAction::PcGi3FullResSr(Gi3FullResSrStub::SpatialFilterTileList),
    },
    // Fix #1b: `0x03597c05` in `0x03597640` (`CS_SpatialFilter_Std` / `CS_SpatialFilter`):
    // Dispatch `SR_buf_C` (`0x0876e6f8`) at `(r14<<5) | 0x40` when `!is_sr_half_res()`, else `r14<<5`.
    FnPatchSpec {
        label: "gi3_sr_sf_dispatch_0x3597c05",
        phase: "GI3-SR",
        rva: 0x0359_7c05,
        // 0x03597c05: mov rdx, [rip+0x51d6aec]; shl r14d, 5; mov rcx, rsi;
        //             mov byte ptr [rsi+0x121a4], 1; mov r8d, r14d (24B -> resume 0x03597c1d)
        expected: &[
            0x48, 0x8b, 0x15, 0xec, 0x6a, 0x1d, 0x05, 0x41, 0xc1, 0xe6, 0x05, 0x48, 0x89, 0xf1,
            0xc6, 0x86, 0xa4, 0x21, 0x01, 0x00, 0x01, 0x45, 0x89, 0xf0,
        ],
        action: PatchAction::PcGi3FullResSr(Gi3FullResSrStub::SpatialFilterDispatch),
    },
    // Fix #3: `0x0358ebd9..0x0358ec8b` in `sr_prepare_frame_constants`:
    // Guard all 3 linear ramps (`[0x0876e160/64]`, `[0x0876e170/74]`, `[0x0876e180/84]`) with
    // `if (a >= b) a = b + (-1e-5f)` before `1/(b - a)` reciprocal Newton-Raphson.
    FnPatchSpec {
        label: "gi3_sr_ramp_guard_0x358ebd9",
        phase: "GI3-SR",
        rva: 0x0358_ebd9,
        expected: &[
            0xc5, 0xf0, 0x57, 0xd8, 0xc5, 0xea, 0x5c, 0xc9, 0xc4, 0xe3, 0x59, 0x21, 0xdb, 0x10,
            0xc4, 0xe2, 0x79, 0x18, 0xc9, 0xc5, 0xf8, 0x53, 0xd1, 0xc4, 0xe2, 0x69, 0xaa, 0xcf,
            0xc4, 0xe2, 0x69, 0x9c, 0xca, 0xc5, 0xfa, 0x10, 0x15, 0x6e, 0xf5, 0x1d, 0x05, 0xc5,
            0xf0, 0x59, 0xcb, 0xc5, 0xfa, 0x10, 0x1d, 0x66, 0xf5, 0x1d, 0x05, 0xc5, 0xe8, 0x57,
            0xe8, 0xc5, 0xf8, 0x29, 0x8c, 0x24, 0x00, 0x01, 0x00, 0x00, 0xc5, 0xfa, 0x10, 0x0d,
            0x5d, 0xf5, 0x1d, 0x05, 0xc4, 0xe3, 0x59, 0x21, 0xed, 0x10, 0xc5, 0xe2, 0x5c, 0xd2,
            0xc4, 0xe2, 0x79, 0x18, 0xd2, 0xc5, 0xf8, 0x53, 0xda, 0xc4, 0xe2, 0x61, 0xaa, 0xd7,
            0xc4, 0xe2, 0x61, 0x9c, 0xd3, 0xc5, 0xf0, 0x57, 0xd8, 0xc4, 0xe3, 0x59, 0x21, 0xdb,
            0x10, 0xc5, 0xe8, 0x59, 0xd5, 0xc5, 0xf8, 0x29, 0x94, 0x24, 0x10, 0x01, 0x00, 0x00,
            0xc5, 0xfa, 0x10, 0x15, 0x25, 0xf5, 0x1d, 0x05, 0xc5, 0xea, 0x5c, 0xc9, 0xc4, 0xe2,
            0x79, 0x18, 0xc9, 0xc5, 0xf8, 0x53, 0xd1, 0xc4, 0xe2, 0x69, 0xaa, 0xcf, 0xc4, 0xe2,
            0x69, 0x9c, 0xca, 0xc5, 0xfa, 0x10, 0x15, 0x22, 0xf3, 0x5b, 0x03, 0xc5, 0xf0, 0x59,
            0xcb, 0xc5, 0xf8, 0x29, 0x8c, 0x24, 0x20, 0x01, 0x00, 0x00,
        ],
        action: PatchAction::PcGi3FullResSr(Gi3FullResSrStub::SrRampGuard),
    },
    // Fix #4 (4 sites): `SR_buf_B +0x20/+0x60` -> `+0x30/+0x70` Mode A folded indirect args.
    // Site 1 (`0x0359409a`): `CS_RaytraceVBuffer_ShaderBinning{,_WithFar}` (`a3d7a44a`, `8f62b5d5`).
    FnPatchSpec {
        label: "gi3_sr_bufb20_site1_0x359409a",
        phase: "GI3-SR",
        rva: 0x0359_409a,
        expected: &[0x41, 0x83, 0xc8, 0x20], // or r8d, 0x20
        action: PatchAction::RawBytes(&[0x41, 0x83, 0xc8, 0x30]), // or r8d, 0x30
    },
    // Site 2 (`0x035949f3`): `CS_ResolveVBuffer` (`1376d37a`).
    FnPatchSpec {
        label: "gi3_sr_bufb20_site2_0x35949f3",
        phase: "GI3-SR",
        rva: 0x0359_49f3,
        expected: &[0x41, 0x83, 0xc8, 0x20], // or r8d, 0x20
        action: PatchAction::RawBytes(&[0x41, 0x83, 0xc8, 0x30]), // or r8d, 0x30
    },
    // Site 3 (`0x03595da1`): `CS_ResolveGBuffer_{Opaque,Alpha,Water}` (`e05f95f4`, `e165fd06`, `003252d6`).
    FnPatchSpec {
        label: "gi3_sr_bufb20_site3_0x3595da1",
        phase: "GI3-SR",
        rva: 0x0359_5da1,
        expected: &[0x41, 0x83, 0xc8, 0x20], // or r8d, 0x20
        action: PatchAction::RawBytes(&[0x41, 0x83, 0xc8, 0x30]), // or r8d, 0x30
    },
    // Site 4 (`0x0359a11e` -> `0x0326e5d0`): `CS_GenerateShaderBins_Tiled` (`b53acd33`, sole caller).
    FnPatchSpec {
        label: "gi3_sr_bufb20_site4_0x359a11e",
        phase: "GI3-SR",
        rva: 0x0359_a11e,
        expected: &[0x83, 0xc8, 0x20], // or eax, 0x20
        action: PatchAction::RawBytes(&[0x83, 0xc8, 0x30]), // or eax, 0x30
    },
    // Fix #5: `0x004d75e5` in `0x004d6570` (Layer 2 Water TemporalResolve dispatch):
    // When `!is_sr_half_res()` (`gi = 3`), take `eax = 0x0f` (`CS_TemporalResolve1_Water`, `cdbeec94`)
    // instead of half-res 2x2 upscaler `CS_TemporalResolve2_Water` (`47601715`).
    FnPatchSpec {
        label: "gi3_sr_water_tr1_0x4d75e5",
        phase: "GI3-SR",
        rva: 0x004d_75e5,
        // 0x004d75e5: cmp byte ptr [0x06b4df59], 0; mov eax, 0xf; je 0x4d7752 (18B -> fallthrough 0x004d75f7)
        expected: &[
            0x80, 0x3d, 0x6d, 0x69, 0x67, 0x06, 0x00, 0xb8, 0x0f, 0x00, 0x00, 0x00, 0x0f, 0x84,
            0x5b, 0x01, 0x00, 0x00,
        ],
        action: PatchAction::PcGi3FullResSr(Gi3FullResSrStub::WaterTemporalResolveFullRes),
    },
    // Fix #6: `0x0358d4a6` in `0x0358d170` (SR target destroy loop):
    // Under `gi = 3`, `0x01eece61..0x01eece96` aliases `[0x0876e680+i] -> [0x0876e640+i]` and
    // `[0x0876e6a0+i] -> [0x0876e660+i]`. Skip freeing aliased entries in the first pair so the
    // second pair (`0x0358d4d1..0x0358d508`) frees each underlying object exactly once.
    FnPatchSpec {
        label: "gi3_sr_destroy_alias_guard_0x358d4a6",
        phase: "GI3-SR",
        rva: 0x0358_d4a6,
        expected: &[
            0x48, 0x85, 0xc9, 0x74, 0x0e, 0xe8, 0xb0, 0xb3, 0x5e, 0xfe, 0x4a, 0xc7, 0x44, 0x2f,
            0x18, 0x00, 0x00, 0x00, 0x00, 0x4a, 0x8b, 0x4c, 0x37, 0x18, 0x48, 0x85, 0xc9, 0x74,
            0x0e, 0xe8, 0x38, 0x21, 0xa2, 0x01, 0x4a, 0xc7, 0x44, 0x37, 0x18, 0x00, 0x00, 0x00,
            0x00,
        ],
        action: PatchAction::PcGi3FullResSr(Gi3FullResSrStub::SrDestroyAliasGuard),
    },
];

pub(crate) fn emit_gi3_fullres_sr_stub(stub_rva: u32, kind: Gi3FullResSrStub) -> Result<Vec<u8>> {
    let mut a = Asm::new(stub_rva);
    match kind {
        Gi3FullResSrStub::SpatialFilterTileList => {
            let lbl_half = a.new_label();
            let lbl_done = a.new_label();
            // Inside `0x03597640`, rsp % 16 == 0. Save live `rdx` (`word[0x0876ea60]`) and reserve
            // 0x28 bytes (8 + 0x28 = 0x30 keeps 16B stack alignment + 32B Win64 shadow space).
            a.emit(&[0x52]); // push rdx
            a.emit(&[0x48, 0x83, 0xec, 0x28]); // sub rsp, 0x28
            a.call_rva(RVA_IS_SR_HALF_RES)?;
            a.emit(&[0x48, 0x83, 0xc4, 0x28]); // add rsp, 0x28
            a.emit(&[0x5a]); // pop rdx
            a.emit(&[0x84, 0xc0]); // test al, al
            a.jnz(lbl_half);
            // Full-res (`al == 0`): rax = qword ptr [0x0876e710 + r14 * 16]
            a.emit_rip_rva(&[0x48, 0x8d, 0x05], RVA_SR_TILE_FULL_BASE)?; // lea rax, [rip+disp32]
            a.emit(&[0x4c, 0x89, 0xf1]); // mov rcx, r14
            a.emit(&[0x48, 0xc1, 0xe1, 0x04]); // shl rcx, 4
            a.emit(&[0x48, 0x8b, 0x04, 0x08]); // mov rax, qword ptr [rax + rcx]
            a.jmp(lbl_done);
            // Half-res (`al != 0`): rax = qword ptr [r12 + r14 * 8]
            a.bind(lbl_half);
            a.emit(&[0x4b, 0x8b, 0x04, 0xf4]); // mov rax, qword ptr [r12 + r14*8]
            a.bind(lbl_done);
            // Displaced tail: mov r15d, edx; shr r15d, 2; jmp 0x03597a55
            a.emit(&[0x41, 0x89, 0xd7, 0x41, 0xc1, 0xef, 0x02]);
            a.jmp_rva(0x0359_7a55)?;
        }
        Gi3FullResSrStub::SpatialFilterDispatch => {
            let lbl_half = a.new_label();
            // Inside `0x03597640`, rsp % 16 == 0 and no volatile regs are live right after `0x4e89080`.
            a.emit(&[0x48, 0x83, 0xec, 0x20]); // sub rsp, 0x20
            a.call_rva(RVA_IS_SR_HALF_RES)?;
            a.emit(&[0x48, 0x83, 0xc4, 0x20]); // add rsp, 0x20
            a.emit(&[0x41, 0xc1, 0xe6, 0x05]); // shl r14d, 5  (0x00 Std / 0x20 Full)
            a.emit(&[0x45, 0x89, 0xf0]); // mov r8d, r14d
            a.emit(&[0x84, 0xc0]); // test al, al
            a.jnz(lbl_half);
            // Full-res (`al == 0`): SR_buf_C +0x40 (Std) / +0x60 (Full)
            a.emit(&[0x41, 0x83, 0xc8, 0x40]); // or r8d, 0x40
            a.bind(lbl_half);
            // Reload SR_buf_C (`rdx`), `rcx = rsi`, `[rsi+0x121a4] = 1`, jmp `0x03597c1d` (`call 0x248ca90`).
            a.emit_rip_rva(&[0x48, 0x8b, 0x15], RVA_SR_BUF_C_PTR)?; // mov rdx, [rip+disp32]
            a.emit(&[0x48, 0x89, 0xf1]); // mov rcx, rsi
            a.emit(&[0xc6, 0x86, 0xa4, 0x21, 0x01, 0x00, 0x01]); // mov byte ptr [rsi+0x121a4], 1
            a.jmp_rva(0x0359_7c1d)?;
        }
        Gi3FullResSrStub::SrRampGuard => {
            // Emit guarded ramp calculation for `(xmm1 = a, xmm2 = b)` -> `[rsp + rsp_off]`:
            //   if (!(a < b)) a = b + (-1e-5f);
            //   [rsp + rsp_off] = (1/(b-a), -a/(b-a), 0, 0)
            let emit_one_ramp = |a: &mut Asm, rsp_off: u32| -> Result<()> {
                let lbl_ok = a.new_label();
                a.emit(&[0xc5, 0xf8, 0x2e, 0xca]); // vucomiss xmm1, xmm2
                a.jb(lbl_ok); // if a < b (ordered): bit-exact original path
                a.emit_rip_rva(&[0xc5, 0xea, 0x58, 0x0d], RVA_NEG_1E_5)?; // vaddss xmm1, xmm2, [-1e-5f]
                a.bind(lbl_ok);
                a.emit(&[0xc5, 0xf0, 0x57, 0xd8]); // vxorps xmm3, xmm1, xmm0 (-a)
                a.emit(&[0xc5, 0xea, 0x5c, 0xc9]); // vsubss xmm1, xmm2, xmm1 (b - a)
                a.emit(&[0xc4, 0xe3, 0x59, 0x21, 0xdb, 0x10]); // vinsertps xmm3, xmm4, xmm3, 0x10
                a.emit(&[0xc4, 0xe2, 0x79, 0x18, 0xc9]); // vbroadcastss xmm1, xmm1
                a.emit(&[0xc5, 0xf8, 0x53, 0xd1]); // vrcpps xmm2, xmm1
                a.emit(&[0xc4, 0xe2, 0x69, 0xaa, 0xcf]); // vfmsub213ps xmm1, xmm2, xmm7
                a.emit(&[0xc4, 0xe2, 0x69, 0x9c, 0xca]); // vfnmadd132ps xmm1, xmm2, xmm2
                a.emit(&[0xc5, 0xf0, 0x59, 0xcb]); // vmulps xmm1, xmm1, xmm3
                a.emit(&[0xc5, 0xf8, 0x29, 0x8c, 0x24]); // vmovaps [rsp + disp32], xmm1
                a.emit(&rsp_off.to_le_bytes());
                Ok(())
            };
            // Ramp 1: xmm1 = [0x0876e160], xmm2 = [0x0876e164] (already loaded at 0x0358ebd9)
            emit_one_ramp(&mut a, 0x100)?;
            // Ramp 2: [0x0876e170] / [0x0876e174] -> [rsp + 0x110]
            a.emit_rip_rva(&[0xc5, 0xfa, 0x10, 0x0d], RVA_SR_RAMP2_A)?; // vmovss xmm1, [0x0876e170]
            a.emit_rip_rva(&[0xc5, 0xfa, 0x10, 0x15], RVA_SR_RAMP2_B)?; // vmovss xmm2, [0x0876e174]
            emit_one_ramp(&mut a, 0x110)?;
            // Ramp 3: [0x0876e180] / [0x0876e184] -> [rsp + 0x120]
            a.emit_rip_rva(&[0xc5, 0xfa, 0x10, 0x0d], RVA_SR_RAMP3_A)?; // vmovss xmm1, [0x0876e180]
            a.emit_rip_rva(&[0xc5, 0xfa, 0x10, 0x15], RVA_SR_RAMP3_B)?; // vmovss xmm2, [0x0876e184]
            emit_one_ramp(&mut a, 0x120)?;
            // Restore xmm2 = [0x06b4dfa0] (0.01f, expected live at 0x0358ec8b) and jump back.
            a.emit_rip_rva(&[0xc5, 0xfa, 0x10, 0x15], RVA_CONST_0_01)?;
            a.jmp_rva(0x0358_ec8b)?;
        }
        Gi3FullResSrStub::WaterTemporalResolveFullRes => {
            let lbl_fullres = a.new_label();
            let lbl_halfres = a.new_label();
            // Inside `0x004d6570`, rsp % 16 == 0 and `rbx`/`rsi`/`rdi`/`r14` are callee-saved.
            // Preserve original `[0x06b4df59] == 0 -> eax = 0x0f -> 0x004d7752` fast path.
            a.emit_rip_rva(&[0x8a, 0x05], RVA_WATER_HALF_RES_FLAG)?; // mov al, [0x06b4df59]
            a.emit(&[0x84, 0xc0]); // test al, al
            a.jz(lbl_fullres);
            a.emit(&[0x48, 0x83, 0xec, 0x20]); // sub rsp, 0x20
            a.call_rva(RVA_IS_SR_HALF_RES)?;
            a.emit(&[0x48, 0x83, 0xc4, 0x20]); // add rsp, 0x20
            a.emit(&[0x84, 0xc0]); // test al, al
            a.jnz(lbl_halfres);
            a.bind(lbl_fullres);
            a.emit(&[0xb8, 0x0f, 0x00, 0x00, 0x00]); // mov eax, 0x0f
            a.jmp_rva(0x004d_7752)?;
            a.bind(lbl_halfres);
            a.jmp_rva(0x004d_75f7)?;
        }
        Gi3FullResSrStub::SrDestroyAliasGuard => {
            let lbl_zero_r13 = a.new_label();
            let lbl_slot2 = a.new_label();
            let lbl_zero_r14 = a.new_label();
            let lbl_done = a.new_label();
            // Inside `0x0358d170`, rsp % 16 == 0 with 0x20B shadow space already reserved:
            //   r13 = 0x0876e660, r14 = 0x0876e640, r12 = 0x0876e6a0, rdi = -0x18/-0x10/-0x08,
            //   rcx = [rdi + r13 + 0x18].
            a.emit(&[0x48, 0x85, 0xc9]); // test rcx, rcx
            a.jz(lbl_slot2);
            a.emit(&[0x4a, 0x3b, 0x4c, 0x27, 0x18]); // cmp rcx, [rdi + r12 + 0x18]
            a.jz(lbl_zero_r13);
            a.call_rva(RVA_FREE_SR_VIEW)?;
            a.bind(lbl_zero_r13);
            a.emit(&[0x4a, 0xc7, 0x44, 0x2f, 0x18, 0x00, 0x00, 0x00, 0x00]); // mov qword [rdi+r13+0x18], 0
            a.bind(lbl_slot2);
            a.emit(&[0x4a, 0x8b, 0x4c, 0x37, 0x18]); // mov rcx, [rdi + r14 + 0x18]
            a.emit(&[0x48, 0x85, 0xc9]); // test rcx, rcx
            a.jz(lbl_done);
            a.emit_rip_rva(&[0x48, 0x8d, 0x05], RVA_SR_FULL_BUF_0X680)?; // lea rax, [0x0876e680]
            a.emit(&[0x48, 0x3b, 0x4c, 0x07, 0x18]); // cmp rcx, [rdi + rax + 0x18]
            a.jz(lbl_zero_r14);
            a.call_rva(RVA_FREE_SR_BUF)?;
            a.bind(lbl_zero_r14);
            a.emit(&[0x4a, 0xc7, 0x44, 0x37, 0x18, 0x00, 0x00, 0x00, 0x00]); // mov qword [rdi+r14+0x18], 0
            a.bind(lbl_done);
            a.jmp_rva(0x0358_d4d1)?;
        }
    }
    a.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emits_valid_gi3_fullres_sr_stubs() {
        let base = 0x0a00_0000_u32;
        let s1 = emit_gi3_fullres_sr_stub(base, Gi3FullResSrStub::SpatialFilterTileList)
            .expect("tilelist stub");
        assert!(s1.len() >= 40 && s1[0] == 0x52 && s1[s1.len() - 5] == 0xE9);

        let s2 = emit_gi3_fullres_sr_stub(base + 0x100, Gi3FullResSrStub::SpatialFilterDispatch)
            .expect("dispatch stub");
        assert!(s2.len() >= 36 && s2[s2.len() - 5] == 0xE9);

        let s3 = emit_gi3_fullres_sr_stub(base + 0x200, Gi3FullResSrStub::SrRampGuard)
            .expect("ramp guard stub");
        assert!(s3.len() >= 180 && s3[s3.len() - 5] == 0xE9);

        let s4 = emit_gi3_fullres_sr_stub(base + 0x400, Gi3FullResSrStub::WaterTemporalResolveFullRes)
            .expect("water tr1 stub");
        assert!(s4.len() >= 40 && s4[0] == 0x8A && s4[s4.len() - 5] == 0xE9);

        let s5 = emit_gi3_fullres_sr_stub(base + 0x500, Gi3FullResSrStub::SrDestroyAliasGuard)
            .expect("destroy alias guard stub");
        assert!(s5.len() >= 60 && s5[0] == 0x48 && s5[s5.len() - 5] == 0xE9);
    }
}
