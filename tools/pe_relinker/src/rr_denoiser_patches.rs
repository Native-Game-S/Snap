//! Build-time EXE patches for Native Ray Regeneration / Ray Reconstruction (`Phase 1` AFRR).
//!
//! Strictly surgical Opaque SR (`layer == 0`) hooks — zero runtime detours, zero bridge,
//! 100% bit-exact stock path when Ray Regeneration is OFF (default), and Alpha/Water (`layer 1/2`)
//! remain 100% untouched:
//!
//! 1. `0x03596564` (`SR_SpatialFilter`, `0x03596520`, 9B):
//!    When `layer == 0` (`edx == 0`), queries `gta6_native_afrr_is_active()`.
//!    - Returns `0` (OFF, unavailable, or Phase 1 dense-input mode): executes original
//!      `test edx, edx; sete r8b; and r8b, al` and resumes `0x0359656d` bit-exact so RAGE9's
//!      GGX spatial ray-reuse pass reconstructs sparse `CS_RayBudgeting_Cull` (bit 29) holes
//!      into dense `0x0876e310[0]` + `0x0876e880[0]`.
//!    - Returns `!= 0` (reserved for Phase 3 full-density raw-ray dual PSOs): jumps to epilogue
//!      `0x035975bb`, skipping Opaque SpatialFilter completely.
//!
//! 2. `0x004d583c` (`SR_Denoise_Orchestrator`, `0x004d57c0`, 14B):
//!    When `layer == 0` (`[rdi] == 0`), calls `gta6_native_afrr_try_dispatch(sga_ctx /* rsi */)`.
//!    - Returns `0` (OFF, `gi == 0`, or fallback): resumes `0x004d584a` (`TemporalResolve` +
//!      `PostTemporal_Transition` + `BilateralBlur`) bit-exact.
//!    - Returns `!= 0` (AFRR succeeded and wrote full-res `R9G9B9E5` to `0x0876e8f0[0][pp]` +
//!      transitioned `0x0876e8c0[0][pp]` to `0x103` NON_PIXEL_SR): skips stock Opaque denoisers
//!      and jumps cleanly to `0x004d5859` (`mov rcx, rsi; ... jmp 0x4fa7ab0`).

use crate::{FnPatchSpec, PatchAction};
use anyhow::{Result, bail};

const RVA_SF_RESUME: u32 = 0x0359_656d;
const RVA_SF_EPILOGUE: u32 = 0x0359_75bb;

const RVA_ORCH_ALPHA_GATE: u32 = 0x06b4_e020;
const RVA_ORCH_STOCK_DENOISE: u32 = 0x004d_584a;
const RVA_ORCH_DONE: u32 = 0x004d_5859;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RrDenoiserStub {
    /// `0x03596564` (`SR_SpatialFilter`, 9B): skip Opaque SpatialFilter when AFRR is active.
    OpaqueSpatialFilterSkip,
    /// `0x004d583c` (`SR_Denoise_Orchestrator`, 14B): dispatch AFRR for Opaque (`layer == 0`).
    OpaqueDenoiseDispatch,
}

impl RrDenoiserStub {
    pub(crate) const fn symbol(self) -> &'static str {
        match self {
            Self::OpaqueSpatialFilterSkip => "gta6_native_afrr_is_active",
            Self::OpaqueDenoiseDispatch => "gta6_native_afrr_try_dispatch",
        }
    }
}

