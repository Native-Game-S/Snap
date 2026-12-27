//! Round 68 (`P2 Tail Closure`): Pure x86-64 `.gta6pc` build-time patches closing the remaining
//! frame-rate-dependent P2 items with ZERO runtime DLL exports, ZERO hooks/trampolines, and
//! ZERO bridge markers.
//!
//! Sub-items (each independently removable in `FN_PATCH_TABLE`):
//! - `R68-F10` (`F-10` TrailMap):
//!   1. `F10MatDecayExp` (`0x050ecccc..0x050eccf8`, 44 B): compute `mat[+8] = exp(-tm_dt / T_fade)`
//!      directly from each material's `[r11+0x44]` (`T_fade`) and `[r11+0x48]` (`fade_en`), with
//!      `1.0` when `fade_en != 1`, paused (`[0x0abbe2e0]!=0 || [0x0abbe2e1]==1`), or `dt<=0/NaN`.
//!   2. `F10MatBlur4Dt` (`0x050ecd5f..0x050ecd6b`, 12 B): scale `mat[+0x3c]` (`blur4_50`) by
//!      `clamp(30.0 * tm_dt, 0.0, 2.0)` (`0.0` when paused or `dt<=0/NaN`, 0 ULP exact at `dt=1/30`).
//!   3. `F10CbFrameSeed` (`0x035bc526..0x035bc530`, 10 B): write `fwTimer::main_seq` (`0x0abbef44`)
//!      into unused padding dword `+0x2c` (`[rsp+0x64]`) of `0x035bc4c0`'s existing 48-byte
//!      `cb_params` buffer (zero new CBs/descriptors) for `trailmap_stochastic_round` IGN dithering.
//! - `R68-F17` (`F-17` `F17-1` `PedDirtUpdate 0x02969620` 2.0 s throttled branch):
//!   4. `F17PedDirtThrottleDt` (`0x02969670..0x02969682`, 18 B): on the `xmm7 >= 2.0f` throttled
//!      branch only (normal branch jumps directly to `0x02969682`, 0 ULP untouched), replace
//!      single-frame `xmm6` with `min(xmm7, 10.0f)` when `2.0 <= xmm7 < 1e6f` (filtering `1e8f`
//!      init sentinel and `NaN` back to original `xmm6`).
//! - `R68-F01` (`F-01` `CS_CreateDisturberTrailMap` 30 Hz step-change gate):
//!   5. `F01DisturberTrail30HzGate` (`0x00aa2c97..0x00aa2caf`, 24 B): because `[grid+0xb198]`
//!      `DisturberTrailMap` is `DXGI_FORMAT_R8_UNORM` (`0x3d`) and `CS_ApplyDisturb` shares
//!      `[0x07c821cc]` `CB+0x20`, gate ONLY the `Dispatch` tail-call at `0x00aa2c97` (after all
//!      quad masks, grid-shift `0x5a760`, and D3D12 SRV/UAV barriers already ran) on per-grid
//!      `swe_30hz_seq` (`[rbx+0x2d2e4]`) change or reset flags (`[rbx+0x34]|[rbx+0x2d1c0]`).
//!      Locksteps trail decay 1:1 with `SWE_30Hz` (exact 30.0 Hz across all frame rates, 0 ULP
//!      identical at 30 fps, zero pause drift, zero R8_UNORM quantization freeze).
//! - `R68-F15` (`F-15` `SecMotion` outer layer — §8.5 Proposals 1 & 2):
//!   6. Proposal 1 (`0x027bfb70`, `0x0522dec6`, `0x0522df47` init `3 -> 198` = `99.0 ms` in
//!      `0.5 ms/tick`; `F15SecMoKa4Dec` at `0x0522df67..0x0522df7e`, `F15SecMoKa3Dec` at
//!      `0x0522df7e..0x0522df8c`): convert `u8` `[+0x3a3]`/`[+0x3a4]` 3-frame keepalive to
//!      `0.5 ms/tick` countdown decrementing `clamp(round(sys_dt * 2000), 1, 198)` saturating to
//!      `0` (exact 3 decrements = `100 ms` at 30 fps, `100.0 ms` at 60/70/120 fps, preserving
//!      `0x0522df51`/`0x0522df57` branch targets, `al` liveness, and loop-invariant `xmm6`/`xmm7`).
//!   7. Proposal 2 (`F15SecMoEmaDt` at `0x0522de38..0x0522de81`, 73 B): replace fixed `0.5` EMA
//!      weight on `[0x078a9984]` with `alpha(dt) = 1 - exp2(-30 * clamp(sys_dt, 1/3000, 0.1))`
//!      (0 ULP fast-path `0.5` at `dt=1/30`, preserving `prev==0 -> 1.0` and re-testing
//!      `cmp byte [0x0a9ec598], 0` before `0x0522de81: jne`).

use anyhow::{Result, bail};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum R68P2TailStub {
    F10MatDecayExp,
    F10MatBlur4Dt,
    F10CbFrameSeed,
    F17PedDirtThrottleDt,
    F01DisturberTrail30HzGate,
    F15SecMoKa4Dec,
    F15SecMoKa3Dec,
    F15SecMoEmaDt,
}

const RVA_TM_DT: u32 = 0x0a95_8364;
const RVA_SYS_DT: u32 = 0x0a94_3794;
const RVA_SECMO_FADE_EMA: u32 = 0x078a_9984;
const RVA_SECMO_FLAG: u32 = 0x0a9e_c598;
const RVA_FWTIMER_MAIN_SEQ: u32 = 0x0abb_ef44;
const RVA_PAUSE_FLAG0: u32 = 0x0abb_e2e0;
const RVA_PAUSE_FLAG1: u32 = 0x0abb_e2e1;

fn disp32(from_next: u32, target: u32) -> Result<[u8; 4]> {
    let d = i64::from(target) - i64::from(from_next);
    if d < i64::from(i32::MIN) || d > i64::from(i32::MAX) {
        bail!("R68 disp32 out of range: {from_next:#x} -> {target:#x}");
    }
    Ok((d as i32).to_le_bytes())
}

struct CodeBuf {
    base_rva: u32,
    code: Vec<u8>,
    f32_pool: Vec<u32>,
    f32_fixups: Vec<(usize, usize)>,      // (disp32_off_in_code, pool_index)
    rel32_fixups: Vec<(usize, u32, u32)>, // (disp32_off_in_code, trailing_imm_bytes, target_rva)
}

impl CodeBuf {
    fn new(base_rva: u32) -> Self {
        Self {
            base_rva,
            code: Vec::with_capacity(256),
            f32_pool: Vec::new(),
            f32_fixups: Vec::new(),
            rel32_fixups: Vec::new(),
        }
    }

    fn emit(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }

    fn f32_slot(&mut self, bits: u32) -> usize {
        if let Some(idx) = self.f32_pool.iter().position(|&b| b == bits) {
            idx
        } else {
            let idx = self.f32_pool.len();
            self.f32_pool.push(bits);
            idx
        }
    }

    fn emit_rip_f32(&mut self, prefix: &[u8], bits: u32) {
        let slot = self.f32_slot(bits);
        self.emit(prefix);
        let off = self.code.len();
        self.emit(&[0, 0, 0, 0]);
        self.f32_fixups.push((off, slot));
    }

    fn emit_rip_rva(&mut self, prefix: &[u8], target_rva: u32) {
        self.emit(prefix);
        let off = self.code.len();
        self.emit(&[0, 0, 0, 0]);
        self.rel32_fixups.push((off, 0, target_rva));
    }

    fn emit_rip_rva_imm8(&mut self, prefix: &[u8], target_rva: u32, imm8: u8) {
        self.emit(prefix);
        let off = self.code.len();
        self.emit(&[0, 0, 0, 0, imm8]);
        self.rel32_fixups.push((off, 1, target_rva));
    }

    fn emit_jmp_rva(&mut self, target_rva: u32) {
        self.emit_rip_rva(&[0xE9], target_rva);
    }

    fn emit_jcc_rel32(&mut self, cc: u8) -> usize {
        self.emit(&[0x0F, cc]);
        let off = self.code.len();
        self.emit(&[0, 0, 0, 0]);
        off
    }

