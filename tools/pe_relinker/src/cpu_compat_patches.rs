//! Build-time CPU ISA compatibility rewrites (`compat` profile) & install-time CPUID detection.
//!
//! Selected strictly by host CPUID feature bits at install time (Step 6 `pe_relinker`):
//! - `native-zen2` (AMD 专用版): host CPUID advertises ALL 6 Zen 2 console features
//!   (`CLZERO`, `RDPRU`, `MWAITX`, `SSE4A`, `RDPID`, `CLWB`) -> keep original console instructions.
//! - `compat` (兼容版 — Intel & any CPU lacking any of the 6 bits, e.g. Intel all gens, Zen 1/Zen+):
//!   rewrites every non-baseline instruction in the EXE at build time so a single static PE runs
//!   natively with ZERO runtime CPU vendor branches, ZERO exception handlers, and ZERO emulation:
//!   - `clzero` (10 -> 0): whole-function AVX2 256B/iter `vmovdqa` loop preserving exact 64B cache-line floor.
//!   - `monitorx` (2 -> 0): 3-byte canonical NOP (`66 66 90`).
//!   - `mwaitx` (2 -> 0): `pause; nop` (`f3 90 90`) inside existing `Sleep(0)`/`Sleep(1)` wait loop.
//!   - `insertq` (19 -> 0): exact VEX `vpextr{b,w}` + `vpinsr{b,w}` stubs (0 clobbered regs/flags).
//!   - `clwb` (8 -> 0): SSE2 `clflush [reg]; nop` (Win11 22H2 supports Intel 8th-10th Gen & Zen+ lacking CLWB/RDPID).
//!   - `rdpru` (0), `extrq` (0), `rdpid` (0): absent in 1.0.2.1 executable.