pub(crate) const RR_DENOISER_PATCHES: &[FnPatchSpec] = &[
    // 1. `SR_SpatialFilter` (`0x03596564`, 9B):
    //    `test edx, edx` (85 d2)
    //    `sete r8b`      (41 0f 94 c0)
    //    `and r8b, al`   (41 20 c0)
    FnPatchSpec {
        label: "rr_afrr_opaque_sf_skip_0x3596564",
        phase: "RR-AFRR",
        rva: 0x0359_6564,
        expected: &[0x85, 0xd2, 0x41, 0x0f, 0x94, 0xc0, 0x41, 0x20, 0xc0],
        action: PatchAction::PcRrDenoiser(RrDenoiserStub::OpaqueSpatialFilterSkip),
    },
    // 2. `SR_Denoise_Orchestrator` (`0x004d583c`, 14B):
    //    `cmp dword ptr [rdi], 0`             (83 3f 00)
    //    `je 0x004d584a`                      (74 09)
    //    `cmp byte ptr [rip + 0x66787d8], 1`  (80 3d d8 87 67 06 01)
    //    `jne 0x004d5859`                     (75 0f)
    FnPatchSpec {
        label: "rr_afrr_opaque_dispatch_0x4d583c",
        phase: "RR-AFRR",
        rva: 0x004d_583c,
        expected: &[
            0x83, 0x3f, 0x00, 0x74, 0x09, 0x80, 0x3d, 0xd8, 0x87, 0x67, 0x06, 0x01, 0x75, 0x0f,
        ],
        action: PatchAction::PcRrDenoiser(RrDenoiserStub::OpaqueDenoiseDispatch),
    },
];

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

    fn jnz(&mut self, label: usize) {
        self.buf.extend_from_slice(&[0x0F, 0x85]);
        let off = self.buf.len();
        self.buf.extend_from_slice(&0i32.to_le_bytes());
        self.rel32_fixups.push((off, label));
    }

    fn call_iat(&mut self, iat_rva: u32) -> Result<()> {
        self.emit_rip_rva(&[0xFF, 0x15], iat_rva)
    }

    fn jmp_rva(&mut self, target_rva: u32) -> Result<()> {
        self.emit_rip_rva(&[0xE9], target_rva)
    }

    fn finish(mut self) -> Result<Vec<u8>> {
        for (off, lbl) in self.rel32_fixups {
            let Some(target) = self.labels[lbl] else {
                bail!("rr_denoiser_patches asm unbound label {lbl}");
            };
            let rel = i32::try_from(target as i64 - (off as i64 + 4))?;
            self.buf[off..off + 4].copy_from_slice(&rel.to_le_bytes());
        }
        Ok(self.buf)
    }
}

pub(crate) fn emit_rr_denoiser_stub(
    stub_rva: u32,
    kind: RrDenoiserStub,
    iat_rva: u32,
) -> Result<Vec<u8>> {
    let mut a = Asm::new(stub_rva);
    match kind {
        RrDenoiserStub::OpaqueSpatialFilterSkip => {
            // Entry (`0x03596564`): `rsp % 16 == 0`, `al` = [0x04f942d0()], `rcx` = tls0, `edx` = layer.
            let orig = a.new_label();
            a.emit(&[0x85, 0xd2]); // test edx, edx
            a.jnz(orig); // layer != 0 (Alpha/Water) -> zero DLL call, run stock!
            // Save caller-saved regs needed by 0x0359656d..0x035965a0 (`rax`, `rcx`, `rdx`).
            // 3 pushes (24B) + sub rsp, 0x28 (40B) = 64B (keeps 16B alignment + 32B shadow space).
            a.emit(&[0x50, 0x51, 0x52, 0x48, 0x83, 0xec, 0x28]);
            a.call_iat(iat_rva)?; // eax = gta6_native_afrr_is_active()
            a.emit(&[0x85, 0xc0]); // test eax, eax
            a.emit(&[0x48, 0x83, 0xc4, 0x28, 0x5a, 0x59, 0x58]); // add rsp, 0x28; pop rdx; pop rcx; pop rax (flags preserved!)
            // NOTE: `add rsp, 0x28` clobbers ZF! Re-save result in r8d before add rsp!
            // Let's check: wait — `add rsp` DOES clobber ZF! Use `r8d` (dead on entry, overwritten by `sete r8b` on orig path)!
            return emit_sf_skip_safe(stub_rva, iat_rva);
        }
        RrDenoiserStub::OpaqueDenoiseDispatch => {
            // Entry (`0x004d583c`): `rsp % 16 == 0`, 32B shadow space already allocated,
            // `rdi` = &layer, `rsi` = sga_ctx.
            let non_opaque = a.new_label();
            let done = a.new_label();
            a.emit(&[0x83, 0x3f, 0x00]); // cmp dword ptr [rdi], 0
            a.jnz(non_opaque);
            a.emit(&[0x48, 0x89, 0xf1]); // mov rcx, rsi (sga_ctx)
            a.call_iat(iat_rva)?; // eax = gta6_native_afrr_try_dispatch(sga_ctx)
            a.emit(&[0x85, 0xc0]); // test eax, eax
            a.jnz(done); // AFRR handled Opaque -> skip stock TemporalResolve + Transition + BilateralBlur!
            a.jmp_rva(RVA_ORCH_STOCK_DENOISE)?;

            a.bind(non_opaque);
            // Original Alpha/Water gate: `cmp byte ptr [0x06b4e020], 1; jne 0x004d5859; jmp 0x004d584a`
            // Encode `cmp byte ptr [rip + disp32], 1`: prefix `80 3d`, disp32, imm8 `01`!
            // Because imm8 follows disp32, RIP-relative next_rva is `cur_rva() + 5`!
            a.emit(&[0x80, 0x3d]);
            let next_rva = a.cur_rva() + 5;
            let disp = i32::try_from(i64::from(RVA_ORCH_ALPHA_GATE) - i64::from(next_rva))?;
            a.emit(&disp.to_le_bytes());
            a.emit(&[0x01]);
            a.jnz(done);
            a.jmp_rva(RVA_ORCH_STOCK_DENOISE)?;

            a.bind(done);
            a.jmp_rva(RVA_ORCH_DONE)?;
        }
    }
    a.finish()
}

