//! Round 63 (`F-02`): Pure x86-64 `.gta6pc` build-time patch converting RAGE's
//! `weathering:CS_Accumulate` CPU constant-buffer decay parameters (`weathering_CB_fill`,
//! `0x00a9d0f0`) from hardcoded 30 Hz per-frame constants (`CB+48 = 0.97f`, `CB+152 = 0.80f`)
//! to continuous exponential time-scaled factors `d_eff = d30^(30 * dt_game)`.
//!
//! Zero runtime DLL exports, zero hooks/trampolines, zero bridge markers.
//! Paired with the generic offline DXIL pass (`gfx10_dxil::emit::weathering_stochastic_round`)
//! that replaces the hard `-1/255` per-frame floor in `CS_Accumulate` with unbiased
//! spatiotemporal blue-noise stochastic UNORM8 rounding.
//!
//! Patch site (`0x00a9d1ac..0x00a9d1d2`, 38 B, branch target of `0x00a9d186: je 0x00a9d1ac`):
//!   `vmovss xmm0, [0x0876f8dc]`       ; CB+152 decay_B (default 0.80f)
//!   `movzx  eax, byte ptr [0x0876f94d]` ; shelter flag (consumed at 0x00a9d1da)
//!   `vmovss [rsp + 0xc8], xmm0`       ; CB+152
//!   `vmovsd xmm0, [0x0876f8e4]`       ; CB+48 decay_A (0.97f) + CB+52 thresh (0.65f)
//!   `vmovsd [rsp + 0x60], xmm0`       ; CB+48 -> [rsp+0x60], CB+52 -> [rsp+0x64]
//!   (resumes at `0x00a9d1d2`, which immediately overwrites `xmm0`).
//!
//! Guarantees:
//! - `dt_game == 1/30 s` (`0x3d088889`): 0 ULP bit-exact fast-path (`0.97f`, `0.80f`).
//! - `dt_game <= 0.0` or `NaN` (pause): `d_eff = 1.0f` exact (zero drying drift while paused).
//! - `dt_game in (0, 0.1]`: `d_eff = clamp(exp2(log2(d30) * (30 * dt_c)), 0.0, 1.0)` (< 5e-7 error).
//! - `CB+52` (`[0x0876f8e8]`) copied unchanged; `eax` loaded from `[0x0876f94d]`; all other
//!   GPRs (`rbx..r15`), XMMs (`xmm1..xmm15`), and `rsp` preserved intact.

use anyhow::{Result, bail};

const RVA_FWTIMER_DT_GAME: u32 = 0x0abb_ef4c;
const RVA_DECAY_B_30HZ: u32 = 0x0876_f8dc; // CB+152 -> [rsp+0xc8] (default 0.80f)
const RVA_DECAY_A_30HZ: u32 = 0x0876_f8e4; // CB+48  -> [rsp+0x60] (default 0.97f)
const RVA_CB52_THRESH: u32 = 0x0876_f8e8;  // CB+52  -> [rsp+0x64] (default 0.65f, unchanged)
const RVA_SHELTER_FLAG: u32 = 0x0876_f94d; // u8 -> eax (consumed at 0x00a9d1da)
const RVA_RESUME: u32 = 0x00a9_d1d2;

fn disp32(from_next: u32, target: u32) -> Result<[u8; 4]> {
    let d = i64::from(target) - i64::from(from_next);
    if d < i64::from(i32::MIN) || d > i64::from(i32::MAX) {
        bail!("F-02 disp32 out of range: {from_next:#x} -> {target:#x}");
    }
    Ok((d as i32).to_le_bytes())
}

struct CodeBuf {
    base_rva: u32,
    code: Vec<u8>,
    f32_pool: Vec<u32>,
    f32_fixups: Vec<(usize, usize)>,
    rel32_fixups: Vec<(usize, u32)>,
}

