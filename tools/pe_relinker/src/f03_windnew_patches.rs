//! Round 64 (`F-03`): Pure x86-64 `.gta6pc` build-time patches time-basing RAGE's
//! `WindNew` Jacobi pressure projection (`Call_PostProjection_0x023763b0` &
//! `WindNew_PackGridHeader_0x050b9200`) so relaxation work/second and pressure impulse/second
//! remain framerate-invariant across 30–120+ fps while preserving a 0 ULP bit-exact 30 fps anchor.
//!
//! Zero runtime DLL exports, zero hooks/trampolines, zero bridge markers.
//! Paired with the generic offline DXIL pass (`gfx10_dxil::emit::windnew_wake_dt`) that scales
//! `WindNew:CS_ApplyAeroWakesToWindField` wake injection by `clamp(30 * dt_this, 0.0, 2.0)`.
//!
//! Two independently removable patches (`phase: "R64-F03"`):
//! 1. `ProjIters` (`0x0237_6511..0x0237_651e`, 13 B in `0x0237_63b0`):
//!      Replaces `inc r14d; cmp r14d, [rdi+0x70]; jb 0x02376490` with time-based loop bound
//!      `N_eff = clamp(floor(N_30 * min(30 * dt_this, 1.0) + 0.5), 1, N_30)` where `N_30 = [rdi+0x70]`
//!      (default 10) and `dt_this = [rdi+0x1f4]`.
//!      - `dt_this == 1/30 s` (`0x3d088889`): bit-exact fast path `N_eff = N_30` (10).
//!      - `dt_this <= 0.0` or `NaN`: safe fallback `N_eff = N_30`.
//!      - 45 fps -> 7, 48 fps -> 6, 60 fps -> 5, 90 fps -> 3, 120 fps -> 3 (`~150–180 iter/s/grid`,
//!        `~300–360 iter/s` combined across both alternating grids).
//!      - Exits to `0x0237_651e` (`and r14d, 1`), selecting the exact final ping-pong buffer for
//!        `CS_PostProjection` for both odd and even `N_eff`.
//! 2. `PInitScale` (`0x050b_9287..0x050b_928f`, 8 B in `0x050b_9200`):
//!      Replaces `mov rax, [rcx+0x5c]; mov [rdx+0x38], rax` (`pInit[0..1] -> GridCB[176..180]`,
//!      read exclusively by `CS_PreProjection` / `CS_PreProjectionChild`) by scaling `pInit[0..1]`
//!      with `clamp(30 * dt_this, 0.0, 2.0)`.
//!      - Offline 3D CFD proof: `CS_PreProjection` initializes `p_0 = lerp(pInit[0], pInit[1], (1-b)*vel.w)`
//!        with live `pInit = [0.0, 1.0]`; without scaling `pInit` alongside `N_eff`, reducing Jacobi
//!        iterations at 60–120 fps leaves `p_0` less smoothed and applied 2–4x/s more often, causing
//!        `div_rms` to inflate 1.28–2.92x. Scaling `pInit` keeps `div_rms` within `0.86–1.05x` and
//!        `exc_max`/`exc_p99` within `0.98–1.06x` across 30–120 fps with zero oscillation.
//!      - `dt_this == 1/30 s` (`0x3d088889`) or init `dt_this == +0.0f` (`0x00000000`): bit-exact
//!        fast copy of `[rcx+0x5c]` unchanged.

use anyhow::{Result, bail};

const RVA_PROJ_LOOP_BODY: u32 = 0x0237_6490;
const RVA_PROJ_LOOP_EXIT: u32 = 0x0237_651e;
const RVA_PINIT_RESUME: u32 = 0x050b_928f;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum F03WindNewStub {
    ProjIters,
    PInitScale,
}