    fn patch_rel32_local(&mut self, fix_off: usize, target_off: usize) -> Result<()> {
        let next = fix_off + 4;
        let rel = i32::try_from((target_off as i64) - (next as i64))?;
        self.code[fix_off..fix_off + 4].copy_from_slice(&rel.to_le_bytes());
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<u8>> {
        if !self.f32_pool.is_empty() {
            while self.code.len() % 4 != 0 {
                self.code.push(0xCC);
            }
            let pool_off = self.code.len();
            for &bits in &self.f32_pool {
                self.code.extend_from_slice(&bits.to_le_bytes());
            }
            for (fix_off, slot) in self.f32_fixups {
                let target = pool_off + slot * 4;
                let next = fix_off + 4;
                let rel = i32::try_from((target as i64) - (next as i64))?;
                self.code[fix_off..fix_off + 4].copy_from_slice(&rel.to_le_bytes());
            }
        }
        for (fix_off, trailing, target_rva) in self.rel32_fixups {
            let next_rva = self.base_rva + (fix_off as u32) + 4 + trailing;
            let rel = disp32(next_rva, target_rva)?;
            self.code[fix_off..fix_off + 4].copy_from_slice(&rel);
        }
        Ok(self.code)
    }
}

pub(crate) fn emit_r68_p2_tail_stub(
    stub_rva: u32,
    kind: R68P2TailStub,
    f01_cache_rva: u32,
) -> Result<Vec<u8>> {
    match kind {
        R68P2TailStub::F10MatDecayExp => emit_f10_mat_decay_exp_impl(
            stub_rva,
            RVA_TM_DT,
            RVA_PAUSE_FLAG0,
            RVA_PAUSE_FLAG1,
            0x050e_ccf8,
        ),
        R68P2TailStub::F10MatBlur4Dt => emit_f10_mat_blur4_dt_impl(
            stub_rva,
            RVA_TM_DT,
            RVA_PAUSE_FLAG0,
            RVA_PAUSE_FLAG1,
            0x050e_cd6b,
        ),
        R68P2TailStub::F10CbFrameSeed => {
            emit_f10_cb_frame_seed_impl(stub_rva, RVA_FWTIMER_MAIN_SEQ, 0x035b_c530)
        }
        R68P2TailStub::F17PedDirtThrottleDt => {
            emit_f17_ped_dirt_throttle_dt_impl(stub_rva, 0x0296_9682, 0x0296_979d)
        }
        R68P2TailStub::F01DisturberTrail30HzGate => emit_f01_disturber_trail_30hz_gate_impl(
            stub_rva,
            0x00aa_2caf,
            0x2d2e4,
            0x34,
            0x2d1c0,
            Some(f01_cache_rva),
        ),
        R68P2TailStub::F15SecMoKa4Dec => emit_f15_secmo_ka_dec_impl(
            stub_rva,
            RVA_SYS_DT,
            0x3a4,
            0x0522_dfab,
            0x0522_ded0,
            true,
        ),
        R68P2TailStub::F15SecMoKa3Dec => emit_f15_secmo_ka_dec_impl(
            stub_rva,
            RVA_SYS_DT,
            0x3a3,
            0x0522_df8c,
            0x0522_df51,
            false,
        ),
        R68P2TailStub::F15SecMoEmaDt => emit_f15_secmo_ema_dt_impl(
            stub_rva,
            RVA_SECMO_FADE_EMA,
            RVA_SECMO_FLAG,
            0x0522_de81,
        ),
    }
}

/// R68-F10 (`0x050ecccc..0x050eccf8`, 44 B): continuous `mat[+8] = exp(-tm_dt / T_fade)`.
/// Reads `T_fade = [r11+0x44]` and `fade_en = [r11+0x48]` directly from the material table.
/// Outputs `1.0` when `fade_en != 1`, paused, `tm_dt <= 0/NaN`, or `T_fade <= 0/NaN`.
/// Preserves all live loop GPRs (`rax, rcx, rdx, r8..r11, rsi`) and `xmm0..xmm2`;
/// sets `edi = 0x870`, `[r8+4] = [r11+0x54]`, `xmm3 = 0.0f` verbatim as original.
fn emit_f10_mat_decay_exp_impl(
    stub_rva: u32,
    tm_dt_rva: u32,
    pause0_rva: u32,
    pause1_rva: u32,
    resume_rva: u32,
) -> Result<Vec<u8>> {
    const F_NEG_LOG2E: u32 = 0xbfb8_aa3b; // -log2(e) = -1.44269504
    const F_NEG30: u32 = 0xc1f0_0000;     // -30.0
    const F_ONE: u32 = 0x3f80_0000;       // 1.0
    // Minimax 2^f degree-5 on f in [-0.5, +0.5] (max err 1.74e-7, E0 = 1.0 exact)
    const F_E1: u32 = 0x3f31_7218;
    const F_E2: u32 = 0x3e75_fc83;
    const F_E3: u32 = 0x3d63_5766;
    const F_E4: u32 = 0x3c1e_883e;
    const F_E5: u32 = 0x3aaf_a464;

    let mut cb = CodeBuf::new(stub_rva);
    // Displaced side-effects: edi = 0x870, [r8+4] = [r11+0x54], xmm3 = 0.0f
    cb.emit(&[0xBF, 0x70, 0x08, 0x00, 0x00]);             // mov edi, 0x870
    cb.emit(&[0xC4, 0xC1, 0x7A, 0x10, 0x5B, 0x54]);       // vmovss xmm3, [r11 + 0x54]
    cb.emit(&[0xC4, 0xC1, 0x7A, 0x11, 0x58, 0x04]);       // vmovss [r8 + 4], xmm3
    cb.emit(&[0xC5, 0xE0, 0x57, 0xDB]);                   // vxorps xmm3, xmm3, xmm3

    // Check fade_en == 1
    cb.emit(&[0x41, 0x80, 0x7B, 0x48, 0x01]);             // cmp byte ptr [r11 + 0x48], 1
    cb.emit(&[0x0F, 0x85, 0, 0, 0, 0]);                   // jne .one
    let j_fade_off = cb.code.len() - 4;

    // Pause guards matching 0x054570b8..d9
    cb.emit_rip_rva_imm8(&[0x80, 0x3D], pause0_rva, 0);   // cmp byte [pause0], 0
    cb.emit(&[0x0F, 0x85, 0, 0, 0, 0]);                   // jne .one
    let j_p0_off = cb.code.len() - 4;
    cb.emit_rip_rva_imm8(&[0x80, 0x3D], pause1_rva, 1);   // cmp byte [pause1], 1
    cb.emit(&[0x0F, 0x84, 0, 0, 0, 0]);                   // je .one
    let j_p1_off = cb.code.len() - 4;

    // Load tm_dt > 0 (jbe after vucomiss catches <= 0.0 AND NaN)
    cb.emit_rip_rva(&[0xC5, 0xFA, 0x10, 0x25], tm_dt_rva); // vmovss xmm4, [tm_dt]
    cb.emit(&[0xC5, 0xF8, 0x2E, 0xE3]);                    // vucomiss xmm4, xmm3
    cb.emit(&[0x0F, 0x86, 0, 0, 0, 0]);                    // jbe .one
    let j_dt_off = cb.code.len() - 4;

    // Load T_fade = [r11 + 0x44] > 0 (jbe catches <= 0.0 AND NaN)
    cb.emit(&[0xC4, 0xC1, 0x7A, 0x10, 0x6B, 0x44]);        // vmovss xmm5, [r11 + 0x44]
    cb.emit(&[0xC5, 0xF8, 0x2E, 0xEB]);                    // vucomiss xmm5, xmm3
    cb.emit(&[0x0F, 0x86, 0, 0, 0, 0]);                    // jbe .one
    let j_tf_off = cb.code.len() - 4;

    // y = clamp(-log2(e) * (tm_dt / T_fade), -30.0, 0.0) in xmm4
    cb.emit(&[0xC5, 0xDA, 0x5E, 0xE5]);                    // vdivss xmm4, xmm4, xmm5
    cb.emit_rip_f32(&[0xC5, 0xDA, 0x59, 0x25], F_NEG_LOG2E); // vmulss xmm4, xmm4, [-log2(e)]
    cb.emit_rip_f32(&[0xC5, 0xDA, 0x5F, 0x25], F_NEG30);   // vmaxss xmm4, xmm4, [-30.0]
    cb.emit(&[0xC5, 0xDA, 0x5D, 0xE3]);                    // vminss xmm4, xmm4, xmm3 (0.0)

    // exp2(y) = 2^ki * poly(f)
    cb.emit(&[0x50]);                                      // push rax
    cb.emit(&[0xC4, 0xE3, 0x59, 0x0A, 0xF4, 0x00]);        // vroundss xmm6, xmm4, xmm4, 0
    cb.emit(&[0xC5, 0xDA, 0x5C, 0xE6]);                    // vsubss xmm4, xmm4, xmm6
    cb.emit(&[0xC5, 0xFA, 0x2D, 0xC6]);                    // vcvtss2si eax, xmm6
    cb.emit(&[0x83, 0xC0, 0x7F]);                          // add eax, 127
    cb.emit(&[0xC1, 0xE0, 0x17]);                          // shl eax, 23
    cb.emit(&[0xC5, 0xF9, 0x6E, 0xF0]);                    // vmovd xmm6, eax
    cb.emit(&[0x58]);                                      // pop rax

    cb.emit_rip_f32(&[0xC5, 0xFA, 0x10, 0x2D], F_E5);       // vmovss xmm5, [E5]
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x59, 0xA9, 0x2D], F_E4); // vfmadd213ss xmm5, xmm4, [E4]
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x59, 0xA9, 0x2D], F_E3); // vfmadd213ss xmm5, xmm4, [E3]
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x59, 0xA9, 0x2D], F_E2); // vfmadd213ss xmm5, xmm4, [E2]
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x59, 0xA9, 0x2D], F_E1); // vfmadd213ss xmm5, xmm4, [E1]
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x59, 0xA9, 0x2D], F_ONE);// vfmadd213ss xmm5, xmm4, [1.0]
    cb.emit(&[0xC5, 0xD2, 0x59, 0xE6]);                     // vmulss xmm4, xmm5, xmm6
    cb.emit(&[0xC5, 0xDA, 0x5F, 0xE3]);                     // vmaxss xmm4, xmm4, xmm3 (0.0)
    cb.emit(&[0xC5, 0xDA, 0x5D, 0xE2]);                     // vminss xmm4, xmm4, xmm2 (1.0)
    cb.emit(&[0xC4, 0xC1, 0x7A, 0x11, 0x60, 0x08]);         // vmovss [r8 + 8], xmm4
    cb.emit_jmp_rva(resume_rva);

    // .one:
    let one_off = cb.code.len();
    for fix in [j_fade_off, j_p0_off, j_p1_off, j_dt_off, j_tf_off] {
        cb.patch_rel32_local(fix, one_off)?;
    }
    cb.emit(&[0xC4, 0xC1, 0x7A, 0x11, 0x50, 0x08]);         // vmovss [r8 + 8], xmm2 (1.0f)
    cb.emit_jmp_rva(resume_rva);
    cb.finish()
}