fn emit_sf_skip_safe(stub_rva: u32, iat_rva: u32) -> Result<Vec<u8>> {
    let mut a = Asm::new(stub_rva);
    let orig = a.new_label();
    let skip = a.new_label();
    a.emit(&[0x85, 0xd2]); // test edx, edx
    a.jnz(orig);
    // Preserve rax, rcx, rdx across Win64 call; store return in r8d (dead before `sete r8b`).
    a.emit(&[0x50, 0x51, 0x52, 0x48, 0x83, 0xec, 0x28]);
    a.call_iat(iat_rva)?;
    a.emit(&[0x41, 0x89, 0xc0]); // mov r8d, eax
    a.emit(&[0x48, 0x83, 0xc4, 0x28, 0x5a, 0x59, 0x58]); // restore rsp, rdx, rcx, rax
    a.emit(&[0x45, 0x85, 0xc0]); // test r8d, r8d
    a.jnz(skip);

    a.bind(orig);
    a.emit(&[0x85, 0xd2, 0x41, 0x0f, 0x94, 0xc0, 0x41, 0x20, 0xc0]); // original 9B
    a.jmp_rva(RVA_SF_RESUME)?;

    a.bind(skip);
    a.jmp_rva(RVA_SF_EPILOGUE)?;
    a.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rr_denoiser_stubs_emit_valid_x64() {
        let sf = emit_rr_denoiser_stub(
            0x0a00_1000,
            RrDenoiserStub::OpaqueSpatialFilterSkip,
            0x0a00_0100,
        )
        .unwrap();
        assert!(sf.len() >= 32 && sf.len() <= 80, "sf stub len={}", sf.len());
        // Must preserve r8d test AFTER `add rsp, 0x28`
        assert!(sf.windows(3).any(|w| w == [0x45, 0x85, 0xc0]));

        let disp = emit_rr_denoiser_stub(
            0x0a00_2000,
            RrDenoiserStub::OpaqueDenoiseDispatch,
            0x0a00_0108,
        )
        .unwrap();
        assert!(disp.len() >= 32 && disp.len() <= 80, "disp stub len={}", disp.len());
        // Must begin with `cmp dword ptr [rdi], 0`
        assert_eq!(&disp[..3], &[0x83, 0x3f, 0x00]);
    }
}
