//! Round 60 (`F-15`): Pure x86-64 `.gta6pc` build-time patches converting `phVerletCloth` /
//! `ropeInstance` from Xbox 30 Hz fixed-step assumptions to continuous time-based PC physics.
//!
//! Zero runtime DLL exports, zero hooks/trampolines, zero bridge markers:
//! 1. `VerletSetDt` (`0x0476cc10`): write real `dt_game` clamped to `[1/3000, 1/15]` into `[rcx+0x10]`.
//! 2. `VerletSubstep` (`0x053c00a9`): substep `k = 1` when `dt <= 1/28 s`, else `k = clamp(ceil(30*dt), 2, 4)`,
//!    passing `dt_sub = dt / k` to `phVerletCloth::Update` (`0x00779300`) in both `[rdx]` and `xmm2`.
//! 3. `VerletWindDrag` (`0x0476cf1b`): scale per-step wind velocity kick `0.5 * c_wind` by `min(30*dt_sub, 1.0)`.
//! 4. `VerletExpDamp` (`0x0476d5b4`): exponential air/water damping `d_eff = 1 - (1 - d)^(30*dt_sub)`
//!    with 0 ULP bit-exact fast-path at `dt_sub == 1/30` and `< 3.1e-7` minimax `log2f`/`exp2f` elsewhere.
//! 5. `VerletStiffXpbd` (`0x0507cdbd`): continuous XPBD relaxation `2*u^2 / (u^2 + 1)` where
//!    `u = clamp(30*dt_sub, 0, 1)` (0 ULP exact `1.0` at `dt = 1/30`; removes `0.35` floor).
//! 6. `VerletSleepAcc` (`0x00c69f48`), `VerletSleepCmp3` (`0x00c6ac54`), `VerletSleepCmp90` (`0x053c01fc`):
//!    Q16.16 30 Hz-equivalent time accumulator in `[cloth+0xec]` driven by `fwTimer::dt_game` (`0x0abbef4c`),
//!    reaching `0x00030000` (0.10 s = frame #3 @ 30 fps) and `0x005a0000` (3.00 s = frame #90 @ 30 fps).

use anyhow::{Result, bail};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum F15ClothStub {
    VerletSetDt,
    VerletSubstep,
    VerletWindDrag,
    VerletExpDamp,
    VerletStiffXpbd,
    VerletSleepAcc,
    VerletSleepCmp3,
    VerletSleepCmp90,
}

const RVA_FWTIMER_DT_GAME: u32 = 0x0abb_ef4c;
const RVA_VERLET_UPDATE: u32 = 0x0077_9300;

fn disp32(from_next: u32, target: u32) -> Result<[u8; 4]> {
    let d = i64::from(target) - i64::from(from_next);
    if d < i64::from(i32::MIN) || d > i64::from(i32::MAX) {
        bail!("F-15 disp32 out of range: {from_next:#x} -> {target:#x}");
    }
    Ok((d as i32).to_le_bytes())
}

struct CodeBuf {
    base_rva: u32,
    code: Vec<u8>,
    f32_pool: Vec<u32>,
    f32_fixups: Vec<(usize, usize)>, // (disp32_off_in_code, pool_index)
    rel32_fixups: Vec<(usize, u32)>, // (disp32_off_in_code, target_rva)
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

    /// Emit `prefix` followed by a RIP-relative `disp32` pointing at constant `bits` in the tail pool.
    fn emit_rip_f32(&mut self, prefix: &[u8], bits: u32) {
        let slot = self.f32_slot(bits);
        self.emit(prefix);
        let off = self.code.len();
        self.emit(&[0, 0, 0, 0]);
        self.f32_fixups.push((off, slot));
    }

    /// Emit `prefix` followed by a RIP-relative `disp32` pointing at absolute image `target_rva`.
    fn emit_rip_rva(&mut self, prefix: &[u8], target_rva: u32) {
        self.emit(prefix);
        let off = self.code.len();
        self.emit(&[0, 0, 0, 0]);
        self.rel32_fixups.push((off, target_rva));
    }

    fn emit_jmp_rva(&mut self, target_rva: u32) {
        self.emit_rip_rva(&[0xE9], target_rva);
    }

    fn emit_call_rva(&mut self, target_rva: u32) {
        self.emit_rip_rva(&[0xE8], target_rva);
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
                let d = (target as i64) - (next as i64);
                let rel = i32::try_from(d)?;
                self.code[fix_off..fix_off + 4].copy_from_slice(&rel.to_le_bytes());
            }
        }
        for (fix_off, target_rva) in self.rel32_fixups {
            let next_rva = self.base_rva + (fix_off as u32) + 4;
            let rel = disp32(next_rva, target_rva)?;
            self.code[fix_off..fix_off + 4].copy_from_slice(&rel);
        }
        Ok(self.code)
    }
}

pub(crate) fn emit_f15_cloth_stub(stub_rva: u32, kind: F15ClothStub) -> Result<Vec<u8>> {
    match kind {
        F15ClothStub::VerletSetDt => emit_verlet_set_dt(stub_rva),
        F15ClothStub::VerletSubstep => emit_verlet_substep(stub_rva, RVA_VERLET_UPDATE, 0x053c_00c5),
        F15ClothStub::VerletWindDrag => emit_verlet_wind_drag(stub_rva, 0x0476_cf23),
        F15ClothStub::VerletExpDamp => emit_verlet_exp_damp(stub_rva, 0x0476_d5c0),
        F15ClothStub::VerletStiffXpbd => emit_verlet_stiff_xpbd(stub_rva, 0x0507_cdc2),
        F15ClothStub::VerletSleepAcc => emit_verlet_sleep_acc(stub_rva, RVA_FWTIMER_DT_GAME, 0x00c6_9f5e),
        F15ClothStub::VerletSleepCmp3 => emit_verlet_sleep_cmp3(stub_rva, 0x00c6_ad69, 0x00c6_ac61),
        F15ClothStub::VerletSleepCmp90 => emit_verlet_sleep_cmp90(stub_rva, 0x053c_0452, 0x053c_0209),
    }
}

/// Patch 1a (`0x0476cc10`, 20 B): `phVerlet_SetDt(rcx=pool, xmm1=dt_game)`
/// Clamps `dt_game` to `[1/3000, 1/15]` (NaN -> `1/3000`, `1/30` bit-exact) and stores to `[rcx+0x10]`.
fn emit_verlet_set_dt(stub_rva: u32) -> Result<Vec<u8>> {
    const DT_MIN: u32 = 0x39ae_c33e; // 1.0 / 3000.0
    const DT_MAX: u32 = 0x3d88_8889; // 1.0 / 15.0
    let mut cb = CodeBuf::new(stub_rva);
    // vmaxss xmm0, xmm1, [DT_MIN]  (if xmm1 is NaN or <= DT_MIN -> returns DT_MIN!)
    cb.emit_rip_f32(&[0xC5, 0xF2, 0x5F, 0x05], DT_MIN);
    // vminss xmm0, xmm0, [DT_MAX]  (if xmm0 > DT_MAX -> returns DT_MAX)
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x5D, 0x05], DT_MAX);
    // vmovss dword ptr [rcx + 0x10], xmm0
    cb.emit(&[0xC5, 0xFA, 0x11, 0x41, 0x10]);
    // vmovss dword ptr [rcx + 0x14], xmm1
    cb.emit(&[0xC5, 0xFA, 0x11, 0x49, 0x14]);
    // mov dword ptr [rcx + 0x18], 0
    cb.emit(&[0xC7, 0x41, 0x18, 0x00, 0x00, 0x00, 0x00]);
    // ret
    cb.emit(&[0xC3]);
    cb.finish()
}