/// R68-F10 (`0x050ecd5f..0x050ecd6b`, 12 B): `mat[+0x3c] = blur4_50 * clamp(30.0 * tm_dt, 0.0, 2.0)`.
/// Outputs `0.0` when paused or `tm_dt <= 0/NaN`; bit-exact `blur4_50` (0 ULP) at `tm_dt == 1/30`.
fn emit_f10_mat_blur4_dt_impl(
    stub_rva: u32,
    tm_dt_rva: u32,
    pause0_rva: u32,
    pause1_rva: u32,
    resume_rva: u32,
) -> Result<Vec<u8>> {
    const DT_30_BITS: u32 = 0x3d08_8889; // 1.0 / 30.0
    const F_30: u32 = 0x41f0_0000;       // 30.0
    const F_TWO: u32 = 0x4000_0000;      // 2.0

    let mut cb = CodeBuf::new(stub_rva);
    cb.emit(&[0xC4, 0xC1, 0x7A, 0x10, 0x63, 0x50]);        // vmovss xmm4, [r11 + 0x50]
    cb.emit_rip_rva_imm8(&[0x80, 0x3D], pause0_rva, 0);    // cmp byte [pause0], 0
    cb.emit(&[0x0F, 0x85, 0, 0, 0, 0]);                    // jne .zero
    let j_p0_off = cb.code.len() - 4;
    cb.emit_rip_rva_imm8(&[0x80, 0x3D], pause1_rva, 1);    // cmp byte [pause1], 1
    cb.emit(&[0x0F, 0x84, 0, 0, 0, 0]);                    // je .zero
    let j_p1_off = cb.code.len() - 4;

    cb.emit_rip_rva(&[0xC5, 0xFA, 0x10, 0x2D], tm_dt_rva); // vmovss xmm5, [tm_dt]
    cb.emit(&[0xC5, 0xF8, 0x2E, 0xEB]);                    // vucomiss xmm5, xmm3 (0.0f)
    cb.emit(&[0x0F, 0x86, 0, 0, 0, 0]);                    // jbe .zero (catches <= 0 and NaN)
    let j_dt_off = cb.code.len() - 4;

    // 0 ULP exact fast-path at tm_dt == 1/30
    cb.emit(&[0x50]);                                      // push rax
    cb.emit(&[0xC5, 0xF9, 0x7E, 0xE8]);                    // vmovd eax, xmm5
    cb.emit(&[0x3D]);                                      // cmp eax, 0x3d088889
    cb.emit(&DT_30_BITS.to_le_bytes());
    cb.emit(&[0x58]);                                      // pop rax (flags preserved!)
    cb.emit(&[0x0F, 0x84, 0, 0, 0, 0]);                    // je .store
    let j_fast_off = cb.code.len() - 4;

    // blur4_50 * min(30.0 * tm_dt, 2.0)
    cb.emit_rip_f32(&[0xC5, 0xD2, 0x59, 0x2D], F_30);      // vmulss xmm5, xmm5, [30.0]
    cb.emit_rip_f32(&[0xC5, 0xD2, 0x5D, 0x2D], F_TWO);     // vminss xmm5, xmm5, [2.0]
    cb.emit(&[0xC5, 0xDA, 0x59, 0xE5]);                    // vmulss xmm4, xmm4, xmm5
    cb.emit(&[0xE9, 0, 0, 0, 0]);                          // jmp .store
    let j_done_off = cb.code.len() - 4;

    // .zero:
    let zero_off = cb.code.len();
    for fix in [j_p0_off, j_p1_off, j_dt_off] {
        cb.patch_rel32_local(fix, zero_off)?;
    }
    cb.emit(&[0xC5, 0xF8, 0x28, 0xE3]);                    // vmovaps xmm4, xmm3 (0.0f)

    // .store:
    let store_off = cb.code.len();
    cb.patch_rel32_local(j_fast_off, store_off)?;
    cb.patch_rel32_local(j_done_off, store_off)?;
    cb.emit(&[0xC4, 0xC1, 0x7A, 0x11, 0x60, 0x3C]);        // vmovss [r8 + 0x3c], xmm4
    cb.emit_jmp_rva(resume_rva);
    cb.finish()
}

/// R68-F10 (`0x035bc526..0x035bc530`, 10 B): write `fwTimer::main_seq` into unused padding dword
/// `[rsp + 0x64]` (`cb_params + 44`) of `0x035bc4c0`'s existing 48-byte CB. `eax` is dead at resume.
fn emit_f10_cb_frame_seed_impl(
    stub_rva: u32,
    main_seq_rva: u32,
    resume_rva: u32,
) -> Result<Vec<u8>> {
    let mut cb = CodeBuf::new(stub_rva);
    cb.emit(&[0xC5, 0xFA, 0x11, 0x4C, 0x24, 0x44]);         // vmovss [rsp + 0x44], xmm1
    cb.emit(&[0x89, 0x44, 0x24, 0x60]);                     // mov [rsp + 0x60], eax
    cb.emit_rip_rva(&[0x8B, 0x05], main_seq_rva);           // mov eax, [fwTimer::main_seq]
    cb.emit(&[0x89, 0x44, 0x24, 0x64]);                     // mov [rsp + 0x64], eax
    cb.emit_jmp_rva(resume_rva);
    cb.finish()
}

/// R68-F17 (`0x02969670..0x02969682`, 18 B): `PedDirtUpdate` 2.0 s throttled branch.
/// Live inputs: `xmm7 = accum_dt`, `xmm6 = dt_frame`; `xmm0` is dead.
/// Normal (unthrottled) Peds jump from `0x029697c0`/`0x029697e1` directly to `0x02969682` (0 ULP).
/// Throttled branch:
///   - if `xmm7 < 2.0f` -> jump to `early_exit_rva` (`0x0296979d`)
///   - if `2.0f <= xmm7 < 1e6f` -> `xmm6 = min(xmm7, 10.0f)`
///   - else (`xmm7 >= 1e6f` sentinel e.g. `1e8f`, or `NaN`) -> keep original `xmm6`
///   - jump to `resume_rva` (`0x02969682`)
fn emit_f17_ped_dirt_throttle_dt_impl(
    stub_rva: u32,
    resume_rva: u32,
    early_exit_rva: u32,
) -> Result<Vec<u8>> {
    let mut cb = CodeBuf::new(stub_rva);

    // vmovss xmm0, [rip + 2.0f]; vucomiss xmm0, xmm7; ja .early_exit
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x10, 0x05], 2.0f32.to_bits());
    cb.emit(&[0xC5, 0xF8, 0x2E, 0xC7]);
    let j_early = cb.emit_jcc_rel32(0x87); // ja (2.0 > xmm7 => xmm7 < 2.0)

    // vmovss xmm0, [rip + 1e6f]; vucomiss xmm0, xmm7; jbe .keep_xmm6 (xmm7 >= 1e6 or NaN)
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x10, 0x05], 1_000_000.0f32.to_bits());
    cb.emit(&[0xC5, 0xF8, 0x2E, 0xC7]);
    let j_keep = cb.emit_jcc_rel32(0x86); // jbe

    // vminss xmm6, xmm7, [rip + 10.0f]
    cb.emit_rip_f32(&[0xC5, 0xC2, 0x5D, 0x35], 10.0f32.to_bits());

    let keep_off = cb.code.len();
    cb.patch_rel32_local(j_keep, keep_off)?;
    cb.emit_jmp_rva(resume_rva);

    let early_off = cb.code.len();
    cb.patch_rel32_local(j_early, early_off)?;
    cb.emit_jmp_rva(early_exit_rva);

    cb.finish()
}

/// R68-F01 (`0x00aa2c97..0x00aa2caf`, 24 B): gate `CS_CreateDisturberTrailMap` `Dispatch` on
/// per-grid `swe_30hz_seq` change (`[rbx + seq_off]`) or reset (`[rbx + rst0] | [rbx + rst1]`).
/// Runs AFTER all D3D12 SRV/UAV barriers and grid-shift `0x5a760` in `0x00aa2af0` so resource
/// states are 100% identical whether dispatched or skipped.
/// Uses a 4-slot RW table (`(u64 grid_ptr, u32 last_seq, u32 pad)`, 64 B zero-initialized):
/// when `slot_table_rva` is `Some(rva)` (production W^X build), points RIP-relatively into the
/// RW BSS arena (`rw_bss_arena`) so the emitted stub is strictly RX; when `None` (legacy test),
/// appends the 64 B table inline. Clobbers only dead GPRs `rax, rcx, rdx, r8, r9`.
fn emit_f01_disturber_trail_30hz_gate_impl(
    stub_rva: u32,
    dispatch_epilogue_rva: u32,
    seq_off: u32,
    rst0_off: u8,
    rst1_off: u32,
    slot_table_rva: Option<u32>,
) -> Result<Vec<u8>> {
    let mut cb = CodeBuf::new(stub_rva);

    // mov eax, dword ptr [rbx + seq_off]
    cb.emit(&[0x8B, 0x83]);
    cb.emit(&seq_off.to_le_bytes());
    // mov cl, byte ptr [rbx + rst0_off]
    cb.emit(&[0x8A, 0x4B, rst0_off]);
    // or cl, byte ptr [rbx + rst1_off]
    cb.emit(&[0x0A, 0x8B]);
    cb.emit(&rst1_off.to_le_bytes());

    // lea rdx, [rip + slot_table]
    let inline_lea_disp_off = if let Some(table_rva) = slot_table_rva {
        cb.emit_rip_rva(&[0x48, 0x8D, 0x15], table_rva);
        None
    } else {
        cb.emit(&[0x48, 0x8D, 0x15]);
        let off = cb.code.len();
        cb.emit(&[0, 0, 0, 0]);
        Some(off)
    };

    // mov r8d, 4
    cb.emit(&[0x41, 0xB8, 0x04, 0x00, 0x00, 0x00]);

    // .loop:
    let loop_off = cb.code.len();
    cb.emit(&[0x4C, 0x8B, 0x0A]); // mov r9, [rdx]
    cb.emit(&[0x49, 0x39, 0xD9]); // cmp r9, rbx
    let j_found = cb.emit_jcc_rel32(0x84); // je .found
    cb.emit(&[0x4D, 0x85, 0xC9]); // test r9, r9
    let j_alloc = cb.emit_jcc_rel32(0x84); // je .alloc
    cb.emit(&[0x48, 0x83, 0xC2, 0x10]); // add rdx, 16
    cb.emit(&[0x41, 0xFF, 0xC8]); // dec r8d
    let j_loop = cb.emit_jcc_rel32(0x85); // jne .loop
    cb.patch_rel32_local(j_loop, loop_off)?;

    // Fallback (>4 grids): dispatch unconditionally
    cb.emit(&[0xE9]);
    let j_fb_disp = cb.code.len();
    cb.emit(&[0, 0, 0, 0]);

    // .alloc:
    let alloc_off = cb.code.len();
    cb.patch_rel32_local(j_alloc, alloc_off)?;
    cb.emit(&[0x48, 0x89, 0x1A]); // mov [rdx], rbx
    cb.emit(&[0x89, 0x42, 0x08]); // mov [rdx + 8], eax
    cb.emit(&[0xE9]);
    let j_al_disp = cb.code.len();
    cb.emit(&[0, 0, 0, 0]);

    // .found:
    let found_off = cb.code.len();
    cb.patch_rel32_local(j_found, found_off)?;
    cb.emit(&[0x84, 0xC9]); // test cl, cl
    let j_rst_disp = cb.emit_jcc_rel32(0x85); // jne .update_and_dispatch
    cb.emit(&[0x39, 0x42, 0x08]); // cmp [rdx + 8], eax
    let j_skip = cb.emit_jcc_rel32(0x84); // je .skip_dispatch

    // .update_and_dispatch:
    let upd_off = cb.code.len();
    cb.patch_rel32_local(j_rst_disp, upd_off)?;
    cb.emit(&[0x89, 0x42, 0x08]); // mov [rdx + 8], eax

    // .do_dispatch: exact original 24B at 0x00aa2c97..0x00aa2caf -> jmp 0x00aa2caf
    let disp_off = cb.code.len();
    cb.patch_rel32_local(j_fb_disp, disp_off)?;
    cb.patch_rel32_local(j_al_disp, disp_off)?;
    cb.emit(&[
        0x48, 0x8B, 0x06,                   // mov rax, [rsi]
        0x48, 0x89, 0xF1,                   // mov rcx, rsi
        0x89, 0xFA,                         // mov edx, edi
        0x41, 0x89, 0xF8,                   // mov r8d, edi
        0x41, 0xB9, 0x01, 0x00, 0x00, 0x00, // mov r9d, 1
        0x48, 0x8B, 0x80, 0x60, 0x01, 0x00, 0x00, // mov rax, [rax + 0x160]
    ]);
    cb.emit_jmp_rva(dispatch_epilogue_rva);

    // .skip_dispatch: identical epilogue to 0x00aa2caf..0x00aa2cbb + ret (skipping jmp rax!)
    let skip_off = cb.code.len();
    cb.patch_rel32_local(j_skip, skip_off)?;
    cb.emit(&[
        0x48, 0x83, 0xC4, 0x38, // add rsp, 0x38
        0x5B,                   // pop rbx
        0x5F,                   // pop rdi
        0x5E,                   // pop rsi
        0x41, 0x5C,             // pop r12
        0x41, 0x5E,             // pop r14
        0x41, 0x5F,             // pop r15
        0xC3,                   // ret
    ]);

    if let Some(lea_disp_off) = inline_lea_disp_off {
        // 8-byte aligned inline 4-slot RW table (64 B zero-initialized)
        while cb.code.len() % 8 != 0 {
            cb.code.push(0xCC);
        }
        let table_off = cb.code.len();
        cb.patch_rel32_local(lea_disp_off, table_off)?;
        cb.code.extend_from_slice(&[0u8; 64]);
    }

    cb.finish()
}