fn disp32(from_next: u32, target: u32) -> Result<[u8; 4]> {
    let d = i64::from(target) - i64::from(from_next);
    if d < i64::from(i32::MIN) || d > i64::from(i32::MAX) {
        bail!("F-03 disp32 out of range: {from_next:#x} -> {target:#x}");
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
            code: Vec::with_capacity(192),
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

    fn emit_jcc_local(&mut self, op2: u8) -> usize {
        self.emit(&[0x0F, op2, 0, 0, 0, 0]);
        self.code.len() - 4
    }

    fn emit_jmp_local(&mut self) -> usize {
        self.emit(&[0xE9, 0, 0, 0, 0]);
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

pub(crate) fn emit_f03_windnew_stub(stub_rva: u32, kind: F03WindNewStub) -> Result<Vec<u8>> {
    match kind {
        F03WindNewStub::ProjIters => {
            emit_proj_iters_impl(stub_rva, RVA_PROJ_LOOP_BODY, RVA_PROJ_LOOP_EXIT)
        }
        F03WindNewStub::PInitScale => emit_pinit_scale_impl(stub_rva, RVA_PINIT_RESUME),
    }
}

fn emit_proj_iters_impl(stub_rva: u32, loop_body_rva: u32, loop_exit_rva: u32) -> Result<Vec<u8>> {
    const DT_30_BITS: u32 = 0x3d08_8889; // 1.0 / 30.0
    const F_30: u32 = 0x41f0_0000;       // 30.0
    const F_ONE: u32 = 0x3f80_0000;      // 1.0
    const F_HALF: u32 = 0x3f00_0000;     // 0.5

    let mut cb = CodeBuf::new(stub_rva);

    // inc r14d
    cb.emit(&[0x41, 0xFF, 0xC6]);
    // mov eax, dword ptr [rdi + 0x70]   ; N_30 (default 10)
    cb.emit(&[0x8B, 0x47, 0x70]);
    // mov ecx, dword ptr [rdi + 0x1f4]  ; dt_this (f32 bits)
    cb.emit(&[0x8B, 0x8F, 0xF4, 0x01, 0x00, 0x00]);

    // Fast-path: dt_this == 1/30 s exact -> N_eff = N_30 (0 ULP anchor)
    cb.emit(&[0x81, 0xF9]);
    cb.emit(&DT_30_BITS.to_le_bytes());
    let je_cmp = cb.emit_jcc_local(0x84);

    // vmovd xmm0, ecx
    cb.emit(&[0xC5, 0xF9, 0x6E, 0xC1]);
    // vxorps xmm1, xmm1, xmm1
    cb.emit(&[0xC5, 0xF0, 0x57, 0xC9]);
    // vucomiss xmm0, xmm1  (dt_this <= 0.0 or NaN -> CF=1 or ZF=1 -> jbe uses N_30)
    cb.emit(&[0xC5, 0xF8, 0x2E, 0xC1]);
    let jbe_cmp = cb.emit_jcc_local(0x86);

    // xmm0 = min(dt_this * 30.0, 1.0)
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x59, 0x05], F_30);  // vmulss xmm0, xmm0, [30.0]
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x5D, 0x05], F_ONE); // vminss xmm0, xmm0, [1.0]
    // xmm1 = float(N_30)
    cb.emit(&[0xC5, 0xF2, 0x2A, 0xC8]);                // vcvtsi2ss xmm1, xmm1, eax
    // xmm0 = N_30 * scale + 0.5
    cb.emit(&[0xC5, 0xFA, 0x59, 0xC1]);                // vmulss xmm0, xmm0, xmm1
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x58, 0x05], F_HALF);// vaddss xmm0, xmm0, [0.5]
    // ecx = trunc(xmm0)
    cb.emit(&[0xC5, 0xFA, 0x2C, 0xC8]);                // vcvttss2si ecx, xmm0

    // ecx = clamp(ecx, 1, N_30)
    cb.emit(&[0x83, 0xF9, 0x01]);                      // cmp ecx, 1
    cb.emit(&[0xBA, 0x01, 0x00, 0x00, 0x00]);          // mov edx, 1
    cb.emit(&[0x0F, 0x4C, 0xCA]);                      // cmovl ecx, edx
    cb.emit(&[0x39, 0xC1]);                            // cmp ecx, eax
    cb.emit(&[0x0F, 0x4F, 0xC8]);                      // cmovg ecx, eax
    cb.emit(&[0x89, 0xC8]);                            // mov eax, ecx

    // .compare_n: cmp r14d, eax; jb loop_body; jmp loop_exit
    let cmp_off = cb.code.len();
    cb.patch_local_rel32(je_cmp, cmp_off)?;
    cb.patch_local_rel32(jbe_cmp, cmp_off)?;
    cb.emit(&[0x41, 0x39, 0xC6]);                      // cmp r14d, eax
    cb.emit_rip_rva(&[0x0F, 0x82], loop_body_rva);     // jb loop_body
    cb.emit_rip_rva(&[0xE9], loop_exit_rva);           // jmp loop_exit

    cb.finish()
}

