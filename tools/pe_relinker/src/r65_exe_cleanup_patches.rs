//! Round 65 (`F-05`/`F-06`/`F-07`/`F-09` EXE Targeted Cleanup):
//! Pure x86-64 `.gta6pc` build-time patches removing proven Class (a) framerate-coupled gameplay,
//! animation, AI, and update-queue defects while preserving a 0 ULP bit-exact 30 fps anchor.
//!
//! Zero runtime DLL exports, zero hooks/trampolines, zero bridge markers.
//!
//! Six independently removable patches across two phases (`R65-F06` x1, `R65-F09` x5):
//!
//! 1. `f06_ped_dt_floor_0xb74de9` (`phase: "R65-F06"`, `0x00b7_4de9..0x00b7_4e12`, 41 B):
//!    In `0x00b74dd0` (ped orientation / wading / swimming dt helper, 7 callers in `0x00b74be0..0x00b78390`),
//!    replaces the `1/60 s` (`0x3c888889`) lower clamp on `comp3[+0x54]` (`CPed::GetTimeStep()`) with
//!    `1/3000 s` (`0x39aec33e`) + `dt <= 0.0 || NaN -> +0.0f` guard, preserving the `0.1 s` ceiling,
//!    the `0x00b74e12` epilogue (`add rsp, 0x28; ret`), and the untouched `0x00b74e17` null-fallback
//!    to `fwTimer::dt_game` (`0x0abbef4c`).
//!    - At 30 / 45 / 60 / 70 / 120 fps (`dt > 1/3000` and `<= 0.1`): returns exact `dt` (0 ULP at 30 fps).
//!    - Eliminates >60 fps 2x overspeed on ped orientation / wading 0.5 s countdown timers and stops
//!      clamping paused/uninitialized `0.0` dt up to `1/60 s`.
//!
//! 2. `f09a_anim_blend_win_0x590294c` (`phase: "R65-F09"`, `0x0590_294c..0x0590_295d`, 17 B):
//!    In `0x05902910` (ped MoVE animation blend-duration selector, called by `0x01c18960`), leaves
//!    `[comp2c + 0x48]` untouched as `fwTimer::main_seq` (shared with `0x056c5250` 1-frame freshness
//!    check) and replaces hardcoded `cmp ecx, 0x12c` (300 frames = 10.0 s @ 30 fps) with
//!    `thresh = clamp(round(min(10.0 / dt_game, 30000.0)), 100, 30000)`.
//!    - `dt_game == 1/30` (`0x3d088889`) fast-path: exact `300` (0 ULP).
//!    - `dt_game <= 0.0 || NaN`: safe fallback `300`.
//!    - Caps `min(10.0 / dt_game, 30000.0)` before `vcvttss2si` to eliminate integer overflow on tiny dt.
//!
//! 3. `f09b_ai_timeout_wr_0x31b2425` (`phase: "R65-F09"`, `0x031b_2425..0x031b_2431`, 12 B) and
//! 4. `f09b_ai_timeout_cmp_0x31b2489` (`phase: "R65-F09"`, `0x031b_2489..0x031b_249e`, 21 B):
//!    In `0x031b23c0` (AI ped task/event state machine, `[rsi+0x214]` has sole writer `0x031b2425` and
//!    sole reader `0x031b248f` across the entire EXE), converts the 90-frame (`3.0 s @ 30 fps`) state-2
//!    timeout from `fwTimer::main_seq` (`0x0abbef44`) to `fwTimer::main_ms` (`0x0abbef40`) with
//!    unsigned 32-bit wrap-safe `(main_ms - [rsi+0x214]) < 3000`.
//!
//! 5. `f09d_queue_age_wr_0x1544cf6` (`phase: "R65-F09"`, `0x0154_4cf6..0x0154_4d02`, 12 B) and
//! 6. `f09d_queue_age_shl_0x1307164` (`phase: "R65-F09"`, `0x0130_7164..0x0130_717f`, 27 B):
//!    In `0x01544ce0` / `0x013070e0` (30 Hz `0x01306b90` ped comp2 update-bucket priority aging;
//!    `[obj+0x27c]` has sole writer `0x01544ce0`, sole clearer `0x0054b070`, sole reader `0x013070e0`):
//!    - Writer stores `fwTimer::main_ms | 1` (guarantees non-zero sentinel `!= 0` for `cmp [rcx+0x27c], 0`).
//!    - Reader computes unsigned wrap-safe `elapsed_ms = min((main_ms | 1) - [rsi+0x27c], 1000)` (defensive
//!      `[rsi+0x27c] == 0 -> divisor = 1.0f`), `shift = (elapsed_ms * 3 + 50) / 100` (`in [0, 30]`),
//!      `xmm1 = float(1u32 << shift)`, preserving `xmm0` and `rsi`.
//!    - Preserves exact 30 fps aging (`0/33/67/100/.../1000 ms -> 1/2/4/8/.../2^30`), keeps priority aging
//!      framerate-invariant across 30–120+ fps, and eliminates `shlx` mod-32 shift wrap when backlog >= 32 frames.