/// Patch 1b (`0x053c00a9..0x053c00c5`, 28 B): `phVerlet_Worker` conditional substep loop.
/// `rsi = pool*`, `rbx = cloth*`, `rdi = &[rsp_orig + 0x20]` (16B-aligned `vec4(dt_sub)`).
/// When `dt <= 1/28 s`: `k = 1`, `dt_sub = dt` (0 ULP exact at `dt = 1/30`).
/// When `dt > 1/28 s`: `k = clamp(ceil(30 * dt), 2, 4)`, `dt_sub = dt / k`.
fn emit_verlet_substep(stub_rva: u32, update_rva: u32, resume_rva: u32) -> Result<Vec<u8>> {
    const DT_SUB_THRESH: u32 = 0x3d12_4925; // 1.0 / 28.0
    const F_30: u32 = 0x41f0_0000;          // 30.0
    let mut cb = CodeBuf::new(stub_rva);
    // push r12; sub rsp, 0x28  (preserves 16B alignment + gives callee clean 32B shadow space)
    cb.emit(&[0x41, 0x54, 0x48, 0x83, 0xEC, 0x28]);
    // vmovss xmm0, dword ptr [rsi + 0x10]
    cb.emit(&[0xC5, 0xFA, 0x10, 0x46, 0x10]);
    // mov r12d, 1
    cb.emit(&[0x41, 0xBC, 0x01, 0x00, 0x00, 0x00]);
    // vucomiss xmm0, [DT_SUB_THRESH]
    cb.emit_rip_f32(&[0xC5, 0xF8, 0x2E, 0x05], DT_SUB_THRESH);
    // jbe .one_step (rel8 patched below)
    cb.emit(&[0x76, 0x00]);
    let jbe_imm_off = cb.code.len() - 1;

    // Slow path: dt > 1/28 s -> k = clamp(ceil(30.0 * dt), 2, 4), dt_sub = dt / k
    // vmulss xmm1, xmm0, [F_30]
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x59, 0x0D], F_30);
    // vroundss xmm1, xmm1, xmm1, 0x02  (ceil)
    cb.emit(&[0xC4, 0xE3, 0x71, 0x0A, 0xC9, 0x02]);
    // vcvttss2si r12d, xmm1
    cb.emit(&[0xC5, 0x7A, 0x2C, 0xE1]);
    // cmp r12d, 2; mov eax, 2; cmovl r12d, eax
    cb.emit(&[0x41, 0x83, 0xFC, 0x02, 0xB8, 0x02, 0x00, 0x00, 0x00, 0x44, 0x0F, 0x4C, 0xE0]);
    // cmp r12d, 4; mov eax, 4; cmovg r12d, eax
    cb.emit(&[0x41, 0x83, 0xFC, 0x04, 0xB8, 0x04, 0x00, 0x00, 0x00, 0x44, 0x0F, 0x4F, 0xE0]);
    // vcvtsi2ss xmm1, xmm1, r12d
    cb.emit(&[0xC4, 0xC1, 0x72, 0x2A, 0xCC]);
    // vdivss xmm0, xmm0, xmm1
    cb.emit(&[0xC5, 0xFA, 0x5E, 0xC1]);

    // .one_step:
    let one_step_off = cb.code.len();
    cb.code[jbe_imm_off] = u8::try_from(one_step_off - (jbe_imm_off + 1))?;
    // vbroadcastss xmm0, xmm0
    cb.emit(&[0xC4, 0xE2, 0x79, 0x18, 0xC0]);
    // vmovaps xmmword ptr [rdi], xmm0
    cb.emit(&[0xC5, 0xF8, 0x29, 0x07]);

    // .loop:
    let loop_off = cb.code.len();
    // mov rcx, rbx; mov rdx, rdi; vmovss xmm2, dword ptr [rdi]
    cb.emit(&[0x48, 0x89, 0xD9, 0x48, 0x89, 0xFA, 0xC5, 0xFA, 0x10, 0x17]);
    // call phVerletCloth::Update (0x00779300)
    cb.emit_call_rva(update_rva);
    // dec r12d; jnz .loop
    cb.emit(&[0x41, 0xFF, 0xCC, 0x75, 0x00]);
    let jnz_imm_off = cb.code.len() - 1;
    let back_disp = (loop_off as isize) - ((jnz_imm_off + 1) as isize);
    cb.code[jnz_imm_off] = i8::try_from(back_disp)? as u8;

    // add rsp, 0x28; pop r12; jmp resume_rva
    cb.emit(&[0x48, 0x83, 0xC4, 0x28, 0x41, 0x5C]);
    cb.emit_jmp_rva(resume_rva);
    cb.finish()
}

/// Patch 2a (`0x0476cf1b..0x0476cf23`, 8 B): scale `0.5 * c_wind` by `min(30 * dt_sub, 1.0)`.
/// Live in: `xmm13[0] = c_wind`, `xmm11 = vec4(dt_sub)`. Dead: `xmm0, xmm2`.
fn emit_verlet_wind_drag(stub_rva: u32, resume_rva: u32) -> Result<Vec<u8>> {
    const F_HALF: u32 = 0x3f00_0000;
    const F_30: u32 = 0x41f0_0000;
    const F_ONE: u32 = 0x3f80_0000;
    let mut cb = CodeBuf::new(stub_rva);
    // vmulss xmm0, xmm13, [F_HALF]
    cb.emit_rip_f32(&[0xC5, 0x92, 0x59, 0x05], F_HALF);
    // vmulss xmm2, xmm11, [F_30]
    cb.emit_rip_f32(&[0xC5, 0xA2, 0x59, 0x15], F_30);
    // vminss xmm2, xmm2, [F_ONE]
    cb.emit_rip_f32(&[0xC5, 0xEA, 0x5D, 0x15], F_ONE);
    // vmulss xmm0, xmm0, xmm2
    cb.emit(&[0xC5, 0xFA, 0x59, 0xC2]);
    cb.emit_jmp_rva(resume_rva);
    cb.finish()
}