impl CodeBuf {
    fn new(base_rva: u32) -> Self {
        Self {
            base_rva,
            code: Vec::with_capacity(512),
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
        self.rel32_fixups.push((off, target_rva));
    }

    fn emit_jmp_rva(&mut self, target_rva: u32) {
        self.emit_rip_rva(&[0xE9], target_rva);
    }

    fn emit_jcc_rel32(&mut self, op2: u8) -> usize {
        self.emit(&[0x0F, op2, 0, 0, 0, 0]);
        self.code.len() - 4
    }

    fn emit_call_local(&mut self) -> usize {
        self.emit(&[0xE8, 0, 0, 0, 0]);
        self.code.len() - 4
    }

    fn patch_local_rel32(&mut self, fix_off: usize, target_off: usize) -> Result<()> {
        let rel = i32::try_from((target_off as i64) - ((fix_off + 4) as i64))?;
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
        for (fix_off, target_rva) in self.rel32_fixups {
            let next_rva = self.base_rva + (fix_off as u32) + 4;
            let rel = disp32(next_rva, target_rva)?;
            self.code[fix_off..fix_off + 4].copy_from_slice(&rel);
        }
        Ok(self.code)
    }
}

pub(crate) fn emit_f02_weathering_cb_decay(stub_rva: u32) -> Result<Vec<u8>> {
    emit_cb_decay_impl(
        stub_rva,
        RVA_FWTIMER_DT_GAME,
        RVA_DECAY_B_30HZ,
        RVA_DECAY_A_30HZ,
        RVA_CB52_THRESH,
        RVA_SHELTER_FLAG,
        RVA_RESUME,
    )
}

fn emit_cb_decay_impl(
    stub_rva: u32,
    dt_game_rva: u32,
    decay_b_rva: u32,
    decay_a_rva: u32,
    cb52_rva: u32,
    shelter_rva: u32,
    resume_rva: u32,
) -> Result<Vec<u8>> {
    const DT_30_BITS: u32 = 0x3d08_8889; // 1.0 / 30.0
    const F_ZERO: u32 = 0x0000_0000;
    const F_ONE: u32 = 0x3f80_0000;
    const F_1E_6: u32 = 0x3586_37bd;     // 1.0e-6
    const F_0P1: u32 = 0x3dcc_cccd;      // 0.1 s max step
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

    // Always copy CB+52 ([cb52_rva] = 0.65f) unchanged to [rsp + 0x64].
    cb.emit_rip_rva(&[0xC5, 0xFA, 0x10, 0x05], cb52_rva); // vmovss xmm0, [cb52_rva]
    cb.emit(&[0xC5, 0xFA, 0x11, 0x44, 0x24, 0x64]);       // vmovss [rsp+0x64], xmm0

    // Fast-path: exact dt_game == 1/30 s (0x3d088889) -> 0 ULP bit-exact original constants.
    cb.emit_rip_rva(&[0x8B, 0x05], dt_game_rva);          // mov eax, [dt_game_rva]
    cb.emit(&[0x3D]);                                      // cmp eax, 0x3d088889
    cb.emit(&DT_30_BITS.to_le_bytes());
    let je_fast = cb.emit_jcc_rel32(0x84);

    // Slow-path: save rcx + xmm1..xmm4 (push rcx; sub rsp, 0x48 -> DELTA = 0x50).
    cb.emit(&[0x51, 0x48, 0x83, 0xEC, 0x48]);
    cb.emit(&[0xC5, 0xF8, 0x11, 0x0C, 0x24]);             // vmovups [rsp+0x00], xmm1
    cb.emit(&[0xC5, 0xF8, 0x11, 0x54, 0x24, 0x10]);       // vmovups [rsp+0x10], xmm2
    cb.emit(&[0xC5, 0xF8, 0x11, 0x5C, 0x24, 0x20]);       // vmovups [rsp+0x20], xmm3
    cb.emit(&[0xC5, 0xF8, 0x11, 0x64, 0x24, 0x30]);       // vmovups [rsp+0x30], xmm4

    // xmm4 = scale = 30.0 * clamp(dt_game, 0.0, 0.1)  (NaN or <=0 -> 0.0 -> d_eff = 1.0)
    cb.emit(&[0xC5, 0xF9, 0x6E, 0xE0]);                   // vmovd xmm4, eax
    cb.emit_rip_f32(&[0xC5, 0xDA, 0x5F, 0x25], F_ZERO);   // vmaxss xmm4, xmm4, [0.0]
    cb.emit_rip_f32(&[0xC5, 0xDA, 0x5D, 0x25], F_0P1);    // vminss xmm4, xmm4, [0.1]
    cb.emit_rip_f32(&[0xC5, 0xDA, 0x59, 0x25], F_30);     // vmulss xmm4, xmm4, [30.0]

    // CB+152 ([rsp_orig + 0xc8] == [rsp + 0x118]): decay_B^scale
    cb.emit_rip_rva(&[0xC5, 0xFA, 0x10, 0x05], decay_b_rva);
    let call_b = cb.emit_call_local();
    cb.emit(&[0xC5, 0xFA, 0x11, 0x84, 0x24, 0x18, 0x01, 0x00, 0x00]); // vmovss [rsp+0x118], xmm0

    // CB+48 ([rsp_orig + 0x60] == [rsp + 0xb0]): decay_A^scale
    cb.emit_rip_rva(&[0xC5, 0xFA, 0x10, 0x05], decay_a_rva);
    let call_a = cb.emit_call_local();
    cb.emit(&[0xC5, 0xFA, 0x11, 0x84, 0x24, 0xB0, 0x00, 0x00, 0x00]); // vmovss [rsp+0xb0], xmm0

    // Restore xmm1..xmm4, rsp, rcx; load shelter flag -> eax; jmp resume_rva.
    cb.emit(&[0xC5, 0xF8, 0x10, 0x0C, 0x24]);             // vmovups xmm1, [rsp+0x00]
    cb.emit(&[0xC5, 0xF8, 0x10, 0x54, 0x24, 0x10]);       // vmovups xmm2, [rsp+0x10]
    cb.emit(&[0xC5, 0xF8, 0x10, 0x5C, 0x24, 0x20]);       // vmovups xmm3, [rsp+0x20]
    cb.emit(&[0xC5, 0xF8, 0x10, 0x64, 0x24, 0x30]);       // vmovups xmm4, [rsp+0x30]
    cb.emit(&[0x48, 0x83, 0xC4, 0x48, 0x59]);             // add rsp, 0x48; pop rcx
    cb.emit_rip_rva(&[0x0F, 0xB6, 0x05], shelter_rva);    // movzx eax, byte ptr [shelter_rva]
    cb.emit_jmp_rva(resume_rva);

    // .fast_exact (dt_game == 1/30 bit-exact):
    let fast_off = cb.code.len();
    cb.patch_local_rel32(je_fast, fast_off)?;
    cb.emit_rip_rva(&[0xC5, 0xFA, 0x10, 0x05], decay_b_rva);
    cb.emit(&[0xC5, 0xFA, 0x11, 0x84, 0x24, 0xC8, 0x00, 0x00, 0x00]); // vmovss [rsp+0xc8], xmm0
    cb.emit_rip_rva(&[0xC5, 0xFA, 0x10, 0x05], decay_a_rva);
    cb.emit(&[0xC5, 0xFA, 0x11, 0x44, 0x24, 0x60]);                   // vmovss [rsp+0x60], xmm0
    cb.emit_rip_rva(&[0x0F, 0xB6, 0x05], shelter_rva);
    cb.emit_jmp_rva(resume_rva);

    // .pow_d30(xmm0 = d30, xmm4 = scale in [0.0, 3.0]) -> xmm0 = clamp(d30^scale, 0.0, 1.0)
    // Clobbers: eax, ecx, xmm0, xmm1, xmm2, xmm3. Preserves: xmm4, all other regs.
    let pow_off = cb.code.len();
    cb.patch_local_rel32(call_b, pow_off)?;
    cb.patch_local_rel32(call_a, pow_off)?;

    // if scale <= 0.0 -> return 1.0 (exact hold on pause/dt==0)
    cb.emit(&[0xC5, 0xF0, 0x57, 0xC9]);                   // vxorps xmm1, xmm1, xmm1
    cb.emit(&[0xC5, 0xF8, 0x2E, 0xE1]);                   // vucomiss xmm4, xmm1
    let jbe_one_pause = cb.emit_jcc_rel32(0x86);

    // if d30 <= 1e-6 or NaN -> return 0.0
    cb.emit_rip_f32(&[0xC5, 0xF8, 0x2E, 0x05], F_1E_6);   // vucomiss xmm0, [1e-6]
    let jbe_zero = cb.emit_jcc_rel32(0x86);

    // if d30 >= 1.0 -> return 1.0
    cb.emit_rip_f32(&[0xC5, 0xF8, 0x2E, 0x05], F_ONE);    // vucomiss xmm0, [1.0]
    let jae_one = cb.emit_jcc_rel32(0x83);

    // Split d30 = 2^e * m, m in [2/3, 4/3], t = m - 1 in xmm1
    cb.emit(&[0xC5, 0xF9, 0x7E, 0xC0]);                   // vmovd eax, xmm0
    cb.emit(&[0x2D, 0xAB, 0xAA, 0x2A, 0x3F]);             // sub eax, 0x3f2aaaab
    cb.emit(&[0x89, 0xC1]);                               // mov ecx, eax
    cb.emit(&[0xC1, 0xF8, 0x17]);                         // sar eax, 23  (e)
    cb.emit(&[0x81, 0xE1, 0xFF, 0xFF, 0x7F, 0x00]);       // and ecx, 0x007fffff
    cb.emit(&[0x81, 0xC1, 0xAB, 0xAA, 0x2A, 0x3F]);       // add ecx, 0x3f2aaaab
    cb.emit(&[0xC5, 0xF9, 0x6E, 0xC9]);                   // vmovd xmm1, ecx
    cb.emit_rip_f32(&[0xC5, 0xF2, 0x5C, 0x0D], F_ONE);    // vsubss xmm1, xmm1, [1.0] (t)

    // Horner log2(1+t)/t in xmm2, then log2(d30) = t*poly(t) + e in xmm1
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x10, 0x15], F_L7);
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x71, 0xA9, 0x15], F_L6);
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x71, 0xA9, 0x15], F_L5);
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x71, 0xA9, 0x15], F_L4);
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x71, 0xA9, 0x15], F_L3);
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x71, 0xA9, 0x15], F_L2);
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x71, 0xA9, 0x15], F_L1);
    cb.emit(&[0xC5, 0xE2, 0x2A, 0xD8]);                   // vcvtsi2ss xmm3, xmm3, eax
    cb.emit(&[0xC4, 0xE2, 0x69, 0xA9, 0xCB]);             // vfmadd213ss xmm1, xmm2, xmm3

    // y = clamp(log2(d30) * scale, -30.0, 0.0) in xmm1
    cb.emit(&[0xC5, 0xF2, 0x59, 0xCC]);                   // vmulss xmm1, xmm1, xmm4
    cb.emit_rip_f32(&[0xC5, 0xF2, 0x5F, 0x0D], F_NEG30);  // vmaxss xmm1, xmm1, [-30.0]
    cb.emit_rip_f32(&[0xC5, 0xF2, 0x5D, 0x0D], F_ZERO);   // vminss xmm1, xmm1, [0.0]

    // exp2(y): ki = round(y), f = y - ki, 2^y = 2^ki * poly(f)
    cb.emit(&[0xC4, 0xE3, 0x71, 0x0A, 0xD9, 0x00]);       // vroundss xmm3, xmm1, xmm1, 0
    cb.emit(&[0xC5, 0xF2, 0x5C, 0xCB]);                   // vsubss xmm1, xmm1, xmm3 (f)
    cb.emit(&[0xC5, 0xFA, 0x2D, 0xC3]);                   // vcvtss2si eax, xmm3
    cb.emit(&[0x83, 0xC0, 0x7F]);                         // add eax, 127
    cb.emit(&[0xC1, 0xE0, 0x17]);                         // shl eax, 23
    cb.emit(&[0xC5, 0xF9, 0x6E, 0xD8]);                   // vmovd xmm3, eax (2^ki)
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x10, 0x15], F_E5);
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x71, 0xA9, 0x15], F_E4);
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x71, 0xA9, 0x15], F_E3);
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x71, 0xA9, 0x15], F_E2);
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x71, 0xA9, 0x15], F_E1);
    cb.emit_rip_f32(&[0xC4, 0xE2, 0x71, 0xA9, 0x15], F_ONE);
    cb.emit(&[0xC5, 0xEA, 0x59, 0xC3]);                   // vmulss xmm0, xmm2, xmm3
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x5F, 0x05], F_ZERO);   // vmaxss xmm0, xmm0, [0.0]
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x5D, 0x05], F_ONE);    // vminss xmm0, xmm0, [1.0]
    cb.emit(&[0xC3]);                                     // ret

    // .ret_one:
    let ret_one_off = cb.code.len();
    cb.patch_local_rel32(jbe_one_pause, ret_one_off)?;
    cb.patch_local_rel32(jae_one, ret_one_off)?;
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x10, 0x05], F_ONE);
    cb.emit(&[0xC3]);

    // .ret_zero:
    let ret_zero_off = cb.code.len();
    cb.patch_local_rel32(jbe_zero, ret_zero_off)?;
    cb.emit(&[0xC5, 0xF8, 0x57, 0xC0]);                   // vxorps xmm0, xmm0, xmm0
    cb.emit(&[0xC3]);

    cb.finish()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    use std::ffi::c_void;

    unsafe extern "system" {
        fn VirtualAlloc(addr: *mut c_void, size: usize, alloc_type: u32, protect: u32) -> *mut c_void;
        fn VirtualFree(addr: *mut c_void, size: usize, free_type: u32) -> i32;
    }

    struct ExecBuf {
        ptr: *mut u8,
    }

    impl ExecBuf {
        fn new(size: usize) -> Self {
            let ptr = unsafe { VirtualAlloc(std::ptr::null_mut(), size, 0x3000, 0x40) } as *mut u8;
            assert!(!ptr.is_null(), "VirtualAlloc RWX failed");
            Self { ptr }
        }
    }

    impl Drop for ExecBuf {
        fn drop(&mut self) {
            unsafe {
                VirtualFree(self.ptr as *mut c_void, 0, 0x8000);
            }
        }
    }

    #[repr(C)]
    #[derive(Default)]
    struct TestOut {
        cb48: f32,
        cb52: f32,
        cb152: f32,
        eax_out: u32,
        rcx_out: u64,
        xmm1_out: f32,
        xmm4_out: f32,
    }

    #[test]
    fn test_f02_weathering_cb_decay_exec() {
        let buf = ExecBuf::new(4096);
        let dt_off = 0x080usize;
        let db_off = 0x084usize;
        let da_off = 0x088usize;
        let c52_off = 0x08cusize;
        let sh_off = 0x090usize;
        let stub_off = 0x100usize;
        let resume_off = 0x500usize;

        let stub = emit_cb_decay_impl(
            stub_off as u32,
            dt_off as u32,
            db_off as u32,
            da_off as u32,
            c52_off as u32,
            sh_off as u32,
            resume_off as u32,
        )
        .unwrap();

        // Entry: extern "C" fn(out: *mut TestOut)
        // Allocates 0x100 stack frame so [rsp+0x60], [rsp+0x64], [rsp+0xc8] match weathering_CB_fill.
        // Saves out_ptr in rbx, sets sentinel values in rcx, xmm1, xmm4, then jumps to stub.
        let mut entry = Vec::new();
        entry.extend_from_slice(&[
            0x53,                                           // push rbx
            0x48, 0x81, 0xEC, 0x00, 0x01, 0x00, 0x00,       // sub rsp, 0x100
            0x48, 0x89, 0xCB,                               // mov rbx, rcx (out*)
            0x48, 0xB9, 0xEF, 0xCD, 0xAB, 0x89, 0x67, 0x45, 0x23, 0x01, // movabs rcx, 0x0123456789abcdef
            0xB8, 0x00, 0x00, 0x90, 0x41,                   // mov eax, 18.0f
            0xC5, 0xF9, 0x6E, 0xC8,                         // vmovd xmm1, eax
            0xB8, 0x00, 0x00, 0x28, 0x42,                   // mov eax, 42.0f
            0xC5, 0xF9, 0x6E, 0xE0,                         // vmovd xmm4, eax
            0xE9,
        ]);
        let rel = (stub_off as i32) - ((entry.len() + 4) as i32);
        entry.extend_from_slice(&rel.to_le_bytes());

        // Resume: capture [rsp+0x60], [rsp+0x64], [rsp+0xc8], eax, rcx, xmm1, xmm4 into [rbx]
        let resume = [
            0xC5, 0xFA, 0x10, 0x44, 0x24, 0x60,             // vmovss xmm0, [rsp+0x60]
            0xC5, 0xFA, 0x11, 0x03,                         // vmovss [rbx+0x00], xmm0 (cb48)
            0xC5, 0xFA, 0x10, 0x44, 0x24, 0x64,             // vmovss xmm0, [rsp+0x64]
            0xC5, 0xFA, 0x11, 0x43, 0x04,                   // vmovss [rbx+0x04], xmm0 (cb52)
            0xC5, 0xFA, 0x10, 0x84, 0x24, 0xC8, 0x00, 0x00, 0x00, // vmovss xmm0, [rsp+0xc8]
            0xC5, 0xFA, 0x11, 0x43, 0x08,                   // vmovss [rbx+0x08], xmm0 (cb152)
            0x89, 0x43, 0x0C,                               // mov [rbx+0x0c], eax
            0x48, 0x89, 0x4B, 0x10,                         // mov [rbx+0x10], rcx
            0xC5, 0xFA, 0x11, 0x4B, 0x18,                   // vmovss [rbx+0x18], xmm1
            0xC5, 0xFA, 0x11, 0x63, 0x1C,                   // vmovss [rbx+0x1c], xmm4
            0x48, 0x81, 0xC4, 0x00, 0x01, 0x00, 0x00,       // add rsp, 0x100
            0x5B, 0xC3,                                     // pop rbx; ret
        ];

        unsafe {
            std::ptr::copy_nonoverlapping(entry.as_ptr(), buf.ptr, entry.len());
            std::ptr::copy_nonoverlapping(stub.as_ptr(), buf.ptr.add(stub_off), stub.len());
            std::ptr::copy_nonoverlapping(resume.as_ptr(), buf.ptr.add(resume_off), resume.len());
            let run: extern "C" fn(*mut TestOut) = std::mem::transmute(buf.ptr);

            let dt_slot = buf.ptr.add(dt_off) as *mut f32;
            let db_slot = buf.ptr.add(db_off) as *mut f32;
            let da_slot = buf.ptr.add(da_off) as *mut f32;
            let c52_slot = buf.ptr.add(c52_off) as *mut f32;
            let sh_slot = buf.ptr.add(sh_off);

            *db_slot = 0.80f32;
            *da_slot = 0.97f32;
            *c52_slot = 0.65f32;
            *sh_slot = 1u8;

            // 1. Exact 30 fps anchor (0x3d088889) -> 0 ULP bit-exact 0.97 / 0.80 / 0.65
            let mut out = TestOut::default();
            *dt_slot = f32::from_bits(0x3d08_8889);
            run(&mut out);
            assert_eq!(out.cb48.to_bits(), 0.97f32.to_bits(), "30fps CB+48 not bit-exact");
            assert_eq!(out.cb152.to_bits(), 0.80f32.to_bits(), "30fps CB+152 not bit-exact");
            assert_eq!(out.cb52.to_bits(), 0.65f32.to_bits(), "CB+52 modified");
            assert_eq!(out.eax_out, 1);
            assert_eq!(out.rcx_out, 0x0123_4567_89ab_cdef);
            assert_eq!(out.xmm1_out.to_bits(), 18.0f32.to_bits());
            assert_eq!(out.xmm4_out.to_bits(), 42.0f32.to_bits());

            // 2. Variable FPS accuracy across 10..1000 fps (< 5e-7 error + semigroup invariance)
            *sh_slot = 0u8;
            for &fps in &[10.0f32, 15.0, 20.0, 29.999, 30.001, 45.0, 60.0, 90.0, 120.0, 240.0, 1000.0] {
                let dt = 1.0f32 / fps;
                *dt_slot = dt;
                run(&mut out);
                let exp_a = 0.97f64.powf(30.0 * f64::from(dt));
                let exp_b = 0.80f64.powf(30.0 * f64::from(dt));
                assert!(
                    (f64::from(out.cb48) - exp_a).abs() < 5e-7,
                    "fps={fps}: cb48={} exact={exp_a}",
                    out.cb48
                );
                assert!(
                    (f64::from(out.cb152) - exp_b).abs() < 5e-7,
                    "fps={fps}: cb152={} exact={exp_b}",
                    out.cb152
                );
                assert_eq!(out.cb52.to_bits(), 0.65f32.to_bits());
                assert_eq!(out.eax_out, 0);
                assert_eq!(out.rcx_out, 0x0123_4567_89ab_cdef);
                assert_eq!(out.xmm1_out.to_bits(), 18.0f32.to_bits());
                assert_eq!(out.xmm4_out.to_bits(), 42.0f32.to_bits());
            }

            // 3. Pause / negative / NaN dt -> exact 1.0 hold (zero drift while paused)
            for dt in [0.0f32, -0.016, f32::NAN] {
                *dt_slot = dt;
                run(&mut out);
                assert_eq!(out.cb48.to_bits(), 1.0f32.to_bits(), "dt={dt} cb48");
                assert_eq!(out.cb152.to_bits(), 1.0f32.to_bits(), "dt={dt} cb152");
            }

            // 4. Large hitch dt = 0.5 s -> clamped to 0.1 s (3x 30 Hz step)
            *dt_slot = 0.5f32;
            run(&mut out);
            assert!((f64::from(out.cb48) - 0.97f64.powi(3)).abs() < 1e-6);
            assert!((f64::from(out.cb152) - 0.80f64.powi(3)).abs() < 1e-6);

            // 5. Degenerate d30 = 0.0 -> 0.0 when dt > 0; d30 = 1.0 -> 1.0 exact
            *dt_slot = 1.0 / 60.0;
            *da_slot = 0.0f32;
            *db_slot = 1.0f32;
            run(&mut out);
            assert_eq!(out.cb48.to_bits(), 0.0f32.to_bits());
            assert_eq!(out.cb152.to_bits(), 1.0f32.to_bits());
        }
    }
}