use anyhow::{Result, bail};

const RVA_FWTIMER_MAIN_MS: u32 = 0x0abb_ef40;
const RVA_FWTIMER_MAIN_SEQ: u32 = 0x0abb_ef44;
const RVA_FWTIMER_DT_GAME: u32 = 0x0abb_ef4c;

const RVA_F06_EPILOGUE: u32 = 0x00b7_4e12;
const RVA_F09A_FALSE: u32 = 0x0590_2938;
const RVA_F09A_TRUE: u32 = 0x0590_295d;
const RVA_F09B_WR_RESUME: u32 = 0x031b_2431;
const RVA_F09B_NOT_EXPIRED: u32 = 0x031b_23e5;
const RVA_F09B_EXPIRED: u32 = 0x031b_249e;
const RVA_F09D_WR_RESUME: u32 = 0x0154_4d02;
const RVA_F09D_SHL_RESUME: u32 = 0x0130_717f;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum R65ExeCleanupStub {
    F06PedDtFloor,
    F09aAnimBlendWin,
    F09bAiTimeoutWr,
    F09bAiTimeoutCmp,
    F09dQueueAgeWr,
    F09dQueueAgeShl,
}

fn disp32(from_next: u32, target: u32) -> Result<[u8; 4]> {
    let d = i64::from(target) - i64::from(from_next);
    if d < i64::from(i32::MIN) || d > i64::from(i32::MAX) {
        bail!("R65 disp32 out of range: {from_next:#x} -> {target:#x}");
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

pub(crate) fn emit_r65_exe_cleanup_stub(stub_rva: u32, kind: R65ExeCleanupStub) -> Result<Vec<u8>> {
    match kind {
        R65ExeCleanupStub::F06PedDtFloor => emit_f06_ped_dt_floor_impl(stub_rva, RVA_F06_EPILOGUE),
        R65ExeCleanupStub::F09aAnimBlendWin => emit_f09a_anim_blend_win_impl(
            stub_rva,
            RVA_FWTIMER_MAIN_SEQ,
            RVA_FWTIMER_DT_GAME,
            RVA_F09A_FALSE,
            RVA_F09A_TRUE,
        ),
        R65ExeCleanupStub::F09bAiTimeoutWr => {
            emit_f09b_ai_timeout_wr_impl(stub_rva, RVA_FWTIMER_MAIN_MS, RVA_F09B_WR_RESUME)
        }
        R65ExeCleanupStub::F09bAiTimeoutCmp => emit_f09b_ai_timeout_cmp_impl(
            stub_rva,
            RVA_FWTIMER_MAIN_MS,
            RVA_F09B_NOT_EXPIRED,
            RVA_F09B_EXPIRED,
        ),
        R65ExeCleanupStub::F09dQueueAgeWr => {
            emit_f09d_queue_age_wr_impl(stub_rva, RVA_FWTIMER_MAIN_MS, RVA_F09D_WR_RESUME)
        }
        R65ExeCleanupStub::F09dQueueAgeShl => {
            emit_f09d_queue_age_shl_impl(stub_rva, RVA_FWTIMER_MAIN_MS, RVA_F09D_SHL_RESUME)
        }
    }
}

fn emit_f06_ped_dt_floor_impl(stub_rva: u32, epilogue_rva: u32) -> Result<Vec<u8>> {
    const F_FLOOR: u32 = 0x39ae_c33e; // 1.0 / 3000.0 s (exact IEEE-754 f32)
    const F_CEIL: u32 = 0x3dcc_cccd;  // 0.1 s (unchanged ceiling)

    let mut cb = CodeBuf::new(stub_rva);

    // vmovss xmm0, dword ptr [rax + 0x54]
    cb.emit(&[0xC5, 0xFA, 0x10, 0x40, 0x54]);
    // vxorps xmm1, xmm1, xmm1
    cb.emit(&[0xC5, 0xF0, 0x57, 0xC9]);
    // vucomiss xmm0, xmm1  (dt <= 0.0 or NaN -> ZF=1 or CF=1 -> jbe returns +0.0f)
    cb.emit(&[0xC5, 0xF8, 0x2E, 0xC1]);
    let jbe_zero = cb.emit_jcc_local(0x86);

    // xmm0 = min(max(dt, 1/3000), 0.1)  (+Inf -> max=+Inf -> min=0.1)
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x5F, 0x05], F_FLOOR); // vmaxss xmm0, xmm0, [1/3000]
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x5D, 0x05], F_CEIL);  // vminss xmm0, xmm0, [0.1]
    cb.emit_rip_rva(&[0xE9], epilogue_rva);              // jmp 0x00b7_4e12

    // .zero_out:
    let zero_off = cb.code.len();
    cb.patch_local_rel32(jbe_zero, zero_off)?;
    cb.emit(&[0xC5, 0xF8, 0x57, 0xC0]);                  // vxorps xmm0, xmm0, xmm0
    cb.emit_rip_rva(&[0xE9], epilogue_rva);              // jmp 0x00b7_4e12

    cb.finish()
}