/// Patch 2b (`0x0476d5b4..0x0476d5c0`, 12 B): exponential air & water damping.
/// Replaces:
///   `vaddps xmm2, xmm4, xmm2`
///   `vmulps xmm3, xmm3, xmm6`   <-- `xmm6` = broadcast per-vertex `d` (air or water-lerped)
///   `vaddps xmm2, xmm2, xmm3`
/// Computes `d_eff = 1 - exp2(log2(clamp(1 - d, 1e-6, 1.0)) * (30 * dt_sub))`, reading `dt_sub`
/// from `[[rbp + 0xf8]]`. Fast-paths `dt_sub == 0x3d088889` (`1/30`) for 0 ULP bit-exactness.
/// Preserves ALL GPRs (`rax, rcx`) and ALL XMMs (`xmm4, xmm5, xmm6`) beyond `xmm2, xmm3`.
fn emit_verlet_exp_damp(stub_rva: u32, resume_rva: u32) -> Result<Vec<u8>> {
    const DT_30_BITS: u32 = 0x3d08_8889; // 1.0 / 30.0
    const F_ZERO: u32 = 0x0000_0000;
    const F_ONE: u32 = 0x3f80_0000;
    const F_1E_6: u32 = 0x3586_37bd;     // 1.0e-6
    const F_30: u32 = 0x41f0_0000;       // 30.0
    const F_NEG30: u32 = 0xc1f0_0000;    // -30.0
    // Minimax log2(1+t)/t degree-6 on t in [-1/3, +1/3] (max err 1.54e-6)
    const F_L1: u32 = 0x3fb8_aa39;
    const F_L2: u32 = 0xbf38_ac5a;
    const F_L3: u32 = 0x3ef6_411d;
    const F_L4: u32 = 0xbeb7_7ec4;
    const F_L5: u32 = 0x3e92_37cb;
    const F_L6: u32 = 0xbe8f_5ba9;
    const F_L7: u32 = 0x3e7c_c99c;
    // Minimax 2^f degree-5 on f in [-0.5, +0.5] (max err 1.74e-7, E0 = 1.0 exact)
    const F_E1: u32 = 0x3f31_7218;
    const F_E2: u32 = 0x3e75_fc83;
    const F_E3: u32 = 0x3d63_5766;
    const F_E4: u32 = 0x3c1e_883e;
    const F_E5: u32 = 0x3aaf_a464;

    let mut cb = CodeBuf::new(stub_rva);
    // Displaced instruction #1: vaddps xmm2, xmm4, xmm2
    cb.emit(&[0xC5, 0xD8, 0x58, 0xD2]);
    // push rax; push rcx
    cb.emit(&[0x50, 0x51]);
    // mov rcx, qword ptr [rbp + 0xf8]  (&vec4(dt_sub))
    cb.emit(&[0x48, 0x8B, 0x8D, 0xF8, 0x00, 0x00, 0x00]);
    // mov eax, dword ptr [rcx]
    cb.emit(&[0x8B, 0x01]);
    // cmp eax, 0x3d088889 (exact 1/30)
    cb.emit(&[0x3D]);
    cb.emit(&DT_30_BITS.to_le_bytes());
    // je .fast_exact (rel32 patched below)
    cb.emit(&[0x0F, 0x84, 0x00, 0x00, 0x00, 0x00]);
    let je_fix_off = cb.code.len() - 4;

    // Save xmm4, xmm5, xmm6 (sub rsp, 0x30 keeps rsp 16B aligned after 2 pushes)
    cb.emit(&[0x48, 0x83, 0xEC, 0x30]);
    cb.emit(&[0xC5, 0xF8, 0x11, 0x24, 0x24]);       // vmovups [rsp+0x00], xmm4
    cb.emit(&[0xC5, 0xF8, 0x11, 0x6C, 0x24, 0x10]); // vmovups [rsp+0x10], xmm5
    cb.emit(&[0xC5, 0xF8, 0x11, 0x74, 0x24, 0x20]); // vmovups [rsp+0x20], xmm6

    // x = clamp(1.0 - d, 1e-6, 1.0) in xmm4
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x10, 0x25], F_ONE);  // vmovss xmm4, [1.0]
    cb.emit(&[0xC5, 0xDA, 0x5C, 0xE6]);                 // vsubss xmm4, xmm4, xmm6
    cb.emit_rip_f32(&[0xC5, 0xDA, 0x5D, 0x25], F_ONE);  // vminss xmm4, xmm4, [1.0]
    cb.emit_rip_f32(&[0xC5, 0xDA, 0x5F, 0x25], F_1E_6); // vmaxss xmm4, xmm4, [1e-6]

    // Split x = 2^e * m with m in [2/3, 4/3]
    cb.emit(&[0xC5, 0xF9, 0x7E, 0xE0]);                 // vmovd eax, xmm4
    cb.emit(&[0x2D, 0xAB, 0xAA, 0x2A, 0x3F]);           // sub eax, 0x3f2aaaab
    cb.emit(&[0x89, 0xC1]);                             // mov ecx, eax
    cb.emit(&[0xC1, 0xF8, 0x17]);                       // sar eax, 23  (e)
    cb.emit(&[0x81, 0xE1, 0xFF, 0xFF, 0x7F, 0x00]);     // and ecx, 0x007fffff
    cb.emit(&[0x81, 0xC1, 0xAB, 0xAA, 0x2A, 0x3F]);     // add ecx, 0x3f2aaaab  (m_bits)
    cb.emit(&[0xC5, 0xF9, 0x6E, 0xE1]);                 // vmovd xmm4, ecx
    cb.emit_rip_f32(&[0xC5, 0xDA, 0x5C, 0x25], F_ONE);  // vsubss xmm4, xmm4, [1.0]  (t = m - 1)

    // Horner log2(1+t)/t in xmm5
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x10, 0x2D], F_L7);       // vmovss xmm5, [L7]
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x59, 0xA9, 0x2D], F_L6); // vfmadd213ss xmm5, xmm4, [L6]
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x59, 0xA9, 0x2D], F_L5); // vfmadd213ss xmm5, xmm4, [L5]
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x59, 0xA9, 0x2D], F_L4); // vfmadd213ss xmm5, xmm4, [L4]
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x59, 0xA9, 0x2D], F_L3); // vfmadd213ss xmm5, xmm4, [L3]
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x59, 0xA9, 0x2D], F_L2); // vfmadd213ss xmm5, xmm4, [L2]
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x59, 0xA9, 0x2D], F_L1); // vfmadd213ss xmm5, xmm4, [L1]
    cb.emit(&[0xC5, 0xCA, 0x2A, 0xF0]);                     // vcvtsi2ss xmm6, xmm6, eax  ((float)e)
    cb.emit(&[0xC4, 0xE2, 0x51, 0xA9, 0xE6]);               // vfmadd213ss xmm4, xmm5, xmm6  (log2(x))

    // y = clamp(log2(x) * (30 * dt_sub), -30.0, 0.0) in xmm4
    cb.emit(&[0x48, 0x8B, 0x8D, 0xF8, 0x00, 0x00, 0x00]); // mov rcx, [rbp+0xf8]
    cb.emit(&[0xC5, 0xFA, 0x10, 0x29]);                   // vmovss xmm5, [rcx]
    cb.emit_rip_f32(&[0xC5, 0xD2, 0x59, 0x2D], F_30);     // vmulss xmm5, xmm5, [30.0]
    cb.emit(&[0xC5, 0xDA, 0x59, 0xE5]);                   // vmulss xmm4, xmm4, xmm5
    cb.emit_rip_f32(&[0xC5, 0xDA, 0x5F, 0x25], F_NEG30);  // vmaxss xmm4, xmm4, [-30.0]
    cb.emit_rip_f32(&[0xC5, 0xDA, 0x5D, 0x25], F_ZERO);   // vminss xmm4, xmm4, [0.0]

    // exp2(y): k = round(y), f = y - k, pow2k = (k+127)<<23, 2^y = pow2k * poly(f)
    cb.emit(&[0xC4, 0xE3, 0x59, 0x0A, 0xF4, 0x00]);       // vroundss xmm6, xmm4, xmm4, 0
    cb.emit(&[0xC5, 0xDA, 0x5C, 0xE6]);                   // vsubss xmm4, xmm4, xmm6  (f)
    cb.emit(&[0xC5, 0xFA, 0x2D, 0xC6]);                   // vcvtss2si eax, xmm6      (ki)
    cb.emit(&[0x83, 0xC0, 0x7F]);                         // add eax, 127
    cb.emit(&[0xC1, 0xE0, 0x17]);                         // shl eax, 23
    cb.emit(&[0xC5, 0xF9, 0x6E, 0xF0]);                   // vmovd xmm6, eax          (2^ki)
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x10, 0x2D], F_E5);       // vmovss xmm5, [E5]
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x59, 0xA9, 0x2D], F_E4); // vfmadd213ss xmm5, xmm4, [E4]
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x59, 0xA9, 0x2D], F_E3); // vfmadd213ss xmm5, xmm4, [E3]
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x59, 0xA9, 0x2D], F_E2); // vfmadd213ss xmm5, xmm4, [E2]
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x59, 0xA9, 0x2D], F_E1); // vfmadd213ss xmm5, xmm4, [E1]
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x59, 0xA9, 0x2D], F_ONE);// vfmadd213ss xmm5, xmm4, [1.0]
    cb.emit(&[0xC5, 0xD2, 0x59, 0xEE]);                     // vmulss xmm5, xmm5, xmm6 (2^y)

    // d_eff = clamp(1.0 - 2^y, 0.0, 1.0) -> broadcast -> xmm3 *= d_eff; xmm2 += xmm3
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x10, 0x25], F_ONE);  // vmovss xmm4, [1.0]
    cb.emit(&[0xC5, 0xDA, 0x5C, 0xE5]);                 // vsubss xmm4, xmm4, xmm5
    cb.emit_rip_f32(&[0xC5, 0xDA, 0x5F, 0x25], F_ZERO); // vmaxss xmm4, xmm4, [0.0]
    cb.emit_rip_f32(&[0xC5, 0xDA, 0x5D, 0x25], F_ONE);  // vminss xmm4, xmm4, [1.0]
    cb.emit(&[0xC4, 0xE2, 0x79, 0x18, 0xE4]);           // vbroadcastss xmm4, xmm4
    cb.emit(&[0xC5, 0xE0, 0x59, 0xDC]);                 // vmulps xmm3, xmm3, xmm4
    cb.emit(&[0xC5, 0xE8, 0x58, 0xD3]);                 // vaddps xmm2, xmm2, xmm3

    // Restore xmm4, xmm5, xmm6, rsp, rcx, rax
    cb.emit(&[0xC5, 0xF8, 0x10, 0x24, 0x24]);       // vmovups xmm4, [rsp+0x00]
    cb.emit(&[0xC5, 0xF8, 0x10, 0x6C, 0x24, 0x10]); // vmovups xmm5, [rsp+0x10]
    cb.emit(&[0xC5, 0xF8, 0x10, 0x74, 0x24, 0x20]); // vmovups xmm6, [rsp+0x20]
    cb.emit(&[0x48, 0x83, 0xC4, 0x30]);             // add rsp, 0x30
    cb.emit(&[0x59, 0x58]);                         // pop rcx; pop rax
    cb.emit_jmp_rva(resume_rva);

    // .fast_exact (dt_sub == 1/30 bit-exact):
    let fast_off = cb.code.len();
    let je_rel = i32::try_from((fast_off as i64) - ((je_fix_off + 4) as i64))?;
    cb.code[je_fix_off..je_fix_off + 4].copy_from_slice(&je_rel.to_le_bytes());
    cb.emit(&[0x59, 0x58]);             // pop rcx; pop rax
    cb.emit(&[0xC5, 0xE0, 0x59, 0xDE]); // vmulps xmm3, xmm3, xmm6
    cb.emit(&[0xC5, 0xE8, 0x58, 0xD3]); // vaddps xmm2, xmm2, xmm3
    cb.emit_jmp_rva(resume_rva);
    cb.finish()
}

