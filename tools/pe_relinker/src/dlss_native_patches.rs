//! Build-time native EXE patches for NVIDIA DLSS Super Resolution / DLAA dispatch directly from
//! RAGE's `FSR` external-upscaler class (`0x028ef1d0..0x028f0668`), eliminating all FFX descriptor
//! translation (`FfxDispatchDescUpscaleView` / `d3d12_state_from_ffx`).
//!
//! When AMD FSR is active, each stub returns `0` immediately and resumes the stock FSR instructions
//! unchanged (zero behavioral or performance impact on AMD/Intel FSR). When NVIDIA DLSS is active,
//! each stub handles the operation directly using RAGE's native `sga::ImageView*` / `ID3D12Resource*`
//! objects and native D3D12 resource states, bypassing all FFX struct marshaling and FFX API calls:
//! 1. `0x028ef22f` (`FSR::Create`): calls `gta6_native_dlss_try_create(fsr_obj)` before FFX context
//!    setup; on `1`, sets `r14 = &fsr_obj[0x10c]` (jitter phase count) and jumps to `0x028ef314`.
//! 2. `0x028ef512` (`FSR::Destroy`): calls `gta6_native_upscaler_destroy_ctx(&fsr_obj[0x128], 0)`
//!    which handles DLSS teardown directly or delegates FSR contexts to `gta6_native_fsr_destroy`.
//! 3. `0x028ef5db` (`FSR::UpdateJitter`): calls `gta6_native_dlss_try_jitter(fsr_obj, idx, &x, &y)`
//!    before building the FFX query struct; on `1`, loads `xmm0/xmm1` and jumps to `0x028ef638`.
//! 4. `0x028eff80` (`FSR::Dispatch`): calls `gta6_native_dlss_try_dispatch(fsr_obj, params, sga_ctx,
//!    &jitter_xy)` after RAGE's native resource transitions (`color/depth/mvec` -> `0x103`, `output`
//!    -> `0x105`) and BEFORE any FFX resource-view marshaling; on `1`, restores `xmm8 = [1.0; 4]`
//!    and jumps directly to `0x028f03e0` (jitter advance + CL state restore + `CS_TAA2_EntityMask`).
//! 5. `0x028f061f` (`FSR::GetGpuMemoryUsage`): calls `gta6_native_dlss_try_gpu_mem(fsr_obj, &out)`
//!    before building the FFX memory-usage query; on `1`, loads `rax = [rsp+0x28]` (cleanly
//!    initialized from `slDLSSGetState`) and jumps to `0x028f0659`.

use crate::{FnPatchSpec, PatchAction, TargetDll};
use anyhow::{Result, bail};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DlssNativeStub {
    /// `0x028ef22f` (`FSR::Create`, 5B): `gta6_native_dlss_try_create`
    Create,
    /// `0x028ef5db` (`FSR::UpdateJitter`, 5B): `gta6_native_dlss_try_jitter`
    Jitter,
    /// `0x028eff80` (`FSR::Dispatch`, 9B): `gta6_native_dlss_try_dispatch`
    Dispatch,
    /// `0x028f061f` (`FSR::GetGpuMemoryUsage`, 5B): `gta6_native_dlss_try_gpu_mem`
    GpuMem,
}

impl DlssNativeStub {
    pub(crate) const fn symbol(self) -> &'static str {
        match self {
            Self::Create => "gta6_native_dlss_try_create",
            Self::Jitter => "gta6_native_dlss_try_jitter",
            Self::Dispatch => "gta6_native_dlss_try_dispatch",
            Self::GpuMem => "gta6_native_dlss_try_gpu_mem",
        }
    }
}