fn emit_f09a_anim_blend_win_impl(
    stub_rva: u32,
    main_seq_rva: u32,
    dt_game_rva: u32,
    false_rva: u32,
    true_rva: u32,
) -> Result<Vec<u8>> {
    const DT_30_BITS: u32 = 0x3d08_8889; // 1.0 / 30.0 s
    const F_10: u32 = 0x4120_0000;       // 10.0 s (= 300 frames @ 30 fps)
    const F_MAX_TH: u32 = 0x46ea_6000;   // 30000.0
    const F_HALF: u32 = 0x3f00_0000;     // 0.5

    let mut cb = CodeBuf::new(stub_rva);

    // ecx = fwTimer::main_seq - [rax + 0x48]  (unsigned 32-bit wrap-safe)
    cb.emit_rip_rva(&[0x8B, 0x0D], main_seq_rva);        // mov ecx, [main_seq]
    cb.emit(&[0x2B, 0x48, 0x48]);                        // sub ecx, [rax + 0x48]
    // edx = 300 (30 fps exact anchor & safe fallback)
    cb.emit(&[0xBA, 0x2C, 0x01, 0x00, 0x00]);            // mov edx, 300
    // eax = fwTimer::dt_game (f32 bits)
    cb.emit_rip_rva(&[0x8B, 0x05], dt_game_rva);         // mov eax, [dt_game]

    // Fast-path: dt_game == 1/30 s exact -> edx = 300 (0 ULP)
    cb.emit(&[0x3D]);
    cb.emit(&DT_30_BITS.to_le_bytes());
    let je_cmp = cb.emit_jcc_local(0x84);

    // vmovd xmm0, eax; vxorps xmm1, xmm1, xmm1; vucomiss xmm0, xmm1; jbe .cmp
    cb.emit(&[0xC5, 0xF9, 0x6E, 0xC0]);
    cb.emit(&[0xC5, 0xF0, 0x57, 0xC9]);
    cb.emit(&[0xC5, 0xF8, 0x2E, 0xC1]);
    let jbe_cmp = cb.emit_jcc_local(0x86);

    // xmm0 = min(10.0 / dt_game, 30000.0) + 0.5  (cap BEFORE vcvttss2si!)
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x10, 0x0D], F_10);     // vmovss xmm1, [10.0]
    cb.emit(&[0xC5, 0xF2, 0x5E, 0xC0]);                   // vdivss xmm0, xmm1, xmm0
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x5D, 0x05], F_MAX_TH); // vminss xmm0, xmm0, [30000.0]
    cb.emit_rip_f32(&[0xC5, 0xFA, 0x58, 0x05], F_HALF);   // vaddss xmm0, xmm0, [0.5]
    cb.emit(&[0xC5, 0xFA, 0x2C, 0xD0]);                   // vcvttss2si edx, xmm0

    // edx = clamp(edx, 100, 30000)
    cb.emit(&[0x83, 0xFA, 0x64]);                         // cmp edx, 100
    cb.emit(&[0xB8, 0x64, 0x00, 0x00, 0x00]);             // mov eax, 100
    cb.emit(&[0x0F, 0x4C, 0xD0]);                         // cmovl edx, eax
    cb.emit(&[0x81, 0xFA, 0x30, 0x75, 0x00, 0x00]);       // cmp edx, 30000
    cb.emit(&[0xB8, 0x30, 0x75, 0x00, 0x00]);             // mov eax, 30000
    cb.emit(&[0x0F, 0x4F, 0xD0]);                         // cmovg edx, eax

    // .cmp:
    let cmp_off = cb.code.len();
    cb.patch_local_rel32(je_cmp, cmp_off)?;
    cb.patch_local_rel32(jbe_cmp, cmp_off)?;
    cb.emit(&[0x39, 0xD1]);                               // cmp ecx, edx  (unsigned)
    cb.emit_rip_rva(&[0x0F, 0x83], false_rva);            // jae false_rva
    cb.emit_rip_rva(&[0xE9], true_rva);                   // jmp true_rva

    cb.finish()
}

fn emit_f09b_ai_timeout_wr_impl(
    stub_rva: u32,
    main_ms_rva: u32,
    resume_rva: u32,
) -> Result<Vec<u8>> {
    let mut cb = CodeBuf::new(stub_rva);
    cb.emit_rip_rva(&[0x8B, 0x05], main_ms_rva);          // mov eax, [main_ms]
    cb.emit(&[0x89, 0x86, 0x14, 0x02, 0x00, 0x00]);       // mov [rsi + 0x214], eax
    cb.emit_rip_rva(&[0xE9], resume_rva);                 // jmp resume_rva
    cb.finish()
}