use crate::{FnPatchSpec, PatchAction};
use clap::ValueEnum;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum CpuProfileArg {
    Auto,
    Compat,
    #[value(name = "native-zen2")]
    NativeZen2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolvedCpuProfile {
    Compat,
    NativeZen2,
}

impl ResolvedCpuProfile {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ResolvedCpuProfile::Compat => "compat",
            ResolvedCpuProfile::NativeZen2 => "native-zen2",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct HostZen2Caps {
    pub(crate) clzero: bool,
    pub(crate) rdpru: bool,
    pub(crate) mwaitx: bool,
    pub(crate) sse4a: bool,
    pub(crate) rdpid: bool,
    pub(crate) clwb: bool,
}

impl HostZen2Caps {
    pub(crate) fn detect() -> Self {
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::x86_64::{__cpuid, __cpuid_count};
            let max_std = __cpuid(0).eax;
            let (rdpid, clwb) = if max_std >= 7 {
                let l7 = __cpuid_count(7, 0);
                (((l7.ecx >> 22) & 1) != 0, ((l7.ebx >> 24) & 1) != 0)
            } else {
                (false, false)
            };
            let max_ext = __cpuid(0x8000_0000).eax;
            let (sse4a, mwaitx) = if max_ext >= 0x8000_0001 {
                let e1 = __cpuid(0x8000_0001);
                (((e1.ecx >> 6) & 1) != 0, ((e1.ecx >> 29) & 1) != 0)
            } else {
                (false, false)
            };
            let (clzero, rdpru) = if max_ext >= 0x8000_0008 {
                let e8 = __cpuid(0x8000_0008);
                ((e8.ebx & 1) != 0, ((e8.ebx >> 4) & 1) != 0)
            } else {
                (false, false)
            };
            Self { clzero, rdpru, mwaitx, sse4a, rdpid, clwb }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            Self { clzero: false, rdpru: false, mwaitx: false, sse4a: false, rdpid: false, clwb: false }
        }
    }

    pub(crate) fn supports_all_zen2(self) -> bool {
        self.clzero && self.rdpru && self.mwaitx && self.sse4a && self.rdpid && self.clwb
    }

    pub(crate) fn summary(self) -> String {
        format!(
            "clzero={} rdpru={} mwaitx={} sse4a={} rdpid={} clwb={}",
            u8::from(self.clzero),
            u8::from(self.rdpru),
            u8::from(self.mwaitx),
            u8::from(self.sse4a),
            u8::from(self.rdpid),
            u8::from(self.clwb),
        )
    }
}

pub(crate) fn resolve_profile(arg: CpuProfileArg) -> (ResolvedCpuProfile, HostZen2Caps) {
    let caps = HostZen2Caps::detect();
    let prof = match arg {
        CpuProfileArg::Auto => {
            if caps.supports_all_zen2() {
                ResolvedCpuProfile::NativeZen2
            } else {
                ResolvedCpuProfile::Compat
            }
        }
        CpuProfileArg::Compat => ResolvedCpuProfile::Compat,
        CpuProfileArg::NativeZen2 => ResolvedCpuProfile::NativeZen2,
    };
    (prof, caps)
}

const CLZERO_FN_ORIG_0X04E8AA10: &[u8] = &[
    0x48, 0x8d, 0x41, 0x40, 0x4c, 0x8d, 0x91, 0xc0, 0x39, 0x00, 0x00, 0x4c, 0x8d, 0x89, 0x40, 0x55,
    0x00, 0x00, 0x4c, 0x8d, 0x81, 0x00, 0x62, 0x00, 0x00, 0x48, 0x8d, 0x91, 0xc0, 0x70, 0x00, 0x00,
    0x48, 0x3d, 0x7f, 0xc6, 0xff, 0xff, 0x0f, 0x87, 0xe9, 0x00, 0x00, 0x00, 0x49, 0x81, 0xfa, 0x7f,
    0xe4, 0xff, 0xff, 0x0f, 0x87, 0xdc, 0x00, 0x00, 0x00, 0x49, 0x81, 0xf9, 0x3f, 0xf3, 0xff, 0xff,
    0x0f, 0x87, 0xcf, 0x00, 0x00, 0x00, 0x49, 0x81, 0xf8, 0x3f, 0xf1, 0xff, 0xff, 0x0f, 0x87, 0xc2,
    0x00, 0x00, 0x00, 0x48, 0x81, 0xfa, 0x7f, 0xfc, 0xff, 0xff, 0x0f, 0x87, 0xb5, 0x00, 0x00, 0x00,
    0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x4c, 0x39, 0xd0, 0x72, 0xf4, 0x4c, 0x89, 0xd0, 0x49,
    0x81, 0xc2, 0x80, 0x1b, 0x00, 0x00, 0x66, 0x2e, 0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x4c, 0x39, 0xd0, 0x72, 0xf4, 0x4c, 0x89, 0xc8, 0x49,
    0x81, 0xc1, 0xc0, 0x0c, 0x00, 0x00, 0x66, 0x2e, 0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x4c, 0x39, 0xc8, 0x72, 0xf4, 0x4c, 0x89, 0xc0, 0x49,
    0x81, 0xc0, 0xc0, 0x0e, 0x00, 0x00, 0x66, 0x2e, 0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x4c, 0x39, 0xc0, 0x72, 0xf4, 0x48, 0x89, 0xd0, 0x48,
    0x81, 0xc2, 0x80, 0x03, 0x00, 0x00, 0x66, 0x2e, 0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xd0, 0x72, 0xf4, 0xc5, 0xf8, 0x57, 0xc0,
    0x48, 0xb8, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0xc5, 0xfc, 0x29, 0x81, 0x40, 0xda,
    0x00, 0x00, 0xc5, 0xfc, 0x29, 0x81, 0xc0, 0xda, 0x00, 0x00, 0x0f, 0xae, 0xf8, 0x48, 0x89, 0x41,
    0x20, 0xc5, 0xf8, 0x77, 0xc3, 0x48, 0x3d, 0x7f, 0xc6, 0xff, 0xff, 0x77, 0x0c, 0x0f, 0x01, 0xfc,
    0x48, 0x83, 0xc0, 0x40, 0x4c, 0x39, 0xd0, 0x72, 0xf4, 0x49, 0x81, 0xfa, 0x7f, 0xe4, 0xff, 0xff,
    0x77, 0x19, 0x4d, 0x89, 0xd3, 0x49, 0x81, 0xc3, 0x80, 0x1b, 0x00, 0x00, 0x4c, 0x89, 0xd0, 0x49,
    0x83, 0xc2, 0x40, 0x0f, 0x01, 0xfc, 0x4d, 0x39, 0xda, 0x72, 0xf1, 0x49, 0x81, 0xf9, 0x3f, 0xf3,
    0xff, 0xff, 0x77, 0x16, 0x4d, 0x8d, 0x91, 0xc0, 0x0c, 0x00, 0x00, 0x4c, 0x89, 0xc8, 0x49, 0x83,
    0xc1, 0x40, 0x0f, 0x01, 0xfc, 0x4d, 0x39, 0xd1, 0x72, 0xf1, 0x49, 0x81, 0xf8, 0x3f, 0xf1, 0xff,
    0xff, 0x77, 0x16, 0x4d, 0x8d, 0x88, 0xc0, 0x0e, 0x00, 0x00, 0x4c, 0x89, 0xc0, 0x49, 0x83, 0xc0,
    0x40, 0x0f, 0x01, 0xfc, 0x4d, 0x39, 0xc8, 0x72, 0xf1, 0x48, 0x81, 0xfa, 0x7f, 0xfc, 0xff, 0xff,
    0x0f, 0x87, 0x56, 0xff, 0xff, 0xff, 0x4c, 0x8d, 0x82, 0x80, 0x03, 0x00, 0x00, 0x48, 0x89, 0xd0,
    0x48, 0x83, 0xc2, 0x40, 0x0f, 0x01, 0xfc, 0x4c, 0x39, 0xc2, 0x72, 0xf1, 0xe9, 0x3b, 0xff, 0xff,
    0xff,
];

const CLZERO_FN_AVX2_0X04E8AA10: &[u8] = &[
    0xc5, 0xf8, 0x57, 0xc0, 0x48, 0x8d, 0x41, 0x40, 0x48, 0x83, 0xe0, 0xc0, 0x48, 0x8d, 0x90, 0x00,
    0x74, 0x00, 0x00, 0x66, 0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0f, 0x1f, 0x40, 0x00,
    0xc5, 0xfd, 0x7f, 0x00, 0xc5, 0xfd, 0x7f, 0x40, 0x20, 0xc5, 0xfd, 0x7f, 0x40, 0x40, 0xc5, 0xfd,
    0x7f, 0x40, 0x60, 0xc5, 0xfd, 0x7f, 0x80, 0x80, 0x00, 0x00, 0x00, 0xc5, 0xfd, 0x7f, 0x80, 0xa0,
    0x00, 0x00, 0x00, 0xc5, 0xfd, 0x7f, 0x80, 0xc0, 0x00, 0x00, 0x00, 0xc5, 0xfd, 0x7f, 0x80, 0xe0,
    0x00, 0x00, 0x00, 0x48, 0x05, 0x00, 0x01, 0x00, 0x00, 0x48, 0x39, 0xd0, 0x72, 0xc2, 0x48, 0xb8,
    0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0xc5, 0xfc, 0x29, 0x81, 0x40, 0xda, 0x00, 0x00,
    0xc5, 0xfc, 0x29, 0x81, 0xc0, 0xda, 0x00, 0x00, 0x0f, 0xae, 0xf8, 0x48, 0x89, 0x41, 0x20, 0xc5,
    0xf8, 0x77, 0xc3, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    0xcc,
];

pub(crate) const CPU_COMPAT_PATCHES: &[FnPatchSpec] = &[
    // 1. Whole-function AVX2 rewrite of `0x04e8aa10` (replaces all 10 `clzero` instructions / 5 contiguous loops).
    FnPatchSpec {
        label: "cpu_clzero_loop_0x4e8aa10",
        phase: "CPU",
        rva: 0x04e8_aa10,
        expected: CLZERO_FN_ORIG_0X04E8AA10,
        action: PatchAction::RawBytes(CLZERO_FN_AVX2_0X04E8AA10),
    },
    // 2. Replace `monitorx` (2 sites in fence wait loop `0x04fb0ad0`) with 3-byte canonical NOP (`66 66 90`).
    FnPatchSpec {
        label: "cpu_monitorx_0x4fb0bd7",
        phase: "CPU",
        rva: 0x04fb_0bd7,
        expected: &[0x0f, 0x01, 0xfa],
        action: PatchAction::RawBytes(&[0x66, 0x66, 0x90]),
    },
    FnPatchSpec {
        label: "cpu_monitorx_0x4fb0d21",
        phase: "CPU",
        rva: 0x04fb_0d21,
        expected: &[0x0f, 0x01, 0xfa],
        action: PatchAction::RawBytes(&[0x66, 0x66, 0x90]),
    },
    // 3. Replace `mwaitx` (2 sites in fence wait loop `0x04fb0ad0`) with `pause; nop` (`f3 90 90`).
    FnPatchSpec {
        label: "cpu_mwaitx_0x4fb0c00",
        phase: "CPU",
        rva: 0x04fb_0c00,
        expected: &[0x0f, 0x01, 0xfb],
        action: PatchAction::RawBytes(&[0xf3, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "cpu_mwaitx_0x4fb0d52",
        phase: "CPU",
        rva: 0x04fb_0d52,
        expected: &[0x0f, 0x01, 0xfb],
        action: PatchAction::RawBytes(&[0xf3, 0x90, 0x90]),
    },
    // 4. Replace all 8 `clwb` sites with SSE2 `clflush [reg]; nop` (Win11 22H2 Intel 8th-10th Gen & Zen+ lack CLWB).
    // clwb [rcx] -> clflush [rcx]; nop
    FnPatchSpec {
        label: "cpu_clwb_0x4e4b680",
        phase: "CPU",
        rva: 0x04e4b680,
        expected: &[0x66, 0x0f, 0xae, 0x31],
        action: PatchAction::RawBytes(&[0x0f, 0xae, 0x39, 0x90]),
    },
    // clwb [r9] -> clflush [r9]; nop (live)
    FnPatchSpec {
        label: "cpu_clwb_0x4ecc84a",
        phase: "CPU",
        rva: 0x04ecc84a,
        expected: &[0x66, 0x41, 0x0f, 0xae, 0x31],
        action: PatchAction::RawBytes(&[0x41, 0x0f, 0xae, 0x39, 0x90]),
    },
    // clwb [r8] -> clflush [r8]; nop
    FnPatchSpec {
        label: "cpu_clwb_0x50f75f5",
        phase: "CPU",
        rva: 0x050f75f5,
        expected: &[0x66, 0x41, 0x0f, 0xae, 0x30],
        action: PatchAction::RawBytes(&[0x41, 0x0f, 0xae, 0x38, 0x90]),
    },
    // clwb [rax] -> clflush [rax]; nop
    FnPatchSpec {
        label: "cpu_clwb_0x532f1b0",
        phase: "CPU",
        rva: 0x0532f1b0,
        expected: &[0x66, 0x0f, 0xae, 0x30],
        action: PatchAction::RawBytes(&[0x0f, 0xae, 0x38, 0x90]),
    },
    // clwb [rax] -> clflush [rax]; nop
    FnPatchSpec {
        label: "cpu_clwb_0x532f1f0",
        phase: "CPU",
        rva: 0x0532f1f0,
        expected: &[0x66, 0x0f, 0xae, 0x30],
        action: PatchAction::RawBytes(&[0x0f, 0xae, 0x38, 0x90]),
    },
    // clwb [rax] -> clflush [rax]; nop
    FnPatchSpec {
        label: "cpu_clwb_0x532f230",
        phase: "CPU",
        rva: 0x0532f230,
        expected: &[0x66, 0x0f, 0xae, 0x30],
        action: PatchAction::RawBytes(&[0x0f, 0xae, 0x38, 0x90]),
    },
    // clwb [rax] -> clflush [rax]; nop
    FnPatchSpec {
        label: "cpu_clwb_0x532f280",
        phase: "CPU",
        rva: 0x0532f280,
        expected: &[0x66, 0x0f, 0xae, 0x30],
        action: PatchAction::RawBytes(&[0x0f, 0xae, 0x38, 0x90]),
    },
    // clwb [rax] -> clflush [rax]; nop
    FnPatchSpec {
        label: "cpu_clwb_0x532f2ba",
        phase: "CPU",
        rva: 0x0532f2ba,
        expected: &[0x66, 0x0f, 0xae, 0x30],
        action: PatchAction::RawBytes(&[0x0f, 0xae, 0x38, 0x90]),
    },
    // 5. Replace all 19 SSE4a immediate-form `insertq` sites with exact VEX `vpextr`/`vpinsr` stubs.
    // insertq xmm9, xmm7, 8, 0
    FnPatchSpec {
        label: "cpu_insertq_0x27c8f2",
        phase: "CPU",
        rva: 0x0027c8f2,
        expected: &[0xf2, 0x44, 0x0f, 0x78, 0xcf, 0x08, 0x00],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0xe3, 0x79, 0x14, 0xf8, 0x00, 0xc4, 0x63, 0x31, 0x20, 0xc8, 0x00, 0x58],
            resume_rva: 0x0027c8f9,
        },
    },
    // insertq xmm8, xmm7, 24, 0
    FnPatchSpec {
        label: "cpu_insertq_0x27e9f1",
        phase: "CPU",
        rva: 0x0027e9f1,
        expected: &[0xf2, 0x44, 0x0f, 0x78, 0xc7, 0x18, 0x00],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0xe3, 0x79, 0x15, 0xf8, 0x00, 0xc4, 0x61, 0x39, 0xc4, 0xc0, 0x00, 0xc4, 0xe3, 0x79, 0x14, 0xf8, 0x02, 0xc4, 0x63, 0x39, 0x20, 0xc0, 0x02, 0x58],
            resume_rva: 0x0027e9f8,
        },
    },
    // insertq xmm0, xmm1, 16, 16
    FnPatchSpec {
        label: "cpu_insertq_0x2e7ff1",
        phase: "CPU",
        rva: 0x002e7ff1,
        expected: &[0xf2, 0x0f, 0x78, 0xc1, 0x10, 0x10],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0xe3, 0x79, 0x15, 0xc8, 0x00, 0xc4, 0xe1, 0x79, 0xc4, 0xc0, 0x01, 0x58],
            resume_rva: 0x002e7ff7,
        },
    },
    // insertq xmm11, xmm12, 16, 16
    FnPatchSpec {
        label: "cpu_insertq_0x7f1ac9",
        phase: "CPU",
        rva: 0x007f1ac9,
        expected: &[0xf2, 0x45, 0x0f, 0x78, 0xdc, 0x10, 0x10],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0x63, 0x79, 0x15, 0xe0, 0x00, 0xc4, 0x61, 0x21, 0xc4, 0xd8, 0x01, 0x58],
            resume_rva: 0x007f1ad0,
        },
    },
    // insertq xmm4, xmm3, 16, 16
    FnPatchSpec {
        label: "cpu_insertq_0x7f1b29",
        phase: "CPU",
        rva: 0x007f1b29,
        expected: &[0xf2, 0x0f, 0x78, 0xe3, 0x10, 0x10],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0xe3, 0x79, 0x15, 0xd8, 0x00, 0xc4, 0xe1, 0x59, 0xc4, 0xe0, 0x01, 0x58],
            resume_rva: 0x007f1b2f,
        },
    },
    // insertq xmm5, xmm3, 16, 16
    FnPatchSpec {
        label: "cpu_insertq_0x7f1b38",
        phase: "CPU",
        rva: 0x007f1b38,
        expected: &[0xf2, 0x0f, 0x78, 0xeb, 0x10, 0x10],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0xe3, 0x79, 0x15, 0xd8, 0x00, 0xc4, 0xe1, 0x51, 0xc4, 0xe8, 0x01, 0x58],
            resume_rva: 0x007f1b3e,
        },
    },
    // insertq xmm6, xmm3, 16, 16
    FnPatchSpec {
        label: "cpu_insertq_0x7f1b44",
        phase: "CPU",
        rva: 0x007f1b44,
        expected: &[0xf2, 0x0f, 0x78, 0xf3, 0x10, 0x10],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0xe3, 0x79, 0x15, 0xd8, 0x00, 0xc4, 0xe1, 0x49, 0xc4, 0xf0, 0x01, 0x58],
            resume_rva: 0x007f1b4a,
        },
    },
    // insertq xmm14, xmm13, 16, 16
    FnPatchSpec {
        label: "cpu_insertq_0xf75fb3",
        phase: "CPU",
        rva: 0x00f75fb3,
        expected: &[0xf2, 0x45, 0x0f, 0x78, 0xf5, 0x10, 0x10],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0x63, 0x79, 0x15, 0xe8, 0x00, 0xc4, 0x61, 0x09, 0xc4, 0xf0, 0x01, 0x58],
            resume_rva: 0x00f75fba,
        },
    },
    // insertq xmm14, xmm13, 16, 16
    FnPatchSpec {
        label: "cpu_insertq_0xf762b7",
        phase: "CPU",
        rva: 0x00f762b7,
        expected: &[0xf2, 0x45, 0x0f, 0x78, 0xf5, 0x10, 0x10],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0x63, 0x79, 0x15, 0xe8, 0x00, 0xc4, 0x61, 0x09, 0xc4, 0xf0, 0x01, 0x58],
            resume_rva: 0x00f762be,
        },
    },
    // insertq xmm14, xmm13, 16, 16
    FnPatchSpec {
        label: "cpu_insertq_0xf765b5",
        phase: "CPU",
        rva: 0x00f765b5,
        expected: &[0xf2, 0x45, 0x0f, 0x78, 0xf5, 0x10, 0x10],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0x63, 0x79, 0x15, 0xe8, 0x00, 0xc4, 0x61, 0x09, 0xc4, 0xf0, 0x01, 0x58],
            resume_rva: 0x00f765bc,
        },
    },
    // insertq xmm14, xmm13, 16, 16
    FnPatchSpec {
        label: "cpu_insertq_0xf768b0",
        phase: "CPU",
        rva: 0x00f768b0,
        expected: &[0xf2, 0x45, 0x0f, 0x78, 0xf5, 0x10, 0x10],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0x63, 0x79, 0x15, 0xe8, 0x00, 0xc4, 0x61, 0x09, 0xc4, 0xf0, 0x01, 0x58],
            resume_rva: 0x00f768b7,
        },
    },
    // insertq xmm4, xmm5, 16, 48
    FnPatchSpec {
        label: "cpu_insertq_0x269dcb2",
        phase: "CPU",
        rva: 0x0269dcb2,
        expected: &[0xf2, 0x0f, 0x78, 0xe5, 0x10, 0x30],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0xe3, 0x79, 0x15, 0xe8, 0x00, 0xc4, 0xe1, 0x59, 0xc4, 0xe0, 0x03, 0x58],
            resume_rva: 0x0269dcb8,
        },
    },
    // insertq xmm0, xmm2, 16, 16
    FnPatchSpec {
        label: "cpu_insertq_0x32bc150",
        phase: "CPU",
        rva: 0x032bc150,
        expected: &[0xf2, 0x0f, 0x78, 0xc2, 0x10, 0x10],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0xe3, 0x79, 0x15, 0xd0, 0x00, 0xc4, 0xe1, 0x79, 0xc4, 0xc0, 0x01, 0x58],
            resume_rva: 0x032bc156,
        },
    },
    // insertq xmm0, xmm0, 8, 8
    FnPatchSpec {
        label: "cpu_insertq_0x43d440e",
        phase: "CPU",
        rva: 0x043d440e,
        expected: &[0xf2, 0x0f, 0x78, 0xc0, 0x08, 0x08],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0xe3, 0x79, 0x14, 0xc0, 0x00, 0xc4, 0xe3, 0x79, 0x20, 0xc0, 0x01, 0x58],
            resume_rva: 0x043d4414,
        },
    },
    // insertq xmm0, xmm0, 8, 8
    FnPatchSpec {
        label: "cpu_insertq_0x43d491b",
        phase: "CPU",
        rva: 0x043d491b,
        expected: &[0xf2, 0x0f, 0x78, 0xc0, 0x08, 0x08],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0xe3, 0x79, 0x14, 0xc0, 0x00, 0xc4, 0xe3, 0x79, 0x20, 0xc0, 0x01, 0x58],
            resume_rva: 0x043d4921,
        },
    },
    // insertq xmm1, xmm1, 8, 16
    FnPatchSpec {
        label: "cpu_insertq_0x455bac7",
        phase: "CPU",
        rva: 0x0455bac7,
        expected: &[0xf2, 0x0f, 0x78, 0xc9, 0x08, 0x10],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0xe3, 0x79, 0x14, 0xc8, 0x00, 0xc4, 0xe3, 0x71, 0x20, 0xc8, 0x02, 0x58],
            resume_rva: 0x0455bacd,
        },
    },
    // insertq xmm0, xmm0, 8, 24
    FnPatchSpec {
        label: "cpu_insertq_0x5084782",
        phase: "CPU",
        rva: 0x05084782,
        expected: &[0xf2, 0x0f, 0x78, 0xc0, 0x08, 0x18],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0xe3, 0x79, 0x14, 0xc0, 0x00, 0xc4, 0xe3, 0x79, 0x20, 0xc0, 0x03, 0x58],
            resume_rva: 0x05084788,
        },
    },
    // insertq xmm0, xmm0, 8, 24
    FnPatchSpec {
        label: "cpu_insertq_0x546d4a2",
        phase: "CPU",
        rva: 0x0546d4a2,
        expected: &[0xf2, 0x0f, 0x78, 0xc0, 0x08, 0x18],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0xe3, 0x79, 0x14, 0xc0, 0x00, 0xc4, 0xe3, 0x79, 0x20, 0xc0, 0x03, 0x58],
            resume_rva: 0x0546d4a8,
        },
    },
    // insertq xmm1, xmm1, 8, 24
    FnPatchSpec {
        label: "cpu_insertq_0x55b1811",
        phase: "CPU",
        rva: 0x055b1811,
        expected: &[0xf2, 0x0f, 0x78, 0xc9, 0x08, 0x18],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x50, 0xc4, 0xe3, 0x79, 0x14, 0xc8, 0x00, 0xc4, 0xe3, 0x71, 0x20, 0xc8, 0x03, 0x58],
            resume_rva: 0x055b1817,
        },
    },
];