fn emit_pinit_scale_impl(stub_rva: u32, resume_rva: u32) -> Result<Vec<u8>> {
    const DT_30_BITS: u32 = 0x3d08_8889; // 1.0 / 30.0
    const F_30: u32 = 0x41f0_0000;       // 30.0
    const F_TWO: u32 = 0x4000_0000;      // 2.0

    let mut cb = CodeBuf::new(stub_rva);

    // mov eax, dword ptr [rcx + 0x1f4]  ; dt_this (f32 bits)
    cb.emit(&[0x8B, 0x81, 0xF4, 0x01, 0x00, 0x00]);
    // test eax, eax  (init +0.0f before first live frame -> exact copy)
    cb.emit(&[0x85, 0xC0]);
    let je_init = cb.emit_jcc_local(0x84);
    // cmp eax, 0x3d088889  (1/30 s exact -> exact copy)
    cb.emit(&[0x3D]);
    cb.emit(&DT_30_BITS.to_le_bytes());
    let je_30 = cb.emit_jcc_local(0x84);

    // vmovd xmm0, eax
    cb.emit(&[0xC5, 0xF9, 0x6E, 0xC0]);
    // vxorps xmm1, xmm1, xmm1
    cb.emit(&[0xC5, 0xF0, 0x57, 0xC9]);
    // vucomiss xmm0, xmm1  (dt <= 0 or NaN -> scale = 0.0)
    cb.emit(&[0xC5, 0xF8, 0x2E, 0xC1]);
    let jbe_zero = cb.emit_jcc_local(0x86);

    // xmm0 = min(dt_this * 30.0, 2.0)
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x59, 0x05], F_30);  // vmulss xmm0, xmm0, [30.0]
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x5D, 0x05], F_TWO); // vminss xmm0, xmm0, [2.0]

    // .apply_scale:
    let apply_off = cb.code.len();
    cb.emit(&[0xC5, 0xFA, 0x59, 0x49, 0x5C]);          // vmulss xmm1, xmm0, [rcx + 0x5c]
    cb.emit(&[0xC5, 0xFA, 0x11, 0x4A, 0x38]);          // vmovss [rdx + 0x38], xmm1
    cb.emit(&[0xC5, 0xFA, 0x59, 0x49, 0x60]);          // vmulss xmm1, xmm0, [rcx + 0x60]
    cb.emit(&[0xC5, 0xFA, 0x11, 0x4A, 0x3C]);          // vmovss [rdx + 0x3c], xmm1
    cb.emit_rip_rva(&[0xE9], resume_rva);              // jmp resume

    // .zero_scale:
    let zero_off = cb.code.len();
    cb.patch_local_rel32(jbe_zero, zero_off)?;
    cb.emit(&[0xC5, 0xF8, 0x57, 0xC0]);                // vxorps xmm0, xmm0, xmm0
    let jmp_apply = cb.emit_jmp_local();
    cb.patch_local_rel32(jmp_apply, apply_off)?;

    // .fast_copy:
    let fast_off = cb.code.len();
    cb.patch_local_rel32(je_init, fast_off)?;
    cb.patch_local_rel32(je_30, fast_off)?;
    cb.emit(&[0x48, 0x8B, 0x41, 0x5C]);                // mov rax, [rcx + 0x5c]
    cb.emit(&[0x48, 0x89, 0x42, 0x38]);                // mov [rdx + 0x38], rax
    cb.emit_rip_rva(&[0xE9], resume_rva);              // jmp resume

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

    #[test]
    fn proj_iters_stub_real_cpu_all_framerates_and_edge_cases() {
        // Build an executable page containing:
        //   0x000: harness(rcx = grid_ptr) -> eax = (iter_count | (final_parity << 16))
        //   0x100: loop_body (counts executions in r8d, then jumps to stub at 0x200)
        //   0x140: loop_exit (`and r14d, 1`, packs return value, restores regs, ret)
        //   0x200: emit_proj_iters_impl(0x200, 0x100, 0x140)
        let buf = ExecBuf::new(4096);
        let mem = unsafe { std::slice::from_raw_parts_mut(buf.ptr, 4096) };
        mem.fill(0xCC);

        let stub = emit_proj_iters_impl(0x200, 0x100, 0x140).unwrap();
        mem[0x200..0x200 + stub.len()].copy_from_slice(&stub);

        // Harness at 0x000: push rdi; push r14; mov rdi, rcx; xor r14d, r14d; xor r8d, r8d; jmp 0x100
        let mut h = Vec::new();
        h.extend_from_slice(&[0x57, 0x41, 0x56]);          // push rdi; push r14
        h.extend_from_slice(&[0x48, 0x89, 0xCF]);          // mov rdi, rcx
        h.extend_from_slice(&[0x45, 0x31, 0xF6]);          // xor r14d, r14d
        h.extend_from_slice(&[0x45, 0x31, 0xC0]);          // xor r8d, r8d
        h.push(0xE9);
        let rel = (0x100i32) - ((h.len() as i32) + 4);
        h.extend_from_slice(&rel.to_le_bytes());
        mem[0x000..h.len()].copy_from_slice(&h);

        // Loop body at 0x100: inc r8d; jmp 0x200
        let mut lb = Vec::new();
        lb.extend_from_slice(&[0x41, 0xFF, 0xC0]);         // inc r8d
        lb.push(0xE9);
        let rel = (0x200i32) - ((0x100 + lb.len() as i32) + 4);
        lb.extend_from_slice(&rel.to_le_bytes());
        mem[0x100..0x100 + lb.len()].copy_from_slice(&lb);

        // Loop exit at 0x140: and r14d, 1; shl r14d, 16; mov eax, r8d; or eax, r14d; pop r14; pop rdi; ret
        let le: &[u8] = &[
            0x41, 0x83, 0xE6, 0x01,       // and r14d, 1
            0x41, 0xC1, 0xE6, 0x10,       // shl r14d, 16
            0x44, 0x89, 0xC0,             // mov eax, r8d
            0x44, 0x09, 0xF0,             // or eax, r14d
            0x41, 0x5E,                   // pop r14
            0x5F,                         // pop rdi
            0xC3,                         // ret
        ];
        mem[0x140..0x140 + le.len()].copy_from_slice(le);

        let run: extern "win64" fn(*const u8) -> u32 = unsafe { std::mem::transmute(buf.ptr) };
        let mut grid = vec![0u8; 0x240];

        let cases: &[(u32, f32, u32)] = &[
            (10, f32::from_bits(0x3d08_8889), 10), // 30 fps bit-exact anchor
            (10, 1.0 / 45.0, 7),
            (10, 1.0 / 48.0, 6),
            (10, 1.0 / 60.0, 5),
            (10, 1.0 / 90.0, 3),
            (10, 1.0 / 120.0, 3),
            (10, 1.0 / 240.0, 1),
            (10, 1.0 / 1000.0, 1),                 // lower clamp = 1
            (10, 1.0 / 15.0, 10),                  // upper clamp = N_30
            (10, 0.0, 10),                         // dt==0 safe fallback
            (10, -0.016, 10),                      // negative safe fallback
            (10, f32::NAN, 10),                    // NaN safe fallback
            (6, 1.0 / 60.0, 3),                    // custom N_30 = 6
        ];
        for &(n30, dt, expected) in cases {
            grid[0x70..0x74].copy_from_slice(&n30.to_le_bytes());
            grid[0x1f4..0x1f8].copy_from_slice(&dt.to_bits().to_le_bytes());
            let res = run(grid.as_ptr());
            let count = res & 0xFFFF;
            let parity = res >> 16;
            assert_eq!(count, expected, "n30={n30} dt={dt}");
            assert_eq!(parity, expected & 1, "parity mismatch n30={n30} dt={dt}");
        }
    }

    #[test]
    fn pinit_scale_stub_real_cpu_all_framerates_and_edge_cases() {
        // 0x000: stub(rcx = grid_ptr, rdx = dst_ptr) -> jumps to 0x180 (ret)
        let buf = ExecBuf::new(4096);
        let mem = unsafe { std::slice::from_raw_parts_mut(buf.ptr, 4096) };
        mem.fill(0xCC);

        let stub = emit_pinit_scale_impl(0x000, 0x180).unwrap();
        mem[0x000..stub.len()].copy_from_slice(&stub);
        mem[0x180] = 0xC3; // ret

        let run: extern "win64" fn(*const u8, *mut u8) = unsafe { std::mem::transmute(buf.ptr) };
        let mut grid = vec![0u8; 0x240];
        let mut dst = vec![0u8; 0x80];

        let p0 = 0.25f32;
        let p1 = 1.0f32;
        grid[0x5c..0x60].copy_from_slice(&p0.to_bits().to_le_bytes());
        grid[0x60..0x64].copy_from_slice(&p1.to_bits().to_le_bytes());

        // 1. Bit-exact fast paths: dt == 1/30 s and init dt == +0.0f
        for dt_bits in [0x3d08_8889u32, 0x0000_0000u32] {
            grid[0x1f4..0x1f8].copy_from_slice(&dt_bits.to_le_bytes());
            dst.fill(0xAA);
            run(grid.as_ptr(), dst.as_mut_ptr());
            let out0 = u32::from_le_bytes(dst[0x38..0x3c].try_into().unwrap());
            let out1 = u32::from_le_bytes(dst[0x3c..0x40].try_into().unwrap());
            assert_eq!(out0, p0.to_bits(), "fast path dt_bits={dt_bits:#x} p0");
            assert_eq!(out1, p1.to_bits(), "fast path dt_bits={dt_bits:#x} p1");
        }

        // 2. Scaled framerates: 60 / 120 / 15 / 10 (clamped 2.0) / negative / NaN (clamped 0.0)
        let cases: &[(f32, f32)] = &[
            (1.0 / 60.0, 0.5),
            (1.0 / 120.0, 0.25),
            (1.0 / 15.0, 2.0),
            (0.5, 2.0),
            (-0.0, 0.0),
            (-0.016, 0.0),
            (f32::NAN, 0.0),
        ];
        for &(dt, exp_scale) in cases {
            grid[0x1f4..0x1f8].copy_from_slice(&dt.to_bits().to_le_bytes());
            dst.fill(0xAA);
            run(grid.as_ptr(), dst.as_mut_ptr());
            let out0 = f32::from_le_bytes(dst[0x38..0x3c].try_into().unwrap());
            let out1 = f32::from_le_bytes(dst[0x3c..0x40].try_into().unwrap());
            assert!((out0 - p0 * exp_scale).abs() < 1e-6, "dt={dt}: out0={out0}");
            assert!((out1 - p1 * exp_scale).abs() < 1e-6, "dt={dt}: out1={out1}");
        }
    }
}