fn emit_f09b_ai_timeout_cmp_impl(
    stub_rva: u32,
    main_ms_rva: u32,
    not_expired_rva: u32,
    expired_rva: u32,
) -> Result<Vec<u8>> {
    const TIMEOUT_MS: u32 = 3000; // 90 frames @ 30 fps = 3000 ms

    let mut cb = CodeBuf::new(stub_rva);
    cb.emit_rip_rva(&[0x8B, 0x05], main_ms_rva);          // mov eax, [main_ms]
    cb.emit(&[0x2B, 0x86, 0x14, 0x02, 0x00, 0x00]);       // sub eax, [rsi + 0x214]
    cb.emit(&[0x3D]);                                     // cmp eax, 3000
    cb.emit(&TIMEOUT_MS.to_le_bytes());
    cb.emit_rip_rva(&[0x0F, 0x82], not_expired_rva);      // jb not_expired_rva (unsigned)
    cb.emit_rip_rva(&[0xE9], expired_rva);                // jmp expired_rva
    cb.finish()
}

fn emit_f09d_queue_age_wr_impl(
    stub_rva: u32,
    main_ms_rva: u32,
    resume_rva: u32,
) -> Result<Vec<u8>> {
    let mut cb = CodeBuf::new(stub_rva);
    cb.emit_rip_rva(&[0x8B, 0x05], main_ms_rva);          // mov eax, [main_ms]
    cb.emit(&[0x83, 0xC8, 0x01]);                         // or eax, 1  (non-zero sentinel)
    cb.emit(&[0x89, 0x81, 0x7C, 0x02, 0x00, 0x00]);       // mov [rcx + 0x27c], eax
    cb.emit_rip_rva(&[0xE9], resume_rva);                 // jmp resume_rva
    cb.finish()
}