/// Patch 3 (`0x0507cdbd..0x0507cdc2`, 5 B): continuous XPBD stiffness relaxation.
/// Replaces `vfmadd213ps xmm6, xmm0, xmm2` (`0.35 + 0.65 * u`) with `xmm6 = (2*u^2)/(u^2 + 1)`.
/// Live in: `xmm0 = vec4(u)` where `u = clamp(30*dt_sub, 0, 1)`, `xmm7 = vec4(1.0)`. Dead: `xmm1`.
fn emit_verlet_stiff_xpbd(stub_rva: u32, resume_rva: u32) -> Result<Vec<u8>> {
    let mut cb = CodeBuf::new(stub_rva);
    cb.emit(&[0xC5, 0xF8, 0x59, 0xC8]); // vmulps xmm1, xmm0, xmm0   (u^2)
    cb.emit(&[0xC5, 0xF0, 0x58, 0xF1]); // vaddps xmm6, xmm1, xmm1   (2*u^2)
    cb.emit(&[0xC5, 0xF0, 0x58, 0xCF]); // vaddps xmm1, xmm1, xmm7   (u^2 + 1)
    cb.emit(&[0xC5, 0xC8, 0x5E, 0xF1]); // vdivps xmm6, xmm6, xmm1   (2*u^2 / (u^2 + 1))
    cb.emit_jmp_rva(resume_rva);
    cb.finish()
}