pub(crate) const DLSS_NATIVE_PATCHES: &[FnPatchSpec] = &[
    // 1. `FSR::Create` (`0x028ef22f`, 5B): `lea r8, [rsp + 0x58]`
    FnPatchSpec {
        label: "dlss_native_create_0x28ef22f",
        phase: "DLSS",
        rva: 0x028e_f22f,
        expected: &[0x4c, 0x8d, 0x44, 0x24, 0x58],
        action: PatchAction::PcDlssNative(DlssNativeStub::Create),
    },
    // 2. `FSR::Destroy` (`0x028ef512`, 5B): `call 0x5f3ffa0` -> unified native destroy router
    FnPatchSpec {
        label: "upscaler_destroy_ctx_0x28ef512",
        phase: "DLSS",
        rva: 0x028e_f512,
        expected: &[0xe8, 0x89, 0x0a, 0x65, 0x03],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_upscaler_destroy_ctx",
            prefix: &[],
            suffix: &[],
        },
    },
    // 3. `FSR::UpdateJitter` (`0x028ef5db`, 5B): `lea rsi, [rsp + 0x30]`
    FnPatchSpec {
        label: "dlss_native_jitter_0x28ef5db",
        phase: "DLSS",
        rva: 0x028e_f5db,
        expected: &[0x48, 0x8d, 0x74, 0x24, 0x30],
        action: PatchAction::PcDlssNative(DlssNativeStub::Jitter),
    },
    // 4. `FSR::Dispatch` (`0x028eff80`, 9B): `vmovups ymmword ptr [rsp + 0xd0], ymm0`
    FnPatchSpec {
        label: "dlss_native_dispatch_0x28eff80",
        phase: "DLSS",
        rva: 0x028e_ff80,
        expected: &[0xc5, 0xfc, 0x11, 0x84, 0x24, 0xd0, 0x00, 0x00, 0x00],
        action: PatchAction::PcDlssNative(DlssNativeStub::Dispatch),
    },
    // 5. `FSR::GetGpuMemoryUsage` (`0x028f061f`, 5B): `lea rdi, [rsp + 0x38]`
    FnPatchSpec {
        label: "dlss_native_gpumem_0x28f061f",
        phase: "DLSS",
        rva: 0x028f_061f,
        expected: &[0x48, 0x8d, 0x7c, 0x24, 0x38],
        action: PatchAction::PcDlssNative(DlssNativeStub::GpuMem),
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
    fn call_iat(&mut self, iat_slot_rva: u32) -> Result<()> {
        self.emit_rip_rva(&[0xFF, 0x15], iat_slot_rva)
    }
    fn jmp_rva(&mut self, target_rva: u32) -> Result<()> {
        self.emit_rip_rva(&[0xE9], target_rva)
    }
    fn jz(&mut self, label: usize) {
        self.buf.extend_from_slice(&[0x0F, 0x84]);
        let off = self.buf.len();
        self.buf.extend_from_slice(&0i32.to_le_bytes());
        self.rel32_fixups.push((off, label));
    }
    fn finish(mut self) -> Result<Vec<u8>> {
        for (off, lbl) in self.rel32_fixups {
            let Some(target) = self.labels[lbl] else {
                bail!("dlss_native asm unbound label {lbl}");
            };
            let rel = i32::try_from(target as i64 - (off as i64 + 4))?;
            self.buf[off..off + 4].copy_from_slice(&rel.to_le_bytes());
        }
        Ok(self.buf)
    }
}