fn emit_f09d_queue_age_shl_impl(
    stub_rva: u32,
    main_ms_rva: u32,
    resume_rva: u32,
) -> Result<Vec<u8>> {
    let mut cb = CodeBuf::new(stub_rva);

    // Preserves xmm0 and rsi; outputs divisor float(1u32 << shift) in xmm1 (shift in [0, 30]).
    cb.emit(&[0x8B, 0x96, 0x7C, 0x02, 0x00, 0x00]);       // mov edx, [rsi + 0x27c]
    cb.emit(&[0x85, 0xD2]);                               // test edx, edx
    let je_unit = cb.emit_jcc_local(0x84);                // je .unit_div

    cb.emit_rip_rva(&[0x8B, 0x05], main_ms_rva);          // mov eax, [main_ms]
    cb.emit(&[0x83, 0xC8, 0x01]);                         // or eax, 1  (match writer |1)
    cb.emit(&[0x29, 0xD0]);                               // sub eax, edx (unsigned elapsed_ms)
    cb.emit(&[0xB9, 0xE8, 0x03, 0x00, 0x00]);             // mov ecx, 1000
    cb.emit(&[0x39, 0xC8]);                               // cmp eax, ecx
    cb.emit(&[0x0F, 0x47, 0xC1]);                         // cmova eax, ecx (elapsed_ms <= 1000)

    // shift = floor((elapsed_ms * 3 + 50) / 100) using exact multiply-high for [0..3050]:
    // ((num * 5243) >> 19) == num / 100 for all num in [0, 43690].
    cb.emit(&[0x8D, 0x44, 0x40, 0x32]);                   // lea eax, [eax + eax*2 + 50]
    cb.emit(&[0x69, 0xC0, 0x7B, 0x14, 0x00, 0x00]);       // imul eax, eax, 5243
    cb.emit(&[0xC1, 0xE8, 0x13]);                         // shr eax, 19  (in [0, 30])
    cb.emit(&[0x89, 0xC1]);                               // mov ecx, eax
    cb.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00]);             // mov eax, 1
    cb.emit(&[0xD3, 0xE0]);                               // shl eax, cl  (1..2^30)
    cb.emit(&[0xC5, 0xF0, 0x57, 0xC9]);                   // vxorps xmm1, xmm1, xmm1
    cb.emit(&[0xC5, 0xF2, 0x2A, 0xC8]);                   // vcvtsi2ss xmm1, xmm1, eax
    cb.emit_rip_rva(&[0xE9], resume_rva);                 // jmp resume_rva

    // .unit_div:
    let unit_off = cb.code.len();
    cb.patch_local_rel32(je_unit, unit_off)?;
    cb.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00]);             // mov eax, 1
    cb.emit(&[0xC5, 0xF0, 0x57, 0xC9]);                   // vxorps xmm1, xmm1, xmm1
    cb.emit(&[0xC5, 0xF2, 0x2A, 0xC8]);                   // vcvtsi2ss xmm1, xmm1, eax
    cb.emit_rip_rva(&[0xE9], resume_rva);                 // jmp resume_rva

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
    fn f06_ped_dt_floor_real_cpu_anchor_edges_and_timer_equivalence() {
        // Layout in 4096-byte RWX page:
        //   0x000: harness(rcx = comp3_ptr) -> xmm0 (f32)
        //          sub rsp, 0x28; mov rax, rcx; jmp 0x100
        //   0x080: epilogue (`add rsp, 0x28; ret`)
        //   0x100: emit_f06_ped_dt_floor_impl(0x100, 0x080)
        let buf = ExecBuf::new(4096);
        let mem = unsafe { std::slice::from_raw_parts_mut(buf.ptr, 4096) };
        mem.fill(0xCC);

        let stub = emit_f06_ped_dt_floor_impl(0x100, 0x080).unwrap();
        mem[0x100..0x100 + stub.len()].copy_from_slice(&stub);

        let mut h = Vec::new();
        h.extend_from_slice(&[0x48, 0x83, 0xEC, 0x28]); // sub rsp, 0x28
        h.extend_from_slice(&[0x48, 0x89, 0xC8]);       // mov rax, rcx
        h.push(0xE9);
        let rel = (0x100i32) - ((h.len() as i32) + 4);
        h.extend_from_slice(&rel.to_le_bytes());
        mem[0x000..h.len()].copy_from_slice(&h);

        let ep: &[u8] = &[0x48, 0x83, 0xC4, 0x28, 0xC3]; // add rsp, 0x28; ret
        mem[0x080..0x080 + ep.len()].copy_from_slice(ep);

        let run: extern "win64" fn(*const u8) -> f32 = unsafe { std::mem::transmute(buf.ptr) };
        let mut comp3 = vec![0u8; 0x80];

        // 1. 0 ULP exact anchor for 30 / 45 / 60 / 70 / 120 / 240 fps
        let exact_cases: &[u32] = &[
            0x3d08_8889,                // 1/30 s (0 ULP anchor)
            (1.0f32 / 45.0).to_bits(),
            0x3c88_8889,                // 1/60 s
            (1.0f32 / 70.0).to_bits(),  // newgame live ~70 fps
            (1.0f32 / 120.0).to_bits(), // 120 fps (was 2x clamped to 1/60!)
            (1.0f32 / 240.0).to_bits(),
            0x3dcc_cccd,                // 0.1 s ceiling exact
        ];
        for &bits in exact_cases {
            comp3[0x54..0x58].copy_from_slice(&bits.to_le_bytes());
            let out = run(comp3.as_ptr());
            assert_eq!(out.to_bits(), bits, "expected 0 ULP for bits={bits:#x}");
        }

        // Verify exact IEEE-754 float literal bit patterns
        assert_eq!(0x39ae_c33eu32, (1.0f32 / 3000.0).to_bits());
        assert_eq!(0x3d08_8889u32, (1.0f32 / 30.0).to_bits());
        assert_eq!(0x3dcc_cccdu32, 0.1f32.to_bits());

        // 2. Floor, ceiling, and edge cases (0, -0, negative, NaN, +/-Inf)
        let edge_cases: &[(f32, u32)] = &[
            (1.0e-6, 0x39ae_c33e),       // tiny positive -> 1/3000
            (1.0 / 5000.0, 0x39ae_c33e), // below floor -> 1/3000
            (0.5, 0x3dcc_cccd),          // above ceiling -> 0.1
            (f32::INFINITY, 0x3dcc_cccd),// +Inf -> 0.1
            (0.0, 0x0000_0000),          // +0.0 -> +0.0 (no longer clamped up to 1/60!)
            (-0.0, 0x0000_0000),         // -0.0 -> +0.0
            (-0.016, 0x0000_0000),       // negative -> +0.0
            (f32::NEG_INFINITY, 0x0000_0000),
            (f32::NAN, 0x0000_0000),     // NaN -> +0.0
        ];
        for &(inp, exp_bits) in edge_cases {
            comp3[0x54..0x58].copy_from_slice(&inp.to_bits().to_le_bytes());
            let out = run(comp3.as_ptr());
            assert_eq!(
                out.to_bits(),
                exp_bits,
                "inp={inp:?} ({:#x}) -> got {:#x} exp {:#x}",
                inp.to_bits(),
                out.to_bits(),
                exp_bits
            );
        }

        // 3. Downstream 0.5 s wading/orientation countdown equivalence across 30/45/60/70/120 fps
        for fps in [30.0f32, 45.0, 60.0, 70.0, 120.0] {
            let dt = 1.0f32 / fps;
            comp3[0x54..0x58].copy_from_slice(&dt.to_bits().to_le_bytes());
            let mut rem = 0.5f32;
            let mut frames = 0u32;
            while rem > 1e-5 {
                rem -= run(comp3.as_ptr());
                frames += 1;
            }
            let elapsed_s = (frames as f32) * dt;
            assert!(
                (elapsed_s - 0.5).abs() <= dt + 1e-4,
                "fps={fps}: elapsed={elapsed_s}s frames={frames}"
            );
        }
    }

    #[test]
    fn f09a_anim_blend_win_real_cpu_anchor_wrap_and_overflow_guards() {
        // Layout in 4096-byte RWX page:
        //   0x000: harness(rcx = comp2c_ptr) -> eax (0 or 1)
        //          mov rax, rcx; jmp 0x100
        //   0x080: false_rva (`xor eax, eax; ret`)
        //   0x090: true_rva (`mov eax, 1; ret`)
        //   0x100: emit_f09a_anim_blend_win_impl(0x100, 0x800, 0x804, 0x080, 0x090)
        //   0x800: mock fwTimer::main_seq (u32)
        //   0x804: mock fwTimer::dt_game (f32)
        let buf = ExecBuf::new(4096);
        let mem = unsafe { std::slice::from_raw_parts_mut(buf.ptr, 4096) };
        mem.fill(0xCC);

        let stub = emit_f09a_anim_blend_win_impl(0x100, 0x800, 0x804, 0x080, 0x090).unwrap();
        mem[0x100..0x100 + stub.len()].copy_from_slice(&stub);

        let mut h = Vec::new();
        h.extend_from_slice(&[0x48, 0x89, 0xC8]); // mov rax, rcx
        h.push(0xE9);
        let rel = (0x100i32) - ((h.len() as i32) + 4);
        h.extend_from_slice(&rel.to_le_bytes());
        mem[0x000..h.len()].copy_from_slice(&h);

        mem[0x080..0x083].copy_from_slice(&[0x31, 0xC0, 0xC3]); // xor eax, eax; ret
        mem[0x090..0x096].copy_from_slice(&[0xB8, 0x01, 0x00, 0x00, 0x00, 0xC3]); // mov eax, 1; ret

        let run: extern "win64" fn(*const u8) -> u32 = unsafe { std::mem::transmute(buf.ptr) };
        let mut comp2c = vec![0u8; 0x60];

        let set_globals = |seq: u32, dt_bits: u32| unsafe {
            let p_seq = buf.ptr.add(0x800) as *mut u32;
            let p_dt = buf.ptr.add(0x804) as *mut u32;
            p_seq.write(seq);
            p_dt.write(dt_bits);
        };

        // Check exact threshold boundaries across 30/45/60/70/120 fps and guards
        let cases: &[(u32, u32)] = &[
            (0x3d08_8889, 300),               // 30 fps 0 ULP exact fast-path
            ((1.0f32 / 45.0).to_bits(), 450), // 45 fps = 10.0 s
            ((1.0f32 / 60.0).to_bits(), 600), // 60 fps = 10.0 s
            ((1.0f32 / 70.0).to_bits(), 700), // 70 fps = 10.0 s
            ((1.0f32 / 120.0).to_bits(), 1200),
            (0.1f32.to_bits(), 100),          // 10 fps = 10.0 s
            (0.5f32.to_bits(), 100),          // lower clamp = 100
            (f32::INFINITY.to_bits(), 100),   // 10/+Inf = 0 -> lower clamp 100
            (1.0e-30f32.to_bits(), 30000),    // pre-conversion cap prevents int overflow!
            (0.0f32.to_bits(), 300),          // dt==0 fallback 300
            ((-0.016f32).to_bits(), 300),     // negative fallback 300
            (f32::NAN.to_bits(), 300),        // NaN fallback 300
        ];
        for &(dt_bits, exp_thresh) in cases {
            let t0 = 1000u32;
            comp2c[0x48..0x4c].copy_from_slice(&t0.to_le_bytes());

            set_globals(t0 + exp_thresh - 1, dt_bits);
            assert_eq!(run(comp2c.as_ptr()), 1, "dt_bits={dt_bits:#x} dseq={} should be TRUE", exp_thresh - 1);

            set_globals(t0 + exp_thresh, dt_bits);
            assert_eq!(run(comp2c.as_ptr()), 0, "dt_bits={dt_bits:#x} dseq={} should be FALSE", exp_thresh);
        }

        // u32 main_seq wrap-around check at 60 fps (thresh = 600)
        let t0_wrap = 0xFFFF_FE00u32;
        comp2c[0x48..0x4c].copy_from_slice(&t0_wrap.to_le_bytes());
        set_globals(t0_wrap.wrapping_add(599), (1.0f32 / 60.0).to_bits());
        assert_eq!(run(comp2c.as_ptr()), 1, "wrap 599 should be TRUE");
        set_globals(t0_wrap.wrapping_add(600), (1.0f32 / 60.0).to_bits());
        assert_eq!(run(comp2c.as_ptr()), 0, "wrap 600 should be FALSE");
    }

    #[test]
    fn f09b_ai_timeout_pair_real_cpu_3000ms_and_wrap() {
        // Layout in 4096-byte RWX page:
        //   0x000: wr_harness(rcx = obj_ptr) -> writes [rsi+0x214] via wr stub at 0x100
        //   0x040: cmp_harness(rcx = obj_ptr) -> returns 0 (not expired) or 1 (expired) via cmp stub at 0x200
        //   0x080: wr_resume (`pop rsi; ret`)
        //   0x090: not_expired (`xor eax, eax; pop rsi; ret`)
        //   0x0A0: expired (`mov eax, 1; pop rsi; ret`)
        //   0x800: mock fwTimer::main_ms (u32)
        let buf = ExecBuf::new(4096);
        let mem = unsafe { std::slice::from_raw_parts_mut(buf.ptr, 4096) };
        mem.fill(0xCC);

        let wr_stub = emit_f09b_ai_timeout_wr_impl(0x100, 0x800, 0x080).unwrap();
        let cmp_stub = emit_f09b_ai_timeout_cmp_impl(0x200, 0x800, 0x090, 0x0A0).unwrap();
        mem[0x100..0x100 + wr_stub.len()].copy_from_slice(&wr_stub);
        mem[0x200..0x200 + cmp_stub.len()].copy_from_slice(&cmp_stub);

        // wr_harness at 0x000: push rsi; mov rsi, rcx; jmp 0x100
        let mut hw = vec![0x56, 0x48, 0x89, 0xCE, 0xE9];
        let rel = (0x100i32) - ((hw.len() as i32) + 4);
        hw.extend_from_slice(&rel.to_le_bytes());
        mem[0x000..hw.len()].copy_from_slice(&hw);

        // cmp_harness at 0x040: push rsi; mov rsi, rcx; jmp 0x200
        let mut hc = vec![0x56, 0x48, 0x89, 0xCE, 0xE9];
        let rel = (0x200i32) - ((0x040 + hc.len() as i32) + 4);
        hc.extend_from_slice(&rel.to_le_bytes());
        mem[0x040..0x040 + hc.len()].copy_from_slice(&hc);

        mem[0x080..0x082].copy_from_slice(&[0x5E, 0xC3]);                         // pop rsi; ret
        mem[0x090..0x094].copy_from_slice(&[0x31, 0xC0, 0x5E, 0xC3]);             // xor eax, eax; pop rsi; ret
        mem[0x0A0..0x0A7].copy_from_slice(&[0xB8, 0x01, 0x00, 0x00, 0x00, 0x5E, 0xC3]); // mov eax, 1; pop rsi; ret

        let run_wr: extern "win64" fn(*mut u8) = unsafe { std::mem::transmute(buf.ptr) };
        let run_cmp: extern "win64" fn(*const u8) -> u32 =
            unsafe { std::mem::transmute(buf.ptr.add(0x040)) };
        let set_ms = |ms: u32| unsafe {
            (buf.ptr.add(0x800) as *mut u32).write(ms);
        };

        let mut obj = vec![0u8; 0x240];

        // Normal timeline & 32-bit wrap-around timeline
        for t0 in [0u32, 123_456, 0xFFFF_FC00u32, 0xFFFF_FFFFu32] {
            set_ms(t0);
            run_wr(obj.as_mut_ptr());
            let stored = u32::from_le_bytes(obj[0x214..0x218].try_into().unwrap());
            assert_eq!(stored, t0);

            for &(delta, exp_expired) in &[
                (0u32, 0u32),
                (33, 0),
                (1500, 0),
                (2999, 0),
                (3000, 1),
                (3001, 1),
                (60_000, 1),
            ] {
                set_ms(t0.wrapping_add(delta));
                assert_eq!(
                    run_cmp(obj.as_ptr()),
                    exp_expired,
                    "t0={t0:#x} delta={delta}"
                );
            }
        }
    }

    #[test]
    fn f09d_queue_age_pair_real_cpu_sentinel_wrap_and_no_shlx_mod32() {
        // Layout in 4096-byte RWX page:
        //   0x000: wr_harness(rcx = obj_ptr) -> writes [rcx+0x27c] via wr stub at 0x100
        //   0x040: shl_harness(rcx = obj_ptr, xmm1 = dist_sq_in) -> returns (dist_sq_in / divisor) in xmm0
        //          and writes raw xmm1 divisor to [r8] to also verify xmm0 preservation!
        //          push rsi; mov rsi, rcx; vmovaps xmm0, xmm1; jmp 0x200
        //   0x080: wr_resume (`ret`)
        //   0x090: shl_resume (`vmovss [r8], xmm1; vdivss xmm0, xmm0, xmm1; pop rsi; ret`)
        //   0x800: mock fwTimer::main_ms (u32)
        let buf = ExecBuf::new(4096);
        let mem = unsafe { std::slice::from_raw_parts_mut(buf.ptr, 4096) };
        mem.fill(0xCC);

        let wr_stub = emit_f09d_queue_age_wr_impl(0x100, 0x800, 0x080).unwrap();
        let shl_stub = emit_f09d_queue_age_shl_impl(0x200, 0x800, 0x090).unwrap();
        mem[0x100..0x100 + wr_stub.len()].copy_from_slice(&wr_stub);
        mem[0x200..0x200 + shl_stub.len()].copy_from_slice(&shl_stub);

        // wr_harness at 0x000: jmp 0x100
        let mut hw = vec![0xE9];
        let rel = (0x100i32) - ((hw.len() as i32) + 4);
        hw.extend_from_slice(&rel.to_le_bytes());
        mem[0x000..hw.len()].copy_from_slice(&hw);

        // shl_harness at 0x040: push rsi; mov rsi, rcx; vmovaps xmm0, xmm1; jmp 0x200
        let mut hs = vec![
            0x56,                   // push rsi
            0x48, 0x89, 0xCE,       // mov rsi, rcx
            0xC5, 0xF8, 0x28, 0xC1, // vmovaps xmm0, xmm1
            0xE9,
        ];
        let rel = (0x200i32) - ((0x040 + hs.len() as i32) + 4);
        hs.extend_from_slice(&rel.to_le_bytes());
        mem[0x040..0x040 + hs.len()].copy_from_slice(&hs);

        mem[0x080] = 0xC3; // wr_resume: ret
        // shl_resume at 0x090: vmovss [r8], xmm1; vdivss xmm0, xmm0, xmm1; pop rsi; ret
        let sr: &[u8] = &[
            0xC4, 0xC1, 0x7A, 0x11, 0x08, // vmovss dword ptr [r8], xmm1
            0xC5, 0xFA, 0x5E, 0xC1,       // vdivss xmm0, xmm0, xmm1
            0x5E,                         // pop rsi
            0xC3,                         // ret
        ];
        mem[0x090..0x090 + sr.len()].copy_from_slice(sr);

        let run_wr: extern "win64" fn(*mut u8) = unsafe { std::mem::transmute(buf.ptr) };
        let run_shl: extern "win64" fn(*const u8, f32, *mut f32) -> f32 =
            unsafe { std::mem::transmute(buf.ptr.add(0x040)) };
        let set_ms = |ms: u32| unsafe {
            (buf.ptr.add(0x800) as *mut u32).write(ms);
        };

        let mut obj = vec![0u8; 0x290];
        let mut div_out = 0.0f32;

        // 1. Defensive zero sentinel guard: [rsi+0x27c] == 0 -> divisor = 1.0f, xmm0 preserved
        set_ms(50_000);
        let q = run_shl(obj.as_ptr(), 123.5, &mut div_out);
        assert_eq!(div_out, 1.0);
        assert_eq!(q, 123.5);

        // 2. Non-zero sentinel even when main_ms == 0, AND same-ms read -> exact 1.0f (never -1!)
        for t0 in [0u32, 1, 100, 101, 0xFFFF_FFFE, 0xFFFF_FFFF] {
            set_ms(t0);
            run_wr(obj.as_mut_ptr());
            let stored = u32::from_le_bytes(obj[0x27c..0x280].try_into().unwrap());
            assert_ne!(stored, 0, "sentinel must never be 0 for t0={t0:#x}");
            assert_eq!(stored, t0 | 1);

            let q_same = run_shl(obj.as_ptr(), 42.0, &mut div_out);
            assert_eq!(div_out, 1.0, "same-ms must yield 1.0 for t0={t0:#x}");
            assert_eq!(q_same, 42.0, "xmm0 must be preserved for t0={t0:#x}");
        }

        // 3. Exact 30 fps frame sequence k = 0..=30 + backlog overflow (>1000 ms, no mod-32 shlx wrap!)
        for t0 in [1000u32, 1001u32, 0xFFFF_FE00u32] {
            set_ms(t0);
            run_wr(obj.as_mut_ptr());

            for k in 0u32..=30 {
                let elapsed_ms = ((k as f64) * 1000.0 / 30.0).round() as u32;
                set_ms(t0.wrapping_add(elapsed_ms));
                let _ = run_shl(obj.as_ptr(), 1024.0, &mut div_out);
                let expected = (1u32 << k) as f32;
                assert_eq!(
                    div_out, expected,
                    "t0={t0:#x} k={k} elapsed_ms={elapsed_ms}: got {div_out} exp {expected}"
                );
            }

            // Backlog overflow: 32, 35, 64, 300 frames -> stays saturated at 2^30 (never wraps to 1!)
            for over_ms in [1033u32, 1067, 1200, 2133, 10_000] {
                set_ms(t0.wrapping_add(over_ms));
                let _ = run_shl(obj.as_ptr(), 1024.0, &mut div_out);
                assert_eq!(
                    div_out,
                    (1u32 << 30) as f32,
                    "t0={t0:#x} over_ms={over_ms} must clamp at 2^30 without mod-32 wrap"
                );
            }
        }
    }
}