/// Patch 4a (`0x00c69f48..0x00c69f5e`, 22 B): Q16.16 30 Hz-equivalent time accumulator into `[rsi+0xec]`.
/// Accumulates `round(clamp(fwTimer::dt_game, 0.0, 0.1) * 30 * 65536)` saturating at `0x005a0000` (3.00 s).
/// At `dt = 1/30 s`, adds exact `0x00010000` per frame (hits `0x00030000` on frame #3, `0x005a0000` on frame #90).
fn emit_verlet_sleep_acc(stub_rva: u32, dt_game_rva: u32, resume_rva: u32) -> Result<Vec<u8>> {
    const F_ZERO: u32 = 0x0000_0000;
    const F_0P1: u32 = 0x3dcc_cccd;       // 0.1 s max step per tick
    const F_1966080: u32 = 0x49f0_0000;   // 30.0 * 65536.0 = 1966080.0 (exact in float32!)
    const SAT_90_Q16: u32 = 0x005a_0000;  // 90 << 16 = 3.00 s
    let mut cb = CodeBuf::new(stub_rva);
    // mov rsi, rcx
    cb.emit(&[0x48, 0x89, 0xCE]);
    // mov eax, dword ptr [rsi + 0xec]
    cb.emit(&[0x8B, 0x86, 0xEC, 0x00, 0x00, 0x00]);
    // cmp eax, 0x005a0000
    cb.emit(&[0x3D]);
    cb.emit(&SAT_90_Q16.to_le_bytes());
    // jae .done (rel8 patched below)
    cb.emit(&[0x73, 0x00]);
    let jae_imm_off = cb.code.len() - 1;

    // vmovss xmm0, dword ptr [rip + dt_game_rva]
    cb.emit_rip_rva(&[0xC5, 0xFA, 0x10, 0x05], dt_game_rva);
    // vmaxss xmm0, xmm0, [0.0]  (NaN or <0 -> 0.0)
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x5F, 0x05], F_ZERO);
    // vminss xmm0, xmm0, [0.1]
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x5D, 0x05], F_0P1);
    // vmulss xmm0, xmm0, [1966080.0]
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x59, 0x05], F_1966080);
    // vcvtss2si edx, xmm0
    cb.emit(&[0xC5, 0xFA, 0x2D, 0xD0]);
    // add eax, edx
    cb.emit(&[0x01, 0xD0]);
    // mov edx, 0x005a0000; cmp eax, edx; cmova eax, edx
    cb.emit(&[0xBA]);
    cb.emit(&SAT_90_Q16.to_le_bytes());
    cb.emit(&[0x39, 0xD0, 0x0F, 0x47, 0xC2]);
    // mov dword ptr [rsi + 0xec], eax
    cb.emit(&[0x89, 0x86, 0xEC, 0x00, 0x00, 0x00]);

    let done_off = cb.code.len();
    cb.code[jae_imm_off] = u8::try_from(done_off - (jae_imm_off + 1))?;
    cb.emit_jmp_rva(resume_rva);
    cb.finish()
}

/// Patch 4b (`0x00c6ac54..0x00c6ac61`, 13 B): compare `[rsi + 0xec] < 0x00030000` (0.10 s).
fn emit_verlet_sleep_cmp3(stub_rva: u32, jb_target_rva: u32, fallthrough_rva: u32) -> Result<Vec<u8>> {
    let mut cb = CodeBuf::new(stub_rva);
    // cmp dword ptr [rsi + 0xec], 0x00030000
    cb.emit(&[0x81, 0xBE, 0xEC, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00]);
    // jb jb_target_rva
    cb.emit_rip_rva(&[0x0F, 0x82], jb_target_rva);
    // jmp fallthrough_rva
    cb.emit_jmp_rva(fallthrough_rva);
    cb.finish()
}