/// R68-F15 Proposal 1 (`0x0522df67..0x0522df7e` ka4, `0x0522df7e..0x0522df8c` ka3):
/// `0.5 ms/tick` countdown (initial `198` = `0xC6` = `99.0 ms`). Decrements by
/// `delta = clamp(round(sys_dt * 2000.0f), 1, 198)` saturating unsigned to `0`.
/// Preserves `rax` (`al = [rbx+0x3a2]`, live at `0x0522dfab`), `rbx`, `rdi`, `rsi`, `r14`, `r15`,
/// and loop-invariant `xmm6`/`xmm7`. Only touches dead `rcx`, `rdx`, `xmm0`.
fn emit_f15_secmo_ka_dec_impl(
    stub_rva: u32,
    sys_dt_rva: u32,
    field_off: u32,
    zero_rva: u32,
    done_rva: u32,
    store_in_stub: bool,
) -> Result<Vec<u8>> {
    let mut cb = CodeBuf::new(stub_rva);

    // movzx ecx, byte ptr [rbx + field_off]
    cb.emit(&[0x0F, 0xB6, 0x8B]);
    cb.emit(&field_off.to_le_bytes());
    // test cl, cl; je .zero
    cb.emit(&[0x84, 0xC9]);
    let j_zero = cb.emit_jcc_rel32(0x84);

    // xmm0 = clamp(sys_dt * 2000.0f, 1.0f, 198.0f)  (NaN -> 1.0f via vmaxss src2)
    cb.emit_rip_rva(&[0xC5, 0xFA, 0x10, 0x05], sys_dt_rva);         // vmovss xmm0, [sys_dt]
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x59, 0x05], 2000.0f32.to_bits()); // vmulss xmm0, xmm0, 2000.0
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x5F, 0x05], 1.0f32.to_bits());    // vmaxss xmm0, xmm0, 1.0
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x5D, 0x05], 198.0f32.to_bits());  // vminss xmm0, xmm0, 198.0
    cb.emit(&[0xC5, 0xFA, 0x2D, 0xD0]);                              // vcvtss2si edx, xmm0

    // cl = cl.saturating_sub(dl)
    cb.emit(&[0x28, 0xD1]);       // sub cl, dl
    cb.emit(&[0x73, 0x02]);       // jae +2
    cb.emit(&[0x30, 0xC9]);       // xor cl, cl

    if store_in_stub {
        // mov byte ptr [rbx + field_off], cl
        cb.emit(&[0x88, 0x8B]);
        cb.emit(&field_off.to_le_bytes());
    }
    cb.emit_jmp_rva(done_rva);

    let zero_off = cb.code.len();
    cb.patch_rel32_local(j_zero, zero_off)?;
    cb.emit_jmp_rva(zero_rva);

    cb.finish()
}