#[cfg(test)]
mod diff_tests {
    use super::*;
    use std::ffi::c_void;

    const MEM_COMMIT: u32 = 0x1000;
    const MEM_RESERVE: u32 = 0x2000;
    const MEM_RELEASE: u32 = 0x8000;
    const PAGE_EXECUTE_READWRITE: u32 = 0x40;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualAlloc(addr: *mut c_void, size: usize, alloc_type: u32, protect: u32) -> *mut c_void;
        fn VirtualFree(addr: *mut c_void, size: usize, free_type: u32) -> i32;
    }

    struct ExecBuf {
        ptr: *mut u8,
    }

    impl ExecBuf {
        fn new(code: &[u8]) -> Self {
            assert!(code.len() <= 0x1000);
            let p = unsafe { VirtualAlloc(std::ptr::null_mut(), 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) };
            assert!(!p.is_null(), "VirtualAlloc RWX failed");
            unsafe {
                std::ptr::copy_nonoverlapping(code.as_ptr(), p.cast::<u8>(), code.len());
            }
            Self { ptr: p.cast::<u8>() }
        }
    }

    impl Drop for ExecBuf {
        fn drop(&mut self) {
            unsafe {
                let _ = VirtualFree(self.ptr.cast(), 0, MEM_RELEASE);
            }
        }
    }

    #[test]
    fn diff_clzero_loop_aligned_and_unaligned() {
        let caps = HostZen2Caps::detect();
        assert!(caps.clzero, "Differential test requires AMD host with CLZERO");

        let orig_exec = ExecBuf::new(CLZERO_FN_ORIG_0X04E8AA10);
        let compat_exec = ExecBuf::new(CLZERO_FN_AVX2_0X04E8AA10);
        let orig_fn: unsafe extern "C" fn(*mut u8) = unsafe { std::mem::transmute(orig_exec.ptr) };
        let compat_fn: unsafe extern "C" fn(*mut u8) = unsafe { std::mem::transmute(compat_exec.ptr) };

        // 0x10000-byte arenas (64 KiB, well above 0xdac0 + 0x20 = 0xdae0) aligned to 64B.
        #[repr(align(64))]
        struct Arena([u8; 0x10000]);

        // Test both 64B-aligned (off=0, 64) and 32B-aligned-but-not-64B-aligned (off=32, 96):
        // note original epilogue executes `vmovaps ymmword ptr [rcx + 0xda40], ymm0`, which requires 32B alignment.
        for base_off in [0usize, 32usize, 64usize, 96usize] {
            let mut a_orig = Box::new(Arena([0u8; 0x10000]));
            let mut a_compat = Box::new(Arena([0u8; 0x10000]));
            for i in 0..0x10000usize {
                let v = ((i.wrapping_mul(37).wrapping_add(0x5A)) | 1) as u8;
                a_orig.0[i] = v;
                a_compat.0[i] = v;
            }

            unsafe {
                orig_fn(a_orig.0.as_mut_ptr().add(base_off));
                compat_fn(a_compat.0.as_mut_ptr().add(base_off));
            }

            assert_eq!(
                &a_orig.0[..],
                &a_compat.0[..],
                "clzero whole-function mismatch at base_off={base_off}"
            );

            // Sanity-check exact zeroed cache-line range: [(base_off + 0x40) & !63 .. +0x7400)
            // (excluding [base_off + 0x20 .. +0x28), which the epilogue writes to 0xffffffffff afterward
            // and which overlaps z_start when base_off % 64 == 32).
            let z_start = (base_off + 0x40) & !63usize;
            let z_end = z_start + 0x7400;
            for idx in z_start..z_end {
                if idx >= base_off + 0x20 && idx < base_off + 0x28 {
                    continue;
                }
                assert_eq!(a_compat.0[idx], 0, "expected zero at idx={idx:#x} (base_off={base_off})");
            }
            if z_start > 0 {
                assert_ne!(a_compat.0[z_start - 1], 0, "over-zeroed before line floor");
            }
            assert_ne!(a_compat.0[z_end], 0, "over-zeroed past 0x7400");
            assert_eq!(
                u64::from_le_bytes(a_compat.0[base_off + 0x20..base_off + 0x28].try_into().unwrap()),
                0xffffffffff
            );
            assert!(a_compat.0[base_off + 0xda40..base_off + 0xda60].iter().all(|&b| b == 0));
            assert!(a_compat.0[base_off + 0xdac0..base_off + 0xdae0].iter().all(|&b| b == 0));
        }
    }

    #[repr(C, align(16))]
    struct InsertqState {
        xmm: [[u8; 16]; 16], // offset 0x000..0x100
        rax: u64,            // offset 0x100
        rflags: u64,         // offset 0x108
    }

    fn emit_vmovdqa_load_xmm(buf: &mut Vec<u8>, reg: u8, disp: i32) {
        // vmovdqa xmm{reg}, [rcx + disp32]: VEX.128.66.0F.WIG 6F /r
        let r_bit = ((!(reg >> 3)) & 1) << 7;
        buf.extend_from_slice(&[0xC4, r_bit | 0x61, 0x79, 0x6F, 0x81 | ((reg & 7) << 3)]);
        buf.extend_from_slice(&disp.to_le_bytes());
    }

    fn emit_vmovdqa_store_xmm(buf: &mut Vec<u8>, reg: u8, disp: i32) {
        // vmovdqa [rcx + disp32], xmm{reg}: VEX.128.66.0F.WIG 7F /r
        let r_bit = ((!(reg >> 3)) & 1) << 7;
        buf.extend_from_slice(&[0xC4, r_bit | 0x61, 0x79, 0x7F, 0x81 | ((reg & 7) << 3)]);
        buf.extend_from_slice(&disp.to_le_bytes());
    }

    fn emit_vmovdqu_stack_xmm(buf: &mut Vec<u8>, load: bool, reg: u8, disp: i32) {
        let r_bit = ((!(reg >> 3)) & 1) << 7;
        let op = if load { 0x6F } else { 0x7F };
        // [rsp + disp32]: mod=10, rm=100(SIB), SIB=0x24(rsp)
        buf.extend_from_slice(&[0xC4, r_bit | 0x61, 0x7A, op, 0x84 | ((reg & 7) << 3), 0x24]);
        buf.extend_from_slice(&disp.to_le_bytes());
    }

    fn build_insertq_harness(body: &[u8]) -> ExecBuf {
        let mut c = Vec::new();
        // sub rsp, 0xa8 (save xmm6..xmm15 at [rsp+0..0xa0], 16B aligned)
        c.extend_from_slice(&[0x48, 0x81, 0xEC, 0xA8, 0x00, 0x00, 0x00]);
        for r in 6..16u8 {
            emit_vmovdqu_stack_xmm(&mut c, false, r, ((r - 6) as i32) * 16);
        }
        for r in 0..16u8 {
            emit_vmovdqa_load_xmm(&mut c, r, (r as i32) * 16);
        }
        // Load test RFLAGS & RAX
        // push qword ptr [rcx + 0x108]; popfq
        c.extend_from_slice(&[0xFF, 0xB1, 0x08, 0x01, 0x00, 0x00, 0x9D]);
        // mov rax, qword ptr [rcx + 0x100]
        c.extend_from_slice(&[0x48, 0x8B, 0x81, 0x00, 0x01, 0x00, 0x00]);
        // Execute instruction/replacement under test
        c.extend_from_slice(body);
        // Save RAX & RFLAGS
        c.extend_from_slice(&[0x48, 0x89, 0x81, 0x00, 0x01, 0x00, 0x00]);
        c.extend_from_slice(&[0x9C, 0x8F, 0x81, 0x08, 0x01, 0x00, 0x00]);
        for r in 0..16u8 {
            emit_vmovdqa_store_xmm(&mut c, r, (r as i32) * 16);
        }
        for r in 6..16u8 {
            emit_vmovdqu_stack_xmm(&mut c, true, r, ((r - 6) as i32) * 16);
        }
        c.extend_from_slice(&[0x48, 0x81, 0xC4, 0xA8, 0x00, 0x00, 0x00, 0xC3]);
        ExecBuf::new(&c)
    }

    #[test]
    fn diff_all_19_insertq_sites() {
        let caps = HostZen2Caps::detect();
        assert!(caps.sse4a, "Differential test requires AMD host with SSE4a");

        let mut tested = 0usize;
        for p in CPU_COMPAT_PATCHES {
            if !p.label.starts_with("cpu_insertq_") {
                continue;
            }
            let PatchAction::EmitStubJmpBack { code, .. } = p.action else {
                panic!("unexpected action for {}", p.label);
            };
            let orig_exec = build_insertq_harness(p.expected);
            let compat_exec = build_insertq_harness(code);
            let orig_fn: unsafe extern "C" fn(*mut InsertqState) = unsafe { std::mem::transmute(orig_exec.ptr) };
            let compat_fn: unsafe extern "C" fn(*mut InsertqState) = unsafe { std::mem::transmute(compat_exec.ptr) };

            // Determine dst register index from original insertq encoding (`f2 [rex] 0f 78 modrm len idx`).
            let (rex, modrm) = if p.expected.len() == 7 {
                (p.expected[1], p.expected[4])
            } else {
                (0u8, p.expected[3])
            };
            let dst = (((rex >> 2) & 1) << 3) | ((modrm >> 3) & 7);

            for seed in [0x11u8, 0x5Au8, 0xC3u8, 0xFFu8] {
                let mut st_orig = InsertqState {
                    xmm: [[0u8; 16]; 16],
                    rax: 0xDEAD_BEEF_CAFE_BABEu64 ^ ((seed as u64) * 0x0101_0101_0101_0101),
                    rflags: 0x0202 | (if seed & 1 != 0 { 0x8D5 } else { 0 }), // arithmetic flags CF|PF|AF|ZF|SF|OF
                };
                for r in 0..16 {
                    for b in 0..16 {
                        st_orig.xmm[r][b] = ((r * 19 + b * 7) as u8).wrapping_add(seed) ^ 0xA5;
                    }
                }
                let mut st_compat = InsertqState {
                    xmm: st_orig.xmm,
                    rax: st_orig.rax,
                    rflags: st_orig.rflags,
                };
                let expected_rax = st_orig.rax;
                let expected_flags = st_orig.rflags & 0x8D5;

                unsafe {
                    orig_fn(&mut st_orig);
                    compat_fn(&mut st_compat);
                }

                assert_eq!(st_compat.rax, expected_rax, "{}: RAX clobbered", p.label);
                assert_eq!(st_compat.rflags & 0x8D5, expected_flags, "{}: RFLAGS modified", p.label);
                for r in 0..16usize {
                    if r == dst as usize {
                        // Architectural SSE4a `insertq` defines low 64 bits (upper 64 bits undefined by spec).
                        assert_eq!(
                            st_compat.xmm[r][0..8],
                            st_orig.xmm[r][0..8],
                            "{}: dst xmm{dst} low64 mismatch (seed={seed:#x})",
                            p.label
                        );
                    } else {
                        assert_eq!(
                            st_compat.xmm[r],
                            st_orig.xmm[r],
                            "{}: non-dst xmm{r} clobbered",
                            p.label
                        );
                    }
                }
            }
            tested += 1;
        }
        assert_eq!(tested, 19);
    }

    #[test]
    fn diff_clwb_vs_clflush_all_8_sites() {
        let caps = HostZen2Caps::detect();
        assert!(caps.clwb, "Differential test requires host with CLWB");

        let mut tested = 0usize;
        for p in CPU_COMPAT_PATCHES {
            if !p.label.starts_with("cpu_clwb_") {
                continue;
            }
            let PatchAction::RawBytes(rep) = p.action else {
                panic!("unexpected action for {}", p.label);
            };
            // Harness receives rcx = ptr; duplicates ptr into rax, r8, r9 so all 4 reg forms work;
            // executes target insn; returns (rflags & 0x8D5) in rax.
            let build = |insn: &[u8]| -> ExecBuf {
                let mut c = Vec::new();
                c.extend_from_slice(&[0x48, 0x89, 0xC8]); // mov rax, rcx
                c.extend_from_slice(&[0x49, 0x89, 0xC8]); // mov r8, rcx
                c.extend_from_slice(&[0x49, 0x89, 0xC9]); // mov r9, rcx
                c.extend_from_slice(&[0x68, 0xD7, 0x0A, 0x00, 0x00, 0x9D]); // push 0xad7; popfq
                c.extend_from_slice(insn);
                c.extend_from_slice(&[0x9C, 0x58, 0x25, 0xD5, 0x08, 0x00, 0x00, 0xC3]); // pushfq; pop rax; and eax, 0x8d5; ret
                ExecBuf::new(&c)
            };
            let orig_exec = build(p.expected);
            let compat_exec = build(rep);
            let f_orig: unsafe extern "C" fn(*mut u8) -> u64 = unsafe { std::mem::transmute(orig_exec.ptr) };
            let f_compat: unsafe extern "C" fn(*mut u8) -> u64 = unsafe { std::mem::transmute(compat_exec.ptr) };

            #[repr(align(64))]
            struct Line([u8; 128]);
            let mut l1 = Line([0x5Au8; 128]);
            let mut l2 = Line([0x5Au8; 128]);
            let fl1 = unsafe { f_orig(l1.0.as_mut_ptr()) };
            let fl2 = unsafe { f_compat(l2.0.as_mut_ptr()) };
            assert_eq!(fl1, fl2, "{}: flags mismatch", p.label);
            assert_eq!(l1.0, l2.0, "{}: memory modified", p.label);
            tested += 1;
        }
        assert_eq!(tested, 8);
    }

    #[test]
    fn diff_monitorx_mwaitx_vs_nop_pause() {
        let caps = HostZen2Caps::detect();
        assert!(caps.mwaitx, "Differential test requires AMD host with MWAITX");

        // Build harness: rcx = &line; arm monitor (rax=rcx, ecx=0, edx=0), then wait (eax=0, ecx=2 timer-enable, ebx=1000).
        // Verify flags & monitored memory unchanged, and both return cleanly.
        let build = |mon: &[u8], mwait: &[u8]| -> ExecBuf {
            let mut c = Vec::new();
            c.extend_from_slice(&[0x53]); // push rbx
            c.extend_from_slice(&[0x48, 0x89, 0xC8]); // mov rax, rcx
            c.extend_from_slice(&[0x31, 0xC9, 0x31, 0xD2]); // xor ecx, ecx; xor edx, edx
            c.extend_from_slice(&[0x68, 0xD7, 0x0A, 0x00, 0x00, 0x9D]); // push 0xad7; popfq
            c.extend_from_slice(mon);
            c.extend_from_slice(&[0xB9, 0x02, 0x00, 0x00, 0x00]); // mov ecx, 2 (timer enable)
            c.extend_from_slice(&[0xBB, 0xE8, 0x03, 0x00, 0x00]); // mov ebx, 1000 (short timeout)
            c.extend_from_slice(&[0x31, 0xC0]); // xor eax, eax
            c.extend_from_slice(mwait);
            c.extend_from_slice(&[0x9C, 0x58, 0x25, 0xD5, 0x08, 0x00, 0x00, 0x5B, 0xC3]); // pushfq; pop rax; and eax, 0x8d5; pop rbx; ret
            ExecBuf::new(&c)
        };
        let orig = build(&[0x0F, 0x01, 0xFA], &[0x0F, 0x01, 0xFB]);
        let compat = build(&[0x66, 0x66, 0x90], &[0xF3, 0x90, 0x90]);
        let f_orig: unsafe extern "C" fn(*mut u8) -> u64 = unsafe { std::mem::transmute(orig.ptr) };
        let f_compat: unsafe extern "C" fn(*mut u8) -> u64 = unsafe { std::mem::transmute(compat.ptr) };

        #[repr(align(64))]
        struct Line([u8; 64]);
        let mut l1 = Line([0x3Cu8; 64]);
        let mut l2 = Line([0x3Cu8; 64]);
        let fl1 = unsafe { f_orig(l1.0.as_mut_ptr()) };
        let fl2 = unsafe { f_compat(l2.0.as_mut_ptr()) };
        assert_eq!(fl1, fl2, "monitorx/mwaitx flags mismatch");
        assert_eq!(l1.0, l2.0, "monitorx/mwaitx memory modified");
    }
}