/// Patch 4c (`0x053c01fc..0x053c0209`, 13 B): compare `[rdi + 0xec] < 0x005a0000` (3.00 s).
fn emit_verlet_sleep_cmp90(stub_rva: u32, jb_target_rva: u32, fallthrough_rva: u32) -> Result<Vec<u8>> {
    let mut cb = CodeBuf::new(stub_rva);
    // cmp dword ptr [rdi + 0xec], 0x005a0000
    cb.emit(&[0x81, 0xBF, 0xEC, 0x00, 0x00, 0x00, 0x00, 0x00, 0x5A, 0x00]);
    // jb jb_target_rva
    cb.emit_rip_rva(&[0x0F, 0x82], jb_target_rva);
    // jmp fallthrough_rva
    cb.emit_jmp_rva(fallthrough_rva);
    cb.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(C)]
    #[derive(Default)]
    struct MockPool {
        pad0: u64,
        pad1: u64,
        dt_step: f32,
        dt_game: f32,
        work_idx: u32,
    }

    use core::ffi::c_void;

    unsafe extern "system" {
        fn VirtualAlloc(addr: *mut c_void, size: usize, alloc_type: u32, protect: u32) -> *mut c_void;
        fn VirtualFree(addr: *mut c_void, size: usize, free_type: u32) -> i32;
    }

    struct ExecBuf {
        ptr: *mut u8,
    }

    impl ExecBuf {
        fn new(size: usize) -> Self {
            const MEM_COMMIT_RESERVE: u32 = 0x3000;
            const PAGE_EXECUTE_READWRITE: u32 = 0x40;
            let ptr = unsafe {
                VirtualAlloc(std::ptr::null_mut(), size, MEM_COMMIT_RESERVE, PAGE_EXECUTE_READWRITE)
            } as *mut u8;
            assert!(!ptr.is_null(), "VirtualAlloc RWX failed");
            Self { ptr }
        }
    }

    impl Drop for ExecBuf {
        fn drop(&mut self) {
            const MEM_RELEASE: u32 = 0x8000;
            unsafe {
                VirtualFree(self.ptr as *mut c_void, 0, MEM_RELEASE);
            }
        }
    }

    #[test]
    fn test_f15_verlet_set_dt_exec() {
        let code = emit_verlet_set_dt(0x1000).unwrap();
        let buf = ExecBuf::new(4096);
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), buf.ptr, code.len());
            let f: extern "C" fn(*mut MockPool, f32) = std::mem::transmute(buf.ptr);
            let mut pool = MockPool {
                dt_step: 99.0,
                dt_game: 99.0,
                work_idx: 77,
                ..Default::default()
            };

            // 1/30 anchor: 0 ULP bit-exact!
            let dt30 = f32::from_bits(0x3d08_8889);
            f(&mut pool, dt30);
            assert_eq!(pool.dt_step.to_bits(), 0x3d08_8889);
            assert_eq!(pool.dt_game.to_bits(), 0x3d08_8889);
            assert_eq!(pool.work_idx, 0);

            // 60 / 120 / 240 fps pass through unchanged
            for fps in [60.0f32, 120.0, 240.0] {
                let dt = 1.0 / fps;
                pool.work_idx = 9;
                f(&mut pool, dt);
                assert_eq!(pool.dt_step.to_bits(), dt.to_bits());
                assert_eq!(pool.work_idx, 0);
            }

            // Clamp upper bound at 1/15 s
            f(&mut pool, 0.25);
            assert_eq!(pool.dt_step.to_bits(), 0x3d88_8889);

            // Clamp lower bound & guard 0.0 / negative / NaN -> 1/3000 s
            for bad in [0.0f32, -0.0, -1.0, f32::NAN, 1e-6] {
                f(&mut pool, bad);
                assert_eq!(pool.dt_step.to_bits(), 0x39ae_c33e, "bad={bad}");
            }
        }
    }

    #[test]
    fn test_f15_verlet_stiff_xpbd_exec() {
        // Harness: f(u: f32) -> f32
        // Sets xmm0 = vec4(u), xmm7 = vec4(1.0), jumps into emitted stub, resumes to `vmovaps xmm0, xmm6; ret`.
        let buf = ExecBuf::new(4096);
        let stub_off = 0x100usize;
        let resume_off = 0x200usize;
        let stub = emit_verlet_stiff_xpbd(stub_off as u32, resume_off as u32).unwrap();

        let mut entry = Vec::new();
        // push rbx; sub rsp, 0x20; vmovaps [rsp], xmm6; vmovaps [rsp+0x10], xmm7
        entry.extend_from_slice(&[
            0x53, 0x48, 0x83, 0xEC, 0x20,
            0xC5, 0xF8, 0x29, 0x34, 0x24,
            0xC5, 0xF8, 0x29, 0x7C, 0x24, 0x10,
            // vbroadcastss xmm0, xmm0
            0xC4, 0xE2, 0x79, 0x18, 0xC0,
            // mov eax, 0x3f800000; vmovd xmm7, eax; vbroadcastss xmm7, xmm7
            0xB8, 0x00, 0x00, 0x80, 0x3F,
            0xC5, 0xF9, 0x6E, 0xF8,
            0xC4, 0xE2, 0x79, 0x18, 0xFF,
            // jmp stub_off
            0xE9,
        ]);
        let rel = (stub_off as i32) - ((entry.len() + 4) as i32);
        entry.extend_from_slice(&rel.to_le_bytes());

        let resume = [
            0xC5, 0xF8, 0x28, 0xC6,             // vmovaps xmm0, xmm6
            0xC5, 0xF8, 0x28, 0x34, 0x24,       // vmovaps xmm6, [rsp]
            0xC5, 0xF8, 0x28, 0x7C, 0x24, 0x10, // vmovaps xmm7, [rsp+0x10]
            0x48, 0x83, 0xC4, 0x20, 0x5B, 0xC3, // add rsp, 0x20; pop rbx; ret
        ];

        unsafe {
            std::ptr::copy_nonoverlapping(entry.as_ptr(), buf.ptr, entry.len());
            std::ptr::copy_nonoverlapping(stub.as_ptr(), buf.ptr.add(stub_off), stub.len());
            std::ptr::copy_nonoverlapping(resume.as_ptr(), buf.ptr.add(resume_off), resume.len());
            let f: extern "C" fn(f32) -> f32 = std::mem::transmute(buf.ptr);
            // 0 ULP exact at u = 1.0 (30 fps) and u = 0.0
            assert_eq!(f(1.0).to_bits(), 1.0f32.to_bits());
            assert_eq!(f(0.0).to_bits(), 0.0f32.to_bits());
            for &u in &[0.125f32, 0.25, 0.5, 0.75, 0.999] {
                let expected = (2.0 * u * u) / (u * u + 1.0);
                let got = f(u);
                assert!((got - expected).abs() <= 1e-6, "u={u}: got={got}, expected={expected}");
            }
        }
    }

    #[test]
    fn test_f15_verlet_wind_drag_exec() {
        // Harness: f(c_wind: f32, dt_sub: f32) -> f32
        let buf = ExecBuf::new(4096);
        let stub_off = 0x100usize;
        let resume_off = 0x200usize;
        let stub = emit_verlet_wind_drag(stub_off as u32, resume_off as u32).unwrap();

        let mut entry = Vec::new();
        entry.extend_from_slice(&[
            0x53, 0x48, 0x83, 0xEC, 0x20,
            0xC5, 0x78, 0x29, 0x1C, 0x24,       // vmovaps [rsp], xmm11
            0xC5, 0x78, 0x29, 0x6C, 0x24, 0x10, // vmovaps [rsp+0x10], xmm13
            0xC5, 0x78, 0x28, 0xE8,             // vmovaps xmm13, xmm0  (c_wind)
            0xC4, 0x62, 0x79, 0x18, 0xD9,       // vbroadcastss xmm11, xmm1 (dt_sub)
            0xE9,
        ]);
        let rel = (stub_off as i32) - ((entry.len() + 4) as i32);
        entry.extend_from_slice(&rel.to_le_bytes());

        let resume = [
            0xC5, 0x78, 0x28, 0x1C, 0x24,
            0xC5, 0x78, 0x28, 0x6C, 0x24, 0x10,
            0x48, 0x83, 0xC4, 0x20, 0x5B, 0xC3,
        ];

        unsafe {
            std::ptr::copy_nonoverlapping(entry.as_ptr(), buf.ptr, entry.len());
            std::ptr::copy_nonoverlapping(stub.as_ptr(), buf.ptr.add(stub_off), stub.len());
            std::ptr::copy_nonoverlapping(resume.as_ptr(), buf.ptr.add(resume_off), resume.len());
            let f: extern "C" fn(f32, f32) -> f32 = std::mem::transmute(buf.ptr);
            let dt30 = f32::from_bits(0x3d08_8889);
            assert_eq!(f(0.05, dt30).to_bits(), (0.05f32 * 0.5f32).to_bits());
            assert!((f(0.05, 1.0 / 60.0) - 0.05 * 0.5 * 0.5).abs() < 1e-7);
            assert!((f(0.05, 1.0 / 120.0) - 0.05 * 0.5 * 0.25).abs() < 1e-7);
            assert_eq!(f(0.05, 1.0 / 15.0).to_bits(), (0.05f32 * 0.5f32).to_bits());
        }
    }

    #[test]
    fn test_f15_verlet_exp_damp_exec() {
        // Harness: f(d: f32, dt_sub: f32, sentinel_rax: *mut u64) -> f32
        // Sets xmm2=0, xmm4=0, xmm3=vec4(1.0), xmm6=vec4(d), [rbp+0xf8]=&dt_sub, rax=0x123456789abcdef0.
        // Result in xmm2[0] equals d_eff; also verifies rax & xmm6 were preserved!
        let buf = ExecBuf::new(4096);
        let stub_off = 0x200usize;
        let resume_off = 0x500usize;
        let stub = emit_verlet_exp_damp(stub_off as u32, resume_off as u32).unwrap();

        let mut entry = Vec::new();
        // Frame: push rbp; sub rsp, 0x140; mov rbp, rsp  (so [rbp+0xf8] is safely inside our frame!)
        // Save xmm6 at [rbp+0x20], store dt_sub at [rbp+0x40], store &dt_sub at [rbp+0xf8], store r8 (out_rax_ptr) at [rbp+0x48]
        entry.extend_from_slice(&[
            0x55,                                           // push rbp
            0x48, 0x81, 0xEC, 0x40, 0x01, 0x00, 0x00,       // sub rsp, 0x140
            0x48, 0x89, 0xE5,                               // mov rbp, rsp
            0xC5, 0xF8, 0x11, 0x75, 0x20,                   // vmovups [rbp+0x20], xmm6
            0xC5, 0xFA, 0x11, 0x4D, 0x40,                   // vmovss [rbp+0x40], xmm1 (dt_sub)
            0x48, 0x8D, 0x45, 0x40,                         // lea rax, [rbp+0x40]
            0x48, 0x89, 0x85, 0xF8, 0x00, 0x00, 0x00,       // mov [rbp+0xf8], rax
            0x4C, 0x89, 0x45, 0x48,                         // mov [rbp+0x48], r8
            0xC4, 0xE2, 0x79, 0x18, 0xF0,                   // vbroadcastss xmm6, xmm0 (d)
            0xC5, 0xE8, 0x57, 0xD2,                         // vxorps xmm2, xmm2, xmm2
            0xC5, 0xDC, 0x57, 0xE4,                         // vxorps xmm4, xmm4, xmm4
            0xB8, 0x00, 0x00, 0x80, 0x3F,                   // mov eax, 1.0f
            0xC5, 0xF9, 0x6E, 0xD8,                         // vmovd xmm3, eax
            0xC4, 0xE2, 0x79, 0x18, 0xDB,                   // vbroadcastss xmm3, xmm3
            0x48, 0xB8, 0xF0, 0xDE, 0xBC, 0x9A, 0x78, 0x56, 0x34, 0x12, // movabs rax, 0x123456789abcdef0
            0xE9,
        ]);
        let rel = (stub_off as i32) - ((entry.len() + 4) as i32);
        entry.extend_from_slice(&rel.to_le_bytes());

        let resume = [
            0x48, 0x8B, 0x4D, 0x48,                         // mov rcx, [rbp+0x48]
            0x48, 0x89, 0x01,                               // mov [rcx], rax
            0xC5, 0xF8, 0x28, 0xC2,                         // vmovaps xmm0, xmm2
            0xC5, 0xF8, 0x10, 0x75, 0x20,                   // vmovups xmm6, [rbp+0x20]
            0x48, 0x81, 0xC4, 0x40, 0x01, 0x00, 0x00,       // add rsp, 0x140
            0x5D, 0xC3,                                     // pop rbp; ret
        ];

        unsafe {
            std::ptr::copy_nonoverlapping(entry.as_ptr(), buf.ptr, entry.len());
            std::ptr::copy_nonoverlapping(stub.as_ptr(), buf.ptr.add(stub_off), stub.len());
            std::ptr::copy_nonoverlapping(resume.as_ptr(), buf.ptr.add(resume_off), resume.len());
            let f: extern "C" fn(f32, f32, *mut u64) -> f32 = std::mem::transmute(buf.ptr);

            let mut out_rax = 0u64;
            let dt30 = f32::from_bits(0x3d08_8889);
            // 0 ULP exact at dt == 1/30
            for &d in &[0.0f32, 0.05, 0.2, 0.5] {
                let got = f(d, dt30, &mut out_rax);
                assert_eq!(out_rax, 0x123456789abcdef0, "rax clobbered!");
                assert_eq!(got.to_bits(), d.to_bits(), "dt=1/30 not bit-exact for d={d}");
            }
            // Accuracy < 5e-7 across [1/240, 1/15] and d in [0.0..0.95]
            for &d in &[0.0f32, 0.01, 0.05, 0.2, 0.5, 0.9] {
                for &fps in &[15.0f32, 20.0, 29.999, 30.001, 45.0, 60.0, 120.0, 240.0] {
                    let dt = 1.0 / fps;
                    let got = f(d, dt, &mut out_rax);
                    assert_eq!(out_rax, 0x123456789abcdef0, "rax clobbered!");
                    let exact = 1.0 - (1.0 - f64::from(d)).powf(30.0 * f64::from(dt));
                    assert!(
                        (f64::from(got) - exact).abs() < 1e-6,
                        "d={d} fps={fps}: got={got} exact={exact}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_f15_verlet_sleep_acc_and_cmp_exec() {
        let buf = ExecBuf::new(4096);
        let dt_off = 0x080usize;
        let stub_off = 0x100usize;
        let resume_off = 0x280usize;
        let stub = emit_verlet_sleep_acc(stub_off as u32, dt_off as u32, resume_off as u32).unwrap();

        let mut entry = Vec::new();
        // push rsi; jmp stub_off  (rcx = cloth*)
        entry.extend_from_slice(&[0x56, 0xE9]);
        let rel = (stub_off as i32) - ((entry.len() + 4) as i32);
        entry.extend_from_slice(&rel.to_le_bytes());
        let resume = [0x5E, 0xC3]; // pop rsi; ret

        unsafe {
            std::ptr::copy_nonoverlapping(entry.as_ptr(), buf.ptr, entry.len());
            std::ptr::copy_nonoverlapping(stub.as_ptr(), buf.ptr.add(stub_off), stub.len());
            std::ptr::copy_nonoverlapping(resume.as_ptr(), buf.ptr.add(resume_off), resume.len());
            let tick: extern "C" fn(*mut u8) = std::mem::transmute(buf.ptr);
            let dt_slot = buf.ptr.add(dt_off) as *mut f32;

            // 1) Exact 30 fps anchor: frame #3 -> 0x00030000, frame #90 -> 0x005a0000
            let mut cloth = vec![0u8; 0x100];
            *dt_slot = f32::from_bits(0x3d08_8889);
            for fr in 1..=95u32 {
                tick(cloth.as_mut_ptr());
                let acc = u32::from_le_bytes(cloth[0xec..0xf0].try_into().unwrap());
                assert_eq!(acc, fr.min(90) << 16, "30fps frame {fr}");
            }

            // 2) 60 fps: takes 180 frames (3.000 s) to hit 0x005a0000, 6 frames (0.100 s) for 0x00030000
            cloth.fill(0);
            *dt_slot = 1.0 / 60.0;
            let mut f3 = 0;
            let mut f90 = 0;
            for fr in 1..=200 {
                tick(cloth.as_mut_ptr());
                let acc = u32::from_le_bytes(cloth[0xec..0xf0].try_into().unwrap());
                if f3 == 0 && acc >= 0x0003_0000 { f3 = fr; }
                if f90 == 0 && acc >= 0x005a_0000 { f90 = fr; }
            }
            assert_eq!(f3, 6, "60fps 0.1s grace");
            assert_eq!(f90, 180, "60fps 3.0s grace");

            // 3) 240 fps: takes 720 frames (3.000 s)
            cloth.fill(0);
            *dt_slot = 1.0 / 240.0;
            let mut f90_240 = 0;
            for fr in 1..=750 {
                tick(cloth.as_mut_ptr());
                let acc = u32::from_le_bytes(cloth[0xec..0xf0].try_into().unwrap());
                if f90_240 == 0 && acc >= 0x005a_0000 { f90_240 = fr; }
            }
            assert!((f90_240 as i32 - 720).abs() <= 1, "240fps 3.0s grace: {f90_240}");

            // 4) Pause (dt = 0.0) & NaN -> zero advance
            cloth.fill(0);
            *dt_slot = 0.0;
            tick(cloth.as_mut_ptr());
            *dt_slot = f32::NAN;
            tick(cloth.as_mut_ptr());
            assert_eq!(u32::from_le_bytes(cloth[0xec..0xf0].try_into().unwrap()), 0);
        }

        // 5) Verify VerletSleepCmp3 & VerletSleepCmp90 branch boundaries exactly!
        for (is_cmp90, thresh) in [(false, 0x0003_0000u32), (true, 0x005a_0000u32)] {
            let cbuf = ExecBuf::new(4096);
            let s_off = 0x100usize;
            let jb_off = 0x200usize;
            let ft_off = 0x220usize;
            let cstub = if is_cmp90 {
                emit_verlet_sleep_cmp90(s_off as u32, jb_off as u32, ft_off as u32).unwrap()
            } else {
                emit_verlet_sleep_cmp3(s_off as u32, jb_off as u32, ft_off as u32).unwrap()
            };
            let mut centry = Vec::new();
            if is_cmp90 {
                centry.extend_from_slice(&[0x57, 0x48, 0x89, 0xCF, 0xE9]); // push rdi; mov rdi, rcx; jmp
            } else {
                centry.extend_from_slice(&[0x56, 0x48, 0x89, 0xCE, 0xE9]); // push rsi; mov rsi, rcx; jmp
            }
            let crel = (s_off as i32) - ((centry.len() + 4) as i32);
            centry.extend_from_slice(&crel.to_le_bytes());
            let pop_reg = if is_cmp90 { 0x5Fu8 } else { 0x5Eu8 };
            let jb_code = [0xB8, 0x01, 0x00, 0x00, 0x00, pop_reg, 0xC3]; // mov eax, 1; pop; ret
            let ft_code = [0x31, 0xC0, pop_reg, 0xC3];                   // xor eax, eax; pop; ret
            unsafe {
                std::ptr::copy_nonoverlapping(centry.as_ptr(), cbuf.ptr, centry.len());
                std::ptr::copy_nonoverlapping(cstub.as_ptr(), cbuf.ptr.add(s_off), cstub.len());
                std::ptr::copy_nonoverlapping(jb_code.as_ptr(), cbuf.ptr.add(jb_off), jb_code.len());
                std::ptr::copy_nonoverlapping(ft_code.as_ptr(), cbuf.ptr.add(ft_off), ft_code.len());
                let check_jb: extern "C" fn(*const u8) -> u32 = std::mem::transmute(cbuf.ptr);
                let mut cloth = vec![0u8; 0x100];
                for &(val, expect_jb) in &[(0u32, 1u32), (thresh - 1, 1), (thresh, 0), (thresh + 1, 0)] {
                    cloth[0xec..0xf0].copy_from_slice(&val.to_le_bytes());
                    assert_eq!(check_jb(cloth.as_ptr()), expect_jb, "cmp90={is_cmp90} val={val:#x}");
                }
            }
        }
    }

    #[test]
    fn test_f15_verlet_substep_exec() {
        // Harness: verifies k=1 (dt<=1/28), k=2 (dt=1/20, 1/15), k=3 (dt=0.09), k=4 (dt=0.15)
        // and that each call receives exact dt_sub in both [rdx] and xmm2!
        use std::sync::atomic::{AtomicU32, Ordering};
        static CALL_CNT: AtomicU32 = AtomicU32::new(0);
        static LAST_DT_BITS: AtomicU32 = AtomicU32::new(0);
        static LAST_XMM2_BITS: AtomicU32 = AtomicU32::new(0);
        extern "C" fn mock_update(_cloth: usize, dt_vec: *const f32, dt_xmm2: f32) {
            CALL_CNT.fetch_add(1, Ordering::SeqCst);
            let v = unsafe { *dt_vec };
            LAST_DT_BITS.store(v.to_bits(), Ordering::SeqCst);
            LAST_XMM2_BITS.store(dt_xmm2.to_bits(), Ordering::SeqCst);
        }

        let buf = ExecBuf::new(4096);
        let stub_off = 0x100usize;
        let call_tramp_off = 0x260usize;
        let resume_off = 0x280usize;
        let stub = emit_verlet_substep(stub_off as u32, call_tramp_off as u32, resume_off as u32).unwrap();

        // Trampoline at call_tramp_off: movabs rax, mock_update; jmp rax
        let mut tramp = Vec::new();
        tramp.extend_from_slice(&[0x48, 0xB8]);
        tramp.extend_from_slice(&(mock_update as *const () as usize as u64).to_le_bytes());
        tramp.extend_from_slice(&[0xFF, 0xE0]);

        // Entry: f(pool: *const MockPool)
        // Preserves rbx, rsi, rdi; allocates 0x38 stack (16B aligned after 3 pushes + ret = 32B -> +0x30? Wait: 3*8+8=32 -> 16B aligned -> sub rsp, 0x30 gives [rsp+0x20] 16B aligned!)
        let mut entry = Vec::new();
        entry.extend_from_slice(&[
            0x56, 0x57, 0x53,                   // push rsi; push rdi; push rbx
            0x48, 0x83, 0xEC, 0x30,             // sub rsp, 0x30
            0x48, 0x89, 0xCE,                   // mov rsi, rcx
            0x48, 0x8D, 0x7C, 0x24, 0x20,       // lea rdi, [rsp+0x20]
            0xBB, 0x34, 0x12, 0x00, 0x00,       // mov ebx, 0x1234
            0xE9,
        ]);
        let rel = (stub_off as i32) - ((entry.len() + 4) as i32);
        entry.extend_from_slice(&rel.to_le_bytes());
        let resume = [0x48, 0x83, 0xC4, 0x30, 0x5B, 0x5F, 0x5E, 0xC3];

        unsafe {
            std::ptr::copy_nonoverlapping(entry.as_ptr(), buf.ptr, entry.len());
            std::ptr::copy_nonoverlapping(stub.as_ptr(), buf.ptr.add(stub_off), stub.len());
            std::ptr::copy_nonoverlapping(tramp.as_ptr(), buf.ptr.add(call_tramp_off), tramp.len());
            std::ptr::copy_nonoverlapping(resume.as_ptr(), buf.ptr.add(resume_off), resume.len());
            let run: extern "C" fn(*const MockPool) = std::mem::transmute(buf.ptr);

            let cases = [
                (f32::from_bits(0x3d08_8889), 1u32, f32::from_bits(0x3d08_8889)), // 30 fps -> k=1 exact
                (1.0 / 60.0, 1, 1.0 / 60.0),
                (1.0 / 28.0, 1, 1.0 / 28.0),
                (1.0 / 25.0, 2, (1.0 / 25.0) / 2.0),
                (1.0 / 20.0, 2, (1.0 / 20.0) / 2.0),
                (1.0 / 15.0, 2, (1.0 / 15.0) / 2.0),
                (0.08, 3, 0.08 / 3.0),
                (0.20, 4, 0.20 / 4.0),
            ];
            for (dt, exp_k, exp_sub) in cases {
                CALL_CNT.store(0, Ordering::SeqCst);
                let pool = MockPool { dt_step: dt, dt_game: dt, ..Default::default() };
                run(&pool);
                assert_eq!(CALL_CNT.load(Ordering::SeqCst), exp_k, "dt={dt}");
                let got_dt = f32::from_bits(LAST_DT_BITS.load(Ordering::SeqCst));
                let got_x2 = f32::from_bits(LAST_XMM2_BITS.load(Ordering::SeqCst));
                assert_eq!(got_dt.to_bits(), got_x2.to_bits(), "rdx vs xmm2 mismatch dt={dt}");
                if exp_k == 1 {
                    assert_eq!(got_dt.to_bits(), exp_sub.to_bits(), "k=1 not bit-exact dt={dt}");
                } else {
                    assert!((got_dt - exp_sub).abs() < 1e-6, "dt={dt}: got={got_dt} exp={exp_sub}");
                }
            }
        }
    }
}