/// R68-F15 Proposal 2 (`0x0522de38..0x0522de81`, 73 B): continuous-time EMA weight
/// `alpha(dt) = 1 - exp2(-30.0 * clamp(sys_dt, 1/3000, 0.1))` for `[0x078a9984]`.
/// Inputs: `xmm0 = sys_dt`, `xmm1 = 0.5f` (`[0x06911660]`).
/// Fast-path `dt == 1/30` (`0x3d08_8889`) yields 0 ULP exact `0.5f`.
/// Preserves `prev == 0 -> alpha = 1.0f` and re-executes `cmp byte [0x0a9ec598], 0` before
/// jumping to `0x0522de81: jne 0x522deaf`. Clobbers only dead `eax`, `xmm2..xmm5`.
fn emit_f15_secmo_ema_dt_impl(
    stub_rva: u32,
    ema_rva: u32,
    flag_rva: u32,
    resume_rva: u32,
) -> Result<Vec<u8>> {
    let mut cb = CodeBuf::new(stub_rva);

    // 30 fps 0 ULP fast-path
    cb.emit(&[0xC5, 0xF9, 0x7E, 0xC0]);                // vmovd eax, xmm0
    cb.emit(&[0x3D, 0x89, 0x88, 0x08, 0x3D]);          // cmp eax, 0x3d088889
    let j_compute = cb.emit_jcc_rel32(0x85);           // jne .compute_alpha
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x10, 0x1D], 0.5f32.to_bits()); // vmovss xmm3, 0.5f
    cb.emit(&[0xE9]);
    let j_have_fast = cb.code.len();
    cb.emit(&[0, 0, 0, 0]);

    // .compute_alpha:
    let comp_off = cb.code.len();
    cb.patch_rel32_local(j_compute, comp_off)?;
    cb.emit(&[0xC5, 0xF8, 0x28, 0xE8]);                // vmovaps xmm5, xmm0
    cb.emit_rip_f32(&[0xC5, 0xD2, 0x5F, 0x2D], (1.0f32 / 3000.0).to_bits()); // vmaxss xmm5, xmm5, 1/3000 (NaN->1/3000)
    cb.emit_rip_f32(&[0xC5, 0xD2, 0x5D, 0x2D], 0.1f32.to_bits());            // vminss xmm5, xmm5, 0.1
    cb.emit_rip_f32(&[0xC5, 0xD2, 0x59, 0x2D], (-30.0f32).to_bits());        // vmulss xmm5, xmm5, -30.0  (u in [-3.0, -0.01])

    // Split u = n + f, 2^n -> xmm4, 2^f via 5th-order minimax -> xmm2
    cb.emit(&[0xC4, 0xE3, 0x51, 0x0A, 0xE5, 0x00]);    // vroundss xmm4, xmm5, xmm5, 0
    cb.emit(&[0xC5, 0xD2, 0x5C, 0xEC]);                // vsubss xmm5, xmm5, xmm4
    cb.emit(&[0xC5, 0xFA, 0x2D, 0xC4]);                // vcvtss2si eax, xmm4
    cb.emit(&[0x83, 0xC0, 0x7F]);                      // add eax, 127
    cb.emit(&[0xC1, 0xE0, 0x17]);                      // shl eax, 23
    cb.emit(&[0xC5, 0xF9, 0x6E, 0xE0]);                // vmovd xmm4, eax (2^n)

    cb.emit_rip_f32(&[0xC5, 0xFA, 0x10, 0x15], 0.001_877_576_7f32.to_bits()); // vmovss xmm2, c5
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x51, 0xA9, 0x15], 0.009_618_129f32.to_bits()); // vfmadd213ss xmm2, xmm5, c4
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x51, 0xA9, 0x15], 0.055_504_11f32.to_bits());  // c3
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x51, 0xA9, 0x15], 0.240_226_51f32.to_bits());  // c2
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x51, 0xA9, 0x15], 0.693_147_2f32.to_bits());   // c1
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x51, 0xA9, 0x15], 1.0f32.to_bits());           // c0
    cb.emit(&[0xC5, 0xEA, 0x59, 0xD4]);                // vmulss xmm2, xmm2, xmm4 (2^u)
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x10, 0x25], 1.0f32.to_bits()); // vmovss xmm4, 1.0f
    cb.emit(&[0xC5, 0xDA, 0x5C, 0xDA]);                // vsubss xmm3, xmm4, xmm2 (1 - 2^u)
    cb.emit(&[0xC5, 0xE8, 0x57, 0xD2]);                // vxorps xmm2, xmm2, xmm2
    cb.emit(&[0xC5, 0xE2, 0x5F, 0xDA]);                // vmaxss xmm3, xmm3, xmm2
    cb.emit(&[0xC5, 0xE2, 0x5D, 0xDC]);                // vminss xmm3, xmm3, xmm4

    // .have_alpha: original EMA body (0x0522de55..0x0522de79) + cmp [flag], 0
    let have_off = cb.code.len();
    cb.patch_rel32_local(j_have_fast, have_off)?;
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x10, 0x25], 1.0f32.to_bits()); // vmovss xmm4, 1.0f
    cb.emit(&[0xC5, 0xE8, 0x57, 0xD2]);                // vxorps xmm2, xmm2, xmm2
    cb.emit(&[0xC5, 0xF2, 0x5F, 0xC8]);                // vmaxss xmm1, xmm1, xmm0
    cb.emit(&[0xC5, 0xFA, 0x5E, 0xC1]);                // vdivss xmm0, xmm0, xmm1
    cb.emit_rip_rva(&[0xC5, 0xFA, 0x10, 0x0D], ema_rva); // vmovss xmm1, [ema_rva]
    cb.emit(&[0xC5, 0xF2, 0xC2, 0xD2, 0x04]);          // vcmpneqss xmm2, xmm1, xmm2
    cb.emit(&[0xC4, 0xE3, 0x59, 0x4A, 0xD3, 0x20]);    // vblendvps xmm2, xmm4, xmm3, xmm2
    cb.emit(&[0xC5, 0xFA, 0x5C, 0xC1]);                // vsubss xmm0, xmm0, xmm1
    cb.emit(&[0xC4, 0xE2, 0x69, 0xA9, 0xC1]);          // vfmadd213ss xmm0, xmm2, xmm1
    cb.emit_rip_rva(&[0xC5, 0xFA, 0x11, 0x05], ema_rva); // vmovss [ema_rva], xmm0
    cb.emit_rip_rva_imm8(&[0x80, 0x3D], flag_rva, 0);  // cmp byte ptr [flag_rva], 0 (sets EFLAGS!)
    cb.emit_jmp_rva(resume_rva);

    cb.finish()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    const MEM_COMMIT_RESERVE: u32 = 0x3000;
    const MEM_RELEASE: u32 = 0x8000;
    const PAGE_READWRITE: u32 = 0x04;
    const PAGE_EXECUTE_READ: u32 = 0x20;
    const PAGE_EXECUTE_READWRITE: u32 = 0x40;

    unsafe extern "system" {
        fn VirtualAlloc(
            addr: *mut std::ffi::c_void,
            size: usize,
            alloc_type: u32,
            protect: u32,
        ) -> *mut std::ffi::c_void;
        fn VirtualProtect(
            addr: *mut std::ffi::c_void,
            size: usize,
            new_protect: u32,
            old_protect: *mut u32,
        ) -> i32;
        fn VirtualFree(addr: *mut std::ffi::c_void, size: usize, free_type: u32) -> i32;
    }

    struct ExecBuf {
        ptr: *mut u8,
    }

    impl ExecBuf {
        fn new(size: usize) -> Self {
            let ptr = unsafe {
                VirtualAlloc(
                    std::ptr::null_mut(),
                    size,
                    MEM_COMMIT_RESERVE,
                    PAGE_EXECUTE_READWRITE,
                )
            } as *mut u8;
            assert!(!ptr.is_null(), "VirtualAlloc(RWX) failed");
            Self { ptr }
        }
    }

    impl Drop for ExecBuf {
        fn drop(&mut self) {
            unsafe {
                VirtualFree(self.ptr as *mut std::ffi::c_void, 0, MEM_RELEASE);
            }
        }
    }

    #[test]
    fn f10_mat_decay_exp_real_cpu_all_materials_and_guards() {
        // Layout:
        //   0x000: harness(rcx = mat_in*, rdx = gpu_out*) -> u32 (returns edi check + preserves rax)
        //          push rdi; push r11; mov r11, rcx; mov r8, rdx;
        //          vmovss xmm2, [0x810] (1.0f); mov eax, 0x12345678; jmp 0x100
        //   0x080: resume -> cmp eax, 0x12345678; sete al; movzx eax, al;
        //          shl eax, 16; or eax, edi; pop r11; pop rdi; ret
        //   0x100: F10MatDecayExp stub
        //   0x800: tm_dt (f32), 0x804: pause0 (u8), 0x805: pause1 (u8), 0x810: 1.0f
        let buf = ExecBuf::new(4096);
        let mem = unsafe { std::slice::from_raw_parts_mut(buf.ptr, 4096) };
        mem.fill(0xCC);
        mem[0x810..0x814].copy_from_slice(&1.0f32.to_bits().to_le_bytes());

        let stub = emit_f10_mat_decay_exp_impl(0x100, 0x800, 0x804, 0x805, 0x080).unwrap();
        mem[0x100..0x100 + stub.len()].copy_from_slice(&stub);

        // Harness at 0x000 (Win64 ABI requires callee-saved xmm6 preserved; real EXE function
        // 0x050ecc40 saves xmm6 at 0x050ecc4a and overwrites ymm6 at 0x050ecd27).
        let mut h = Vec::new();
        h.extend_from_slice(&[0x57, 0x41, 0x53]);                   // push rdi; push r11
        h.extend_from_slice(&[0x48, 0x83, 0xEC, 0x18]);             // sub rsp, 0x18 (16B-aligned)
        h.extend_from_slice(&[0xC5, 0xF9, 0x7F, 0x34, 0x24]);       // vmovdqa [rsp], xmm6
        h.extend_from_slice(&[0x49, 0x89, 0xCB]);                   // mov r11, rcx
        h.extend_from_slice(&[0x49, 0x89, 0xD0]);                   // mov r8, rdx
        // vmovss xmm2, [rip + disp32(0x810)]
        h.extend_from_slice(&[0xC5, 0xFA, 0x10, 0x15]);
        let d810 = (0x810i32) - ((h.len() as i32) + 4);
        h.extend_from_slice(&d810.to_le_bytes());
        h.extend_from_slice(&[0xB8, 0x78, 0x56, 0x34, 0x12]);       // mov eax, 0x12345678
        h.push(0xE9);
        let d100 = (0x100i32) - ((h.len() as i32) + 4);
        h.extend_from_slice(&d100.to_le_bytes());
        mem[0x000..h.len()].copy_from_slice(&h);

        // Resume at 0x080
        let r: &[u8] = &[
            0x3D, 0x78, 0x56, 0x34, 0x12, // cmp eax, 0x12345678
            0x0F, 0x94, 0xC0,             // sete al
            0x0F, 0xB6, 0xC0,             // movzx eax, al
            0xC1, 0xE0, 0x10,             // shl eax, 16
            0x09, 0xF8,                   // or eax, edi
            0xC5, 0xF9, 0x6F, 0x34, 0x24, // vmovdqa xmm6, [rsp]
            0x48, 0x83, 0xC4, 0x18,       // add rsp, 0x18
            0x41, 0x5B, 0x5F, 0xC3,       // pop r11; pop rdi; ret
        ];
        mem[0x080..0x080 + r.len()].copy_from_slice(r);

        let run: extern "win64" fn(*const u8, *mut u8) -> u32 =
            unsafe { std::mem::transmute(buf.ptr) };
        let set_env = |dt: f32, p0: u8, p1: u8| unsafe {
            (buf.ptr.add(0x800) as *mut u32).write(dt.to_bits());
            buf.ptr.add(0x804).write(p0);
            buf.ptr.add(0x805).write(p1);
        };

        let mut mat = vec![0u8; 0x90];
        let mut out = vec![0u8; 0x40];
        mat[0x54..0x58].copy_from_slice(&0.75f32.to_bits().to_le_bytes());

        // 1. fade_en == 0 (all 13 persistent materials) -> exact 1.0f regardless of dt
        mat[0x48] = 0;
        mat[0x44..0x48].copy_from_slice(&1.666_666f32.to_bits().to_le_bytes());
        set_env(1.0 / 60.0, 0, 0);
        let rc = run(mat.as_ptr(), out.as_mut_ptr());
        assert_eq!(rc, 0x0001_0870, "rax preserved & edi == 0x870");
        assert_eq!(u32::from_le_bytes(out[4..8].try_into().unwrap()), 0.75f32.to_bits());
        assert_eq!(u32::from_le_bytes(out[8..12].try_into().unwrap()), 1.0f32.to_bits());

        // 2. Mat 1 (60s), Mat 2 (300s), Mat 6 (1.666666s), plus custom T=12.5s (proves zero hardcoding)
        mat[0x48] = 1;
        for &t_fade in &[1.666_666f32, 12.5, 60.0, 300.0] {
            mat[0x44..0x48].copy_from_slice(&t_fade.to_bits().to_le_bytes());
            for &fps in &[30.0f32, 45.0, 60.0, 70.0, 120.0, 240.0] {
                let dt = 1.0 / fps;
                set_env(dt, 0, 0);
                assert_eq!(run(mat.as_ptr(), out.as_mut_ptr()), 0x0001_0870);
                let got = f32::from_bits(u32::from_le_bytes(out[8..12].try_into().unwrap()));
                let exp = (-dt / t_fade).exp();
                assert!(
                    (got - exp).abs() < 1.0e-6,
                    "T={t_fade} fps={fps}: got={got:.8} exp={exp:.8}"
                );
            }
        }

        // 3. Pause / dt<=0 / NaN / T_fade<=0 / NaN -> exact 1.0f
        mat[0x44..0x48].copy_from_slice(&1.666_666f32.to_bits().to_le_bytes());
        for &(dt, p0, p1) in &[
            (0.0, 0, 0),
            (-0.0, 0, 0),
            (-0.03, 0, 0),
            (f32::NAN, 0, 0),
            (1.0 / 60.0, 1, 0),
            (1.0 / 60.0, 0, 1),
        ] {
            set_env(dt, p0, p1);
            run(mat.as_ptr(), out.as_mut_ptr());
            assert_eq!(
                u32::from_le_bytes(out[8..12].try_into().unwrap()),
                1.0f32.to_bits(),
                "guard failed for dt={dt:?} p0={p0} p1={p1}"
            );
        }
        mat[0x44..0x48].copy_from_slice(&0.0f32.to_bits().to_le_bytes());
        set_env(1.0 / 60.0, 0, 0);
        run(mat.as_ptr(), out.as_mut_ptr());
        assert_eq!(u32::from_le_bytes(out[8..12].try_into().unwrap()), 1.0f32.to_bits());
    }

    #[test]
    fn f10_mat_blur4_dt_real_cpu_anchor_and_guards() {
        let buf = ExecBuf::new(4096);
        let mem = unsafe { std::slice::from_raw_parts_mut(buf.ptr, 4096) };
        mem.fill(0xCC);

        let stub = emit_f10_mat_blur4_dt_impl(0x100, 0x800, 0x804, 0x805, 0x080).unwrap();
        mem[0x100..0x100 + stub.len()].copy_from_slice(&stub);

        // Harness: push r11; mov r11, rcx; mov r8, rdx; vxorps xmm3, xmm3, xmm3; jmp 0x100
        let mut h = vec![0x41, 0x53, 0x49, 0x89, 0xCB, 0x49, 0x89, 0xD0, 0xC5, 0xE0, 0x57, 0xDB, 0xE9];
        let d100 = (0x100i32) - ((h.len() as i32) + 4);
        h.extend_from_slice(&d100.to_le_bytes());
        mem[0x000..h.len()].copy_from_slice(&h);
        mem[0x080..0x083].copy_from_slice(&[0x41, 0x5B, 0xC3]); // pop r11; ret

        let run: extern "win64" fn(*const u8, *mut u8) = unsafe { std::mem::transmute(buf.ptr) };
        let set_env = |dt: f32, p0: u8, p1: u8| unsafe {
            (buf.ptr.add(0x800) as *mut u32).write(dt.to_bits());
            buf.ptr.add(0x804).write(p0);
            buf.ptr.add(0x805).write(p1);
        };

        let mut mat = vec![0u8; 0x90];
        let mut out = vec![0u8; 0x40];
        mat[0x50..0x54].copy_from_slice(&1.0f32.to_bits().to_le_bytes());

        // 0 ULP exact at dt = 1/30
        set_env(f32::from_bits(0x3d08_8889), 0, 0);
        run(mat.as_ptr(), out.as_mut_ptr());
        assert_eq!(u32::from_le_bytes(out[0x3c..0x40].try_into().unwrap()), 1.0f32.to_bits());

        // 60 / 120 / 15 / 10 fps clamp
        for &(dt, exp) in &[
            (1.0 / 60.0f32, 0.5f32),
            (1.0 / 120.0, 0.25),
            (1.0 / 15.0, 2.0),
            (0.25, 2.0),
        ] {
            set_env(dt, 0, 0);
            run(mat.as_ptr(), out.as_mut_ptr());
            let got = f32::from_bits(u32::from_le_bytes(out[0x3c..0x40].try_into().unwrap()));
            assert!((got - exp).abs() < 1e-6, "dt={dt}: got={got} exp={exp}");
        }

        // Pause / dt<=0 / NaN -> 0.0f
        for &(dt, p0, p1) in &[
            (0.0, 0, 0),
            (-0.01, 0, 0),
            (f32::NAN, 0, 0),
            (1.0 / 30.0, 1, 0),
            (1.0 / 30.0, 0, 1),
        ] {
            set_env(dt, p0, p1);
            run(mat.as_ptr(), out.as_mut_ptr());
            assert_eq!(u32::from_le_bytes(out[0x3c..0x40].try_into().unwrap()), 0);
        }
    }

    #[test]
    fn f10_cb_frame_seed_real_cpu_writes_offset44() {
        let buf = ExecBuf::new(4096);
        let mem = unsafe { std::slice::from_raw_parts_mut(buf.ptr, 4096) };
        mem.fill(0xCC);
        let stub = emit_f10_cb_frame_seed_impl(0x100, 0x800, 0x080).unwrap();
        mem[0x100..0x100 + stub.len()].copy_from_slice(&stub);

        // Harness(rcx = out_3_dwords*, edx = orig_eax, xmm2 = orig_xmm1):
        //   sub rsp, 0x78; mov eax, edx; vmovaps xmm1, xmm2; jmp 0x100
        // Resume 0x080: copy [rsp+0x44], [rsp+0x60], [rsp+0x64] to [rcx+0..12]; add rsp, 0x78; ret
        let mut h = vec![
            0x48, 0x83, 0xEC, 0x78, // sub rsp, 0x78
            0x89, 0xD0,             // mov eax, edx
            0xC5, 0xF8, 0x28, 0xCA, // vmovaps xmm1, xmm2
            0xE9,
        ];
        let d100 = (0x100i32) - ((h.len() as i32) + 4);
        h.extend_from_slice(&d100.to_le_bytes());
        mem[0x000..h.len()].copy_from_slice(&h);

        let r: &[u8] = &[
            0x8B, 0x44, 0x24, 0x44, 0x89, 0x01,       // [rcx+0] = [rsp+0x44]
            0x8B, 0x44, 0x24, 0x60, 0x89, 0x41, 0x04, // [rcx+4] = [rsp+0x60]
            0x8B, 0x44, 0x24, 0x64, 0x89, 0x41, 0x08, // [rcx+8] = [rsp+0x64]
            0x48, 0x83, 0xC4, 0x78, 0xC3,
        ];
        mem[0x080..0x080 + r.len()].copy_from_slice(r);

        let run: extern "win64" fn(*mut u32, u32, f32) = unsafe { std::mem::transmute(buf.ptr) };
        unsafe {
            (buf.ptr.add(0x800) as *mut u32).write(0xCAFE_BABEu32);
        }
        let mut out = [0u32; 3];
        run(out.as_mut_ptr(), 4, 0.03125f32);
        assert_eq!(out[0], 0.03125f32.to_bits());
        assert_eq!(out[1], 4);
        assert_eq!(out[2], 0xCAFE_BABEu32);
    }

    #[test]
    fn f17_ped_dirt_throttle_dt_real_cpu_all_branches_and_sentinels() {
        let buf = ExecBuf::new(4096);
        let mem = unsafe { std::slice::from_raw_parts_mut(buf.ptr, 4096) };
        mem.fill(0xCC);
        // resume = 0x080 (returns (1, xmm6)), early_exit = 0x0A0 (returns (0, xmm6))
        let stub = emit_f17_ped_dirt_throttle_dt_impl(0x100, 0x080, 0x0A0).unwrap();
        mem[0x100..0x100 + stub.len()].copy_from_slice(&stub);

        // Harness(xmm0 = dt_frame -> xmm6, xmm1 = accum -> xmm7, r8 = out_dt_ptr*):
        //   sub rsp, 0x28; vmovaps [rsp+0x10], xmm6; vmovaps [rsp+0x00], xmm7
        //   vmovaps xmm6, xmm0; vmovaps xmm7, xmm1; jmp 0x100
        let mut h = vec![
            0x48, 0x83, 0xEC, 0x28,
            0xC5, 0xF8, 0x29, 0x74, 0x24, 0x10,
            0xC5, 0xF8, 0x29, 0x3C, 0x24,
            0xC5, 0xF8, 0x28, 0xF0, // vmovaps xmm6, xmm0
            0xC5, 0xF8, 0x28, 0xF9, // vmovaps xmm7, xmm1
            0xE9,
        ];
        let d100 = (0x100i32) - ((h.len() as i32) + 4);
        h.extend_from_slice(&d100.to_le_bytes());
        mem[0x000..h.len()].copy_from_slice(&h);

        // Resume @ 0x080: vmovss [r8], xmm6; mov eax, 1; restore xmm6/7; add rsp, 0x28; ret
        let resume_ep: &[u8] = &[
            0xC4, 0xC1, 0x7A, 0x11, 0x30,       // vmovss [r8], xmm6
            0xB8, 0x01, 0x00, 0x00, 0x00,       // mov eax, 1
            0xC5, 0xF8, 0x28, 0x74, 0x24, 0x10, // vmovaps xmm6, [rsp+0x10]
            0xC5, 0xF8, 0x28, 0x3C, 0x24,       // vmovaps xmm7, [rsp]
            0x48, 0x83, 0xC4, 0x28, 0xC3,
        ];
        mem[0x080..0x080 + resume_ep.len()].copy_from_slice(resume_ep);

        // Early exit @ 0x0A0: vmovss [r8], xmm6; xor eax, eax; restore xmm6/7; add rsp, 0x28; ret
        let early_ep: &[u8] = &[
            0xC4, 0xC1, 0x7A, 0x11, 0x30,
            0x31, 0xC0,
            0xC5, 0xF8, 0x28, 0x74, 0x24, 0x10,
            0xC5, 0xF8, 0x28, 0x3C, 0x24,
            0x48, 0x83, 0xC4, 0x28, 0xC3,
        ];
        mem[0x0A0..0x0A0 + early_ep.len()].copy_from_slice(early_ep);

        let run: extern "win64" fn(f32, f32, *mut f32) -> u32 = unsafe { std::mem::transmute(buf.ptr) };

        // 1. accum < 2.0 -> early exit (0), xmm6 preserved
        for &acc in &[0.0f32, 0.016, 1.9999] {
            let mut out = -1.0f32;
            assert_eq!(run(1.0 / 60.0, acc, &mut out), 0, "acc={acc}");
            assert_eq!(out.to_bits(), (1.0f32 / 60.0).to_bits());
        }

        // 2. 2.0 <= accum <= 10.0 -> resume (1), xmm6 = accum (frame-rate independent!)
        for &acc in &[2.0f32, 2.0083333, 2.0333333, 5.5, 10.0] {
            let mut out = -1.0f32;
            assert_eq!(run(1.0 / 120.0, acc, &mut out), 1, "acc={acc}");
            assert_eq!(out.to_bits(), acc.to_bits(), "acc={acc}");
        }

        // 3. 10.0 < accum < 1e6 -> clamped to 10.0f
        for &acc in &[10.01f32, 42.0, 999_999.0] {
            let mut out = -1.0f32;
            assert_eq!(run(1.0 / 60.0, acc, &mut out), 1, "acc={acc}");
            assert_eq!(out.to_bits(), 10.0f32.to_bits(), "acc={acc}");
        }

        // 4. Sentinel (1e6, 1e8, +Inf) and NaN -> resume (1), original xmm6 preserved!
        for &acc in &[1_000_000.0f32, 1e8, f32::INFINITY, f32::NAN] {
            let mut out = -1.0f32;
            assert_eq!(run(1.0 / 60.0, acc, &mut out), 1, "acc={acc:?}");
            assert_eq!(out.to_bits(), (1.0f32 / 60.0).to_bits(), "acc={acc:?}");
        }

        // 5. Simulate 20s throttled Ped dirt accumulation across 30/45/60/70/120 fps:
        //    total_eff + residual_acc == 20.0s (zero lost time!) and each trigger integrates ~2.0s
        //    across ALL frame rates (before: 0.30s @ 30fps, 0.08s @ 120fps!).
        for &fps in &[30u32, 45, 60, 70, 120] {
            let dt = 1.0f32 / (fps as f32);
            let mut acc = 0.0f32;
            let mut total_eff = 0.0f32;
            let mut triggers = 0u32;
            for _ in 0..(20 * fps) {
                acc += dt;
                let mut eff = 0.0f32;
                if run(dt, acc, &mut eff) == 1 {
                    total_eff += eff;
                    triggers += 1;
                    acc = 0.0;
                }
            }
            assert!(triggers == 9 || triggers == 10, "fps={fps}: triggers={triggers}");
            assert!(
                (total_eff + acc - 20.0).abs() < 1e-2,
                "fps={fps}: total_eff={total_eff:.4} acc={acc:.4}"
            );
            assert!(
                total_eff >= 18.0 && total_eff <= 20.05,
                "fps={fps}: total_eff={total_eff:.4}"
            );
        }
    }

    #[test]
    fn f01_disturber_trail_30hz_gate_real_cpu_two_grids_wrap_reset_and_rates() {
        #[repr(C)]
        struct FakeGrid {
            rst0: u8,
            _pad0: [u8; 3],
            rst1: u8,
            _pad1: [u8; 3],
            seq: u32,
        }
        #[repr(C)]
        struct FakeCmdVtbl {
            pad: [usize; 0x160 / 8],
            dispatch: usize,
        }
        #[repr(C)]
        struct FakeCmd {
            vtbl: *const FakeCmdVtbl,
            calls: u32,
            last_x: u32,
            last_y: u32,
            last_z: u32,
        }
        extern "win64" fn fake_dispatch(cmd: *mut FakeCmd, x: u32, y: u32, z: u32) {
            unsafe {
                (*cmd).calls += 1;
                (*cmd).last_x = x;
                (*cmd).last_y = y;
                (*cmd).last_z = z;
            }
        }

        let buf = ExecBuf::new(4096);
        let mem = unsafe { std::slice::from_raw_parts_mut(buf.ptr, 4096) };
        mem.fill(0xCC);

        // Put dispatch epilogue (0x00aa2caf..0x00aa2cbf) at 0x080
        let epilogue: &[u8] = &[
            0x48, 0x83, 0xC4, 0x38, // add rsp, 0x38
            0x5B, 0x5F, 0x5E, 0x41, 0x5C, 0x41, 0x5E, 0x41, 0x5F, // pop rbx..r15
            0x48, 0xFF, 0xE0, // jmp rax
        ];
        mem[0x080..0x080 + epilogue.len()].copy_from_slice(epilogue);

        // Emit stub at 0x100 with FakeGrid offsets: seq=8, rst0=0, rst1=4 (inline table)
        let stub = emit_f01_disturber_trail_30hz_gate_impl(0x100, 0x080, 8, 0, 4, None).unwrap();
        mem[0x100..0x100 + stub.len()].copy_from_slice(&stub);

        // Harness matching 0x00aa2af0 prologue (rcx=grid*, rdx=cmd*, r8d=groups):
        //   push r15; push r14; push r12; push rsi; push rdi; push rbx; sub rsp, 0x38
        //   mov rbx, rcx; mov rsi, rdx; mov edi, r8d; jmp 0x100
        let mut h = vec![
            0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53,
            0x48, 0x83, 0xEC, 0x38,
            0x48, 0x89, 0xCB, // mov rbx, rcx
            0x48, 0x89, 0xD6, // mov rsi, rdx
            0x44, 0x89, 0xC7, // mov edi, r8d
            0xE9,
        ];
        let d100 = (0x100i32) - ((h.len() as i32) + 4);
        h.extend_from_slice(&d100.to_le_bytes());
        mem[0x000..h.len()].copy_from_slice(&h);

        let run: extern "win64" fn(*const FakeGrid, *mut FakeCmd, u32) =
            unsafe { std::mem::transmute(buf.ptr) };

        let vtbl = FakeCmdVtbl {
            pad: [0; 0x160 / 8],
            dispatch: fake_dispatch as *const () as usize,
        };
        let mut cmd = FakeCmd {
            vtbl: &vtbl,
            calls: 0,
            last_x: 0,
            last_y: 0,
            last_z: 0,
        };
        let mut g0 = FakeGrid { rst0: 0, _pad0: [0; 3], rst1: 0, _pad1: [0; 3], seq: 100 };
        let mut g1 = FakeGrid { rst0: 0, _pad0: [0; 3], rst1: 0, _pad1: [0; 3], seq: 100 };

        // 1. First call per grid always dispatches & records args (x=y=groups, z=1)
        run(&g0, &mut cmd, 32);
        assert_eq!((cmd.calls, cmd.last_x, cmd.last_y, cmd.last_z), (1, 32, 32, 1));
        run(&g1, &mut cmd, 64);
        assert_eq!((cmd.calls, cmd.last_x, cmd.last_y, cmd.last_z), (2, 64, 64, 1));

        // 2. Same seq (no 30Hz step / paused) -> skipped cleanly (0 dispatches, stack balanced!)
        run(&g0, &mut cmd, 32);
        run(&g1, &mut cmd, 64);
        assert_eq!(cmd.calls, 2);

        // 3. Reset flags force dispatch even with unchanged seq
        g0.rst0 = 1;
        run(&g0, &mut cmd, 32);
        assert_eq!(cmd.calls, 3);
        g0.rst0 = 0;
        g1.rst1 = 1;
        run(&g1, &mut cmd, 64);
        assert_eq!(cmd.calls, 4);
        g1.rst1 = 0;

        // 4. u32 wraparound (0xFFFF_FFFF -> 0) dispatches cleanly
        g0.seq = u32::MAX;
        run(&g0, &mut cmd, 32);
        assert_eq!(cmd.calls, 5);
        g0.seq = 0;
        run(&g0, &mut cmd, 32);
        assert_eq!(cmd.calls, 6);
        run(&g0, &mut cmd, 32);
        assert_eq!(cmd.calls, 6);

        // 5. Simulate 10s across 30/45/60/70/120 fps using exact 0x04fefb40 accumulator:
        //    both grids must dispatch ~300 times in 10s (30.0 Hz/grid = 60.0 Hz total) at ALL fps!
        let step_dt = f32::from_bits(0x3d08_8889);
        for &fps in &[30u32, 45, 60, 70, 120] {
            let mut acc = 0.0f32;
            let dt = 1.0f32 / (fps as f32);
            let before = cmd.calls;
            let mut steps = 0u32;
            for _ in 0..(10 * fps) {
                let d = dt.min(step_dt);
                acc += d;
                if acc >= step_dt {
                    while acc >= step_dt {
                        acc -= step_dt;
                    }
                    g0.seq = g0.seq.wrapping_add(1);
                    g1.seq = g1.seq.wrapping_add(1);
                    steps += 1;
                }
                run(&g0, &mut cmd, 32);
                run(&g1, &mut cmd, 64);
            }
            let dispatches = cmd.calls - before;
            assert_eq!(dispatches, steps * 2, "fps={fps}: exact 1:1 lockstep with SWE_30Hz");
            assert!(
                (295..=305).contains(&steps),
                "fps={fps}: steps={steps} (expected ~300 in 10s)"
            );
        }
    }

    #[test]
    fn f01_disturber_trail_30hz_gate_strict_wx_rx_code_rw_bss() {
        #[repr(C)]
        struct FakeGrid {
            rst0: u8,
            _pad0: [u8; 3],
            rst1: u8,
            _pad1: [u8; 3],
            seq: u32,
        }
        #[repr(C)]
        struct FakeCmdVtbl {
            pad: [usize; 0x160 / 8],
            dispatch: usize,
        }
        #[repr(C)]
        struct FakeCmd {
            vtbl: *const FakeCmdVtbl,
            calls: u32,
        }
        extern "win64" fn fake_dispatch(cmd: *mut FakeCmd, _x: u32, _y: u32, _z: u32) {
            unsafe {
                (*cmd).calls += 1;
            }
        }

        // Allocate 2 adjacent 4 KiB pages: page 0 = strictly RX code, page 1 = strictly RW BSS!
        let buf = ExecBuf::new(8192);
        let mem = unsafe { std::slice::from_raw_parts_mut(buf.ptr, 8192) };
        mem[..4096].fill(0xCC);
        mem[4096..].fill(0x00);

        let epilogue: &[u8] = &[
            0x48, 0x83, 0xC4, 0x38,
            0x5B, 0x5F, 0x5E, 0x41, 0x5C, 0x41, 0x5E, 0x41, 0x5F,
            0x48, 0xFF, 0xE0,
        ];
        mem[0x080..0x080 + epilogue.len()].copy_from_slice(epilogue);

        // Emit stub at 0x100 pointing its 64B slot table to 0x1000 (RW page 1)
        let stub =
            emit_f01_disturber_trail_30hz_gate_impl(0x100, 0x080, 8, 0, 4, Some(0x1000)).unwrap();
        let stub_inline =
            emit_f01_disturber_trail_30hz_gate_impl(0x100, 0x080, 8, 0, 4, None).unwrap();
        assert!(
            stub.len() + 64 <= stub_inline.len(),
            "W^X stub must omit inline 64B mutable table"
        );
        mem[0x100..0x100 + stub.len()].copy_from_slice(&stub);

        let mut h = vec![
            0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53,
            0x48, 0x83, 0xEC, 0x38,
            0x48, 0x89, 0xCB,
            0x48, 0x89, 0xD6,
            0x44, 0x89, 0xC7,
            0xE9,
        ];
        let d100 = (0x100i32) - ((h.len() as i32) + 4);
        h.extend_from_slice(&d100.to_le_bytes());
        mem[0x000..h.len()].copy_from_slice(&h);

        // Enforce hardware W^X via VirtualProtect: page 0 = PAGE_EXECUTE_READ, page 1 = PAGE_READWRITE!
        let mut old = 0u32;
        assert_ne!(
            unsafe { VirtualProtect(buf.ptr as *mut _, 4096, PAGE_EXECUTE_READ, &mut old) },
            0
        );
        assert_ne!(
            unsafe {
                VirtualProtect(
                    buf.ptr.add(4096) as *mut _,
                    4096,
                    PAGE_READWRITE,
                    &mut old,
                )
            },
            0
        );

        let run: extern "win64" fn(*const FakeGrid, *mut FakeCmd, u32) =
            unsafe { std::mem::transmute(buf.ptr) };
        let vtbl = FakeCmdVtbl {
            pad: [0; 0x160 / 8],
            dispatch: fake_dispatch as *const () as usize,
        };
        let mut cmd = FakeCmd { vtbl: &vtbl, calls: 0 };
        let mut g0 = FakeGrid { rst0: 0, _pad0: [0; 3], rst1: 0, _pad1: [0; 3], seq: 42 };

        run(&g0, &mut cmd, 16);
        assert_eq!(cmd.calls, 1);
        run(&g0, &mut cmd, 16);
        assert_eq!(cmd.calls, 1);
        g0.seq = 43;
        run(&g0, &mut cmd, 16);
        assert_eq!(cmd.calls, 2);

        // Verify the slot table in RW page 1 recorded g0's pointer and seq=43
        let recorded_ptr = unsafe { (buf.ptr.add(4096) as *const usize).read() };
        let recorded_seq = unsafe { (buf.ptr.add(4096 + 8) as *const u32).read() };
        assert_eq!(recorded_ptr, (&g0 as *const FakeGrid) as usize);
        assert_eq!(recorded_seq, 43);
    }

    #[test]
    fn f15_secmo_keepalive_ms_real_cpu_all_framerates_and_reg_preservation() {
        let buf = ExecBuf::new(4096);
        let mem = unsafe { std::slice::from_raw_parts_mut(buf.ptr, 4096) };
        mem.fill(0xCC);

        // Emit ka4 (store_in_stub=true) at 0x100: zero->0x080, done->0x090
        let stub_ka4 = emit_f15_secmo_ka_dec_impl(0x100, 0x800, 0x14, 0x080, 0x090, true).unwrap();
        mem[0x100..0x100 + stub_ka4.len()].copy_from_slice(&stub_ka4);

        // Harness(rcx = obj*, edx = orig_al):
        //   push rbx; mov rbx, rcx; mov eax, edx; jmp 0x100
        let mut h = vec![0x53, 0x48, 0x89, 0xCB, 0x89, 0xD0, 0xE9];
        let d100 = (0x100i32) - ((h.len() as i32) + 4);
        h.extend_from_slice(&d100.to_le_bytes());
        mem[0x000..h.len()].copy_from_slice(&h);

        // zero @ 0x080: return (1 << 8) | al
        mem[0x080..0x089].copy_from_slice(&[0x0F, 0xB6, 0xC0, 0x0D, 0x00, 0x01, 0x00, 0x00, 0x5B]);
        mem[0x089] = 0xC3;
        // done @ 0x090: return (0 << 8) | al
        mem[0x090..0x095].copy_from_slice(&[0x0F, 0xB6, 0xC0, 0x5B, 0xC3]);

        let run_ka4: extern "win64" fn(*mut u8, u32) -> u32 =
            unsafe { std::mem::transmute(buf.ptr) };
        let set_dt = |dt: f32| unsafe {
            (buf.ptr.add(0x800) as *mut u32).write(dt.to_bits());
        };

        let mut obj = [0u8; 0x20];

        // 1. 30 fps exact 3-frame equivalence (198 -> 131 -> 64 -> 0 -> trigger on 4th check)
        //    and verify `al` (0x5A) is preserved on BOTH done & zero exits!
        set_dt(f32::from_bits(0x3d08_8889));
        obj[0x14] = 198;
        assert_eq!(run_ka4(obj.as_mut_ptr(), 0x5A), 0x005A);
        assert_eq!(obj[0x14], 131);
        assert_eq!(run_ka4(obj.as_mut_ptr(), 0x5A), 0x005A);
        assert_eq!(obj[0x14], 64);
        assert_eq!(run_ka4(obj.as_mut_ptr(), 0x5A), 0x005A);
        assert_eq!(obj[0x14], 0);
        assert_eq!(run_ka4(obj.as_mut_ptr(), 0x5A), 0x015A); // zero trigger!

        // 2. Across 30/48/60/70/120 fps, wall-clock from init=198 to reaching 0 is 95..105 ms!
        for &fps in &[30u32, 48, 60, 70, 120] {
            let dt = 1.0f32 / (fps as f32);
            set_dt(dt);
            obj[0x14] = 198;
            let mut dec_frames = 0u32;
            loop {
                let r = run_ka4(obj.as_mut_ptr(), 0x33);
                assert_eq!(r & 0xFF, 0x33, "al clobbered at fps={fps}");
                if (r >> 8) == 1 {
                    break;
                }
                dec_frames += 1;
                assert!(dec_frames < 100);
            }
            let ms = (dec_frames as f32) * dt * 1000.0;
            assert!(
                (95.0..=105.0).contains(&ms),
                "fps={fps}: dec_frames={dec_frames}, wall_ms={ms:.2} (expected 95..105 ms)"
            );
        }

        // 3. NaN / dt<=0 still decrements by 1 (never stalls forever); stutter dt=0.5s zeroes in 1 step
        for &bad_dt in &[0.0f32, -0.01, f32::NAN] {
            set_dt(bad_dt);
            obj[0x14] = 5;
            assert_eq!(run_ka4(obj.as_mut_ptr(), 0x11), 0x0011);
            assert_eq!(obj[0x14], 4);
        }
        set_dt(0.5);
        obj[0x14] = 198;
        assert_eq!(run_ka4(obj.as_mut_ptr(), 0x11), 0x0011);
        assert_eq!(obj[0x14], 0);
    }

    #[test]
    fn f15_secmo_ema_dt_real_cpu_anchor_step_response_and_eflags() {
        let buf = ExecBuf::new(4096);
        let mem = unsafe { std::slice::from_raw_parts_mut(buf.ptr, 4096) };
        mem.fill(0xCC);

        // ema @ 0x800, flag @ 0x804, resume @ 0x080
        let stub = emit_f15_secmo_ema_dt_impl(0x100, 0x800, 0x804, 0x080).unwrap();
        mem[0x100..0x100 + stub.len()].copy_from_slice(&stub);

        // Harness(xmm0 = sys_dt, xmm1 = 0.5f): jmp 0x100
        let mut h = vec![0xE9];
        let d100 = (0x100i32) - ((h.len() as i32) + 4);
        h.extend_from_slice(&d100.to_le_bytes());
        mem[0x000..h.len()].copy_from_slice(&h);

        // Resume @ 0x080: setne al; movzx eax, al; ret (tests EFLAGS from cmp [flag], 0!)
        mem[0x080..0x087].copy_from_slice(&[0x0F, 0x95, 0xC0, 0x0F, 0xB6, 0xC0, 0xC3]);

        let run: extern "win64" fn(f32, f32) -> u32 = unsafe { std::mem::transmute(buf.ptr) };
        let set_ema = |v: f32| unsafe { (buf.ptr.add(0x800) as *mut u32).write(v.to_bits()); };
        let get_ema = || unsafe { f32::from_bits((buf.ptr.add(0x800) as *const u32).read()) };
        let set_flag = |f: u8| unsafe { buf.ptr.add(0x804).write(f); };

        // 1. prev == 0.0 -> alpha = 1.0 (instant init), flag=0 -> returns 0, flag=1 -> returns 1
        set_ema(0.0);
        set_flag(0);
        assert_eq!(run(1.0 / 60.0, 0.5), 0);
        let init_val = get_ema();
        assert!((init_val - (1.0 / 60.0) / 0.5).abs() < 1e-6);

        set_ema(0.0);
        set_flag(1);
        assert_eq!(run(1.0 / 60.0, 0.5), 1);

        // 2. dt = 1/30 -> 0 ULP exact alpha = 0.5f
        let dt30 = f32::from_bits(0x3d08_8889);
        let prev = 0.125f32;
        set_ema(prev);
        set_flag(0);
        assert_eq!(run(dt30, 0.5), 0);
        let sample30 = dt30 / 0.5f32.max(dt30);
        let expected30 = prev + 0.5f32 * (sample30 - prev);
        assert_eq!(get_ema().to_bits(), expected30.to_bits(), "dt=1/30 must be 0 ULP exact");

        // 3. Step response 95% convergence time across 30/45/60/70/120 fps: ~144 ms (exact log2(20)/30 = 144.06 ms)
        //    And steady fade-in duration (1 / (fps * steady_ema)) == 0.500s at ALL frame rates!
        for &fps in &[30u32, 45, 60, 70, 120] {
            let dt = 1.0f32 / (fps as f32);
            let target = dt / 0.5f32;
            // Start from 2x target (simulated hitch), step to steady dt, measure time to close 95% of gap
            let start = target * 2.0;
            set_ema(start);
            let mut t95_ms = None;
            for f in 1..=(2 * fps) {
                run(dt, 0.5);
                let cur = get_ema();
                let frac_rem = (cur - target).abs() / (start - target).abs();
                if t95_ms.is_none() && frac_rem <= 0.05 {
                    t95_ms = Some((f as f32) * dt * 1000.0);
                }
            }
            let t95 = t95_ms.expect("never converged");
            assert!(
                (135.0..=170.0).contains(&t95),
                "fps={fps}: t95={t95:.2} ms (expected ~144 ms)"
            );
            let steady_fade_s = 1.0 / ((fps as f32) * get_ema());
            assert!(
                (steady_fade_s - 0.5).abs() < 1e-4,
                "fps={fps}: steady_fade_s={steady_fade_s:.6}"
            );
        }
    }
}