pub(crate) fn emit_dlss_native_stub(
    stub_rva: u32,
    kind: DlssNativeStub,
    iat_slot_rva: u32,
) -> Result<Vec<u8>> {
    let mut a = Asm::new(stub_rva);
    let lbl_fsr = a.new_label();
    match kind {
        DlssNativeStub::Create => {
            // Entry (`0x028ef22f`): `rsp % 16 == 0`, `rsi = fsr_obj`, `rdi = rsp+0xa8`, `r14 = 0`.
            a.emit(&[0x48, 0x89, 0xf1]); // mov rcx, rsi
            a.emit(&[0x48, 0x83, 0xec, 0x20]); // sub rsp, 0x20 (shadow space)
            a.call_iat(iat_slot_rva)?;
            a.emit(&[0x48, 0x83, 0xc4, 0x20]); // add rsp, 0x20
            a.emit(&[0x85, 0xc0]); // test eax, eax
            a.jz(lbl_fsr);
            // DLSS created: set `r14 = &fsr_obj[0x10c]` (used by `0x028ef31f`) and skip FFX setup.
            a.emit(&[0x4c, 0x8d, 0xb6, 0x0c, 0x01, 0x00, 0x00]); // lea r14, [rsi + 0x10c]
            a.jmp_rva(0x028e_f314)?;
            // FSR fallback: restore `ymm0 = 0` and execute original `lea r8, [rsp + 0x58]`.
            a.bind(lbl_fsr);
            a.emit(&[0xc5, 0xf8, 0x57, 0xc0]); // vxorps xmm0, xmm0, xmm0
            a.emit(&[0x4c, 0x8d, 0x44, 0x24, 0x58]); // lea r8, [rsp + 0x58]
            a.jmp_rva(0x028e_f234)?;
        }
        DlssNativeStub::Jitter => {
            // Entry (`0x028ef5db`): `rsp % 16 == 0`, `rcx = fsr_obj`, `eax = jitter_idx`,
            // `rbx = frame_slot`; `r14`/`r15` are dead from here on.
            a.emit(&[0x49, 0x89, 0xce]); // mov r14, rcx
            a.emit(&[0x41, 0x89, 0xc7]); // mov r15d, eax
            a.emit(&[0x89, 0xc2]); // mov edx, eax
            a.emit(&[0x4c, 0x8d, 0x44, 0x24, 0x2c]); // lea r8, [rsp + 0x2c] (out_x)
            a.emit(&[0x4c, 0x8d, 0x4c, 0x24, 0x28]); // lea r9, [rsp + 0x28] (out_y)
            a.emit(&[0x48, 0x83, 0xec, 0x20]); // sub rsp, 0x20 (shadow space)
            a.call_iat(iat_slot_rva)?;
            a.emit(&[0x48, 0x83, 0xc4, 0x20]); // add rsp, 0x20
            a.emit(&[0x4c, 0x89, 0xf1]); // mov rcx, r14 (restore fsr_obj)
            a.emit(&[0x85, 0xc0]); // test eax, eax
            a.jz(lbl_fsr);
            // DLSS jitter computed: load xmm0/xmm1 and jump to `0x028ef638`.
            a.emit(&[0xc5, 0xfa, 0x10, 0x44, 0x24, 0x2c]); // vmovss xmm0, dword ptr [rsp + 0x2c]
            a.emit(&[0xc5, 0xfa, 0x10, 0x4c, 0x24, 0x28]); // vmovss xmm1, dword ptr [rsp + 0x28]
            a.jmp_rva(0x028e_f638)?;
            // FSR fallback: restore `eax = jitter_idx` and execute original `lea rsi, [rsp + 0x30]`.
            a.bind(lbl_fsr);
            a.emit(&[0x44, 0x89, 0xf8]); // mov eax, r15d
            a.emit(&[0x48, 0x8d, 0x74, 0x24, 0x30]); // lea rsi, [rsp + 0x30]
            a.jmp_rva(0x028e_f5e0)?;
        }
        DlssNativeStub::Dispatch => {
            // Entry (`0x028eff80`): `rsp % 16 == 0`, `rdi = fsr_obj`, `rbx = params`,
            // `r13 = &tls0->sga_ctx`, `r14 = sga_ctx`, `rsi = out_result`,
            // `xmm6 = jitter_x`, `xmm7 = jitter_y` (all nonvolatile across Win64 call).
            a.emit(&[0x48, 0x83, 0xec, 0x30]); // sub rsp, 0x30 (0x20 shadow + 0x10 scratch)
            a.emit(&[0xc5, 0xfa, 0x11, 0x74, 0x24, 0x20]); // vmovss dword ptr [rsp + 0x20], xmm6
            a.emit(&[0xc5, 0xfa, 0x11, 0x7c, 0x24, 0x24]); // vmovss dword ptr [rsp + 0x24], xmm7
            a.emit(&[0x48, 0x89, 0xf9]); // mov rcx, rdi (fsr_obj)
            a.emit(&[0x48, 0x89, 0xda]); // mov rdx, rbx (params)
            a.emit(&[0x4d, 0x89, 0xf0]); // mov r8, r14  (sga_ctx)
            a.emit(&[0x4c, 0x8d, 0x4c, 0x24, 0x20]); // lea r9, [rsp + 0x20] (&jitter_xy)
            a.emit(&[0xc5, 0xf8, 0x77]); // vzeroupper
            a.call_iat(iat_slot_rva)?;
            a.emit(&[0x48, 0x83, 0xc4, 0x30]); // add rsp, 0x30
            a.emit(&[0x85, 0xc0]); // test eax, eax
            a.jz(lbl_fsr);
            // DLSS dispatched: populate `xmm8 = [1.0, 1.0, 1.0, 1.0]` (needed by `0x028f04c4` /
            // `0x028f04e9` in the post-dispatch EntityMask CB path) and jump to `0x028f03e0`.
            a.emit(&[0xb8, 0x00, 0x00, 0x80, 0x3f]); // mov eax, 0x3f800000 (1.0f)
            a.emit(&[0xc5, 0x79, 0x6e, 0xc0]); // vmovd xmm8, eax
            a.emit(&[0xc4, 0x41, 0x79, 0x70, 0xc0, 0x00]); // vpshufd xmm8, xmm8, 0
            a.jmp_rva(0x028f_03e0)?;
            // FSR fallback: restore volatile `ymm0=0`, `r8d=0xc`, `rcx=rsp+0x40`, and original store.
            a.bind(lbl_fsr);
            a.emit(&[0xc5, 0xf8, 0x57, 0xc0]); // vxorps xmm0, xmm0, xmm0
            a.emit(&[0x41, 0xb8, 0x0c, 0x00, 0x00, 0x00]); // mov r8d, 0xc
            a.emit(&[0x48, 0x8d, 0x4c, 0x24, 0x40]); // lea rcx, [rsp + 0x40]
            a.emit(&[0xc5, 0xfc, 0x11, 0x84, 0x24, 0xd0, 0x00, 0x00, 0x00]); // vmovups [rsp+0xd0], ymm0
            a.jmp_rva(0x028e_ff89)?;
        }
        DlssNativeStub::GpuMem => {
            // Entry (`0x028f061f`): `rsp % 16 == 0`, `rsi = fsr_obj`, `[rsp+0x28]` = out u64.
            a.emit(&[0x48, 0x89, 0xf1]); // mov rcx, rsi
            a.emit(&[0x48, 0x8d, 0x54, 0x24, 0x28]); // lea rdx, [rsp + 0x28]
            a.emit(&[0x48, 0x83, 0xec, 0x20]); // sub rsp, 0x20 (shadow space)
            a.call_iat(iat_slot_rva)?;
            a.emit(&[0x48, 0x83, 0xc4, 0x20]); // add rsp, 0x20
            a.emit(&[0x85, 0xc0]); // test eax, eax
            a.jz(lbl_fsr);
            // DLSS GPU memory reported cleanly into `[rsp + 0x28]`: load rax and jump to `0x028f0659`.
            a.emit(&[0x48, 0x8b, 0x44, 0x24, 0x28]); // mov rax, qword ptr [rsp + 0x28]
            a.jmp_rva(0x028f_0659)?;
            // FSR fallback: execute original `lea rdi, [rsp + 0x38]` and resume `0x028f0624`.
            a.bind(lbl_fsr);
            a.emit(&[0x48, 0x8d, 0x7c, 0x24, 0x38]); // lea rdi, [rsp + 0x38]
            a.jmp_rva(0x028f_0624)?;
        }
    }
    a.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dlss_native_stubs_assemble_and_target_expected_resumes() {
        let base = 0x0a80_0000u32;
        let iat = 0x0af4_1000u32;
        for (kind, fsr_resume) in [
            (DlssNativeStub::Create, 0x028e_f234u32),
            (DlssNativeStub::Jitter, 0x028e_f5e0u32),
            (DlssNativeStub::Dispatch, 0x028e_ff89u32),
            (DlssNativeStub::GpuMem, 0x028f_0624u32),
        ] {
            let code = emit_dlss_native_stub(base, kind, iat).expect("stub must assemble");
            let n = code.len();
            assert!(n >= 24, "stub {kind:?} too short: {n}");
            assert_eq!(code[n - 5], 0xE9, "stub {kind:?} must end with jmp rel32");
            let rel = i32::from_le_bytes(code[n - 4..n].try_into().unwrap());
            let target = (i64::from(base) + n as i64 + i64::from(rel)) as u32;
            assert_eq!(target, fsr_resume, "stub {kind:?} fallback target mismatch");
        }
    }

    #[test]
    fn dlss_native_patch_table_is_ordered_and_non_overlapping() {
        assert_eq!(DLSS_NATIVE_PATCHES.len(), 5);
        for p in DLSS_NATIVE_PATCHES {
            assert!(p.expected.len() >= 5, "{} needs >=5B", p.label);
        }
        for w in DLSS_NATIVE_PATCHES.windows(2) {
            assert!(w[0].rva + w[0].expected.len() as u32 <= w[1].rva);
        }
    }
}
