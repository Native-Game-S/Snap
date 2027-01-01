//! GTA VI Static PE Relinker (`tools/pe_relinker`).
//!
//! Offline static binary rewriter:
//!   game_scarlett_master.exe.bak
//!     -> build\gta6pc.exe
//!
//! Transformations performed offline at build time (zero runtime DLL injection/detours):
//! 1. Appends `.gta6pc` section with clean import table + early-init entry trampoline +
//!    IAT tail-jump trampolines for table-driven whole-function replacement (`gta6_native.dll`
//!    for all D3D12/DXR/FSR graphics and `gta6_platform.dll` for Windows platform services).
//! 2. Rewrites the 4 graphics DLLs to `gta6_native.dll` and the 12 platform DLLs to `gta6_platform.dll`.
//! 3. Rewrites the 4 `ext-ms-win-rtcore-ntuser-*` DLLs to native `USER32.dll`.
//! 4. Drops GameInput.dll after replacing the RAGE input paths with Win32/XInput.
//! 5. Applies declarative table-driven build-time whole-function replacements with exact
//!    original-byte verification and overlap checking (HC-1: ZERO integrity/RSA/TFIT2 patches!).

use anyhow::{Context, Result, bail};
use clap::Parser;
use std::collections::BTreeMap;
use std::path::PathBuf;

mod cpu_compat_patches;
mod oi_017_helpers;
mod r2_03_patches;
mod r2_04_patches;
mod r2_05_desc_helpers;
mod r2_08_patches;
mod r2_10_patches;
mod smh_hair_patches;
mod test_harness_patches;

use cpu_compat_patches::{CpuProfileArg, ResolvedCpuProfile};

#[derive(Parser)]
#[command(name = "pe_relinker", about = "snap Offline Static PE Relinker")]
struct Cli {
    #[arg(long, default_value = "game_scarlett_master.exe.bak")]
    src: PathBuf,

    #[arg(long, default_value = "build/snap.exe")]
    dst: PathBuf,

    /// Optional extra copy destination
    #[arg(long)]
    also_copy: Option<PathBuf>,

    /// CPU ISA profile: auto (Zen2+ native iff CPUID supports Zen2 extensions, else compat), compat, or native-zen2.
    #[arg(long, value_enum, default_value_t = CpuProfileArg::Auto)]
    cpu_profile: CpuProfileArg,
    /// Opt-in Fixed-World Test Harness Layers 1 & 2 patches (default OFF; release EXE unchanged).
    #[arg(long, default_value_t = false)]
    test_harness: bool,

    /// R2-09 PC Native v2 `.ttpf` `.rdata` LUT patch (`0x06535364 lut[29..31]=[36864,61440,126976]`, default ON).
    #[arg(long, default_value_t = true)]
    pc_ttpf_v2: bool,
}

const XBOX_DLLS_TO_GTA6_NATIVE: &[&str] = &[];

/// Xbox DLLs whose call sites have ALL been replaced by native functions and can be dropped
/// completely from the output PE's Import Directory (zero runtime imports!).
const XBOX_DLLS_DROPPED: &[&str] = &[
    "xg_xs.dll",
    "d3d12_xs.dll",
    "amd_fidelityfx_loader_xbox.dll",
    "xboxbvhbuilder.dll",
    "xmem.dll",
    "xcrdapi.dll",
    "acphal.dll",
    "gameinput.dll",
    "chad.dll",
    "xapu.dll",
    "api-ms-win-core-psm-appnotify-l1-1-0.dll",
    "api-ms-win-core-psm-appnotify-l1-1-1.dll",
    "libhttpclient.gdk.dll",
    "bink2scarlett.dll",
];

const XBOX_DLLS_TO_GTA6_PLATFORM: &[&str] = &[];

const USER32_FORWARD_DLLS: &[&str] = &[
    "ext-ms-win-rtcore-ntuser-window-ansi-l1-1-0.dll",
    "ext-ms-win-rtcore-ntuser-window-l1-1-0.dll",
    "ext-ms-win-rtcore-ntuser-message-ansi-l1-1-0.dll",
    "ext-ms-win-rtcore-ntuser-message-l1-1-0.dll",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TargetDll {
    Gta6Native,
    Gta6Platform,
}

impl TargetDll {
    fn filename(self) -> &'static [u8] {
        match self {
            TargetDll::Gta6Native => b"snap_native.dll\0",
            TargetDll::Gta6Platform => b"snap_platform.dll\0",
        }
    }

    fn display(self) -> &'static str {
        match self {
            TargetDll::Gta6Native => "snap_native.dll",
            TargetDll::Gta6Platform => "snap_platform.dll",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum PatchAction {
    /// Tail-jump (`E9 rel32`) to a `.gta6pc` indirect IAT trampoline (`FF 25 [rip+disp32]`).
    JumpToExport { dll: TargetDll, symbol: &'static str },
    /// In-place `prefix + E8 rel32(tramp) + suffix + nop` call to an imported export.
    CallExport {
        dll: TargetDll,
        symbol: &'static str,
        prefix: &'static [u8],
        suffix: &'static [u8],
    },
    /// In-place 5-byte `E8 rel32(tramp)` call to a `.gta6pc` trampoline that executes
    /// `tramp_prefix` (e.g. loading a stack slot into `rdx`) before `FF 25 [rip + IAT]`.
    CallExportTrampPrefix {
        dll: TargetDll,
        symbol: &'static str,
        tramp_prefix: &'static [u8],
    },
    /// In-place `prefix + E9 rel32(tramp) + int3` tail-jump to an imported export (e.g. epilogue + jmp).
    TailJumpExport {
        dll: TargetDll,
        symbol: &'static str,
        prefix: &'static [u8],
    },
    /// Wrap a function entry whose RIP-free prologue (`expected.len() >= 5`) is copied into a
    /// `.gta6pc` `orig_tramp` (`expected + E9 rel32(rva + expected.len())`), and tail-jump from
    /// `rva` into a `.gta6pc` stub that loads `orig_tramp` into `r8` (`orig_arg_reg=2`) or `r9`
    /// (`orig_arg_reg=3`) before `FF 25 [rip + IAT[symbol]]`.
    WrapFunctionPrologue {
        dll: TargetDll,
        symbol: &'static str,
        orig_arg_reg: u8,
    },
    /// In-place `prefix + rel32(tramp)` RIP-relative LEA of an export trampoline (e.g. `48 8d 35 disp32` = `lea rsi, [tramp]`).
    LeaRegExport {
        dll: TargetDll,
        symbol: &'static str,
        prefix: &'static [u8],
    },
    /// Replace function entry with immediate `ret` (`0xC3`) + `0xCC` padding.
    InlineRet,
    /// Replace function entry with `mov eax, imm32; ret` (`B8 xx xx xx xx C3`).
    #[allow(dead_code)]
    ReturnConstU32(u32),
    /// Replace exact verified instruction bytes in-place (same length as `expected`).
    RawBytes(&'static [u8]),
    /// Emit self-contained machine code stub into `.gta6pc` and tail-jump (`E9 rel32`) to it.
    EmitStub(&'static [u8]),
    /// Emit machine code stub into `.gta6pc` followed by an automatic `E9 rel32` jump back to `resume_rva`.
    EmitStubJmpBack {
        code: &'static [u8],
        resume_rva: u32,
    },
    /// Finish a filled vertex copy before publishing it; AL=0 takes the engine's cleanup path.
    FinishVertexCopy { load: &'static [u8], failure: u32 },
    /// Emit `.gta6pc` stub `[prefix] [call [rip+iat_slot]] [suffix] [jmp resume_rva]` and patch `E9 stub` at `p.rva` (needs 5B).
    CallExportJmpBack {
        dll: TargetDll,
        symbol: &'static str,
        prefix: &'static [u8],
        suffix: &'static [u8],
        resume_rva: u32,
    },
    /// Rewrite RIP-relative `lea reg, [rip + disp32]` to point at `.gta6pc` UTF-16 `g_TempPathW`.
    LeaTempPathW { prefix: &'static [u8] },
    /// Emit pure x64 PC path-prefix router for `fiDevice::GetDevice` (`0x0096856b`) matching
    /// `g_RootPath` (`0x074530b0`), `g_TempPath` (`0x06cb4ba0`), and `g_SavesPath` (`0x078d5690`)
    /// directly without Xbox `G:`/`T:` drive letters or `subst`.
    PcGetDeviceRouter,
    /// Redirect a 5-byte `call 0x04e3a780` (`SyncAfter` site) to the shared `.gta6pc` leaf helper
    /// that returns `D3D12_BARRIER_SYNC_ALL (1)` for RAGE state `0x1c (UNDEFINED)` and tail-jumps
    /// to `0x04e3a780` for all other states (leaving `SyncBefore` at original `SYNC_NONE (0)`).
    CallSyncAfterHelper,
    /// R38 / R2-07 T4 & T5: redirect 5-byte `call 0x01d962a0` (`CreateDepthTarget`) to a shared
    /// pure-x64 `.gta6pc` helper identical to `0x01d962a0` except `or r10d, 0x08` (no `0x40` DSV),
    /// routing through RAGE's native non-DSV `0x00cc2520` (`RTV | SRV | UAV`, 0 companions, 0 DLL calls).
    CallNonDsvTargetHelper,
    /// R2-05 native `.gta6pc` BIG0 RAW SRV writer (`kind` 1..=4 = `cbv_inline1..4`, 5 = `big0_lazy_srv_gfx/comp`).
    PcBig0RawSrv { kind: u8, resume_rva: u32 },
    /// R2-05 native `.gta6pc` BIG0 SRV writer (`0x04d9dd6b` Gfx / `0x04e32586` Comp).
    PcBig0Srv { size_in_rax: bool, resume_rva: u32 },
    /// R2-05 native `.gta6pc` BIG0 UAV writer (`0x00a71eb3` Gfx / `0x0511f241` Comp).
    PcBig0Uav { is_gfx: bool, resume_rva: u32 },
    /// R30 native `.gta6pc` inline payload binder (22 sites; eliminates `gta6_native_bind_inline` DLL roundtrip).
    PcBindInline {
        prefix: &'static [u8],
        suffix: &'static [u8],
        resume_rva: u32,
    },
    /// R2-05 native `.gta6pc` startup NULL CBV (`0x0247924f` -> NULL RAW SRV via `0x00164ee0`).
    PcStartupNullCbv { resume_rva: u32 },
    /// R2-05 native `.gta6pc` persistent Structured->RAW conversion (`site` 1=`buf_srv3`, 2=`uav_buf1`, 3=`uav_buf3`).
    PcStructToRaw { site: u8, resume_rva: u32 },
    /// OI-017 native `.gta6pc` `compact_geom` pre-assigned raw SRV slot tagging (`site` 1..=9).
    PcTagCompactGeom { site: u8, resume_rva: u32 },
    /// OI-017 native `.gta6pc` `bvh_record` post-build VB/IB setter (`site` 1=`0x016f16a3`, 2=`0x0503c4f3`).
    PcSetBvhRecordVb { site: u8 },
    /// Native PC static BLAS VRAM LRU lookup at `0x04ee14ab` (`STATIC_BLAS_PREBUILD.md` P0).
    PcStaticBlasLruLookup,
    /// R2-10: `DSVFormat == 0` DS state index normalization at `0x0086f356`.
    PcR210DsNorm,
    /// R2-10: padding zero + DepthBounds gate + int-RTV blend disable + Mesh compact repack at `0x0086f475`.
    PcR210StreamFixup,
    /// R2-10: zero-initialize Blend (`0x158`) or DepthStencil (`0x50`) heap allocations.
    PcR210ZeroAlloc { bytes: u32, resume_rva: u32 },
    /// R2-10: native `ID3D12GraphicsCommandList1::OMSetDepthBounds` (`+0x1f0`) gated by adapter cap.
    PcR210DepthBoundsCall,
    /// R2-10: repoint embedded `Sh#1`/`Sh#2` `lea r8, [rip+disp32]; mov r9d, len` into `.gta6pc`.
    PcR210EmbeddedSh { which: u8 },
    /// R2-03: redirect 5-byte `call 0x04f54050` at `TRIANGLEFAN` producer sites to shared `.gta6pc`
    /// static-IB `DrawIndexedInstanced` (`0x0248ce00`) helper using `g_TriFanStaticIB` (`0x075e77d0`).
    PcR203DrawTriFanIndexed,
    /// R2-03: redirect 5-byte `call 0x04f54050` at `QUADLIST` producer sites to shared `.gta6pc`
    /// static-IB `DrawIndexedInstanced` (`0x0248ce00`) helper using `g_QuadListStaticIB` (`0x075e77c8`).
    PcR203DrawQuadListIndexed, PcF15Cloth(f15_cloth_patches::F15ClothStub), PcF02WeatheringCbDecay, PcF03WindNew(f03_windnew_patches::F03WindNewStub), PcR65ExeCleanup(r65_exe_cleanup_patches::R65ExeCleanupStub), PcR68P2Tail(r68_p2_tail_patches::R68P2TailStub), PcVeh2LyrPool(veh_2lyr_pool_patches::Veh2LyrPoolStub), PcGi3FullResSr(gi3_fullres_sr_patches::Gi3FullResSrStub), PcTaa2EntityMask(taa2_entitymask_patches::Taa2EntityMaskStub), PcTreeHandoff(tree_handoff_patches::TreeHandoffStub), PcDlssNative(dlss_native_patches::DlssNativeStub), PcRrDenoiser(rr_denoiser_patches::RrDenoiserStub), PcSmhPathBDtSync,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct FnPatchSpec {
    pub(crate) label: &'static str,
    pub(crate) phase: &'static str,
    pub(crate) rva: u32,
    pub(crate) expected: &'static [u8],
    pub(crate) action: PatchAction,
}

const IA_INDEX: &[u8; 72] = &[
    0x49,0x8b,0x56,0x18,0x49,0x3b,0x56,0x30,0x73,0x2a,0x81,0xc9,0,0xb7,1,0x40,
    0x89,0x0a,0x48,0x89,0x42,4,0x48,0x83,0xc2,0x0c,0x49,0x89,0x56,0x18,0xeb,0x28,
    0x49,0x8b,0x46,0x18,0x49,0x3b,0x46,0x30,0x72,0x1e,0x49,0x8b,6,0x4c,0x89,0xf1,
    0x31,0xd2,0xeb,0x0e,0x49,0x8b,6,0x48,0x8d,0x94,0x24,0x10,1,0,0,0x4c,0x89,0xf1,
    0xff,0x90,0x78,1,0,0,
];
const IA_VERTEX: &[u8; 36] = &[
    0x49,0x8b,0x46,0x18,0x49,0x3b,0x46,0x30,0x0f,0x82,0xcd,0x12,0,0,0x49,0x8b,6,
    0x4c,0x8d,0x8c,0x24,0x10,1,0,0,0x4c,0x89,0xf1,0x31,0xd2,0xff,0x90,0x80,1,0,0,
];

/// Declarative whole-function replacement table.
/// HC-1 ENFORCED: ZERO patches to RPF9 RSA-2048 (`0x28ce530`), TFIT2, or TOC checks (`0x6bd040`/`0x8ec350`).
const FN_PATCH_TABLE: &[FnPatchSpec] = &[
    // Build-time elimination of Xbox G:/T: drive roots (replaces subst + runtime resolve_asset_path).
    // `gta6_pc_early_init` populates `g_RootPath` (0x074530b0), `g_TempPath` (0x06cb4ba0), and
    // `.gta6pc` `g_TempPathW` with native PC paths before CRT startup.
    FnPatchSpec {
        label: "pc_root_path_preserve_02236c9e", phase: "Plat", rva: 0x0223_6c9e,
        expected: &[0xc7, 0x05, 0x08, 0xc4, 0x21, 0x05, 0x47, 0x3a, 0x2f, 0x00],
        action: PatchAction::RawBytes(&[0x90; 10]),
    },
    FnPatchSpec {
        label: "pc_root_macro_02236bcc", phase: "Plat", rva: 0x0223_6bcc,
        expected: &[0x4c, 0x8d, 0x05, 0x67, 0x2c, 0x55, 0x04],
        action: PatchAction::RawBytes(&[0x4c, 0x8d, 0x05, 0xdd, 0xc4, 0x21, 0x05]), // lea r8, [0x074530b0]
    },
    FnPatchSpec {
        label: "pc_settings_fallback_02236a1f", phase: "Plat", rva: 0x0223_6a1f,
        expected: &[0x48, 0x8d, 0x15, 0x03, 0x2d, 0x55, 0x04],
        action: PatchAction::RawBytes(&[0x48, 0x8d, 0x15, 0x7a, 0xe1, 0xa7, 0x04]), // lea rdx, [0x06cb4ba0]
    },
    FnPatchSpec {
        label: "pc_studiocache_temp_00308964", phase: "Plat", rva: 0x0030_8964,
        expected: &[0x4c, 0x8d, 0x05, 0xb1, 0xd8, 0x47, 0x06],
        action: PatchAction::RawBytes(&[0x4c, 0x8d, 0x05, 0x35, 0xc2, 0x9a, 0x06]), // lea r8, [0x06cb4ba0]
    },
    FnPatchSpec {
        label: "pc_crashlog_tempw_02213d78", phase: "Plat", rva: 0x0221_3d78,
        expected: &[0x4c, 0x8d, 0x05, 0x27, 0x95, 0x57, 0x04],
        action: PatchAction::LeaTempPathW { prefix: &[0x4c, 0x8d, 0x05] },
    },
    FnPatchSpec {
        label: "pc_crashlog_tempw_022145cd", phase: "Plat", rva: 0x0221_45cd,
        expected: &[0x4c, 0x8d, 0x05, 0xd2, 0x8c, 0x57, 0x04],
        action: PatchAction::LeaTempPathW { prefix: &[0x4c, 0x8d, 0x05] },
    },
    FnPatchSpec {
        label: "pc_crashlog_drive_022149d7", phase: "Plat", rva: 0x0221_49d7,
        expected: &[0x48, 0x8d, 0x15, 0xd8, 0x88, 0x57, 0x04],
        action: PatchAction::LeaTempPathW { prefix: &[0x48, 0x8d, 0x15] },
    },
    FnPatchSpec {
        label: "pc_fidevice_getdevice_0096856b", phase: "Plat", rva: 0x0096_856b,
        expected: &[0x48, 0x8d, 0x15, 0x25, 0x03, 0xe2, 0x05, 0x41, 0xb8, 0x02, 0x00, 0x00, 0x00],
        action: PatchAction::PcGetDeviceRouter,
    },
    // 0x54bebca publishes slices of this array at 52-byte intervals. The frame
    // allocator at 0x31e30 combines R8 (via 0x4e333d0) with the pool's 16B
    // alignment relative to BIG0, so every slice starts on a structured element.
    FnPatchSpec {
        label: "glass_fragment_alignment", phase: "R14", rva: 0x054be777,
        expected: &[0x41, 0xb8, 1, 0, 0, 0],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 52, 0, 0, 0]),
    },
    // The arena contains only the layout header here. Both callers fill attributes via
    // 0x9b23c0; like 0x3361ca9, create the immutable GPU buffer only after the loop.
    FnPatchSpec {
        label: "glass_prepare_vertices", phase: "R13", rva: 0x00f83b9c,
        expected: &[0x48,0x89,0xf1,0x48,0x01,0x05,0xda,0x49,0x7d,0x07,0xe8,0x25,0,0,0,0x90],
        action: PatchAction::RawBytes(&[
            0x48,0x01,0x05,0xdd,0x49,0x7d,0x07, // retain arena byte accounting
            0x48,0x83,0x7e,0x18,0,0x0f,0x95,0xc0,0x90, // return copy->data != nullptr
        ]),
    },
    FnPatchSpec {
        label: "glass_finish_vertices", phase: "R13", rva: 0x009b2385,
        expected: &[0x48,0x81,0xc4,0x38,0x01,0,0], // success epilogue
        action: PatchAction::FinishVertexCopy {
            load: &[0x48,0x8b,0x4c,0x24,0x70,0x48,0x8b,0x49,0x20], // [owner+0x20]
            failure: 0x009b2399,
        },
    },
    FnPatchSpec {
        label: "glass_finish_editor_vertices", phase: "R13", rva: 0x00f838be,
        expected: &[0x49,0x8b,0x47,0x28,0x49,0x89,0x47,0x20], // publish pending copy
        action: PatchAction::FinishVertexCopy {
            load: &[0x49,0x8b,0x4f,0x28], // [r15+0x28]
            failure: 0x00f83af8,
        },
    },
    // Bind inline payloads directly inside `.gta6pc` (zero DLL forwarding). RCX=context,
    // EDX=resource, R8D=size, R9D=writer kind. Restore the group mask in EAX for SHLX.
    FnPatchSpec {
        label: "pc_inline_4877ed", phase: "R2-02", rva: 0x4877ed,
        expected: &[0x66,0x43,0x89,0xbc,0x7e,0x00,0x62,0x00,0x00],
        action: PatchAction::PcBindInline {
            prefix: &[0x4c,0x89,0xf1,0x44,0x89,0xfa,0x44,0x0f,0xb7,0xc7,0x41,0xb9,0x00,0x00,0x00,0x00],
            suffix: &[0xb8,1,0,0,0], resume_rva: 0x004877f6,
        },
    },
    FnPatchSpec {
        label: "pc_inline_487850", phase: "R2-02", rva: 0x487850,
        expected: &[0x66,0x43,0x89,0xbc,0x7e,0xc0,0x70,0x00,0x00],
        action: PatchAction::PcBindInline {
            prefix: &[0x4c,0x89,0xf1,0x44,0x89,0xfa,0x44,0x0f,0xb7,0xc7,0x41,0xb9,0x01,0x00,0x00,0x00],
            suffix: &[0xb8,0,0x10,0,0], resume_rva: 0x00487859,
        },
    },
    FnPatchSpec {
        label: "pc_inline_6b6331", phase: "R2-02", rva: 0x6b6331,
        expected: &[0x66,0x42,0xc7,0x84,0x7e,0x00,0x62,0x00,0x00,0x80,0x00],
        action: PatchAction::PcBindInline {
            prefix: &[0x48,0x89,0xf1,0x44,0x89,0xfa,0x41,0xb8,0x80,0x00,0x00,0x00,0x41,0xb9,0x02,0x00,0x00,0x00],
            suffix: &[0xb8,1,0,0,0], resume_rva: 0x006b633c,
        },
    },
    FnPatchSpec {
        label: "pc_inline_6b6660", phase: "R2-02", rva: 0x6b6660,
        expected: &[0x66,0x42,0xc7,0x84,0x76,0xc0,0x70,0x00,0x00,0xe0,0x01],
        action: PatchAction::PcBindInline {
            prefix: &[0x48,0x89,0xf1,0x44,0x89,0xf2,0x41,0xb8,0xe0,0x01,0x00,0x00,0x41,0xb9,0x03,0x00,0x00,0x00],
            suffix: &[0xb8,0,0x10,0,0], resume_rva: 0x006b666b,
        },
    },
    FnPatchSpec {
        label: "pc_inline_4e310d2", phase: "R2-02", rva: 0x4e310d2,
        expected: &[0x66,0x42,0x89,0x9c,0x7f,0x00,0x62,0x00,0x00],
        action: PatchAction::PcBindInline {
            prefix: &[0x48,0x89,0xf9,0x44,0x89,0xfa,0x44,0x0f,0xb7,0xc3,0x41,0xb9,0x00,0x00,0x00,0x00],
            suffix: &[0xb8,1,0,0,0], resume_rva: 0x04e310db,
        },
    },
    FnPatchSpec {
        label: "pc_inline_4e31a37", phase: "R2-02", rva: 0x4e31a37,
        expected: &[0x66,0x42,0xc7,0x84,0x76,0x00,0x62,0x00,0x00,0x0c,0x00],
        action: PatchAction::PcBindInline {
            prefix: &[0x48,0x89,0xf1,0x44,0x89,0xf2,0x41,0xb8,0x0c,0x00,0x00,0x00,0x41,0xb9,0x00,0x00,0x00,0x00],
            suffix: &[0xb8,1,0,0,0], resume_rva: 0x04e31a42,
        },
    },
    FnPatchSpec {
        label: "pc_inline_4e31aa4", phase: "R2-02", rva: 0x4e31aa4,
        expected: &[0x66,0x42,0xc7,0x84,0x76,0xc0,0x70,0x00,0x00,0x90,0x02],
        action: PatchAction::PcBindInline {
            prefix: &[0x48,0x89,0xf1,0x44,0x89,0xf2,0x41,0xb8,0x90,0x02,0x00,0x00,0x41,0xb9,0x01,0x00,0x00,0x00],
            suffix: &[0xb8,0,0x10,0,0], resume_rva: 0x04e31aaf,
        },
    },
    FnPatchSpec {
        label: "pc_inline_4e31b11", phase: "R2-02", rva: 0x4e31b11,
        expected: &[0x66,0x42,0xc7,0x84,0x76,0x00,0x62,0x00,0x00,0x44,0x00],
        action: PatchAction::PcBindInline {
            prefix: &[0x48,0x89,0xf1,0x44,0x89,0xf2,0x41,0xb8,0x44,0x00,0x00,0x00,0x41,0xb9,0x00,0x00,0x00,0x00],
            suffix: &[0xb8,1,0,0,0], resume_rva: 0x04e31b1c,
        },
    },
    FnPatchSpec {
        label: "pc_inline_4e3da66", phase: "R2-02", rva: 0x4e3da66,
        expected: &[0x66,0x42,0xc7,0x84,0x66,0x00,0x62,0x00,0x00,0x80,0x00],
        action: PatchAction::PcBindInline {
            prefix: &[0x48,0x89,0xf1,0x44,0x89,0xe2,0x41,0xb8,0x80,0x00,0x00,0x00,0x41,0xb9,0x00,0x00,0x00,0x00],
            suffix: &[0xb8,1,0,0,0], resume_rva: 0x04e3da71,
        },
    },
    FnPatchSpec {
        label: "pc_inline_4e3dad6", phase: "R2-02", rva: 0x4e3dad6,
        expected: &[0x66,0x42,0xc7,0x84,0x76,0xc0,0x70,0x00,0x00,0xe0,0x01],
        action: PatchAction::PcBindInline {
            prefix: &[0x48,0x89,0xf1,0x44,0x89,0xf2,0x41,0xb8,0xe0,0x01,0x00,0x00,0x41,0xb9,0x01,0x00,0x00,0x00],
            suffix: &[0xb8,0,0x10,0,0], resume_rva: 0x04e3dae1,
        },
    },
    FnPatchSpec {
        label: "pc_inline_4e3dc2f", phase: "R2-02", rva: 0x4e3dc2f,
        expected: &[0x66,0x42,0xc7,0x84,0x66,0x00,0x62,0x00,0x00,0x40,0x00],
        action: PatchAction::PcBindInline {
            prefix: &[0x48,0x89,0xf1,0x44,0x89,0xe2,0x41,0xb8,0x40,0x00,0x00,0x00,0x41,0xb9,0x00,0x00,0x00,0x00],
            suffix: &[0xb8,1,0,0,0], resume_rva: 0x04e3dc3a,
        },
    },
    FnPatchSpec {
        label: "pc_inline_4e3dc9f", phase: "R2-02", rva: 0x4e3dc9f,
        expected: &[0x66,0x42,0xc7,0x84,0x76,0xc0,0x70,0x00,0x00,0xe0,0x01],
        action: PatchAction::PcBindInline {
            prefix: &[0x48,0x89,0xf1,0x44,0x89,0xf2,0x41,0xb8,0xe0,0x01,0x00,0x00,0x41,0xb9,0x01,0x00,0x00,0x00],
            suffix: &[0xb8,0,0x10,0,0], resume_rva: 0x04e3dcaa,
        },
    },
    FnPatchSpec {
        label: "pc_inline_4fa2f41", phase: "R2-02", rva: 0x4fa2f41,
        expected: &[0x66,0x42,0xc7,0x84,0x7e,0x00,0x62,0x00,0x00,0x80,0x00],
        action: PatchAction::PcBindInline {
            prefix: &[0x48,0x89,0xf1,0x44,0x89,0xfa,0x41,0xb8,0x80,0x00,0x00,0x00,0x41,0xb9,0x00,0x00,0x00,0x00],
            suffix: &[0xb8,1,0,0,0], resume_rva: 0x04fa2f4c,
        },
    },
    FnPatchSpec {
        label: "pc_inline_4fa3292", phase: "R2-02", rva: 0x4fa3292,
        expected: &[0x66,0x42,0xc7,0x84,0x76,0xc0,0x70,0x00,0x00,0xe0,0x01],
        action: PatchAction::PcBindInline {
            prefix: &[0x48,0x89,0xf1,0x44,0x89,0xf2,0x41,0xb8,0xe0,0x01,0x00,0x00,0x41,0xb9,0x01,0x00,0x00,0x00],
            suffix: &[0xb8,0,0x10,0,0], resume_rva: 0x04fa329d,
        },
    },
    FnPatchSpec {
        label: "pc_inline_4fba38e", phase: "R2-02", rva: 0x4fba38e,
        expected: &[0x66,0x42,0x89,0x9c,0x7f,0x00,0x62,0x00,0x00],
        action: PatchAction::PcBindInline {
            prefix: &[0x48,0x89,0xf9,0x44,0x89,0xfa,0x44,0x0f,0xb7,0xc3,0x41,0xb9,0x02,0x00,0x00,0x00],
            suffix: &[0xb8,1,0,0,0], resume_rva: 0x04fba397,
        },
    },
    FnPatchSpec {
        label: "pc_inline_4fba3ea", phase: "R2-02", rva: 0x4fba3ea,
        expected: &[0x66,0x42,0xc7,0x84,0x76,0x00,0x62,0x00,0x00,0x0c,0x00],
        action: PatchAction::PcBindInline {
            prefix: &[0x48,0x89,0xf1,0x44,0x89,0xf2,0x41,0xb8,0x0c,0x00,0x00,0x00,0x41,0xb9,0x02,0x00,0x00,0x00],
            suffix: &[0xb8,1,0,0,0], resume_rva: 0x04fba3f5,
        },
    },
    FnPatchSpec {
        label: "pc_inline_4fbaa7d", phase: "R2-02", rva: 0x4fbaa7d,
        expected: &[0x66,0x42,0xc7,0x84,0x76,0xc0,0x70,0x00,0x00,0x90,0x02],
        action: PatchAction::PcBindInline {
            prefix: &[0x48,0x89,0xf1,0x44,0x89,0xf2,0x41,0xb8,0x90,0x02,0x00,0x00,0x41,0xb9,0x03,0x00,0x00,0x00],
            suffix: &[0xb8,0,0x10,0,0], resume_rva: 0x04fbaa88,
        },
    },
    FnPatchSpec {
        label: "pc_inline_4fbaada", phase: "R2-02", rva: 0x4fbaada,
        expected: &[0x66,0x42,0xc7,0x84,0x76,0x00,0x62,0x00,0x00,0x44,0x00],
        action: PatchAction::PcBindInline {
            prefix: &[0x48,0x89,0xf1,0x44,0x89,0xf2,0x41,0xb8,0x44,0x00,0x00,0x00,0x41,0xb9,0x02,0x00,0x00,0x00],
            suffix: &[0xb8,1,0,0,0], resume_rva: 0x04fbaae5,
        },
    },
    FnPatchSpec {
        label: "pc_inline_52a0c63", phase: "R2-02", rva: 0x52a0c63,
        expected: &[0x66,0x43,0xc7,0x84,0x7c,0x00,0x62,0x00,0x00,0x80,0x00],
        action: PatchAction::PcBindInline {
            prefix: &[0x4c,0x89,0xe1,0x44,0x89,0xfa,0x41,0xb8,0x80,0x00,0x00,0x00,0x41,0xb9,0x02,0x00,0x00,0x00],
            suffix: &[0xb8,1,0,0,0], resume_rva: 0x052a0c6e,
        },
    },
    FnPatchSpec {
        label: "pc_inline_52a0fd8", phase: "R2-02", rva: 0x52a0fd8,
        expected: &[0x66,0x42,0xc7,0x84,0x76,0xc0,0x70,0x00,0x00,0xe0,0x01],
        action: PatchAction::PcBindInline {
            prefix: &[0x48,0x89,0xf1,0x44,0x89,0xf2,0x41,0xb8,0xe0,0x01,0x00,0x00,0x41,0xb9,0x03,0x00,0x00,0x00],
            suffix: &[0xb8,0,0x10,0,0], resume_rva: 0x052a0fe3,
        },
    },
    FnPatchSpec {
        label: "pc_inline_5cabf00", phase: "R2-02", rva: 0x5cabf00,
        expected: &[0x66,0x43,0x89,0xbc,0x7e,0xc0,0x70,0x00,0x00],
        action: PatchAction::PcBindInline {
            prefix: &[0x4c,0x89,0xf1,0x44,0x89,0xfa,0x44,0x0f,0xb7,0xc7,0x41,0xb9,0x03,0x00,0x00,0x00],
            suffix: &[0xb8,0,0x10,0,0], resume_rva: 0x05cabf09,
        },
    },
    FnPatchSpec {
        label: "pc_inline_5eb2c6d", phase: "R2-02", rva: 0x5eb2c6d,
        expected: &[0x66,0x43,0x89,0xbc,0x7e,0x00,0x62,0x00,0x00],
        action: PatchAction::PcBindInline {
            prefix: &[0x4c,0x89,0xf1,0x44,0x89,0xfa,0x44,0x0f,0xb7,0xc7,0x41,0xb9,0x02,0x00,0x00,0x00],
            suffix: &[0xb8,1,0,0,0], resume_rva: 0x05eb2c76,
        },
    },
    // RAGE loads named resources here, before any PSO or command context uses them.
    FnPatchSpec {
        label: "pc_layout_link",
        phase: "R2-02", rva: 0x008e8530,
        expected: &[0x41,0x57,0x41,0x56,0x41,0x55,0x41,0x54,0x56,0x57,0x55,0x53],
        action: PatchAction::JumpToExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_link_material" },
    },
    FnPatchSpec {
        // Graphics (1d65b59) and compute (247c72f) share the program constructor.
        label: "pc_program_layout",
        phase: "R2-02", rva: 0x02476d40,
        expected: &[0x53,0x8a,0x44,0x24,0x30,0x66,0xc7,0x41,0x24,0xff,0xff],
        action: PatchAction::JumpToExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_link_program" },
    },
    FnPatchSpec {
        label: "pc_global_block",
        phase: "R2-02", rva: 0x04fd29e0,
        expected: &[0x41,0x57,0x41,0x56,0x41,0x54,0x56,0x57,0x55,0x53],
        action: PatchAction::JumpToExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_write_global_block" },
    },
    FnPatchSpec {
        label: "pc_global_srv",
        phase: "R2-02", rva: 0x000317a0,
        expected: &[0x56,0x48,0x8b,0x41,0x08,0x48,0x83,0xe0,0xfc],
        action: PatchAction::JumpToExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_write_global_srv" },
    },
    FnPatchSpec {
        label: "pc_global_buffer",
        phase: "R2-02", rva: 0x04e31b30,
        expected: &[0x56,0x53,0x48,0x8b,0x41,8,0x48,0x83,0xe0,0xfc],
        action: PatchAction::JumpToExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_write_global_buffer" },
    },
    // The global-block constructor builds a 62-bit update mask for the
    // per-view constants. Match the group, then PcSlot.source at stride 8.
    // R8D is the SRV count; DEE0/DEDC feed the original set/clear bit code.
    FnPatchSpec {
        label: "pc_global_update_mask", phase: "R2-02", rva: 0x01a0de58,
        expected: &[
            0x8b,0x10,0x44,0x8b,0x58,0x18,0x0f,0xb7,0x0d,0x0b,0x33,0xc4,0x05,
            0x83,0xe2,0x03,0x45,0x21,0xfb,0x46,0x8d,0x1c,0x9a,0x66,0x44,0x39,0xd9,0x74,0x6b,
            0x4f,0x8d,0x54,0x0a,0xff,0x45,0x89,0xc0,0x45,0x31,0xc9,0x4d,0x39,0xca,0x74,0x52,
            0x46,0x8b,0x5c,0x88,0x1c,0x49,0xff,0xc1,0x45,0x21,0xfb,0x46,0x8d,0x1c,0x9a,
            0x66,0x44,0x39,0xd9,0x75,0xe6,0x4d,0x39,0xc1,0x0f,0x92,0xc0,
        ],
        action: PatchAction::RawBytes(&[
            0x8b,0x10,0x45,0x31,0xc9,0x90,0x0f,0xb7,0x0d,0x0b,0x33,0xc4,0x05,
            0x31,0xca,0xf6,0xc2,0x03,0x75,0x70,0xc1,0xe9,0x02,0x8d,0x0c,0xcd,0x40,0,0,0,
            0x66,0x42,0x39,0x4c,0xc8,0x18,0x74,0x62,0x49,0xff,0xc1,0x45,0x39,0xc1,0x72,0xf0,0xeb,0x54,
            0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,
            0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,
        ]),
    },
    // Keep the native DXR address with its SRV. Only the TLAS constructor
    // writes the extra qword; no table-slot to acceleration-structure map.
    FnPatchSpec {
        label: "pc_srv_object_size",
        phase: "R2-02", rva: 0x00f7d468,
        expected: &[0xb9,0x20,0,0,0],
        action: PatchAction::RawBytes(&[0xb9,0x28,0,0,0]),
    },
    FnPatchSpec {
        label: "pc_tlas_view",
        phase: "R2-02", rva: 0x056ac04e,
        expected: &[0x48,0x8d,0x54,0x24,0x20,0x31,0xc9,0x48,0x89,0x72,0x10,0xc5,0xf8,0x77,0xe8,0x7f,0x8e,0xab,0xfa],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native, symbol: "gta6_native_create_tlas_view",
            prefix: &[0x48,0x89,0xf9,0x48,0x89,0xf2,0xc5,0xf8,0x77], suffix: &[],
        },
    },
    // Preserve list acquisition and PSO selection. Replace the whole root
    // writer (including both cached and first-use paths), resume at epilogue.
    FnPatchSpec {
        label: "pc_graphics_roots",
        phase: "R2-02", rva: 0x0003216f,
        expected: &[0x41,0xbf,0x30,0x64,0,0],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native, symbol: "gta6_native_record_graphics_roots",
            prefix: &[0x48,0x89,0xf1,0x48,0x89,0xda,0x49,0x89,0xf8,0x49,0x89,0xe9],
            suffix: &[], resume_rva: 0x00032472,
        },
    },
    FnPatchSpec {
        label: "pc_compute_on_direct_roots",
        phase: "R2-02", rva: 0x0248c396,
        expected: &[0x41,0x83,0xbd,0x08,0x01,0,0,0xff],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native, symbol: "gta6_native_record_compute_roots",
            prefix: &[0x48,0x89,0xf1,0x31,0xd2,0x49,0x89,0xf8,0x4d,0x89,0xe9],
            suffix: &[], resume_rva: 0x0248c606,
        },
    },
    FnPatchSpec {
        label: "pc_compute_roots",
        phase: "R2-02", rva: 0x0248c76a,
        expected: &[0xbd,0xa0,0x63,0,0],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native, symbol: "gta6_native_record_compute_roots",
            prefix: &[0x48,0x89,0xf1,0xba,1,0,0,0,0x49,0x89,0xf8,0x4d,0x89,0xe9],
            suffix: &[], resume_rva: 0x0248c9bd,
        },
    },
    // Phase 1.2: Native BIG0 5-region split (pure DescSpace + GPU_UPLOAD R0 + DEFAULT R1/R2)
    FnPatchSpec {
        label: "big0_init_0x1e86440",
        phase: "P1.2",
        rva: 0x01e8_6440,
        expected: &[0x55, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x81],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_big0_init",
        },
    },
    FnPatchSpec {
        label: "big0_ring_init_0x247ac20",
        phase: "P1.2",
        rva: 0x0247_ac20,
        expected: &[0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0x44, 0x89, 0xc0, 0x48, 0x89, 0x0d, 0x87],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_big0_ring_init",
        },
    },
    FnPatchSpec {
        label: "big0_shutdown_0x2473090",
        phase: "P1.2",
        rva: 0x0247_3090,
        expected: &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0xe8, 0x20, 0x01],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_big0_shutdown",
        },
    },
    FnPatchSpec {
        label: "big0_release_views_0x24731c0",
        phase: "P1.2",
        rva: 0x0247_31c0,
        expected: &[0x56, 0x48, 0x83, 0xec, 0x20, 0x0f, 0xb7, 0x35, 0x2a, 0xbf, 0x16, 0x05, 0x89, 0xf0],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_big0_release_views",
        },
    },
    FnPatchSpec {
        label: "big0_reset_0x2481c30",
        phase: "P1.2",
        rva: 0x0248_1c30,
        expected: &[0x48, 0x83, 0xec, 0x28, 0xe8, 0x57, 0x14, 0xff, 0xff, 0x48, 0x8d, 0x0d, 0xa8, 0xd4],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_big0_reset",
        },
    },
    // Xbox `clwb` range flush: pure no-op on unified ReBAR BIG0 & discrete RAM
    FnPatchSpec {
        label: "clwb_range_0x4e4b670",
        phase: "P1.2",
        rva: 0x04e4_b670,
        expected: &[0x48, 0x8d, 0x44, 0x0a, 0xff, 0x48, 0x83, 0xe1, 0xc0],
        action: PatchAction::InlineRet,
    },
    FnPatchSpec {
        label: "big0_align_stride_0x3d0e20",
        phase: "P1.2",
        rva: 0x003d_0e20,
        expected: &[0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x89, 0xd6, 0x48, 0x89, 0xcf],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_big0_align_stride",
        },
    },
    // Phase 1.2: PC D3D12 native 256-byte alignment (`mov r8d, 0x10` -> `mov r8d, 0x100`) at all 11 BIG0_R0
    // allocation sites so every dynamic CBV/SRV points directly at native `BIG0` (`GPU_UPLOAD`) with
    // zero alignment copies.
    FnPatchSpec {
        label: "cbv_align256_gfx_copy_0x378dd",
        phase: "P1.2",
        rva: 0x0003_78dd,
        expected: &[0x41, 0xb8, 0x10, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x00, 0x01, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "cbv_align256_comp_copy_0x4c11d",
        phase: "P1.2",
        rva: 0x0004_c11d,
        expected: &[0x41, 0xb8, 0x10, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x00, 0x01, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "r0_align256_copy_0x4f459f",
        phase: "P1.2",
        rva: 0x004f_459f,
        expected: &[0x41, 0xb8, 0x10, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x00, 0x01, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "cbv_align256_gfx_cb_0x248d6ed",
        phase: "P1.2",
        rva: 0x0248_d6ed,
        expected: &[0x41, 0xb8, 0x10, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x00, 0x01, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "cbv_align256_comp_cb_0x248d79d",
        phase: "P1.2",
        rva: 0x0248_d79d,
        expected: &[0x41, 0xb8, 0x10, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x00, 0x01, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "r0_align256_lazysrv_gfx_0x4d9f223",
        phase: "P1.2",
        rva: 0x04d9_f223,
        expected: &[0x41, 0xb8, 0x10, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x00, 0x01, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "cbv_align256_gfx_lazy_0x4d9f530",
        phase: "P1.2",
        rva: 0x04d9_f530,
        expected: &[0x41, 0xb8, 0x10, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x00, 0x01, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "r0_align256_gfx_0x4e51ac5",
        phase: "P1.2",
        rva: 0x04e5_1ac5,
        expected: &[0x41, 0xb8, 0x10, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x00, 0x01, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "r0_align256_lazysrv_comp_0x4eecb63",
        phase: "P1.2",
        rva: 0x04ee_cb63,
        expected: &[0x41, 0xb8, 0x10, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x00, 0x01, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "cbv_align256_comp_lazy_0x4eeccd0",
        phase: "P1.2",
        rva: 0x04ee_ccd0,
        expected: &[0x41, 0xb8, 0x10, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x00, 0x01, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "cbv_align256_root64_0x555e582",
        phase: "P1.2",
        rva: 0x0555_e582,
        expected: &[0x41, 0xb8, 0x10, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x00, 0x01, 0x00, 0x00]),
    },
    // Step 3: 256B-aligned `p380` inside unified BIG0 (0 upload-ring copies for material CBVs)
    FnPatchSpec {
        label: "p380_init_call_0x5acf0e4",
        phase: "P1.2",
        rva: 0x05ac_f0e4,
        expected: &[0xe8, 0x17, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_p380_init",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "p380_alloc_call_0_0x249a8f7",
        phase: "P1.2",
        rva: 0x0249_a8f7,
        expected: &[0xe8, 0x04, 0xf6, 0xc5, 0xfd],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_p380_alloc",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "p380_alloc_call_1_0x4f66a65",
        phase: "P1.2",
        rva: 0x04f6_6a65,
        expected: &[0xe8, 0x96, 0x34, 0x19, 0xfb],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_p380_alloc",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "p380_alloc_call_2_0x4f96713",
        phase: "P1.2",
        rva: 0x04f9_6713,
        expected: &[0xe8, 0xe8, 0x37, 0x16, 0xfb],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_p380_alloc",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "p380_alloc_call_3_0x4f9676b",
        phase: "P1.2",
        rva: 0x04f9_676b,
        expected: &[0xe8, 0x90, 0x37, 0x16, 0xfb],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_p380_alloc",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "p380_alloc_call_4_0x4f969d3",
        phase: "P1.2",
        rva: 0x04f9_69d3,
        expected: &[0xe8, 0x28, 0x35, 0x16, 0xfb],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_p380_alloc",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "p380_free_align256_imm_0x4fb021b",
        phase: "P1.2",
        rva: 0x04fb_021b,
        expected: &[0x41, 0xb8, 0x10, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x00, 0x01, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "p380_free_align256_defer_0x4fb02ae",
        phase: "P1.2",
        rva: 0x04fb_02ae,
        expected: &[0x48, 0xc7, 0x44, 0x06, 0x18, 0x10, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x48, 0xc7, 0x44, 0x06, 0x18, 0x00, 0x01, 0x00, 0x00]),
    },
    // Step 3: Direct Root SRV real PC GPU VA binding (`[buf+0x18] -> [buf+0x38]` at all 13 sites)
    FnPatchSpec {
        label: "rsrv_gpuva_0x33ef9",
        phase: "P1.3",
        rva: 0x0003_3ef9,
        expected: &[0x48, 0x8b, 0x50, 0x18],
        action: PatchAction::RawBytes(&[0x48, 0x8b, 0x50, 0x38]),
    },
    FnPatchSpec {
        label: "rsrv_gpuva_0x3433e",
        phase: "P1.3",
        rva: 0x0003_433e,
        expected: &[0x49, 0x8b, 0x51, 0x18],
        action: PatchAction::RawBytes(&[0x49, 0x8b, 0x51, 0x38]),
    },
    FnPatchSpec {
        label: "rsrv_gpuva_0x9d3995",
        phase: "P1.3",
        rva: 0x009d_3995,
        expected: &[0x48, 0x8b, 0x50, 0x18],
        action: PatchAction::RawBytes(&[0x48, 0x8b, 0x50, 0x38]),
    },
    FnPatchSpec {
        label: "rsrv_gpuva_0xef5f6f",
        phase: "P1.3",
        rva: 0x00ef_5f6f,
        expected: &[0x48, 0x8b, 0x50, 0x18],
        action: PatchAction::RawBytes(&[0x48, 0x8b, 0x50, 0x38]),
    },
    FnPatchSpec {
        label: "rsrv_gpuva_0x14201c5",
        phase: "P1.3",
        rva: 0x0142_01c5,
        expected: &[0x48, 0x8b, 0x56, 0x18],
        action: PatchAction::RawBytes(&[0x48, 0x8b, 0x56, 0x38]),
    },
    FnPatchSpec {
        label: "rsrv_gpuva_0x39db069",
        phase: "P1.3",
        rva: 0x039d_b069,
        expected: &[0x49, 0x8b, 0x57, 0x18],
        action: PatchAction::RawBytes(&[0x49, 0x8b, 0x57, 0x38]),
    },
    FnPatchSpec {
        label: "rsrv_gpuva_0x39db2f6",
        phase: "P1.3",
        rva: 0x039d_b2f6,
        expected: &[0x48, 0x8b, 0x57, 0x18],
        action: PatchAction::RawBytes(&[0x48, 0x8b, 0x57, 0x38]),
    },
    FnPatchSpec {
        label: "rsrv_gpuva_0x3a00efc",
        phase: "P1.3",
        rva: 0x03a0_0efc,
        expected: &[0x48, 0x8b, 0x50, 0x18],
        action: PatchAction::RawBytes(&[0x48, 0x8b, 0x50, 0x38]),
    },
    FnPatchSpec {
        label: "rsrv_gpuva_0x43c5937",
        phase: "P1.3",
        rva: 0x043c_5937,
        expected: &[0x49, 0x8b, 0x54, 0x24, 0x18],
        action: PatchAction::RawBytes(&[0x49, 0x8b, 0x54, 0x24, 0x38]),
    },
    FnPatchSpec {
        label: "rsrv_gpuva_0x4b95c27",
        phase: "P1.3",
        rva: 0x04b9_5c27,
        expected: &[0x48, 0x8b, 0x57, 0x18],
        action: PatchAction::RawBytes(&[0x48, 0x8b, 0x57, 0x38]),
    },
    FnPatchSpec {
        label: "rsrv_gpuva_0x4e96cbb",
        phase: "P1.3",
        rva: 0x04e9_6cbb,
        expected: &[0x48, 0x8b, 0x50, 0x18],
        action: PatchAction::RawBytes(&[0x48, 0x8b, 0x50, 0x38]),
    },
    FnPatchSpec {
        label: "rsrv_gpuva_0x4f801c6",
        phase: "P1.3",
        rva: 0x04f8_01c6,
        expected: &[0x48, 0x8b, 0x50, 0x18],
        action: PatchAction::RawBytes(&[0x48, 0x8b, 0x50, 0x38]),
    },
    FnPatchSpec {
        label: "rsrv_gpuva_0x325a33b",
        phase: "P1.3",
        rva: 0x0325_a33b,
        expected: &[0x48, 0x8b, 0x50, 0x18],
        action: PatchAction::RawBytes(&[0x48, 0x8b, 0x50, 0x38]),
    },
    FnPatchSpec {
        label: "gctx_rsrv_nop_pool2_0x4f8025e",
        phase: "P1.3",
        rva: 0x04f8_025e,
        expected: &[
            0x4c, 0x8b, 0x0d, 0x5b, 0xd8, 0xe9, 0x04, 0x48, 0x89, 0xd0, 0x4c, 0x29, 0xc8, 0x72,
            0x16, 0x4c, 0x03, 0x0d, 0x54, 0xd8, 0xe9, 0x04, 0x49, 0x39, 0xd1, 0x76, 0x0a, 0x48,
            0x03, 0x05, 0x50, 0xd8, 0xe9, 0x04, 0x48, 0x89, 0xc2,
        ],
        action: PatchAction::RawBytes(&[0x90; 37]),
    },
    FnPatchSpec {
        label: "cctx_rsrv_nop_pool2_0x248ff90",
        phase: "P1.3",
        rva: 0x0248_ff90,
        expected: &[
            0x4c, 0x8b, 0x0d, 0x29, 0xdb, 0x98, 0x07, 0x48, 0x89, 0xd0, 0x4c, 0x29, 0xc8, 0x72,
            0x16, 0x4c, 0x03, 0x0d, 0x22, 0xdb, 0x98, 0x07, 0x49, 0x39, 0xd1, 0x76, 0x0a, 0x48,
            0x03, 0x05, 0x1e, 0xdb, 0x98, 0x07, 0x48, 0x89, 0xc2,
        ],
        action: PatchAction::RawBytes(&[0x90; 37]),
    },
    // Phase 1.3: Native sga::Buffer, sga::QueryHeap & Fence-Gated RetireRing
    FnPatchSpec {
        label: "buf_init_0x6dc20",
        phase: "P1.3",
        rva: 0x0006_dc20,
        expected: &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xec, 0x98, 0x00, 0x00],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_buf_init",
        },
    },
    FnPatchSpec {
        label: "buf_destroy_0x4fafdb0",
        phase: "P1.3",
        rva: 0x04fa_fdb0,
        expected: &[0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0x8b, 0x41, 0x20, 0x48, 0x89, 0xce, 0x48, 0x89],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_buf_destroy",
        },
    },
    FnPatchSpec {
        label: "res_map_0x5121690",
        phase: "P1.3",
        rva: 0x0512_1690,
        expected: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_res_map",
        },
    },
    FnPatchSpec {
        label: "res_unmap_0x4e8abe0",
        phase: "P1.3",
        rva: 0x04e8_abe0,
        expected: &[0x49, 0x89, 0xc8, 0x48, 0x8b, 0x49, 0x10, 0x48, 0x85, 0xc9, 0x75, 0x01, 0xc3, 0x49],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_res_unmap",
        },
    },
    FnPatchSpec {
        label: "retire_com_0x108660",
        phase: "P1.3",
        rva: 0x0010_8660,
        expected: &[0x48, 0x85, 0xc9, 0x74, 0x07, 0x48, 0x8b, 0x01, 0x48, 0xff, 0x60, 0x10, 0xc3],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_retire_com",
        },
    },
    FnPatchSpec {
        label: "free_mem_0x1086b0",
        phase: "P1.3",
        rva: 0x0010_86b0,
        expected: &[0x56, 0x53, 0x48, 0x83, 0xec, 0x28, 0x89, 0xcb, 0x48, 0x89, 0xd1, 0x48, 0x89, 0xd6],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_free_mem",
        },
    },
    FnPatchSpec {
        label: "query_heap_init_0x2481aa0",
        phase: "P1.3",
        rva: 0x0248_1aa0,
        expected: &[0x56, 0x57, 0x53, 0x48, 0x81, 0xec, 0xa0, 0x00, 0x00, 0x00, 0x48, 0x89, 0xce, 0x0f],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_query_heap_init",
        },
    },
    // Phase 1.4a: Native sga::Image Lifecycle (Init, EnsureResource, Destroy, ReleaseParts, GetAddr)
    FnPatchSpec {
        label: "img_init_0x193de10",
        phase: "P1.4a",
        rva: 0x0193_de10,
        expected: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xec, 0xe0],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_img_init",
        },
    },
    FnPatchSpec {
        label: "img_ensure_0x56f7fc0",
        phase: "P1.4a",
        rva: 0x056f_7fc0,
        expected: &[0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x78, 0x48, 0x83, 0x79, 0x20, 0x00],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_img_ensure",
        },
    },
    FnPatchSpec {
        label: "img_destroy_0x4fb0460",
        phase: "P1.4a",
        rva: 0x04fb_0460,
        expected: &[0x56, 0x48, 0x83, 0xec, 0x40, 0xf6, 0x41, 0x44, 0x40, 0x48, 0x89, 0xce, 0x74, 0x0b],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_img_destroy",
        },
    },
    FnPatchSpec {
        label: "img_release_parts_0x4fb0540",
        phase: "P1.4a",
        rva: 0x04fb_0540,
        expected: &[0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xce, 0x48, 0x8b, 0x09, 0xe8, 0x10, 0x81],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_img_release_parts",
        },
    },
    FnPatchSpec {
        label: "img_get_addr_0x4ecc8f0",
        phase: "P1.4a",
        rva: 0x04ec_c8f0,
        expected: &[0x48, 0x83, 0xec, 0x28, 0x48, 0x89, 0xc8, 0x48, 0x8b, 0x49, 0x20, 0x48, 0x85, 0xc9],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_img_get_addr",
        },
    },
    FnPatchSpec {
        label: "sga_get_cpu_addr_0x4fd2940",
        phase: "P1.4a",
        rva: 0x04fd_2940,
        // Replaces Xbox UMA Pool2->Pool1 range conversion (`[0x09e1dad0] -> [0x09e1dac0]`)
        // and `call 0x04fd2980` with `mov rax, rcx; ret` (+ int3 padding): PC uses single
        // Pool1 (`Pool1 == Pool2`) and explicit CPU readback views for GPU-only targets.
        expected: &[
            0x48, 0x83, 0xec, 0x28, 0xe8, 0x37, 0x00, 0x00, 0x00, 0x48, 0x8b, 0x0d, 0x80, 0xb1,
            0xe4, 0x04, 0x48, 0x39, 0xc1, 0x77, 0x0f, 0x48, 0x8b, 0x15, 0x6c, 0xb1, 0xe4, 0x04,
            0x48, 0x01, 0xca, 0x48, 0x39, 0xc2, 0x77, 0x05, 0x48, 0x83, 0xc4, 0x28, 0xc3, 0x48,
            0x29, 0xc8, 0x48, 0x03, 0x05, 0x4d, 0xb1, 0xe4, 0x04, 0xeb, 0xef,
        ],
        action: PatchAction::RawBytes(&[
            0x48, 0x89, 0xc8, 0xc3, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
            0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
            0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
            0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
        ]),
    },
    // P0a-2: Replace ALL remaining `xg_xs.dll` callers so `xg_xs.dll` is completely dropped!
    FnPatchSpec {
        label: "xg_suggest_swizzle_1_0xc4b3cc",
        phase: "P0a-2",
        rva: 0x00c4_b3cc,
        expected: &[0x31, 0xd2, 0xe8, 0x7d, 0x4b, 0x2f, 0x05, 0x89, 0xc1],
        // mov dword ptr [r8], 1; xor ecx, ecx
        action: PatchAction::RawBytes(&[0x41, 0xc7, 0x00, 0x01, 0x00, 0x00, 0x00, 0x31, 0xc9]),
    },
    FnPatchSpec {
        label: "xg_suggest_swizzle_2_0x4eccc9d",
        phase: "P0a-2",
        rva: 0x04ec_cc9d,
        expected: &[0x31, 0xd2, 0x49, 0x89, 0xc0, 0xe8, 0xa9, 0x32, 0x07, 0x01, 0x89, 0xc1],
        // mov dword ptr [rax], 1; xor ecx, ecx; 4x nop
        action: PatchAction::RawBytes(&[
            0xc7, 0x00, 0x01, 0x00, 0x00, 0x00, 0x31, 0xc9, 0x90, 0x90, 0x90, 0x90,
        ]),
    },
    FnPatchSpec {
        label: "xg_query_sparse_tiling_0x3441f0",
        phase: "P0a-2",
        rva: 0x0034_41f0,
        expected: &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xec, 0x68, 0x01, 0x00],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_query_sparse_tiling",
        },
    },
    FnPatchSpec {
        label: "xg_tex_mapper_init_0x979c40",
        phase: "P0a-2",
        rva: 0x0097_9c40,
        expected: &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0xb8, 0x98, 0x1b, 0x00, 0x00, 0xe8],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_tex_mapper_init",
        },
    },
    FnPatchSpec {
        label: "xg_tex_mapper_offset_0x55acdd0",
        phase: "P0a-2",
        rva: 0x055a_cdd0,
        expected: &[0x56, 0x57, 0x48, 0x83, 0xec, 0x48, 0x48, 0x8b, 0x41, 0x08, 0x44, 0x8b, 0x51, 0x1c],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_tex_mapper_get_offset",
        },
    },
    FnPatchSpec {
        label: "xg_tex_mapper_copy_into_0x2484b70",
        phase: "P0a-2",
        rva: 0x0248_4b70,
        expected: &[0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0x8b, 0x41, 0x08, 0x44, 0x8b, 0x51, 0x24, 0x44],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_tex_mapper_copy_into",
        },
    },
    FnPatchSpec {
        label: "xg_tex_mapper_copy_from_0x979e30",
        phase: "P0a-2",
        rva: 0x0097_9e30,
        expected: &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x48, 0x8b, 0x69],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_tex_mapper_copy_from",
        },
    },
    FnPatchSpec {
        label: "xg_dead_img_init_copy_0x16f7100",
        phase: "P0a-2",
        rva: 0x016f_7100,
        expected: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81],
        action: PatchAction::RawBytes(&[
            0xc3, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
        ]),
    },
    // Native Windows SwapChain RTs (`0x0247ae8f`) and 4K UI RTs (`0x05eb2590`) are committed directly
    // in discrete VRAM (`sga::Image::Init` -> `D3D12_HEAP_TYPE_DEFAULT`), allocating 0 bytes from Xbox's
    // UMA scanout RAM suballocator (`0x056a2a60`). Set the UMA scanout RAM pool budget at `0x0247ad45`
    // to 0 bytes (`xor eax, eax; xor ecx, ecx`) so RAGE's untouched `0x0247af2b` leftover-pool assertion
    // (`0 <= 0x1fffff`) passes natively without bypassing the assertion.
    FnPatchSpec {
        label: "swapchain_discrete_vram_uma_pool_zero_0x247ad45",
        phase: "P1.4a",
        rva: 0x0247_ad45,
        expected: &[0xb8, 0x00, 0x00, 0x20, 0x05, 0xb9, 0x00, 0x00, 0x00, 0x04],
        action: PatchAction::RawBytes(&[0x31, 0xc0, 0x31, 0xc9, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    // Phase 1.5: Native Windows Virtual Streaming Memory (Pool1 == Pool2, demand MEM_COMMIT/MEM_DECOMMIT)
    // Eliminates D3D12ConfigureVirtualMemoryX, 6,236 MiB streaming page pool, 710 MiB Render-Graph phys pool,
    // all MapViewOfFile3/UnmapViewOfFile2 placeholder splitting, and UpdateVirtualMemoryMappingsX!
    FnPatchSpec {
        label: "vm_init_skip_0x1e1cfe0",
        phase: "P1.5",
        rva: 0x01e1_cfe0,
        expected: &[0xe8, 0x7b, 0x2d, 0x12, 0x04, 0x85, 0xc0, 0x79, 0x01, 0xcc, 0x41, 0xb9, 0x21, 0x00],
        action: PatchAction::RawBytes(&[0xeb, 0x69, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "init_phys_pool_0x1e6c110",
        phase: "P1.5",
        rva: 0x01e6_c110,
        expected: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_vmem_init_phys_pool",
        },
    },
    FnPatchSpec {
        label: "commit_vm_0xf2c470",
        phase: "P1.5",
        rva: 0x00f2_c470,
        expected: &[0x55, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x83],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_vmem_commit_pages",
        },
    },
    FnPatchSpec {
        label: "flush_unmap_0xb18dc0",
        phase: "P1.5",
        rva: 0x00b1_8dc0,
        expected: &[0x48, 0x83, 0xec, 0x28, 0x8b, 0x15, 0x2e, 0x71, 0x6a, 0x06, 0x48, 0x85, 0xd2, 0x75],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_vmem_flush_unmap_queue",
        },
    },
    FnPatchSpec {
        label: "is_range_pending_unmap_0x4fd2870",
        phase: "P1.5",
        rva: 0x04fd_2870,
        expected: &[0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x28, 0x48, 0x89, 0xcb, 0x48, 0x8b],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_vmem_is_range_pending_unmap",
        },
    },
    FnPatchSpec {
        label: "rg_phys_pool_0x5eb2780",
        phase: "P1.5",
        rva: 0x05eb_2780,
        expected: &[0x56, 0x48, 0x83, 0xec, 0x30, 0x48, 0x89, 0xce, 0x48, 0x8d, 0x54, 0x24, 0x28, 0x4c],
        action: PatchAction::InlineRet,
    },
    FnPatchSpec {
        label: "rg_map_page_0x2474660",
        phase: "P1.5",
        rva: 0x0247_4660,
        expected: &[0x48, 0x83, 0xec, 0x28, 0x4c, 0x8d, 0x44, 0x24, 0x20, 0x49, 0x89, 0x10, 0xba, 0x01],
        action: PatchAction::RawBytes(&[0x48, 0x89, 0xc8, 0xc3, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc]),
    },
    FnPatchSpec {
        label: "rg_realize_pool_0x2473e20",
        phase: "RG-Alias",
        rva: 0x0247_3e20,
        expected: &[
            0x55, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x81,
            0xec, 0xb8,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rg_realize_pool",
        },
    },
    // Phase 2.1 / R2-10: Disable RAGE's Xbox PipelineLibrary init (replaced by `pipeline.rs` v6).
    FnPatchSpec {
        label: "plib_init_0x24801b0",
        phase: "P2.1",
        rva: 0x0248_01b0,
        expected: &[0x55, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x81],
        action: PatchAction::InlineRet,
    },
    // Phase 2.2: Native Views, Copies, Sampler Flush & Inline RDNA2 CBV Elimination
    FnPatchSpec {
        label: "srv_0x164ee0",
        phase: "P2.2",
        rva: 0x0016_4ee0,
        expected: &[0x56, 0x48, 0x83, 0xec, 0x20, 0x4c, 0x89, 0xc6, 0x49, 0x89, 0xd0, 0x48, 0x89, 0xca],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_create_srv_rage",
        },
    },
    FnPatchSpec {
        label: "uav_0x16475f0",
        phase: "P2.2",
        rva: 0x0164_75f0,
        expected: &[0x56, 0x48, 0x83, 0xec, 0x30, 0x49, 0x89, 0xd1, 0x48, 0x89, 0xca, 0x48, 0x8b, 0x0d],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_create_uav_rage",
        },
    },
    // Build-time native PC `D3D12_SAMPLER_DESC` builder (`0x012b96b0`, sole caller of `0x012b9800`):
    // RAGE's 36-byte `sga::SamplerDesc` (`rcx`: `+0x01..0x03` AddressU/V/W, `+0x04` MipLODBias,
    // `+0x08` MaxAnisotropy, `+0x09` ComparisonFunc, `+0x0a` `D3D12_FILTER` u16, `+0x0c..0x1b`
    // BorderColor[4], `+0x1c..0x23` MinLOD/MaxLOD) previously unpacked into a 108-byte Xbox
    // `D3D12X_SAMPLER_DESC` (`+0x04=MagFilter=1`, `+0x08=MinFilter=1`, `+0x2c..0x30=0`), causing
    // PC `ID3D12Device::CreateSampler` to misread every bindless sampler as `Filter=POINT(0)`,
    // `AddressU/V=WRAP(1)` (instead of `BORDER(4)`/`CLAMP(3)`), and `MaxLOD=0.0`.
    // Rewrites `0x012b96b0..0x012b97f6` in-place (preserving exact `.pdata` prologue/epilogue)
    // to write a genuine 52-byte PC `D3D12_SAMPLER_DESC` at `[rsp + 0x20]` with zero runtime bridge.
    FnPatchSpec {
        label: "r2_08_pc_sampler_desc_0x12b96b0",
        phase: "R2-08",
        rva: 0x012b_96b0,
        expected: &[
            0x56, 0x48, 0x81, 0xec, 0x90, 0x00, 0x00, 0x00, 0xc5, 0xf8, 0x57, 0xc0, 0x41, 0x89,
            0xd0, 0x4c, 0x8b, 0x15, 0x62, 0xdd, 0x32, 0x06, 0x48, 0x8b, 0x15, 0x6b, 0xdd, 0x32,
            0x06, 0xc5, 0xfc, 0x11, 0x44, 0x24, 0x6c, 0xc5, 0xfc, 0x11, 0x44, 0x24, 0x60, 0xc5,
            0xfc, 0x11, 0x44, 0x24, 0x40, 0xc5, 0xfc, 0x11, 0x44, 0x24, 0x20, 0x44, 0x0f, 0xb7,
            0x49, 0x0a, 0x41, 0xf6, 0xc1, 0x40, 0x0f, 0x85, 0xf2, 0x00, 0x00, 0x00, 0x44, 0x89,
            0xc8, 0x45, 0x31, 0xdb, 0xbe, 0x00, 0x00, 0x00, 0x00, 0x83, 0xe0, 0x04, 0x83, 0xf8,
            0x01, 0x44, 0x89, 0xc8, 0x83, 0xd6, 0x01, 0x83, 0xe0, 0x10, 0x66, 0x83, 0xf8, 0x01,
            0x41, 0x83, 0xd3, 0x01, 0xc4, 0xc1, 0x79, 0x6e, 0xc1, 0x45, 0x89, 0xc0, 0xc4, 0xe2,
            0x79, 0x58, 0x15, 0x4d, 0xa0, 0xc8, 0x04, 0xc5, 0xf1, 0xef, 0xc9, 0x48, 0x8d, 0x44,
            0x24, 0x20, 0x49, 0x0f, 0xaf, 0xd0, 0x45, 0x89, 0xc8, 0x89, 0x70, 0x04, 0x44, 0x89,
            0x58, 0x08, 0x41, 0xc1, 0xe8, 0x07, 0xc4, 0xe2, 0x79, 0x79, 0xc0, 0xc5, 0xf9, 0xdb,
            0x05, 0x61, 0x29, 0xea, 0x04, 0x4c, 0x01, 0xd2, 0x4c, 0x8d, 0x15, 0x47, 0x98, 0xeb,
            0x04, 0x47, 0x8b, 0x04, 0x82, 0xc5, 0xf9, 0x75, 0xc1, 0xc4, 0xe2, 0x79, 0x23, 0xc0,
            0xc5, 0xf9, 0xfe, 0xc2, 0xc5, 0xf9, 0xd6, 0x40, 0x0c, 0x44, 0x89, 0x40, 0x14, 0x44,
            0x0f, 0xb7, 0x41, 0x01, 0xc4, 0xc1, 0x79, 0x6e, 0xc0, 0xc4, 0xe2, 0x79, 0x31, 0xc0,
            0xc5, 0xf9, 0xd6, 0x40, 0x18, 0x44, 0x0f, 0xb6, 0x41, 0x03, 0x44, 0x89, 0x40, 0x20,
            0xc5, 0xfb, 0x10, 0x41, 0x1c, 0xc5, 0xfb, 0x11, 0x40, 0x24, 0xc5, 0xfa, 0x10, 0x41,
            0x04, 0xc5, 0xfa, 0x11, 0x40, 0x30, 0x44, 0x0f, 0xb6, 0x41, 0x08, 0x41, 0x83, 0xe0,
            0x1f, 0x45, 0x84, 0xc9, 0x41, 0xb9, 0x01, 0x00, 0x00, 0x00, 0x44, 0x89, 0x40, 0x34,
            0x44, 0x0f, 0xb6, 0x41, 0x09, 0x45, 0x0f, 0x48, 0xc8, 0x44, 0x89, 0x48, 0x40, 0xc5,
            0xf8, 0x10, 0x41, 0x0c, 0x48, 0x89, 0xc1, 0xc5, 0xf8, 0x11, 0x40, 0x44, 0xc5, 0xf8,
            0x77, 0xe8, 0x24, 0x00, 0x00, 0x00, 0x90, 0x48, 0x81, 0xc4, 0x90, 0x00, 0x00, 0x00,
            0x5e, 0xc3, 0xbe, 0x03, 0x00, 0x00, 0x00, 0x41, 0xbb, 0x03, 0x00, 0x00, 0x00, 0xe9,
            0x20, 0xff, 0xff, 0xff,
        ],
        action: PatchAction::RawBytes(&[
            0x56, 0x48, 0x81, 0xec, 0x90, 0x00, 0x00, 0x00, 0x41, 0x89, 0xd2, 0x4c, 0x0f, 0xaf,
            0x15, 0x75, 0xdd, 0x32, 0x06, 0x4c, 0x03, 0x15, 0x5e, 0xdd, 0x32, 0x06, 0x44, 0x0f,
            0xb7, 0x49, 0x0a, 0x44, 0x89, 0xc8, 0xa8, 0x40, 0x74, 0x0a, 0x25, 0x80, 0x01, 0x00,
            0x00, 0x83, 0xc8, 0x55, 0xeb, 0x05, 0x25, 0x95, 0x01, 0x00, 0x00, 0x89, 0x44, 0x24,
            0x20, 0x0f, 0xb6, 0x41, 0x01, 0x41, 0xb8, 0x01, 0x00, 0x00, 0x00, 0x85, 0xc0, 0x41,
            0x0f, 0x44, 0xc0, 0x83, 0xf8, 0x05, 0x41, 0xb8, 0x04, 0x00, 0x00, 0x00, 0x41, 0x0f,
            0x47, 0xc0, 0x89, 0x44, 0x24, 0x24, 0x0f, 0xb6, 0x41, 0x02, 0x41, 0xb8, 0x01, 0x00,
            0x00, 0x00, 0x85, 0xc0, 0x41, 0x0f, 0x44, 0xc0, 0x83, 0xf8, 0x05, 0x41, 0xb8, 0x04,
            0x00, 0x00, 0x00, 0x41, 0x0f, 0x47, 0xc0, 0x89, 0x44, 0x24, 0x28, 0x0f, 0xb6, 0x41,
            0x03, 0x41, 0xb8, 0x01, 0x00, 0x00, 0x00, 0x85, 0xc0, 0x41, 0x0f, 0x44, 0xc0, 0x83,
            0xf8, 0x05, 0x41, 0xb8, 0x04, 0x00, 0x00, 0x00, 0x41, 0x0f, 0x47, 0xc0, 0x89, 0x44,
            0x24, 0x2c, 0x8b, 0x41, 0x04, 0x89, 0x44, 0x24, 0x30, 0x0f, 0xb6, 0x41, 0x08, 0x83,
            0xe0, 0x1f, 0x41, 0xb8, 0x01, 0x00, 0x00, 0x00, 0x85, 0xc0, 0x41, 0x0f, 0x44, 0xc0,
            0x83, 0xf8, 0x10, 0x41, 0xb8, 0x10, 0x00, 0x00, 0x00, 0x41, 0x0f, 0x47, 0xc0, 0x89,
            0x44, 0x24, 0x34, 0xb8, 0x01, 0x00, 0x00, 0x00, 0x44, 0x0f, 0xb6, 0x41, 0x09, 0x45,
            0x84, 0xc9, 0x41, 0x0f, 0x48, 0xc0, 0x41, 0xb8, 0x01, 0x00, 0x00, 0x00, 0x85, 0xc0,
            0x41, 0x0f, 0x44, 0xc0, 0x83, 0xf8, 0x08, 0x41, 0x0f, 0x47, 0xc0, 0x89, 0x44, 0x24,
            0x38, 0x0f, 0x10, 0x41, 0x0c, 0x0f, 0x11, 0x44, 0x24, 0x3c, 0x48, 0x8b, 0x41, 0x1c,
            0x48, 0x89, 0x44, 0x24, 0x4c, 0x48, 0x8d, 0x4c, 0x24, 0x20, 0x4c, 0x89, 0xd2, 0xe8,
            0x42, 0x00, 0x00, 0x00, 0x48, 0x81, 0xc4, 0x90, 0x00, 0x00, 0x00, 0x5e, 0xc3, 0xcc,
            0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
            0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
            0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
            0xcc, 0xcc, 0xcc, 0xcc,
        ]),
    },
    FnPatchSpec {
        label: "samp_0x12b9800",
        phase: "P2.2",
        rva: 0x012b_9800,
        expected: &[0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xd6, 0x48, 0x89, 0xca, 0x48, 0x8b, 0x0d],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_create_sampler_rage",
        },
    },
    FnPatchSpec {
        // Alias the existing SRV handle, then share the function's normal epilogue.
        // 05bdba7e used kind=0 for an Xbox cache writeback, not sampler publication.
        label: "buf_srv_alias_0x5bdba7a",
        phase: "P2.2",
        rva: 0x05bd_ba7a,
        expected: &[0x48,0x8b,0x4e,0x38,0x31,0xd2,0x48,0x89,0x4b,0x18,0x48,0x81,0xc4,0xc8,0,0,0,0x5b,0x5f,0x5e,0x41,0x5e,0xe9,0x9b,0x0d,0x2f,0xff],
        action: PatchAction::RawBytes(&[
            0x48,0x8b,0x4e,0x38,0x48,0x89,0x4b,0x18,
            0xeb,(0x05bd_ba6d_i32 - 0x05bd_ba84) as i8 as u8,
            0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,0xcc,
        ]),
    },
    FnPatchSpec {
        label: "copy4_null_0x555eb94",
        phase: "P2.2",
        rva: 0x0555_eb94,
        expected: &[
            0x48, 0x8b, 0x05, 0x65, 0xb1, 0x1f, 0x03, 0x0f, 0xb6, 0x52, 0x3e, 0x4c, 0x8d, 0x05,
            0x9a, 0x89, 0x08, 0x02, 0x80, 0x78, 0x18, 0x00, 0x4d, 0x8b, 0x0c, 0xd0, 0x4c, 0x8b,
            0x41, 0x18, 0x75, 0x26, 0xc4, 0xc1, 0x78, 0x10, 0x01, 0xc4, 0xc1, 0x78, 0x11, 0x00,
            0xc4, 0xc1, 0x78, 0x10, 0x41, 0x10, 0xc4, 0xc1, 0x78, 0x11, 0x40, 0x10, 0x48, 0x8b,
            0x49, 0x18, 0x31, 0xd2, 0x48, 0x83, 0xc4, 0x30, 0x5e, 0xe9, 0x56, 0xdc, 0x96, 0xff,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_copy_null_srv_rage",
            prefix: &[
                0x48, 0x8b, 0x49, 0x18, // mov rcx, [rcx + 0x18]
                0x0f, 0xb6, 0x52, 0x3e, // movzx edx, byte ptr [rdx + 0x3e]
            ],
            suffix: &[0x48, 0x83, 0xc4, 0x30, 0x5e, 0xc3], // add rsp, 0x30; pop rsi; ret
        },
    },
    FnPatchSpec {
        label: "cbv_inline1_0x4da8efd",
        phase: "R2-05",
        rva: 0x04da_8efd,
        expected: &[
            0x80, 0x78, 0x18, 0x00, 0x75, 0x4b, 0x48, 0xb8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x10, 0x00, 0xc1, 0xea, 0x04, 0x49, 0x01, 0xc1, 0x4d, 0x89, 0x08, 0x49, 0xb9, 0x00,
            0x00, 0x00, 0x00, 0x3c, 0x40, 0x02, 0x00, 0x49, 0x09, 0xd1, 0x4d, 0x89, 0x48, 0x08,
        ],
        action: PatchAction::PcBig0RawSrv {
            kind: 1,
            resume_rva: 0x04da_8f27,
        },
    },
    FnPatchSpec {
        label: "cbv_inline2_0x4e6d12d",
        phase: "R2-05",
        rva: 0x04e6_d12d,
        expected: &[
            0x80, 0x78, 0x18, 0x00, 0x75, 0x4b, 0x48, 0xb8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x10, 0x00, 0xc1, 0xea, 0x04, 0x49, 0x01, 0xc1, 0x4d, 0x89, 0x08, 0x49, 0xb9, 0x00,
            0x00, 0x00, 0x00, 0x3c, 0x40, 0x02, 0x00, 0x49, 0x09, 0xd1, 0x4d, 0x89, 0x48, 0x08,
        ],
        action: PatchAction::PcBig0RawSrv {
            kind: 2,
            resume_rva: 0x04e6_d157,
        },
    },
    FnPatchSpec {
        label: "cbv_inline3_0x4d9f5dc",
        phase: "R2-05",
        rva: 0x04d9_f5dc,
        expected: &[
            0x80, 0x79, 0x18, 0x00, 0x75, 0x33, 0x48, 0xb9, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x10, 0x00, 0x41, 0xc1, 0xe9, 0x04, 0x48, 0x01, 0xca, 0x49, 0x89, 0x10, 0x48, 0xba,
            0x00, 0x00, 0x00, 0x00, 0x3c, 0x40, 0x02, 0x00, 0x4c, 0x09, 0xca, 0x49, 0x89, 0x50,
            0x08,
        ],
        action: PatchAction::PcBig0RawSrv {
            kind: 3,
            resume_rva: 0x04d9_f607,
        },
    },
    FnPatchSpec {
        label: "cbv_inline4_0x4eecd63",
        phase: "R2-05",
        rva: 0x04ee_cd63,
        expected: &[
            0x80, 0x79, 0x18, 0x00, 0x75, 0x33, 0x48, 0xb9, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x10, 0x00, 0x41, 0xc1, 0xe9, 0x04, 0x48, 0x01, 0xca, 0x49, 0x89, 0x10, 0x48, 0xba,
            0x00, 0x00, 0x00, 0x00, 0x3c, 0x40, 0x02, 0x00, 0x4c, 0x09, 0xca, 0x49, 0x89, 0x50,
            0x08,
        ],
        action: PatchAction::PcBig0RawSrv {
            kind: 4,
            resume_rva: 0x04ee_cd8e,
        },
    },
    FnPatchSpec {
        label: "clwb_list_0x50f75c0",
        phase: "P0/P1",
        rva: 0x050f_75c0,
        expected: &[0x48, 0x8b, 0x05, 0xf9, 0x64, 0xd2, 0x04],
        action: PatchAction::InlineRet,
    },
    FnPatchSpec {
        label: "clwb_ctx_0x532f140",
        phase: "P0/P1",
        rva: 0x0532_f140,
        expected: &[0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20],
        action: PatchAction::InlineRet,
    },
    // Phase 3.1: Native Command List Reset, Barriers, Cross-Queue Sync & CopyMemory
    FnPatchSpec {
        label: "cl_resetx_0x2474cc0",
        phase: "P3.1",
        rva: 0x0247_4cc0,
        expected: &[0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x8b, 0x01, 0x45, 0x31, 0xc0, 0x45, 0x31, 0xc9],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_reset_rage",
        },
    },
    FnPatchSpec {
        label: "barrier_flush_gfx_0x320e0",
        phase: "P3.1",
        rva: 0x0003_20e0,
        expected: &[0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xce, 0x48, 0x8b, 0x49, 0x48, 0x48, 0x85],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_flush_barriers_gfx",
        },
    },
    FnPatchSpec {
        label: "barrier_flush_comp_0x4da61b0",
        phase: "P3.1",
        rva: 0x04da_61b0,
        expected: &[0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xce, 0x48, 0x8b, 0x49, 0x48, 0x48, 0x85],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_flush_barriers_comp",
        },
    },
    FnPatchSpec {
        label: "sig_gfx_0x6c6630",
        phase: "P3.1",
        rva: 0x006c_6630,
        expected: &[0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x89, 0xd7, 0x48, 0x89, 0xce, 0xe8, 0xcf],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_signal_sync_gfx",
        },
    },
    FnPatchSpec {
        label: "sig_comp_0x7d2150",
        phase: "P3.1",
        rva: 0x007d_2150,
        expected: &[0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x89, 0xd7, 0x48, 0x89, 0xce, 0xe8, 0x2f],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_signal_sync_comp",
        },
    },
    FnPatchSpec {
        label: "wait_gfx_0x2484ad0",
        phase: "P3.1",
        rva: 0x0248_4ad0,
        expected: &[0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0x89, 0xcf, 0x48, 0x8b, 0x49, 0x48],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_wait_sync_gfx",
        },
    },
    FnPatchSpec {
        label: "wait_comp_0x248ff40",
        phase: "P3.1",
        rva: 0x0248_ff40,
        expected: &[0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0x89, 0xcf, 0x48, 0x8b, 0x49, 0x48],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_wait_sync_comp",
        },
    },
    // R2-06: Inline real PC ID3D12Fence* at [CrossQueueSyncPoint + 0x58] (size 0x58 -> 0x60)
    FnPatchSpec {
        label: "sync_point_alloc_size_0x15ddff9",
        phase: "R2-06",
        rva: 0x015d_dff9,
        expected: &[0xb9, 0x58, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xb9, 0x60, 0x00, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "sync_point_create_0x15ddf85",
        phase: "R2-06",
        rva: 0x015d_df85,
        expected: &[0xe8, 0x16, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_sync_point_create",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "sync_point_vtdtor_rel_0x56a6e63",
        phase: "R2-06",
        rva: 0x056a_6e63,
        expected: &[
            0xc7, 0x46, 0x10, 0x00, 0x00, 0x00, 0x00,
            0x48, 0xc7, 0x46, 0x18, 0x00, 0x00, 0x00, 0x00,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_sync_point_release",
            prefix: &[0x89, 0xd7, 0x48, 0x89, 0xf1],
            suffix: &[0x89, 0xfa],
        },
    },
    FnPatchSpec {
        label: "sync_point_del_size_0x56a6e76",
        phase: "R2-06",
        rva: 0x056a_6e76,
        expected: &[0xba, 0x58, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xba, 0x60, 0x00, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "sync_point_dtor_0x24892b8",
        phase: "R2-06",
        rva: 0x0248_92b8,
        expected: &[0xe8, 0x13, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_sync_point_destroy",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "wait_sync_gfx_obj_0x4e39e69",
        phase: "R2-06",
        rva: 0x04e3_9e69,
        expected: &[0x48, 0x8b, 0x52, 0x50],
        // 4-byte NOP: keep `rdx = sync_obj` directly
        action: PatchAction::RawBytes(&[0x0f, 0x1f, 0x40, 0x00]),
    },
    FnPatchSpec {
        label: "wait_sync_comp_obj_0x5207f19",
        phase: "R2-06",
        rva: 0x0520_7f19,
        expected: &[0x48, 0x8b, 0x52, 0x50],
        // 4-byte NOP: keep `rdx = sync_obj` directly
        action: PatchAction::RawBytes(&[0x0f, 0x1f, 0x40, 0x00]),
    },
    FnPatchSpec {
        label: "upload_epoch_init_0x2479312",
        phase: "R2-06",
        rva: 0x0247_9312,
        expected: &[
            0xb9, 8, 0, 0, 0, 0xba, 8, 0, 0, 0, 0xe8, 0xef, 0xd2, 0x40, 3,
            0x48, 0x8b, 0x0d, 0xd8, 0x86, 0x41, 4, 0x45, 0x31, 0xc0, 0x31, 0xf6, 0x48, 0x89, 8,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_upload_epoch_init",
            prefix: &[0x48, 0x8b, 0x0d, 0xe7, 0x86, 0x41, 4], // rcx = [0x06891a00]
            suffix: &[0x45, 0x31, 0xc0, 0x31, 0xf6], // 0x2479337 stores rax in 0x075e75d0
        },
    },
    FnPatchSpec {
        label: "upload_epoch_publish_0x44b6b0",
        phase: "R2-06",
        rva: 0x0044_b6b0,
        expected: &[0x48, 0x8b, 0x05, 0x19, 0xbf, 0x19, 7, 0x48, 0x85, 0xc0, 0x74, 0x0a],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_upload_epoch_publish",
        },
    },
    FnPatchSpec {
        label: "upload_epoch_consume_0x31a6f0",
        phase: "R2-06",
        rva: 0x0031_a6f0,
        expected: &[0x48, 0x8b, 0x15, 0xd9, 0xce, 0x2c, 7, 0x48, 0x85, 0xd2, 0x74, 0x13],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_upload_epoch_consume",
        },
    },
    FnPatchSpec {
        label: "wv32_0x248ffd0",
        phase: "P3.1",
        rva: 0x0248_ffd0,
        expected: &[0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0x89, 0xcf, 0x8b, 0x89, 0xc4, 0xf9],
        action: PatchAction::InlineRet,
    },
    FnPatchSpec {
        label: "copy_mem_0x979650",
        phase: "P3.1",
        rva: 0x0097_9650,
        expected: &[0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0x83, 0x7a, 0x50, 0x00, 0x75, 0x08],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_copy_mem_rage",
        },
    },
    // Phase 3.2: Native Queues, Fences, Present & Frame Pacing (0 XboxQueue / 0 XboxFence / 0 DXGI stubs!)
    FnPatchSpec {
        label: "create_fence_0x1d0b2b0",
        phase: "P3.2",
        rva: 0x01d0_b2b0,
        expected: &[0x56, 0x57, 0x48, 0x83, 0xec, 0x38, 0x48, 0x8d, 0x7c, 0x24, 0x30, 0x48],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_fence_create_rage",
        },
    },
    FnPatchSpec {
        label: "fence_wait_0x4fb0a90",
        phase: "P3.2",
        rva: 0x04fb_0a90,
        expected: &[0x48, 0x83, 0xec, 0x48, 0x45, 0x89, 0xc1, 0x4c, 0x8d, 0x44, 0x24, 0x28],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_fence_wait_rage",
        },
    },
    FnPatchSpec {
        label: "queue_exec_0x24821dd",
        phase: "P3.2",
        rva: 0x0248_21dd,
        expected: &[0xff, 0x90, 0x18, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_queue_exec_rage",
            prefix: &[],
            suffix: &[],
        },
    },
    // Native RAGE SubmissionThread (`0x02482217`): handle `type=4` (`ID3D12CommandQueue::Signal`)
    // and `type=5` (`ID3D12CommandQueue::Wait`) emitted natively by `cl_signal_sync`/`cl_wait_sync`
    // via RAGE's own `CloseCL` + `AppendNode` (eliminates runtime OI-012 CL splitting & shadow state).
    // For `type < 4`, skips directly to `0x02482221` with zero DLL call overhead.
    // For `type >= 4`, calls `gta6_native_queue_sync_node(r15, r12)` and sets `eax = 1` so
    // `0x02482226` -> `0x0248222b` sees `[rbx] == [r12+8] == 0` and jumps to `0x02482549`.
    FnPatchSpec {
        label: "queue_sync_node_0x2482217",
        phase: "R2-06",
        rva: 0x0248_2217,
        expected: &[
            0x41, 0x0f, 0xb6, 0x04, 0x24, // movzx eax, byte ptr [r12]
            0x49, 0x8d, 0x5c, 0x24, 0x08, // lea rbx, [r12 + 8]
        ],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_queue_sync_node",
            prefix: &[
                0x41, 0x0f, 0xb6, 0x04, 0x24, // movzx eax, byte ptr [r12] (5B)
                0x49, 0x8d, 0x5c, 0x24, 0x08, // lea rbx, [r12 + 8]        (5B)
                0x83, 0xf8, 0x04,             // cmp eax, 4                (3B)
                0x72, 0x11,                   // jb +0x11 (skip 3+3+6+5B)  (2B)
                0x4c, 0x89, 0xf9,             // mov rcx, r15 (queue)      (3B)
                0x4c, 0x89, 0xe2,             // mov rdx, r12 (node)       (3B)
            ],
            // After 6B `call [rip+iat]`: set eax=1 (5B), then auto `jmp 0x02482221`
            suffix: &[0xb8, 0x01, 0x00, 0x00, 0x00],
            resume_rva: 0x0248_2221,
        },
    },
    // Native Windows DXGI Waitable SwapChain replaces Xbox Frame-Event `_x` APIs (`SetFrameIntervalX`,
    // `ScheduleFrameEventX`, `WaitFrameEventX`): `gta6_native_present` waits natively on
    // `IDXGISwapChain2::GetFrameLatencyWaitableObject()` + per-backbuffer D3D12 fence.
    FnPatchSpec {
        label: "skip_xbox_wait_present_0x248239f",
        phase: "P3.2",
        rva: 0x0248_239f,
        expected: &[0x49, 0x8b, 0x44, 0x24, 0x48],
        // jmp 0x024824a6 (direct to native gta6_native_present)
        action: PatchAction::RawBytes(&[0xe9, 0x02, 0x01, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "skip_xbox_origin_node_0x2482249",
        phase: "P3.2",
        rva: 0x0248_2249,
        expected: &[0x48, 0x8b, 0x03, 0x48, 0x85, 0xc0],
        // jmp 0x02482549 (type==3 Xbox origin token node -> done)
        action: PatchAction::RawBytes(&[0xe9, 0xfb, 0x02, 0x00, 0x00, 0x90]),
    },
    FnPatchSpec {
        label: "single_win_create_0x247853a",
        phase: "P3.2",
        rva: 0x0247_853a,
        expected: &[0xff, 0x15, 0x08, 0xb7, 0x31, 0x04],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_create_engine_window",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "single_win_wndproc_0x247a660",
        phase: "P3.2",
        rva: 0x0247_a660,
        expected: &[0x48, 0xff, 0x25, 0xe9, 0x95, 0x31, 0x04],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_wnd_proc",
        },
    },
    FnPatchSpec {
        label: "present_x_0x24824ab",
        phase: "R2-01",
        rva: 0x0248_24ab,
        expected: &[
            0x49, 0x8b, 0x07, 0x4c, 0x89, 0xf9, 0x4c, 0x8d, 0x84, 0x24, 0x00, 0x01, 0x00, 0x00,
            0x4c, 0x8d, 0x8c, 0x24, 0xc0, 0x00, 0x00, 0x00, 0xff, 0x90, 0x00, 0x01, 0x00, 0x00,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_present",
            // [rsp+0x100..0x190] is zeroed via `vxorps ymm0` at `0x024822d2`:
            // rcx = [rsp+0x110] (ppSceneResource), rdx = [rsp+0x158] (ppUi4kResource, NULL when single-plane)
            prefix: &[
                0x48, 0x8b, 0x8c, 0x24, 0x10, 0x01, 0x00, 0x00,
                0x48, 0x8b, 0x94, 0x24, 0x58, 0x01, 0x00, 0x00,
            ],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "queue_sig_0x2482608",
        phase: "P3.2",
        rva: 0x0248_2608,
        expected: &[0xff, 0x90, 0x80, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_queue_signal_rage",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "queue_ts_0x24841a6",
        phase: "P3.2",
        rva: 0x0248_41a6,
        expected: &[0xff, 0x90, 0x90, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_queue_ts_freq_rage",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "present_null_0x248d83c",
        phase: "R2-01",
        rva: 0x0248_d83c,
        expected: &[
            0x31, 0xd2, 0x45, 0x31, 0xc0, 0x45, 0x31, 0xc9, 0x48, 0x8b, 0x01, 0xff, 0x90, 0x00,
            0x01, 0x00, 0x00,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_present",
            prefix: &[0x31, 0xc9, 0x31, 0xd2], // xor ecx, ecx; xor edx, edx
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "frame_token_0x2482660",
        phase: "P3.2",
        rva: 0x0248_2660,
        expected: &[0x48, 0x83, 0xec, 0x28, 0x0f, 0xb6, 0xc2, 0x48, 0x8d, 0x15, 0x92, 0x4c],
        action: PatchAction::InlineRet,
    },
    FnPatchSpec {
        label: "frame_stats_0x24826a0",
        phase: "P3.2",
        rva: 0x0248_26a0,
        expected: &[0x56, 0x57, 0x53, 0x48, 0x81, 0xec, 0x80, 0x01, 0x00, 0x00, 0x44, 0x8b],
        action: PatchAction::InlineRet,
    },
    FnPatchSpec {
        label: "suspend_cb_0x2490080",
        phase: "P3.2",
        rva: 0x0249_0080,
        expected: &[0x48, 0x83, 0xec, 0x28, 0xe8, 0x97, 0x88, 0xd8, 0xff, 0xe8, 0x62, 0xb3],
        action: PatchAction::InlineRet,
    },
    FnPatchSpec {
        label: "query_refresh_0x2481ca0",
        phase: "P3.2",
        rva: 0x0248_1ca0,
        expected: &[0x55, 0x56, 0x57, 0x48, 0x83, 0xec, 0x20, 0x48, 0x8d, 0x6c, 0x24, 0x20],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_query_refresh_rage",
        },
    },
    FnPatchSpec {
        label: "skip_xbox_frame_interval_0x247abc4",
        phase: "P3.2",
        rva: 0x0247_abc4,
        expected: &[0x48, 0x8b, 0x0d, 0x35, 0xf1, 0x2d, 0x06],
        // jmp 0x0247ac06 (store [rsi] -> [0x075e0e90] and return, skip SetFrameIntervalX/ScheduleFrameEventX)
        action: PatchAction::RawBytes(&[0xeb, 0x40, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "skip_xbox_sched_init_0x2478dc7",
        phase: "P3.2",
        rva: 0x0247_8dc7,
        expected: &[0x48, 0x8b, 0x0d, 0x32, 0x0f, 0x2e, 0x06],
        // jmp 0x02478e22 (skip ScheduleFrameEventX in Device::Init)
        action: PatchAction::RawBytes(&[0xeb, 0x59, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "skip_xbox_wait_origin_0x2484609",
        phase: "P3.2",
        rva: 0x0248_4609,
        expected: &[0x48, 0x8b, 0x0d, 0xf0, 0x56, 0x2d, 0x06],
        // jmp 0x0248464f (return 0 via function's native non-Xbox path)
        action: PatchAction::RawBytes(&[0xeb, 0x44, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "skip_xbox_origin_enq_0x24842a0",
        phase: "P3.2",
        rva: 0x0248_42a0,
        expected: &[0x80, 0x3d, 0xec, 0xcb, 0x15, 0x05, 0x00],
        // jmp 0x02484319 (skip Xbox FrameTokenRing[slot]+8 read & dead type==3 enqueue)
        action: PatchAction::RawBytes(&[0xeb, 0x77, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    // P0a-3: Eliminate ALLOC_VTABLE — return real PC ID3D12CommandAllocator* directly
    // (NOP Xbox-only slot 9 OOM callback in LazyOpenGfx/LazyOpenComp, route Recycle Reset -> fence-gated reset)
    FnPatchSpec {
        label: "alloc_oom_cb_gfx_nop",
        phase: "P0a-3",
        rva: 0x0018_84f8,
        expected: &[0x49, 0x8b, 0x0e, 0x48, 0x8b, 0x01, 0xff, 0x50, 0x48],
        action: PatchAction::RawBytes(&[0x90; 9]),
    },
    FnPatchSpec {
        label: "alloc_oom_cb_comp_nop",
        phase: "P0a-3",
        rva: 0x0247_4b58,
        expected: &[0x49, 0x8b, 0x0e, 0x48, 0x8b, 0x01, 0xff, 0x50, 0x48],
        action: PatchAction::RawBytes(&[0x90; 9]),
    },
    FnPatchSpec {
        label: "alloc_reset_0x4e9b575",
        phase: "P0a-3",
        rva: 0x04e9_b575,
        // `mov rcx, [rsi]; mov rax, [rcx]; call [rax + 0x40]` -> `mov rcx, rsi; call gta6_native_alloc_reset; nop`
        expected: &[0x48, 0x8b, 0x0e, 0x48, 0x8b, 0x01, 0xff, 0x50, 0x40],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_alloc_reset",
            prefix: &[0x48, 0x89, 0xf1],
            suffix: &[],
        },
    },
    // Device::Init: construct heap 0 directly in slots. Do not subtract BIG0.R0's
    // byte size from the persistent CPU range (0x05eb2540) after initialization.
    FnPatchSpec {
        label: "pc_view_heap_budget_0x2478e9d",
        phase: "P0a-4",
        rva: 0x0247_8e9d,
        expected: &[
            0x48,0x8b,0x35,0xc4,0x62,0x16,0x05,0x48,0x8b,0x15,0xe5,0x62,0x16,0x05,
            0x48,0x8b,0x0d,0xd6,0x62,0x16,0x05,0x48,0x01,0xf2,0xe8,0x46,0x2c,0x83,0x03,
            0x48,0x89,0xf1,0xe8,0x7e,0x96,0xa3,0x03,
        ],
        action: PatchAction::RawBytes(&[
            0x48,0x8d,0x0d,0xd4,0xe4,0x16,0x05, // rcx = &heap0 (0x075e7378)
            0x31,0xd2,0x45,0x31,0xc0,           // kind=0, no placed address
            0x41,0xb9,0x20,0x3a,0x0f,0x00,      // r9d = 997920
            0xc7,0x44,0x24,0x20,0x01,0,0,0,     // shader visible
            0xe8,0xc4,0xa3,0x87,0xff,           // DescriptorHeap::Init (0x01cf3280)
            0x90,0x90,0x90,0x90,0x90,0x90,
        ]),
    },
    // P0a-4: Eliminate NATIVE_HEAP_VT — return real PC ID3D12DescriptorHeap* directly
    // (Replace sga::DescriptorHeap::Init + Gfx/Comp CmdCtx heap init + 2 Device::Init GetCPUStart calls)
    FnPatchSpec {
        label: "desc_heap_init_0x1cf3280",
        phase: "P0a-4",
        rva: 0x01cf_3280,
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x50,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_heap_init",
        },
    },
    FnPatchSpec {
        label: "ctx_desc_heap_gfx_0x1c74513",
        phase: "P0a-4",
        rva: 0x01c7_4513,
        expected: &[
            0xc5, 0xf8, 0x10, 0x05, 0x95, 0x8a, 0x57, 0x04, 0x48, 0x8b, 0x0d, 0xde, 0x57, 0xae,
            0x06, 0x48, 0x8d, 0x54, 0x24, 0x20, 0x48, 0x8d, 0xbe, 0xd8, 0xf9, 0x01, 0x00, 0x4c,
            0x8d, 0x05, 0xf3, 0xc0, 0x56, 0x04, 0x49, 0x89, 0xf9, 0xc5, 0xf8, 0x29, 0x02, 0x48,
            0x8b, 0x01, 0xff, 0x50, 0x70, 0x89, 0xc1, 0x89, 0xc5, 0xe8, 0x15, 0x71, 0x22, 0x03,
            0x85, 0xed, 0x0f, 0x88, 0x9a, 0x00, 0x00, 0x00, 0x48, 0x8b, 0x0f, 0x48, 0x8b, 0x01,
            0xff, 0x50, 0x48, 0x48, 0x8b, 0x0d, 0x9d, 0x57, 0xae, 0x06, 0x48, 0x89, 0xc7, 0x31,
            0xd2, 0x48, 0x8b, 0x01, 0xff, 0x50, 0x78,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_ctx_desc_heap_init",
            // lea rcx, [rsi+0x1f9d8]; lea rdx, [rsp+0x20]
            prefix: &[
                0x48, 0x8d, 0x8e, 0xd8, 0xf9, 0x01, 0x00, 0x48, 0x8d, 0x54, 0x24, 0x20,
            ],
            // mov rdi, [rsp+0x20]
            suffix: &[0x48, 0x8b, 0x7c, 0x24, 0x20],
        },
    },
    FnPatchSpec {
        label: "ctx_desc_heap_comp_0x1f75f85",
        phase: "P0a-4",
        rva: 0x01f7_5f85,
        expected: &[
            0xc5, 0xf8, 0x10, 0x05, 0x23, 0x70, 0x27, 0x04, 0x48, 0x8b, 0x0d, 0x6c, 0x3d, 0x7e,
            0x06, 0x48, 0x8d, 0x54, 0x24, 0x20, 0x48, 0x8d, 0xbe, 0xd8, 0xf9, 0x01, 0x00, 0x4c,
            0x8d, 0x05, 0x81, 0xa6, 0x26, 0x04, 0x49, 0x89, 0xf9, 0xc5, 0xf8, 0x29, 0x02, 0x48,
            0x8b, 0x01, 0xff, 0x50, 0x70, 0x89, 0xc1, 0x89, 0xc5, 0xe8, 0xa3, 0x56, 0xf2, 0x02,
            0x85, 0xed, 0x0f, 0x88, 0x9a, 0x00, 0x00, 0x00, 0x48, 0x8b, 0x0f, 0x48, 0x8b, 0x01,
            0xff, 0x50, 0x48, 0x48, 0x8b, 0x0d, 0x2b, 0x3d, 0x7e, 0x06, 0x48, 0x89, 0xc7, 0x31,
            0xd2, 0x48, 0x8b, 0x01, 0xff, 0x50, 0x78,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_ctx_desc_heap_init",
            // lea rcx, [rsi+0x1f9d8]; lea rdx, [rsp+0x20]
            prefix: &[
                0x48, 0x8d, 0x8e, 0xd8, 0xf9, 0x01, 0x00, 0x48, 0x8d, 0x54, 0x24, 0x20,
            ],
            // mov rdi, [rsp+0x20]
            suffix: &[0x48, 0x8b, 0x7c, 0x24, 0x20],
        },
    },
    FnPatchSpec {
        label: "desc_heap_cpu_start_main",
        phase: "P0a-4",
        rva: 0x0247_8f50,
        expected: &[
            0x48, 0x8b, 0x0d, 0x39, 0xe4, 0x16, 0x05, 0x48, 0x8b, 0x01, 0xff, 0x50, 0x48,
        ],
        // mov rax, qword ptr [rip + 0x516e441] ([0x075e7398] = main heap cpu_start) + 6 NOPs
        action: PatchAction::RawBytes(&[
            0x48, 0x8b, 0x05, 0x41, 0xe4, 0x16, 0x05, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
        ]),
    },
    FnPatchSpec {
        label: "desc_heap_cpu_start_samp",
        phase: "P0a-4",
        rva: 0x0247_8f8a,
        expected: &[
            0x48, 0x8b, 0x0d, 0x8f, 0xe4, 0x16, 0x05, 0x48, 0x8b, 0x37, 0x48, 0x8b, 0x01, 0xff,
            0x50, 0x48,
        ],
        // mov rsi, [rdi]; mov rax, qword ptr [rip + 0x516e494] ([0x075e7428] = cpu sampler start) + 6 NOPs
        action: PatchAction::RawBytes(&[
            0x48, 0x8b, 0x37, 0x48, 0x8b, 0x05, 0x94, 0xe4, 0x16, 0x05, 0x90, 0x90, 0x90, 0x90,
            0x90, 0x90,
        ]),
    },
    // Step 20: Real PC D3D12_CPU/GPU_DESCRIPTOR_HANDLEs — slot-aligned subrange allocator &
    // lock-free sidecar descriptor free-lists (eliminates 38 MiB VirtualAlloc DescSpace,
    // backing_ram, xbox_base, xbox_increment, and lookup_rtv_dsv_cpu!)
    FnPatchSpec {
        label: "desc_subrange_alloc_0x156c240",
        phase: "P2.2",
        rva: 0x0156_c240,
        expected: &[
            0x56, 0x57, 0x53, 0x48, 0x8b, 0x01, 0x4c, 0x8b, 0x59, 0x10, 0x49, 0x8d, 0x71, 0xff,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_subrange_alloc",
        },
    },
    FnPatchSpec {
        label: "desc_pool0_init_0x555e340",
        phase: "P2.2",
        rva: 0x0555_e340,
        expected: &[
            0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x89, 0xce, 0x48, 0x8d, 0x7c, 0x24, 0x20,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_pool0_init",
        },
    },
    FnPatchSpec {
        label: "desc_pool0_alloc_0x55ac240",
        phase: "P2.2",
        rva: 0x055a_c240,
        expected: &[
            0x56, 0x57, 0x53, 0x48, 0x8b, 0x05, 0x96, 0xb2, 0x03, 0x02, 0x4c, 0x8b, 0x0d, 0x97,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_pool0_alloc",
        },
    },
    FnPatchSpec {
        label: "desc_pool0_free_0x4fb0580",
        phase: "P2.2",
        rva: 0x04fb_0580,
        expected: &[
            0x48, 0x89, 0xc8, 0x48, 0x2b, 0x05, 0x5e, 0x6f, 0x63, 0x02, 0x4c, 0x8b, 0x05, 0x4f,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_pool0_free",
        },
    },
    FnPatchSpec {
        label: "desc_pool1_init_0x1f76f20",
        phase: "P2.2",
        rva: 0x01f7_6f20,
        expected: &[
            0x56, 0x48, 0x83, 0xec, 0x30, 0x48, 0x8d, 0x74, 0x24, 0x28, 0x48, 0x8d, 0x0d, 0xd7,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_pool1_init",
        },
    },
    FnPatchSpec {
        label: "desc_pool2_init_0x1f76fb0",
        phase: "P2.2",
        rva: 0x01f7_6fb0,
        expected: &[
            0x56, 0x48, 0x83, 0xec, 0x30, 0x48, 0x8d, 0x74, 0x24, 0x28, 0x48, 0x8d, 0x0d, 0x8f,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_pool2_init",
        },
    },
    FnPatchSpec {
        label: "desc_pool2_alloc_0x2474350",
        phase: "P2.2",
        rva: 0x0247_4350,
        expected: &[
            0x56, 0x57, 0x53, 0x48, 0x8b, 0x05, 0xb6, 0x31, 0x17, 0x05, 0x4c, 0x8b, 0x0d, 0xb7,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_pool2_alloc",
        },
    },
    FnPatchSpec {
        label: "desc_pool2_free_0x47c960",
        phase: "P2.2",
        rva: 0x0047_c960,
        expected: &[
            0x48, 0x89, 0xc8, 0x48, 0x2b, 0x05, 0xae, 0xab, 0x16, 0x07, 0x4c, 0x8b, 0x05, 0x9f,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_pool2_free",
        },
    },
    FnPatchSpec {
        label: "desc_pool3_init_0x1f77040",
        phase: "P2.2",
        rva: 0x01f7_7040,
        expected: &[
            0x56, 0x48, 0x83, 0xec, 0x30, 0x48, 0x8d, 0x74, 0x24, 0x28, 0x48, 0x8d, 0x0d, 0x47,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_pool3_init",
        },
    },
    FnPatchSpec {
        label: "desc_pool3_alloc_0x24743c0",
        phase: "P2.2",
        rva: 0x0247_43c0,
        expected: &[
            0x56, 0x57, 0x53, 0x48, 0x8b, 0x05, 0x5e, 0x31, 0x17, 0x05, 0x4c, 0x8b, 0x0d, 0x5f,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_pool3_alloc",
        },
    },
    FnPatchSpec {
        label: "desc_pool3_free_0x56c2f20",
        phase: "P2.2",
        rva: 0x056c_2f20,
        expected: &[
            0x48, 0x89, 0xc8, 0x48, 0x2b, 0x05, 0x06, 0x46, 0xf2, 0x01, 0x4c, 0x8b, 0x05, 0xf7,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_pool3_free",
        },
    },
    // P0a-5: Eliminate DEVICE_VTABLE + drop d3d12_xs.dll completely from PE Import Directory!
    // All 12 g_Device globals (0x075deff8..0x075df048 & 0x08759d00) hold REAL PC ID3D12Device*.
    FnPatchSpec {
        label: "dev_create_0x24785b7",
        phase: "P0a-5",
        rva: 0x0247_85b7,
        expected: &[0xe8, 0xc4, 0x77, 0xac, 0x03],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_create_device",
            prefix: &[],
            suffix: &[],
        },
    },
    // Unreachable dead call inside replaced `create_root_sig_0xfa09f0` (`0x55ac630` only caller = `0xfa0ae8`).
    FnPatchSpec {
        label: "ser_rs_dead_0x55ac80a",
        phase: "P0a-5",
        rva: 0x055a_c80a,
        expected: &[0xe8, 0xa1, 0x35, 0x99, 0x00],
        action: PatchAction::RawBytes(&[0x0f, 0x0b, 0x90, 0x90, 0x90]),
    },
    // Device::Init Xbox-only slot 49 (+0x188) -> xor eax, eax; nop*4
    FnPatchSpec {
        label: "dev_init_slot49_0x2478698",
        phase: "P0a-5",
        rva: 0x0247_8698,
        expected: &[0xff, 0x90, 0x88, 0x01, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x31, 0xc0, 0x90, 0x90, 0x90, 0x90]),
    },
    // Device::Init GetCustomHeapProperties (+0xd0: xchg rcx, rdx -> direct PC ID3D12Device::GetCustomHeapProperties)
    FnPatchSpec {
        label: "dev_init_chp1_0x247870d",
        phase: "R2-10",
        rva: 0x0247_870d,
        expected: &[0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x48, 0x87, 0xca, 0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
            resume_rva: 0x0247_8713,
        },
    },
    FnPatchSpec {
        label: "dev_init_chp2_0x2478731",
        phase: "R2-10",
        rva: 0x0247_8731,
        expected: &[0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x48, 0x87, 0xca, 0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
            resume_rva: 0x0247_8737,
        },
    },
    FnPatchSpec {
        label: "dev_init_chp3_0x2478758",
        phase: "R2-10",
        rva: 0x0247_8758,
        expected: &[0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x48, 0x87, 0xca, 0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
            resume_rva: 0x0247_875e,
        },
    },
    // Device::Init CommandQueues (+0x40 & 4x +0x180)
    FnPatchSpec {
        label: "dev_init_q0_0x2478787",
        phase: "P0a-5",
        rva: 0x0247_8787,
        expected: &[0x48, 0x8b, 0x01, 0xff, 0x50, 0x40],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_queue",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dev_init_qx1_0x247880c",
        phase: "R2-11",
        rva: 0x0247_880c,
        expected: &[0xc5, 0xf8, 0x29, 0x02, 0x48, 0x8b, 0x01, 0xff, 0x90, 0x80, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_queue",
            prefix: &[0xc5, 0xfa, 0x7e, 0xc0, 0xc5, 0xf8, 0x29, 0x02],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dev_init_qx2_0x247884c",
        phase: "R2-11",
        rva: 0x0247_884c,
        expected: &[0xc5, 0xf8, 0x29, 0x02, 0x48, 0x8b, 0x01, 0xff, 0x90, 0x80, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_queue",
            prefix: &[0xc5, 0xfa, 0x7e, 0xc0, 0xc5, 0xf8, 0x29, 0x02],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dev_init_qx3_0x247888c",
        phase: "R2-11",
        rva: 0x0247_888c,
        expected: &[0xc5, 0xf8, 0x29, 0x02, 0x48, 0x8b, 0x01, 0xff, 0x90, 0x80, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_queue",
            prefix: &[0xc5, 0xfa, 0x7e, 0xc0, 0xc5, 0xf8, 0x29, 0x02],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dev_init_qx4_0x24788cc",
        phase: "R2-11",
        rva: 0x0247_88cc,
        expected: &[0xc5, 0xf8, 0x29, 0x02, 0x48, 0x8b, 0x01, 0xff, 0x90, 0x80, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_queue",
            prefix: &[0xc5, 0xfa, 0x7e, 0xc0, 0xc5, 0xf8, 0x29, 0x02],
            suffix: &[],
        },
    },
    // Allocators & standard native CommandList creation (ZERO XboxListDescX!)
    FnPatchSpec {
        label: "dev_init_alloc0_0x2478b27",
        phase: "P0a-5",
        rva: 0x0247_8b27,
        expected: &[0x48, 0x8b, 0x01, 0xc5, 0xf8, 0x77, 0xff, 0x50, 0x48],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_alloc",
            prefix: &[0xc5, 0xf8, 0x77], // preserve vzeroupper
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dev_init_cl0_0x2478b61",
        phase: "R2-11",
        rva: 0x0247_8b61,
        expected: &[
            0x48, 0x8b, 0x01,
            0x4c, 0x89, 0x4c, 0x24, 0x28,
            0x45, 0x31, 0xc9,
            0x4c, 0x89, 0x7c, 0x24, 0x20,
            0xff, 0x90, 0x48, 0x02, 0x00, 0x00,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_list",
            prefix: &[
                0x4c, 0x89, 0x4c, 0x24, 0x28,
                0x45, 0x31, 0xc9,
                0x4c, 0x89, 0x7c, 0x24, 0x20,
                0x8b, 0x12,
            ],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dev_init_alloc1_0x2478c38",
        phase: "P0a-5",
        rva: 0x0247_8c38,
        expected: &[0x48, 0x8b, 0x01, 0xff, 0x50, 0x48],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_alloc",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dev_init_cl1_0x2478c60",
        phase: "R2-11",
        rva: 0x0247_8c60,
        expected: &[
            0x48, 0x8b, 0x01,
            0x48, 0x89, 0x54, 0x24, 0x28,
            0x48, 0x89, 0xda,
            0x4c, 0x89, 0x7c, 0x24, 0x20,
            0xff, 0x90, 0x48, 0x02, 0x00, 0x00,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_list",
            prefix: &[
                0x48, 0x89, 0x54, 0x24, 0x28,
                0x8b, 0x13,
                0x4c, 0x89, 0x7c, 0x24, 0x20,
            ],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "alloc_pool_item_0x161d080",
        phase: "P0a-5",
        rva: 0x0161_d080,
        expected: &[
            0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x8b, 0x02, 0x44, 0x89, 0xc6, 0x48, 0x89,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_alloc_pool_item_init",
        },
    },
    FnPatchSpec {
        label: "alloc_tmp1_0x17f6bc9",
        phase: "P0a-5",
        rva: 0x017f_6bc9,
        expected: &[0x48, 0x8b, 0x07, 0x48, 0x89, 0xf9, 0xff, 0x50, 0x48],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_alloc",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "alloc_tmp2_0x1f75d34",
        phase: "P0a-5",
        rva: 0x01f7_5d34,
        expected: &[0x48, 0x8b, 0x03, 0x48, 0x89, 0xd9, 0xff, 0x50, 0x48],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_alloc",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "cl_helper_0x17f6d24",
        phase: "R2-11",
        rva: 0x017f_6d24,
        expected: &[
            0x4c, 0x8b, 0x11,
            0x48, 0x89, 0x54, 0x24, 0x20,
            0x48, 0x89, 0xc2,
            0x48, 0x89, 0x7c, 0x24, 0x28,
            0x41, 0xff, 0x92, 0x48, 0x02, 0x00, 0x00,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_list",
            prefix: &[
                0x48, 0x89, 0x54, 0x24, 0x20,
                0x8b, 0x10,
                0x48, 0x89, 0x7c, 0x24, 0x28,
            ],
            suffix: &[],
        },
    },
    // Descriptor handle increment sizes (+0x78)
    FnPatchSpec {
        label: "dev_init_inc0_0x2478e3f",
        phase: "P0a-5",
        rva: 0x0247_8e3f,
        expected: &[0x48, 0x8b, 0x01, 0xff, 0x50, 0x78],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_desc_inc",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dev_init_inc1_0x2478e5c",
        phase: "P0a-5",
        rva: 0x0247_8e5c,
        expected: &[0x48, 0x8b, 0x01, 0xff, 0x50, 0x78],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_desc_inc",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dev_init_inc2_0x2478e6e",
        phase: "P0a-5",
        rva: 0x0247_8e6e,
        expected: &[0x48, 0x8b, 0x01, 0xff, 0x50, 0x78],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_desc_inc",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dev_init_inc3_0x2478e80",
        phase: "P0a-5",
        rva: 0x0247_8e80,
        expected: &[0x48, 0x8b, 0x01, 0xff, 0x50, 0x78],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_desc_inc",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dev_init_inc4_0x2478e97",
        phase: "P0a-5",
        rva: 0x0247_8e97,
        expected: &[0x48, 0x8b, 0x01, 0xff, 0x50, 0x78],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_desc_inc",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "desc_inc_0x5c5ff2c",
        phase: "P0a-5",
        rva: 0x05c5_ff2c,
        expected: &[0x48, 0x8b, 0x01, 0xff, 0x50, 0x78],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_desc_inc",
            prefix: &[],
            suffix: &[],
        },
    },
    // Device::Init 5x CreateCommandSignature (+0x148) + R2-11 direct D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH (2)
    FnPatchSpec {
        label: "dev_init_csig_arg105_0x24794da",
        phase: "R2-11",
        rva: 0x0247_94da,
        expected: &[0x49, 0xc7, 0x01, 0x69, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x49, 0xc7, 0x01, 0x02, 0x00, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "dev_init_csig1_0x247954e",
        phase: "P0a-5",
        rva: 0x0247_954e,
        expected: &[0xff, 0x90, 0x48, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_cmd_sig",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dev_init_csig2_0x247958a",
        phase: "P0a-5",
        rva: 0x0247_958a,
        expected: &[0xff, 0x90, 0x48, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_cmd_sig",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dev_init_csig3_0x24795c6",
        phase: "P0a-5",
        rva: 0x0247_95c6,
        expected: &[0xff, 0x90, 0x48, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_cmd_sig",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dev_init_csig4_0x2479605",
        phase: "P0a-5",
        rva: 0x0247_9605,
        expected: &[0xff, 0x90, 0x48, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_cmd_sig",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dev_init_csig5_0x2479646",
        phase: "P0a-5",
        rva: 0x0247_9646,
        expected: &[0xff, 0x90, 0x48, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_cmd_sig",
            prefix: &[],
            suffix: &[],
        },
    },
    // Startup NULL CBV (0x0247924f -> NULL RAW SRV via 0x00164ee0, zero DLL bridge)
    FnPatchSpec {
        label: "dev_init_null_cbv_0x247924f",
        phase: "R2-05",
        rva: 0x0247_924f,
        expected: &[0x80, 0x79, 0x18, 0x00, 0x75, 0x1d],
        action: PatchAction::PcStartupNullCbv {
            resume_rva: 0x0247_9280,
        },
    },
    // RTV / DSV / Native BIG0 SRV (4x) & UAV (2x) + Persistent Structured->RAW (3x)
    FnPatchSpec {
        label: "rtv_0xcc29e4",
        phase: "P0a-5",
        rva: 0x00cc_29e4,
        expected: &[0xff, 0x90, 0xa0, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_rtv",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dsv_0x14a69e2",
        phase: "P0a-5",
        rva: 0x014a_69e2,
        expected: &[0xff, 0x90, 0xa8, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dev_create_dsv",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "big0_srv_gfx_0x4d9dd6b",
        phase: "R2-05",
        rva: 0x04d9_dd6b,
        expected: &[0x4d, 0x85, 0xff, 0x0f, 0x84, 0xba, 0x00, 0x00, 0x00],
        action: PatchAction::PcBig0Srv {
            size_in_rax: true,
            resume_rva: 0x04d9_de06,
        },
    },
    FnPatchSpec {
        label: "big0_lazy_srv_gfx_0x4d9f34e",
        phase: "R2-05",
        rva: 0x04d9_f34e,
        expected: &[
            0x48, 0x8d, 0x54, 0x24, 0x60, 0x4c, 0x8d, 0x44, 0x24, 0x20, 0x4c, 0x8b, 0x8c, 0x37,
            0x38, 0xfa, 0x01, 0x00, 0x48, 0x8b, 0x01, 0xff, 0x90, 0x30, 0x02, 0x00, 0x00,
        ],
        action: PatchAction::PcBig0RawSrv {
            kind: 5,
            resume_rva: 0x04d9_f369,
        },
    },
    FnPatchSpec {
        label: "big0_srv_comp_0x4e32586",
        phase: "R2-05",
        rva: 0x04e3_2586,
        expected: &[0x4d, 0x85, 0xff, 0x0f, 0x84, 0xbd, 0x00, 0x00, 0x00],
        action: PatchAction::PcBig0Srv {
            size_in_rax: false,
            resume_rva: 0x04e3_2624,
        },
    },
    FnPatchSpec {
        label: "big0_lazy_srv_comp_0x4eecc5e",
        phase: "R2-05",
        rva: 0x04ee_cc5e,
        expected: &[
            0x48, 0x8d, 0x54, 0x24, 0x60, 0x4c, 0x8d, 0x44, 0x24, 0x20, 0x4c, 0x8b, 0x8c, 0x37,
            0x38, 0xfa, 0x01, 0x00, 0x48, 0x8b, 0x01, 0xff, 0x90, 0x30, 0x02, 0x00, 0x00,
        ],
        action: PatchAction::PcBig0RawSrv {
            kind: 5,
            resume_rva: 0x04ee_cc79,
        },
    },
    // Persistent StructuredBuffer -> RAW conversion at creation sites (R2-05)
    FnPatchSpec {
        label: "buf_srv3_raw_0x4ec5c49",
        phase: "R2-05",
        rva: 0x04ec_5c49,
        expected: &[
            0x44, 0x89, 0x54, 0x24, 0x3c, 0x0f, 0x94, 0xc0, 0x89, 0x44, 0x24, 0x40,
        ],
        action: PatchAction::PcStructToRaw {
            site: 1,
            resume_rva: 0x04ec_5c55,
        },
    },
    FnPatchSpec {
        label: "uav_buf1_raw_0x6eb9dc",
        phase: "R2-05",
        rva: 0x006e_b9dc,
        expected: &[
            0x89, 0x43, 0x14, 0x89, 0x4b, 0x20, 0x4c, 0x89, 0xf1, 0x48, 0xc7, 0x43, 0x18, 0x00,
            0x00, 0x00, 0x00,
        ],
        action: PatchAction::PcStructToRaw {
            site: 2,
            resume_rva: 0x006e_b9ed,
        },
    },
    FnPatchSpec {
        label: "uav_buf3_raw_0x5c4d7a9",
        phase: "R2-05",
        rva: 0x05c4_d7a9,
        expected: &[
            0x89, 0x4b, 0x14, 0x4c, 0x89, 0xf1, 0x44, 0x89, 0x43, 0x20, 0x48, 0xc7, 0x43, 0x18,
            0x00, 0x00, 0x00, 0x00,
        ],
        action: PatchAction::PcStructToRaw {
            site: 3,
            resume_rva: 0x05c4_d7bb,
        },
    },
    // Direct sga::Buffer SRV sites (4x: rsi=sga::Buffer*, [rsi+0x38]=gpu_va, zero table lookup)
    FnPatchSpec {
        label: "buf_srv1_0x15e6d5c",
        phase: "P2.2",
        rva: 0x015e_6d5c,
        expected: &[
            0x48, 0x8b, 0x46, 0x38, 0x48, 0x89, 0xd9, 0x4c, 0x89, 0xf2, 0x49, 0x89, 0xf8, 0x49,
            0x89, 0x46, 0x28, 0xe8, 0x8e, 0x5a, 0x8e, 0x03,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_create_buf_srv_res",
            prefix: &[
                0x48, 0x89, 0xf1,       // mov rcx, rsi
                0x48, 0x8b, 0x56, 0x38, // mov rdx, [rsi + 0x38]
                0x4d, 0x89, 0xf0,       // mov r8, r14
                0x49, 0x89, 0xf9,       // mov r9, rdi
            ],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "buf_srv2_0x4ec5b76",
        phase: "P2.2",
        rva: 0x04ec_5b76,
        expected: &[
            0x48, 0x8b, 0x46, 0x38, 0x48, 0x89, 0xd9, 0x4c, 0x89, 0xf2, 0x49, 0x89, 0xf8, 0x49,
            0x89, 0x46, 0x28, 0xe8, 0x74, 0x6c, 0x00, 0x00,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_create_buf_srv_res",
            prefix: &[
                0x48, 0x89, 0xf1,       // mov rcx, rsi
                0x48, 0x8b, 0x56, 0x38, // mov rdx, [rsi + 0x38]
                0x4d, 0x89, 0xf0,       // mov r8, r14
                0x49, 0x89, 0xf9,       // mov r9, rdi
            ],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "buf_srv3_0x4ec5cef",
        phase: "P2.2",
        rva: 0x04ec_5cef,
        expected: &[
            0x48, 0x8b, 0x46, 0x38, 0x48, 0x8d, 0x4c, 0x24, 0x48, 0x48, 0x89, 0xfa, 0x49, 0x89,
            0xd8, 0x48, 0x89, 0x84, 0x24, 0xa8, 0x00, 0x00, 0x00, 0xe8, 0xf5, 0x6a, 0x00, 0x00,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_create_buf_srv_res",
            prefix: &[
                0x48, 0x89, 0xf1,       // mov rcx, rsi
                0x48, 0x8b, 0x56, 0x38, // mov rdx, [rsi + 0x38]
                0x49, 0x89, 0xf8,       // mov r8, rdi
                0x49, 0x89, 0xd9,       // mov r9, rbx
            ],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "buf_srv4_0x5bdba56",
        phase: "P2.2",
        rva: 0x05bd_ba56,
        expected: &[
            0x48, 0x8b, 0x46, 0x38, 0x48, 0x89, 0xd9, 0x4c, 0x89, 0xf2, 0x49, 0x89, 0xf8, 0x49,
            0x89, 0x46, 0x28, 0xe8, 0x94, 0x0d, 0x2f, 0xff,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_desc_create_buf_srv_res",
            prefix: &[
                0x48, 0x89, 0xf1,       // mov rcx, rsi
                0x48, 0x8b, 0x56, 0x38, // mov rdx, [rsi + 0x38]
                0x4d, 0x89, 0xf0,       // mov r8, r14
                0x49, 0x89, 0xf9,       // mov r9, rdi
            ],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "big0_uav_gfx_0xa71eb3",
        phase: "R2-05",
        rva: 0x00a7_1eb3,
        expected: &[
            0x49, 0x89, 0x42, 0x30, 0x41, 0xc7, 0x42, 0x38, 0x00, 0x00, 0x00, 0x00, 0x4d, 0x89,
            0xd0, 0xc5, 0xf8, 0x11, 0x42, 0x20, 0xc7, 0x42, 0x30, 0x04, 0x00, 0x02, 0x00, 0x4d,
            0x8b, 0x4f, 0x18, 0x48, 0x8b, 0x01, 0xff, 0x90, 0x38, 0x02, 0x00, 0x00,
        ],
        action: PatchAction::PcBig0Uav {
            is_gfx: true,
            resume_rva: 0x00a7_1edb,
        },
    },
    FnPatchSpec {
        label: "big0_uav_comp_0x511f241",
        phase: "R2-05",
        rva: 0x0511_f241,
        expected: &[
            0x49, 0x89, 0x40, 0x30, 0x41, 0xc7, 0x40, 0x38, 0x00, 0x00, 0x00, 0x00, 0xc5, 0xf8,
            0x11, 0x42, 0x20, 0xc7, 0x42, 0x30, 0x04, 0x00, 0x02, 0x00, 0x4d, 0x8b, 0x4c, 0x24,
            0x18, 0x48, 0x8b, 0x01, 0xff, 0x90, 0x38, 0x02, 0x00, 0x00,
        ],
        action: PatchAction::PcBig0Uav {
            is_gfx: false,
            resume_rva: 0x0511_f267,
        },
    },
    // Buffer GetResourceAllocationInfo -> direct PC ID3D12Device::GetResourceAllocationInfo (xchg rcx, rdx);
    // `.rpf`/`.ttpf` archive decompression byte layout `0x051fbd80` -> `gta6_native_tex_stream_alloc_info`
    // (dead `0x00343e80` / `0x00abfad0` XboxResourceDesc helpers dropped!)
    FnPatchSpec {
        label: "tex_stream_alloc_info_0x51fbd80",
        phase: "R2-10",
        rva: 0x051f_bd80,
        expected: &[0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x68],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_tex_stream_alloc_info",
        },
    },
    FnPatchSpec {
        label: "alloc_info_0x1a0dce9",
        phase: "R2-10",
        rva: 0x01a0_dce9,
        expected: &[0xff, 0x90, 0xc8, 0x00, 0x00, 0x00],
        action: PatchAction::EmitStubJmpBack {
            code: &[0x48, 0x87, 0xca, 0xff, 0x90, 0xc8, 0x00, 0x00, 0x00],
            resume_rva: 0x01a0_dcef,
        },
    },
    // Xbox PLM Suspend/Resume (3x) & PM4/PipelineLibrary decline (3x)
    FnPatchSpec {
        label: "plm_susp1_0x24745cf",
        phase: "P0a-5",
        rva: 0x0247_45cf,
        expected: &[0xff, 0x90, 0x90, 0x01, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x31, 0xc0, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "plm_susp2_0x24745e4",
        phase: "P0a-5",
        rva: 0x0247_45e4,
        expected: &[0xff, 0x90, 0x20, 0x04, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x31, 0xc0, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "plm_res_0x247464e",
        phase: "P0a-5",
        rva: 0x0247_464e,
        expected: &[0xff, 0x90, 0xb8, 0x03, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x31, 0xc0, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "pm4_pso1_0x2477578",
        phase: "P0a-5",
        rva: 0x0247_7578,
        expected: &[0xff, 0x90, 0xc8, 0x01, 0x00, 0x00],
        // mov eax, E_NOTIMPL (0x80004001); nop
        action: PatchAction::RawBytes(&[0xb8, 0x01, 0x40, 0x00, 0x80, 0x90]),
    },
    FnPatchSpec {
        label: "pm4_pso2_0x247a5b2",
        phase: "P0a-5",
        rva: 0x0247_a5b2,
        expected: &[
            0x48, 0x8b, 0x01, 0x48, 0x89, 0x54, 0x24, 0x20, 0x48, 0x89, 0xda, 0x48, 0x89, 0x7c,
            0x24, 0x28, 0xff, 0x90, 0xb8, 0x01, 0x00, 0x00,
        ],
        // mov qword ptr [rdi], 0; mov eax, E_NOTIMPL (0x80004001); 10x nop
        action: PatchAction::RawBytes(&[
            0x48, 0xc7, 0x07, 0x00, 0x00, 0x00, 0x00, 0xb8, 0x01, 0x40, 0x00, 0x80, 0x90, 0x90,
            0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
        ]),
    },
    FnPatchSpec {
        label: "pm4_pso3_0x24800d5",
        phase: "P0a-5",
        rva: 0x0248_00d5,
        expected: &[0xff, 0x90, 0x18, 0x02, 0x00, 0x00],
        // mov eax, E_NOTIMPL (0x80004001); nop
        action: PatchAction::RawBytes(&[0xb8, 0x01, 0x40, 0x00, 0x80, 0x90]),
    },

    // =========================================================================
    // P0b-2: Eliminate ALL Command-List inline PM4 branches & vtable calls
    // =========================================================================
    FnPatchSpec {
        label: "cl_devinit0_420_0x2478b9e",
        phase: "P0b-2",
        rva: 0x02478b9e,
        expected: &[0xff, 0x90, 0x20, 0x04, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "cl_devinit0_418_0x2478bbf",
        phase: "P0b-2",
        rva: 0x02478bbf,
        expected: &[0xff, 0x90, 0x18, 0x04, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "cl_devinit0_close_0x2478bca",
        phase: "P0b-2",
        rva: 0x02478bca,
        expected: &[0x48, 0x8b, 0x01, 0xff, 0x50, 0x48],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_close", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_devinit1_420_0x2478c93",
        phase: "P0b-2",
        rva: 0x02478c93,
        expected: &[0xff, 0x90, 0x20, 0x04, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "cl_devinit1_418_0x2478cb4",
        phase: "P0b-2",
        rva: 0x02478cb4,
        expected: &[0xff, 0x90, 0x18, 0x04, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "cl_devinit1_close_0x2478cbf",
        phase: "P0b-2",
        rva: 0x02478cbf,
        expected: &[0x48, 0x8b, 0x01, 0xff, 0x50, 0x48],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_close", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_helper_close_0x17f6d45",
        phase: "P0b-2",
        rva: 0x017f6d45,
        expected: &[0x48, 0x8b, 0x01, 0xff, 0x50, 0x48],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_close", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_close_gfx_0x7298",
        phase: "P0b-2",
        rva: 0x00007298,
        expected: &[0x48, 0x8b, 0x03, 0x48, 0x89, 0xd9, 0xff, 0x50, 0x48],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_close", prefix: &[0x48, 0x89, 0xd9], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_close_comp_0x10e0d8",
        phase: "P0b-2",
        rva: 0x0010e0d8,
        expected: &[0x48, 0x8b, 0x03, 0x48, 0x89, 0xd9, 0xff, 0x50, 0x48],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_close", prefix: &[0x48, 0x89, 0xd9], suffix: &[] },
    },
    FnPatchSpec {
        label: "pc_heap_slot_gfx_0x4e4cac2",
        phase: "R2-02",
        rva: 0x04e4cac2,
        expected: &[0x41, 0xff, 0x91, 0x00, 0x01, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xff, 0x91, 0xe0, 0x00, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "pc_heap_slot_comp_0x4e89dea",
        phase: "R2-02",
        rva: 0x04e89dea,
        expected: &[0x41, 0xff, 0x91, 0x00, 0x01, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xff, 0x91, 0xe0, 0x00, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "cl_gfxps_3f0_0x32638",
        phase: "P0b-2",
        rva: 0x00032638,
        expected: &[0xff, 0x90, 0xf0, 0x03, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "cl_gfxps_pm4_pso_0x32786",
        phase: "P0b-2",
        rva: 0x00032786,
        expected: &[0xc5, 0xf8, 0x28, 0x42, 0x10, 0xc4, 0xc1, 0x78, 0x11, 0x86, 0x44, 0x05, 0x00, 0x00, 0xc5, 0xf9, 0x6f, 0x42, 0x20, 0xc4, 0xc1, 0x7a, 0x7f, 0x86, 0x54, 0x05, 0x00, 0x00, 0x49, 0x8b, 0x46, 0x18, 0x49, 0x3b, 0x46, 0x30, 0x0f, 0x82, 0x32, 0x14, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xeb, 0x28, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "cl_gfxps_258_0x3281a",
        phase: "P0b-2",
        rva: 0x0003281a,
        expected: &[0xff, 0x90, 0x58, 0x02, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    // Verify each complete IA block, including the argument setup between the PM4
    // branch and the PC call. 0x32896 is also entered directly for a null IB.
    FnPatchSpec {
        label: "pc_ia_index_buffer", phase: "P0b-2", rva: 0x00032876,
        expected: IA_INDEX,
        action: PatchAction::RawBytes(&const {
            let mut b = *IA_INDEX;
            let mut i = 0;
            while i < 10 { b[i] = 0x90; b[32+i] = 0x90; i += 1; }
            b[0] = 0xeb;
            b[1] = 0x32;
            b[68] = 0x58; // IASetIndexBuffer +0x158
            b
        }),
    },
    FnPatchSpec {
        label: "pc_ia_vertex_buffers", phase: "P0b-2", rva: 0x00032942,
        expected: IA_VERTEX,
        action: PatchAction::RawBytes(&const {
            let mut b = *IA_VERTEX;
            let mut i = 0;
            while i < 14 { b[i] = 0x90; i += 1; }
            b[32] = 0x60; // IASetVertexBuffers +0x160
            b
        }),
    },
    FnPatchSpec {
        label: "cl_gfxps_pm4_st_0x32978",
        phase: "P0b-2",
        rva: 0x00032978,
        expected: &[0x49, 0x8b, 0x46, 0x18, 0x49, 0x3b, 0x46, 0x30, 0x73, 0x13],
        action: PatchAction::RawBytes(&[0xeb, 0x1b, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    // `0x0003299b` (OMSetStencilRef +0xc0) and `0x00032a06` (OMSetBlendFactor +0xb8) match PC
    // ID3D12GraphicsCommandList vtable slots verbatim — left unpatched for direct COM dispatch.
    FnPatchSpec {
        label: "cl_gfxps_470_0x329e3",
        phase: "P0b-2",
        rva: 0x000329e3,
        expected: &[0xff, 0x90, 0x70, 0x04, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        // 32a2f/32a5d build separate handles; 331a7 -> 33482 clears RBX for no DSV.
        label: "om_pc_0x33311",
        phase: "P0b-2",
        rva: 0x00033311,
        expected: &[0xff,0x90,0x90,0x01,0x00,0x00],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native, symbol: "gta6_native_profile_targets",
            prefix: &[
                0xff,0x90,0x70,0x01,0,0,       // call [rax+170h] (PC OMSetRenderTargets)
                0x48,0x89,0xf9,                 // rcx = gfx context
                0x8b,0x94,0x24,0xdc,0,0,0,     // edx = RTV count, as at 332fa
                0x45,0x31,0xc0,0x48,0x85,0xdb,0x41,0x0f,0x95,0xc0, // r8d = RBX != 0
            ], suffix: &[], resume_rva: 0x33317,
        },
    },
    // 33403 and 33431 already call PC RSSetScissorRects/RSSetViewports.
    // (`0x00033390` OMSetDepthBounds & `cl_cgfx/ccomp_pso/rs` moved to `r2_10_patches.rs`.)
    FnPatchSpec {
        label: "cl_cgfx_pm4_pso_0x248c30d",
        phase: "P0b-2",
        rva: 0x0248c30d,
        expected: &[0xc5, 0xf8, 0x28, 0x42, 0x10, 0xc5, 0xf8, 0x11, 0x87, 0x44, 0x05, 0x00, 0x00, 0xc5, 0xf8, 0x28, 0x42, 0x20, 0xc5, 0xf8, 0x11, 0x87, 0x54, 0x05, 0x00, 0x00, 0x48, 0x8b, 0x47, 0x18, 0x48, 0x3b, 0x47, 0x30, 0x0f, 0x82, 0xed, 0x02, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xeb, 0x26, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "cl_ccomp_pm4_pso_0x248c700",
        phase: "P0b-2",
        rva: 0x0248c700,
        expected: &[0xc5, 0xf8, 0x28, 0x42, 0x10, 0xc5, 0xf8, 0x11, 0x87, 0x44, 0x05, 0x00, 0x00, 0xc5, 0xf8, 0x28, 0x42, 0x20, 0xc5, 0xf8, 0x11, 0x87, 0x54, 0x05, 0x00, 0x00, 0x48, 0x8b, 0x47, 0x18, 0x48, 0x3b, 0x47, 0x30, 0x0f, 0x82, 0xae, 0x02, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xeb, 0x26, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    // The original four draw sites already use the PC ABI (+60/+68). Bind state in
    // the old PM4 branch space; the engine owns all draw arguments and issues the calls.
    FnPatchSpec {
        label: "gfx_bind_0xbfe47",
        phase: "R2-02",
        rva: 0x000bfe47,
        expected: &[0x48,0x8b,0x47,0x18,0x48,0x3b,0x47,0x28,0x0f,0x82,0xc3,0,0,0],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native, symbol: "gta6_native_bind_graphics",
            // The last use of RBX is before bfe33. Keep the index count across the call.
            prefix: &[0x89,0xd3,0x48,0x89,0xf9,0x31,0xd2], suffix: &[0x89,0xda],
        },
    },
    FnPatchSpec {
        label: "gfx_bind_0xbfede",
        phase: "R2-02",
        rva: 0x000bfede,
        expected: &[0x48,0x8b,0x47,0x18,0x48,0x3b,0x47,0x28,0x0f,0x82,0x8f,0,0,0],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native, symbol: "gta6_native_bind_graphics",
            prefix: &[0x48,0x89,0xf9,0x31,0xd2], suffix: &[],
        },
    },
    FnPatchSpec {
        label: "gfx_bind_0x2748b1",
        phase: "R2-02",
        rva: 0x002748b1,
        expected: &[0x49,0x8b,0x46,0x18,0x49,0x3b,0x46,0x28,0x72,0x32],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native, symbol: "gta6_native_bind_graphics",
            prefix: &[0x4c,0x89,0xf1,0x31,0xd2], suffix: &[],
        },
    },
    FnPatchSpec {
        label: "gfx_bind_0x248cf61",
        phase: "R2-02",
        rva: 0x0248cf61,
        expected: &[0x8b,0x84,0x24,0xa0,0,0,0,0x49,0x8b,0x4e,0x18,0x49,0x3b,0x4e,0x28,0x72,0x30],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native, symbol: "gta6_native_bind_graphics",
            // Load BaseVertexLocation only after the call has clobbered EAX.
            prefix: &[0x4c,0x89,0xf1,0x31,0xd2], suffix: &[0x8b,0x84,0x24,0xa0,0,0,0],
        },
    },
    FnPatchSpec {
        label: "cl_dispgfx_pm4_0x56b13",
        phase: "P0b-2",
        rva: 0x00056b13,
        expected: &[0x49, 0x8b, 0x46, 0x18, 0x49, 0x3b, 0x46, 0x28, 0x72, 0x25],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "cl_dispgfx_0x56b2b",
        phase: "P0b-2",
        rva: 0x00056b2b,
        expected: &[0x48, 0x8b, 0x40, 0x70, 0x48, 0x83, 0xc4, 0x28, 0x5b, 0x5d, 0x5f, 0x5e, 0x41, 0x5c, 0x41, 0x5d, 0x41, 0x5e, 0x41, 0x5f, 0x48, 0xff, 0xe0],
        action: PatchAction::TailJumpExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_dispatch", prefix: &[0x48, 0x83, 0xc4, 0x28, 0x5b, 0x5d, 0x5f, 0x5e, 0x41, 0x5c, 0x41, 0x5d, 0x41, 0x5e, 0x41, 0x5f] },
    },
    FnPatchSpec {
        label: "cl_dispcomp_pm4_0x13e3ec",
        phase: "P0b-2",
        rva: 0x0013e3ec,
        expected: &[0x49, 0x8b, 0x46, 0x18, 0x49, 0x3b, 0x46, 0x28, 0x72, 0x22],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "cl_dispcomp_0x13e404",
        phase: "P0b-2",
        rva: 0x0013e404,
        expected: &[0x48, 0x8b, 0x40, 0x70, 0x48, 0x83, 0xc4, 0x28, 0x5b, 0x5f, 0x5e, 0x41, 0x5c, 0x41, 0x5e, 0x41, 0x5f, 0x48, 0xff, 0xe0],
        action: PatchAction::TailJumpExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_dispatch", prefix: &[0x48, 0x83, 0xc4, 0x28, 0x5b, 0x5f, 0x5e, 0x41, 0x5c, 0x41, 0x5e, 0x41, 0x5f] },
    },
    FnPatchSpec {
        label: "mesh_bind_0x555e778",
        phase: "R2-02",
        rva: 0x0555e778,
        expected: &[0x48,0x8b,0x01,0x89,0xf2,0x41,0xb8,1,0,0,0,0x41,0xb9,1,0,0,0,0x48,0x8b,0x80,8,4,0,0],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native, symbol: "gta6_native_bind_graphics",
            prefix: &[0xba,1,0,0,0],
            suffix: &[
                0x48,0x89,0xc1,0x48,0x8b,0x00, // borrowed CL6 and its vtable
                0x89,0xf2,0x41,0xb8,1,0,0,0,0x45,0x89,0xc1, // (ESI, 1, 1)
                0x48,0x8b,0x80,0x78,2,0,0, // DispatchMesh; original epilogue tail-jumps
            ], resume_rva: 0x0555e790,
        },
    },
    FnPatchSpec {
        label: "cl_ei1_0x94445",
        phase: "P0b-2",
        rva: 0x00094445,
        expected: &[0x41, 0xff, 0x92, 0xe8, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_exec_indirect", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_ei2_0x248cbba",
        phase: "P0b-2",
        rva: 0x0248cbba,
        expected: &[0x41, 0xff, 0x92, 0xe8, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_exec_indirect", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_ei3_0x248cd09",
        phase: "P0b-2",
        rva: 0x0248cd09,
        expected: &[0xff, 0x90, 0xe8, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_exec_indirect", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_ei4_0x248cdef",
        phase: "P0b-2",
        rva: 0x0248cdef,
        expected: &[0xff, 0x90, 0xe8, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_exec_indirect", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_ei5_0x248d198",
        phase: "P0b-2",
        rva: 0x0248d198,
        expected: &[0x41, 0xff, 0x92, 0xe8, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_exec_indirect", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_ei6_0x248d33a",
        phase: "P0b-2",
        rva: 0x0248d33a,
        expected: &[0xff, 0x90, 0xe8, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_exec_indirect", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_ei7_0x248d4e8",
        phase: "P0b-2",
        rva: 0x0248d4e8,
        expected: &[0x41, 0xff, 0x92, 0xe8, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_exec_indirect", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_ei8_0x248d68a",
        phase: "P0b-2",
        rva: 0x0248d68a,
        expected: &[0xff, 0x90, 0xe8, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_exec_indirect", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_ei9_0x4e33f91",
        phase: "P0b-2",
        rva: 0x04e33f91,
        expected: &[0x41, 0xff, 0x92, 0xe8, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_exec_indirect", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_ei10_0x555e976",
        phase: "P0b-2",
        rva: 0x0555e976,
        expected: &[0xff, 0x90, 0xe8, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_exec_indirect", prefix: &[], suffix: &[] },
    },
    // Direct PC COM calls for CopyTextureRegion (+0x80) and CopyResource (+0x88);
    // CopyBufferRegion (+0x78 at 0x4f45e0/0x4f46a5/0x4f4aac/0xfe544b/0x249070b) matches PC verbatim.
    FnPatchSpec {
        label: "cl_copytex1_0x4f4574",
        phase: "P0b-2",
        rva: 0x004f4574,
        expected: &[0xff, 0x96, 0xa8, 0x02, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xff, 0x96, 0x80, 0x00, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "cl_copytex2_0x4f4819",
        phase: "P0b-2",
        rva: 0x004f4819,
        expected: &[0x41, 0xff, 0x92, 0xa8, 0x02, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xff, 0x92, 0x80, 0x00, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "cl_copytex3_0x4f49b7",
        phase: "P0b-2",
        rva: 0x004f49b7,
        expected: &[0x41, 0xff, 0x92, 0xa8, 0x02, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xff, 0x92, 0x80, 0x00, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "cl_copyres1_0x4f4b4c",
        phase: "P0b-2",
        rva: 0x004f4b4c,
        expected: &[0xff, 0x90, 0xb0, 0x02, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xff, 0x90, 0x88, 0x00, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "cl_clrrtv_0x50a62d8",
        phase: "P0b-2",
        rva: 0x050a62d8,
        expected: &[0xff, 0x90, 0xa0, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_clear_rtv", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_clrdsv_0x50a64ad",
        phase: "P0b-2",
        rva: 0x050a64ad,
        expected: &[0xff, 0x90, 0x98, 0x01, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_clear_dsv", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_hint1_0x50a6651",
        phase: "P0b-2",
        rva: 0x050a6651,
        expected: &[0xff, 0x90, 0x28, 0x03, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "cl_hint2_0x50a666a",
        phase: "P0b-2",
        rva: 0x050a666a,
        expected: &[0xff, 0x90, 0x28, 0x03, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    // Direct PC COM calls for BeginQuery (+0x1a0), EndQuery (+0x1a8), and ResolveQueryData (+0x1b0)
    // on ID3D12GraphicsCommandList (Xbox offsets were +0xe0 / +0xe8 / +0xf0).
    FnPatchSpec {
        label: "cl_qbeg_cb_0x2474f61",
        phase: "P0b-2",
        rva: 0x02474f61,
        expected: &[0x48, 0x8b, 0x80, 0xe0, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x48, 0x8b, 0x80, 0xa0, 0x01, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "cl_qend_cb_0x2475021",
        phase: "P0b-2",
        rva: 0x02475021,
        expected: &[0x48, 0x8b, 0x80, 0xe8, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x48, 0x8b, 0x80, 0xa8, 0x01, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "cl_qbeg_tail_0x4f5507f",
        phase: "P0b-2",
        rva: 0x04f5507f,
        expected: &[0x4d, 0x8b, 0x91, 0xe0, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x4d, 0x8b, 0x91, 0xa0, 0x01, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "cl_wv64_ts_0x2482b31",
        phase: "P0b-2",
        rva: 0x0248_2b16,
        expected: &[
            0x89, 0xf2,                               // mov edx, esi
            0x48, 0x8b, 0x01,                         // mov rax, [rcx]
            0x45, 0x31, 0xc0,                         // xor r8d, r8d
            0x45, 0x31, 0xc9,                         // xor r9d, r9d
            0x48, 0xc1, 0xe2, 0x03,                   // shl rdx, 3
            0x48, 0x03, 0x53, 0x58,                   // add rdx, [rbx + 0x58]
            0xc7, 0x44, 0x24, 0x20, 0x01, 0x00, 0x00, 0x00, // mov dword ptr [rsp+0x20], 1
            0xff, 0x90, 0x40, 0x02, 0x00, 0x00,       // call [rax + 0x240]
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_write_timestamp",
            prefix: &[0x48, 0x89, 0xda, 0x41, 0x89, 0xf0], // mov rdx, rbx (qh); mov r8d, esi (idx)
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "cl_qend_occ_0x2482b99",
        phase: "P0b-2",
        rva: 0x02482b99,
        expected: &[0xff, 0x90, 0xe8, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xff, 0x90, 0xa8, 0x01, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "cl_qres1_0x24843b0",
        phase: "P0b-2",
        rva: 0x024843b0,
        expected: &[0x41, 0xff, 0x92, 0xf0, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xff, 0x92, 0xb0, 0x01, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "cl_qres2_0x2484434",
        phase: "P0b-2",
        rva: 0x02484434,
        expected: &[0x41, 0xff, 0x94, 0x24, 0xf0, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xff, 0x94, 0x24, 0xb0, 0x01, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "cl_misc_3f8_0x57629",
        phase: "P0b-2",
        rva: 0x00057629,
        expected: &[0x41, 0xff, 0x90, 0xf8, 0x03, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "cl_misc_418_0x1560994",
        phase: "P0b-2",
        rva: 0x01560994,
        expected: &[0xff, 0x90, 0x18, 0x04, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "cl_misc_3f8t_0x248c191",
        phase: "P0b-2",
        rva: 0x0248c191,
        expected: &[0x48, 0x8b, 0x01, 0x48, 0x8b, 0x80, 0xf8, 0x03, 0x00, 0x00, 0x48, 0x83, 0xc4, 0x20, 0x5e, 0x48, 0xff, 0xe0],
        action: PatchAction::RawBytes(&[0x48, 0x83, 0xc4, 0x20, 0x5e, 0xc3, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "cl_misc_400_0x248c215",
        phase: "P0b-2",
        rva: 0x0248c215,
        expected: &[0xff, 0x90, 0x00, 0x04, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "cl_wv32_inline_0x4ed4698",
        phase: "P0b-2",
        rva: 0x04ed_4698,
        expected: &[
            0x45, 0x31, 0xc9, 0xc7, 0x44, 0x24, 0x20, 0x00, 0x00, 0x00, 0x00, 0x41, 0xff, 0x92,
            0x38, 0x02, 0x00, 0x00,
        ],
        action: PatchAction::RawBytes(&[
            0x48, 0x3d, 0x00, 0x00, 0x01, 0x00, // cmp rax, 0x10000
            0x76, 0x02, // jbe +2
            0x89, 0x30, // mov dword ptr [rax], esi
            0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
        ]),
    },
    FnPatchSpec {
        label: "cl_bvh1_bar_0xbd97a7",
        phase: "P0b-2",
        rva: 0x00bd97a7,
        expected: &[0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_barrier", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_bvh2_bar_0xea6ec1",
        phase: "P0b-2",
        rva: 0x00ea6ec1,
        expected: &[0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_barrier", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_bvh3_bar1_0xfe4ee5",
        phase: "P0b-2",
        rva: 0x00fe4ee5,
        expected: &[0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_barrier", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_bvh3_bar2_0xfe5012",
        phase: "P0b-2",
        rva: 0x00fe5012,
        expected: &[0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_barrier", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_bvh3_bar3_0xfe5400",
        phase: "P0b-2",
        rva: 0x00fe5400,
        expected: &[0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_barrier", prefix: &[], suffix: &[] },
    },
    // `0x00fe544b` & `0x0249070b`: direct PC CopyBufferRegion (+0x78) — left unpatched.
    FnPatchSpec {
        label: "cl_bvh3_bar4_0xfe54e1",
        phase: "P0b-2",
        rva: 0x00fe54e1,
        expected: &[0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_barrier", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_bvh3_bar5_0xfe555f",
        phase: "P0b-2",
        rva: 0x00fe555f,
        expected: &[0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_barrier", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_bvh4_bar1_0x24901a5",
        phase: "P0b-2",
        rva: 0x024901a5,
        expected: &[0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_barrier", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_bvh4_bar2_0x24902d2",
        phase: "P0b-2",
        rva: 0x024902d2,
        expected: &[0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_barrier", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_bvh4_bar3_0x24906c0",
        phase: "P0b-2",
        rva: 0x024906c0,
        expected: &[0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_barrier", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_bvh4_bar4_0x24907a1",
        phase: "P0b-2",
        rva: 0x024907a1,
        expected: &[0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_barrier", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_bvh4_bar5_0x249081f",
        phase: "P0b-2",
        rva: 0x0249081f,
        expected: &[0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_barrier", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_bvh5_bar_0x24909f7",
        phase: "P0b-2",
        rva: 0x024909f7,
        expected: &[0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_barrier", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "cl_bvh6_bar_0x2490c81",
        phase: "P0b-2",
        rva: 0x02490c81,
        expected: &[0xff, 0x90, 0xd0, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_barrier", prefix: &[], suffix: &[] },
    },
    // (P0 P-04: removed dead `xgameruntime_load_dead_0x55e29dc` [0x055e29dc]: sole caller 0x055e2aac
    //  lived inside whole-replaced `xgr_init_0x55e2a70`; 0 callers/abs64/rip refs in patched EXE.)
    // Step 21: Direct `sga::Image*` SRV creation & mip-residency update (`0x04ecc510` & `0x0501f530`),
    // routing 100% of textures (RT/DSV/UAV/Bink/cooked RPF/sparse TTPF) directly via `sga::Image*` (`rdi`)
    // and eliminating `CreatePlacedSRV_X` (`0x04ecc800`), `image::by_addr`, `COOKED_TEX_CACHE`, & `COOKED_BY_ADDR`!
    FnPatchSpec {
        label: "img_srv_direct_res_0x4ecc5d9",
        phase: "P2-1",
        rva: 0x04ecc5d9,
        expected: &[
            0x0f, 0xb7, 0x47, 0x12, 0xff, 0xc8, 0x66, 0x3b, 0x05, 0xd2, 0x74, 0xa7, 0x05, 0x0f,
            0x82, 0xe9, 0x01, 0x00, 0x00, 0xc5, 0xf8, 0x57, 0xc0, 0x48, 0x8d, 0x4c, 0x24, 0x50,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_img_write_srv",
            prefix: &[
                0x48, 0x89, 0xf9,                   // mov rcx, rdi (sga::Image*)
                0x48, 0x8d, 0x54, 0x24, 0x28,       // lea rdx, [rsp + 0x28] (&srv_desc)
                0x4c, 0x8b, 0x46, 0x18,             // mov r8, [rsi + 0x18] (dest handle)
                0x41, 0xb9, 0x01, 0x00, 0x00, 0x00, // mov r9d, 1 (is_mip_rewrite = 1)
            ],
            suffix: &[
                0xeb, 0x6b, // jmp +0x6b -> 0x04ecc65d (epilogue; prefix 18 + call 5 + jmp 2 = 25)
            ],
        },
    },
    FnPatchSpec {
        label: "img_srv_mip_direct_res_0x4ecc6a9",
        phase: "P2-1",
        rva: 0x04ecc6a9,
        expected: &[
            0x0f, 0xb7, 0x4f, 0x12, 0xff, 0xc9, 0x66, 0x3b, 0x0d, 0x02, 0x74, 0xa7, 0x05, 0x0f,
            0x82, 0x1d, 0xff, 0xff, 0xff,
        ],
        action: PatchAction::RawBytes(&[
            0xe9, 0x2b, 0xff, 0xff, 0xff, // jmp 0x04ecc5d9 -> gta6_native_img_write_srv
            0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
        ]),
    },
    FnPatchSpec {
        label: "img_srv_direct_res_0x501f66e",
        phase: "P2-1",
        rva: 0x0501_f66e,
        expected: &[
            0x0f, 0xb7, 0x4f, 0x12, 0xff, 0xc9, 0x66, 0x3b, 0x0d, 0x3d, 0x44, 0x92, 0x05, 0x0f,
            0x82, 0xd2, 0x00, 0x00, 0x00, 0x45, 0x31, 0xf6, 0x89, 0xc5,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_img_write_srv",
            prefix: &[
                0x48, 0x89, 0xf9,             // mov rcx, rdi (sga::Image*)
                0x48, 0x8d, 0x54, 0x24, 0x20, // lea rdx, [rsp + 0x20] (&srv_desc)
                0x4c, 0x8b, 0x46, 0x18,       // mov r8, [rsi + 0x18] (dest handle)
                0x45, 0x31, 0xc9,             // xor r9d, r9d (is_mip_rewrite = 0)
            ],
            suffix: &[
                0xeb, 0x7f, // jmp +0x7f -> 0x0501f703 (mov al, 1; prefix 15 + call 5 + jmp 2 = 22)
            ],
        },
    },
    FnPatchSpec {
        label: "img_srv_plane_direct_0x501f82a",
        phase: "P2-1",
        rva: 0x0501_f82a,
        expected: &[0x41, 0xb6, 0x01, 0xe9, 0x54, 0xfe, 0xff, 0xff],
        action: PatchAction::RawBytes(&[
            0xe9, 0x3f, 0xfe, 0xff, 0xff, // jmp 0x0501f66e -> gta6_native_img_write_srv
            0x90, 0x90, 0x90,
        ]),
    },
    // R38 / R2-07 T4 (`[0x07665bc8]` `"im"` depth target): native `R32_FLOAT (RTV|SRV|UAV)`,
    // zero DSV, zero companion, zero `im_depth_srv_only_0x1edb9a9` bridge.
    FnPatchSpec {
        label: "t4_im_fmt_r32f_0x1edb946",
        phase: "R38",
        rva: 0x01ed_b946,
        expected: &[0xb2, 0x14], // mov dl, 0x14 (D32_FLOAT_S8X24_UINT)
        action: PatchAction::RawBytes(&[0xb2, 0x29]), // mov dl, 0x29 (R32_FLOAT)
    },
    FnPatchSpec {
        label: "t4_im_non_dsv_0x1edb9a9",
        phase: "R38",
        rva: 0x01ed_b9a9,
        expected: &[0xe8, 0xf2, 0xa8, 0xeb, 0xff], // call 0x01d962a0
        action: PatchAction::CallNonDsvTargetHelper,
    },
    FnPatchSpec {
        label: "t4_im_uav_plane0_0x1edb9bd",
        phase: "R38",
        rva: 0x01ed_b9bd,
        expected: &[0x48, 0xb9, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x48, 0xb9, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
    },
    // R38 / R2-07 T5 (`[rsi+0x9d330]`): already `R32_FLOAT (0x29)` + UAV; strip DSV via shared helper.
    FnPatchSpec {
        label: "t5_non_dsv_0x2e67e6a",
        phase: "R38",
        rva: 0x02e6_7e6a,
        expected: &[0xe8, 0x31, 0xe4, 0xf2, 0xfe], // call 0x01d962a0
        action: PatchAction::CallNonDsvTargetHelper,
    },
    // R38 / R2-07 T2 (`[0x07b97610]` upscaled depth): pure `D32_FLOAT` DSV (no UAV, no companion) +
    // offline SM 6.6 `PS_DepthUpscale` (`SV_Depth` output) replacing `0x025f3dda..0x025f4507`.
    FnPatchSpec {
        label: "t2_strip_uav_flag_0x1df9a58",
        phase: "R38",
        rva: 0x01df_9a58,
        expected: &[0x80, 0x8c, 0x24, 0xe1, 0x00, 0x00, 0x00, 0x10],
        action: PatchAction::RawBytes(&[0x90; 8]),
    },
    FnPatchSpec {
        label: "t2_skip_uav_create_0x1df9ad5",
        phase: "R38",
        rva: 0x01df_9ad5,
        expected: &[0x84, 0xc0, 0x74, 0x51],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0xeb, 0x51]),
    },
    FnPatchSpec {
        label: "t2_depth_upscale_ps_0x25f3dda",
        phase: "R38",
        rva: 0x025f_3dda,
        expected: &[0x48, 0xc7, 0x44, 0x24, 0x38, 0x00, 0x00, 0x00, 0x00],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_t2_depth_upscale_ps",
            prefix: &[
                0x48, 0x89, 0xf9, // mov rcx, rdi (src_img)
                0x48, 0x89, 0xda, // mov rdx, rbx (dst_rt)
                0x65, 0x48, 0x8b, 0x04, 0x25, 0x58, 0x00, 0x00, 0x00, // mov rax, gs:[0x58]
                0x4c, 0x8b, 0x00, // mov r8, [rax]
                0x4d, 0x8b, 0x80, 0xa8, 0x12, 0x00, 0x00, // mov r8, [r8 + 0x12a8] (gfx_ctx)
            ],
            suffix: &[],
            resume_rva: 0x025f_4507,
        },
    },
    // R38+R39 / R2-07 T3 (`[0x076585e0]` Mirror Reflection G-Buffer DSV `D32_FLOAT_S8X24_UINT`):
    // R39 audit proved `0x025e6af0()` tests `g_timeCycle.m_currRenderKeyframe.m_vars[1328] > 0.0f`
    // (`.rdata tcVarInfo[1328]` default = `1.0f` = true in retail; NOT a dead toggle), and Branch A
    // (`0x025e6cd8`) is the ONLY site clearing the 5 Mirror G-Buffer RTs `[0x076585a0..5c8]`.
    // Therefore leave `0x025e6af0` untouched (zero fake return), set T3's optimal clear depth at
    // `0x01ebcbcf` from `1.0f` (occluded) to `0.0f` (passable reversed-Z far plane, keeping stencil=7),
    // strip UAV bit on `[0x076585e0]` (`0x01ebcbc3`), skip `[0x07658630]` UAV creation (`0x01ebcc6e`),
    // and skip the Xbox-only UAV-scatter early-Z pre-cull call `0x025ee930` (-> `0x03597cb0`) at its
    // sole caller `0x0329c0c4`. All 5 Mirror G-Buffer RTs + T3 DSV (0.0f/7) are cleared natively by
    // `0x025e6cd8` and rendered natively by `0x0329c100` (tradeoff recorded in `OPEN_ISSUES.md`).
    FnPatchSpec {
        label: "t3_mirror_clear_depth_zero_0x1ebcbcf",
        phase: "R39",
        rva: 0x01eb_cbcf,
        expected: &[0x48, 0xb8, 0x00, 0x00, 0x80, 0x3f, 0x07, 0x00, 0x00, 0x00], // movabs rax, 0x000000073f800000 (1.0f, s=7)
        action: PatchAction::RawBytes(&[0x48, 0xb8, 0x00, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00]), // depth=0.0f, s=7
    },
    FnPatchSpec {
        label: "t3_mirror_skip_uav_precull_0x329c0c4",
        phase: "R39",
        rva: 0x0329_c0c4,
        expected: &[0xe8, 0x67, 0x28, 0x35, 0xff], // call 0x025ee930 (-> 0x03597cb0)
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "t3_mirror_strip_uav_flag_0x1ebcbc3",
        phase: "R38",
        rva: 0x01eb_cbc3,
        expected: &[0x41, 0x80, 0x4e, 0x0d, 0x12], // or byte ptr [r14+0xd], 0x12
        action: PatchAction::RawBytes(&[0x41, 0x80, 0x4e, 0x0d, 0x02]), // strip UAV 0x10, keep 0x02
    },
    FnPatchSpec {
        label: "t3_mirror_skip_uav_create_0x1ebcc6e",
        phase: "R38",
        rva: 0x01eb_cc6e,
        expected: &[0xe8, 0x8d, 0xa5, 0x78, 0xff], // call 0x01647200
        action: PatchAction::RawBytes(&[0x31, 0xc0, 0x90, 0x90, 0x90]), // xor eax, eax; nop*3
    },
    // G-02 / R2-07 T1 (`[0x08d41f58]` Material-ID Depth + Stencil):
    // - Pure native `D24_UNORM_S8_UINT` (`DSV | SRV`, zero UAV, zero `DepthCompanion`, zero `DepthUavBlitter`):
    //   skip `[0x08d41f68]` T1 Depth UAV creation (`0x00cd186c`) and both UAV binds (`0x035d95e9`, `0x035da150`),
    //   skip Pass 1B entry UAV barrier (`0x035da141`), and write the combined Pass 1A+1B `SV_Depth` once directly
    //   via offline SM 6.6 `PS_T1MaterialDepth` at Pass 1B exit (`0x035da54f`).
    // - Stencil plane (`[0x08d41f70]` UAV / `[0x08d41f78]` SRV): independent native `R8_UINT` (`T1_STENCIL_RT`).
    FnPatchSpec {
        label: "t1_create_depth_stencil_0x00cd17b7",
        phase: "G-02",
        rva: 0x00cd_17b7,
        expected: &[0xe8, 0xe4, 0x4a, 0x0c, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_t1_create_depth_and_stencil",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "t1_stencil_srv_0x00cd1802",
        phase: "R38",
        rva: 0x00cd_1802,
        expected: &[0xe8, 0x89, 0x73, 0x01, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_t1_create_stencil_srv",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "t1_skip_depth_uav_create_0x00cd186c",
        phase: "G-02",
        rva: 0x00cd_186c,
        expected: &[0xe8, 0x8f, 0x59, 0x97, 0x00], // call 0x01647200 ([0x08d41f68] T1 Depth UAV)
        action: PatchAction::RawBytes(&[0x31, 0xc0, 0x90, 0x90, 0x90]), // xor eax, eax; nop*3
    },
    FnPatchSpec {
        label: "t1_stencil_uav_0x00cd1895",
        phase: "R38",
        rva: 0x00cd_1895,
        expected: &[0xe8, 0x66, 0x59, 0x97, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_t1_create_stencil_uav",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "t1_destroy_rt_0x035d5778",
        phase: "R38",
        rva: 0x035d_5778,
        expected: &[0xe8, 0xb3, 0x69, 0xcc, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_t1_destroy_rt",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "t1_pass1a_enter_bar_0x035d95da",
        phase: "G-02",
        rva: 0x035d_95da,
        expected: &[0xe8, 0x21, 0x38, 0x7e, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_t1_pass1a_enter_barrier",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "t1_pass1a_skip_depth_uav_bind_0x035d95e9",
        phase: "G-02",
        rva: 0x035d_95e9,
        expected: &[0x74, 0x2e], // je 0x035d9619
        action: PatchAction::RawBytes(&[0xeb, 0x2e]), // jmp 0x035d9619 (skip [0x08d41f68] bind)
    },
    FnPatchSpec {
        label: "t1_matmasks_exit_bar_0x35d9a03",
        phase: "G-02",
        rva: 0x035d_9a03,
        expected: &[0xe8, 0xf8, 0x33, 0x7e, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_t1_pass1a_exit_barrier",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "t1_pass1b_skip_enter_uav_bar_0x035da141",
        phase: "G-02",
        rva: 0x035d_a141,
        expected: &[0xe8, 0xba, 0x2c, 0x7e, 0x01], // call 0x04dbce00 (T1 depth -> 0x0105 UAV)
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "t1_pass1b_skip_depth_uav_bind_0x035da150",
        phase: "G-02",
        rva: 0x035d_a150,
        expected: &[0x74, 0x2e], // je 0x035da180
        action: PatchAction::RawBytes(&[0xeb, 0x2e]), // jmp 0x035da180 (skip [0x08d41f68] bind)
    },
    FnPatchSpec {
        label: "t1_mattiles_ps_depth_0x35da54f",
        phase: "G-02",
        rva: 0x035d_a54f,
        expected: &[0xe8, 0xac, 0x28, 0x7e, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_t1_write_material_depth_ps",
            prefix: &[],
            suffix: &[],
        },
    },
    // R21: Disable Xbox D3D12X compute Depth-UAV mode for local shadow static->dynamic copy
    // (`shadowZCM`, `[0x0849fb80] = 0`). On Xbox, `0x00cbfe81` sets `[0x0849fb80] = 1` (`bpl`),
    // causing `0x00f7d8be`/`0x0327d28c` to create all 104 local shadow maps with `ALLOW_UAV`,
    // `0x00f7ca4a`/`0x00f7d01f` to call `InitUAV`, and `0x01064960` to run compute shader
    // `0x03281920` into PC `DepthCompanion` without ever updating the real DSV/SRV depth texture
    // (leaving stale/wrong-light shadow maps in dynamic slots `84..103`, causing local lights
    // to vanish or show another light's shadow when dynamic shadow slot assignment shifts).
    // Setting `[0x0849fb80] = 0` uses RAGE's own built-in native graphics `SV_Depth` copy path
    // (`0x010652b9` + `0x050eca08`) directly into the real DSV and eliminates all local-shadow
    // `DepthCompanion` allocations (zero bridge, zero DepthUavBlitter).
    FnPatchSpec {
        label: "shadowzcm_disable_depth_uav_0x00cbfe81",
        phase: "R21",
        rva: 0x00cb_fe81,
        expected: &[0x40, 0x88, 0x2d, 0xf8, 0xfc, 0x7d, 0x07], // mov byte ptr [0x0849fb80], bpl
        action: PatchAction::RawBytes(&[0xc6, 0x05, 0xf8, 0xfc, 0x7d, 0x07, 0x00]), // mov byte ptr [0x0849fb80], 0
    },
    // R21: Fix stale hardcoded 6-slice barrier subresource range in RAGE's native graphics
    // `shadowZCM` path (`0x0106534f`): original code packed `0x21` (1 slice) for `light_type==3`
    // and hardcoded `0xc1` (6 slices) for all other types, causing D3D12 `Barrier` error #1355
    // (`FirstArraySlice=[3..5]` out of bounds on 3-slice hemisphere shadow maps, `Close()` ->
    // `E_INVALIDARG 0x80070057`). Read the actual `sga::Image::array_size` from `[[r15+8]+0x3c]`
    // and pack `(array_size << 5) | 1`.
    FnPatchSpec {
        label: "shadowzcm_barrier_array_size_0x0106534f",
        phase: "R21",
        rva: 0x0106_534f,
        expected: &[
            0xb8, 0xc1, 0x00, 0x00, 0x00, // mov eax, 0xc1
            0xb9, 0x21, 0x00, 0x00, 0x00, // mov ecx, 0x21
            0x0f, 0x45, 0xc8,             // cmovne ecx, eax
        ],
        action: PatchAction::RawBytes(&[
            0x49, 0x8b, 0x47, 0x08,       // mov rax, qword ptr [r15 + 8]
            0x0f, 0xb7, 0x48, 0x3c,       // movzx ecx, word ptr [rax + 0x3c]
            0xc1, 0xe1, 0x05,             // shl ecx, 5
            0xff, 0xc1,                   // inc ecx
        ]),
    },
    // P0a-2 fix: Disable all 5 PGO devirtualized inline copies of `0x055acdd0`
    // (`sga::TextureMapper::GetTexelOffset`) so they always call vtable[2] (`0x055acdd0` ->
    // `gta6_native_tex_mapper_get_offset`) instead of dereferencing eliminated `[mapper+8]` XG COM!
    FnPatchSpec {
        label: "xg_mapper_devirt_0x5151d53",
        phase: "P0a-2",
        rva: 0x0515_1d53,
        expected: &[0x0f, 0x85, 0x5e, 0x01, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xe9, 0x5f, 0x01, 0x00, 0x00, 0x90]),
    },
    FnPatchSpec {
        label: "xg_mapper_devirt_0x5151e3c",
        phase: "P0a-2",
        rva: 0x0515_1e3c,
        expected: &[0x0f, 0x85, 0x84, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xe9, 0x85, 0x00, 0x00, 0x00, 0x90]),
    },
    FnPatchSpec {
        label: "xg_mapper_devirt_0x51a0da4",
        phase: "P0a-2",
        rva: 0x051a_0da4,
        expected: &[0x0f, 0x85, 0x84, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xe9, 0x85, 0x00, 0x00, 0x00, 0x90]),
    },
    FnPatchSpec {
        label: "xg_mapper_devirt_0x51de640",
        phase: "P0a-2",
        rva: 0x051d_e640,
        expected: &[0x75, 0x43],
        action: PatchAction::RawBytes(&[0xeb, 0x43]),
    },
    FnPatchSpec {
        label: "xg_mapper_devirt_0x51df050",
        phase: "P0a-2",
        rva: 0x051d_f050,
        expected: &[0x75, 0x4e],
        action: PatchAction::RawBytes(&[0xeb, 0x4e]),
    },
    // Native PC `sga::FillTextureCopyLocation` (`0x0555e9e0`): replaces the sole live caller of
    // Xbox `0x05121980` layout wrapper with native PC `ID3D12Device::GetCopyableFootprints`!
    FnPatchSpec {
        label: "fill_tex_copy_loc_0x555e9e0",
        phase: "R2-09",
        rva: 0x0555_e9e0,
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xec, 0xf0,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_fill_tex_copy_loc",
        },
    },
    // =========================================================================
    // P0c-1: Eliminate `amd_fidelityfx_loader_xbox.dll` (all 4 thunks -> native PC FSR exports)
    // =========================================================================
    FnPatchSpec {
        label: "fsr_create_0x5f3ff90",
        phase: "P0c-1",
        rva: 0x05f3_ff90,
        expected: &[0xff, 0x25, 0x32, 0x40, 0x85, 0x00],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_fsr_create",
        },
    },
    FnPatchSpec {
        label: "fsr_destroy_0x5f3ffa0",
        phase: "P0c-1",
        rva: 0x05f3_ffa0,
        expected: &[0xff, 0x25, 0x2a, 0x40, 0x85, 0x00],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_fsr_destroy",
        },
    },
    FnPatchSpec {
        label: "fsr_dispatch_0x5f3ffb0",
        phase: "P0c-1",
        rva: 0x05f3_ffb0,
        expected: &[0xff, 0x25, 0x22, 0x40, 0x85, 0x00],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_fsr_dispatch",
        },
    },
    FnPatchSpec {
        label: "fsr_query_0x5f3ffc0",
        phase: "P0c-1",
        rva: 0x05f3_ffc0,
        expected: &[0xff, 0x25, 0x1a, 0x40, 0x85, 0x00],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_fsr_query",
        },
    },
    // =========================================================================
    // P0c-2: Eliminate `XboxBvhBuilder.dll` (all 27 refs -> native PC DXR 1.1 exports; 0 gfx DLLs!)
    // =========================================================================
    // BD-011: Store real PC `ID3D12Device*` (`[0x075df048]`) directly into `[0x075df0a8]`
    // (zero wrapper heap allocation, zero fake sentinel).
    FnPatchSpec {
        label: "rtas_store_dev_0x2479430",
        phase: "P0c-2",
        rva: 0x0247_9430,
        expected: &[0xb9, 0x18, 0x00, 0x00, 0x00, 0xe8, 0xf6, 0xdc, 0xb1, 0x02],
        // mov rsi, [rip + 0x5165c11] ([0x075df048] = ID3D12Device*); jmp 0x02479455
        action: PatchAction::RawBytes(&[0x48, 0x8b, 0x35, 0x11, 0x5c, 0x16, 0x05, 0xeb, 0x1c, 0x90]),
    },
    FnPatchSpec {
        label: "rtas_clear_dev_0x248b582",
        phase: "P0c-2",
        rva: 0x0248_b582,
        expected: &[0x48, 0x8b, 0x35, 0x1f, 0x3b, 0x15, 0x05],
        // jmp 0x0248b5a4 (clear [0x075df0a8] = 0 without calling dtor/free on ID3D12Device*)
        action: PatchAction::RawBytes(&[0xeb, 0x20, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    // BD-011 complete demolition: emit 1 standard PC `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC`
    // at a time directly to `gta6_native_cl_build_rtas(cl, &desc, num_post, p_post)` (eliminating
    // the 80-byte batched descriptor wrapper).
    FnPatchSpec {
        label: "rtas_comp_blas_batch1_0xfe4fb3",
        phase: "P0c-2",
        rva: 0x00fe_4fb3,
        expected: &[0x83, 0xfb, 0x0f],
        action: PatchAction::RawBytes(&[0x83, 0xfb, 0x00]),
    },
    FnPatchSpec {
        label: "rtas_build_0xfe4fca",
        phase: "P0c-2",
        rva: 0x00fe_4fca,
        expected: &[
            0x48, 0x8b, 0x0d, 0xd7, 0xa0, 0x5f, 0x06, 0x89, 0x55, 0x0c, 0x48, 0x89, 0x7d, 0xc0,
            0x48, 0x83, 0xec, 0x20, 0x48, 0x8b, 0x7d, 0xf0, 0x41, 0x89, 0xd8, 0x4d, 0x89, 0xe1,
            0x48, 0x89, 0xfa, 0xc5, 0xf8, 0x77, 0xff, 0x15, 0x96, 0xef, 0x7a, 0x05,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_build_rtas",
            // mov [rbp+0xc], edx; mov [rbp-0x40], rdi; sub rsp, 0x20; mov rdi, [rbp-0x10];
            // test ebx, ebx; je +0x15 (to 0xfe4ff2); mov rcx, rdi; mov rdx, r12;
            // mov r8d, [rdx+0x30]; mov r9, [rdx+0x38]
            prefix: &[
                0x89, 0x55, 0x0c, 0x48, 0x89, 0x7d, 0xc0, 0x48, 0x83, 0xec, 0x20, 0x48, 0x8b,
                0x7d, 0xf0, 0x85, 0xdb, 0x74, 0x15, 0x48, 0x89, 0xf9, 0x4c, 0x89, 0xe2, 0x44,
                0x8b, 0x42, 0x30, 0x4c, 0x8b, 0x4a, 0x38,
            ],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rtas_comp_tlas_nop_rsi_0xfe51e9",
        phase: "P0c-2",
        rva: 0x00fe_51e9,
        expected: &[0x48, 0x8b, 0x35, 0x98, 0xed, 0x7a, 0x05],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "rtas_comp_tlas_batch1_0xfe5207",
        phase: "P0c-2",
        rva: 0x00fe_5207,
        expected: &[0x41, 0x83, 0xf8, 0x10],
        action: PatchAction::RawBytes(&[0x41, 0x83, 0xf8, 0x01]),
    },
    FnPatchSpec {
        label: "rtas_build_0xfe520d",
        phase: "P0c-2",
        rva: 0x00fe_520d,
        expected: &[
            0x48, 0x8b, 0x0d, 0x94, 0x9e, 0x5f, 0x06, 0x48, 0x83, 0xec, 0x20, 0x4c, 0x89, 0xd2,
            0x4d, 0x89, 0xe1, 0xc5, 0xf8, 0x77, 0xff, 0xd6,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_build_rtas",
            // sub rsp, 0x20; mov rcx, r10; mov rdx, r12; xor r8d, r8d; xor r9d, r9d
            prefix: &[
                0x48, 0x83, 0xec, 0x20, 0x4c, 0x89, 0xd1, 0x4c, 0x89, 0xe2, 0x45, 0x31, 0xc0,
                0x45, 0x31, 0xc9,
            ],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rtas_build_0xfe533a",
        phase: "P0c-2",
        rva: 0x00fe_533a,
        expected: &[
            0x48, 0x8b, 0x0d, 0x67, 0x9d, 0x5f, 0x06, 0x48, 0x83, 0xec, 0x20, 0x48, 0x8b, 0x55,
            0xf0, 0x41, 0x89, 0xd8, 0x4d, 0x89, 0xe1, 0xc5, 0xf8, 0x77, 0xff, 0x15, 0x30, 0xec,
            0x7a, 0x05,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_build_rtas",
            // sub rsp, 0x20; mov rcx, [rbp-0x10]; mov rdx, r12; mov r8d, [rdx+0x30]; mov r9, [rdx+0x38]; vzeroupper
            prefix: &[
                0x48, 0x83, 0xec, 0x20, 0x48, 0x8b, 0x4d, 0xf0, 0x4c, 0x89, 0xe2, 0x44, 0x8b,
                0x42, 0x30, 0x4c, 0x8b, 0x4a, 0x38, 0xc5, 0xf8, 0x77,
            ],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rtas_build_0xfe54ec",
        phase: "P0c-2",
        rva: 0x00fe_54ec,
        expected: &[
            0x48, 0x8b, 0x0d, 0xb5, 0x9b, 0x5f, 0x06, 0x48, 0x83, 0xec, 0x20, 0x4c, 0x89, 0xd2,
            0x4d, 0x89, 0xe1, 0xc5, 0xf8, 0x77, 0xff, 0x15, 0x82, 0xea, 0x7a, 0x05,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_build_rtas",
            // sub rsp, 0x20; mov rcx, r10; mov rdx, r12; xor r8d, r8d; xor r9d, r9d; vzeroupper
            prefix: &[
                0x48, 0x83, 0xec, 0x20, 0x4c, 0x89, 0xd1, 0x4c, 0x89, 0xe2, 0x45, 0x31, 0xc0,
                0x45, 0x31, 0xc9, 0xc5, 0xf8, 0x77,
            ],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rtas_gfx_blas_batch1_0x2490273",
        phase: "P0c-2",
        rva: 0x0249_0273,
        expected: &[0x83, 0xfb, 0x0f],
        action: PatchAction::RawBytes(&[0x83, 0xfb, 0x00]),
    },
    FnPatchSpec {
        label: "rtas_build_0x249028a",
        phase: "P0c-2",
        rva: 0x0249_028a,
        expected: &[
            0x48, 0x8b, 0x0d, 0x17, 0xee, 0x14, 0x05, 0x89, 0x55, 0x0c, 0x48, 0x89, 0x7d, 0xc0,
            0x48, 0x83, 0xec, 0x20, 0x48, 0x8b, 0x7d, 0xf0, 0x41, 0x89, 0xd8, 0x4d, 0x89, 0xe1,
            0x48, 0x89, 0xfa, 0xc5, 0xf8, 0x77, 0xff, 0x15, 0xd6, 0x3c, 0x30, 0x04,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_build_rtas",
            prefix: &[
                0x89, 0x55, 0x0c, 0x48, 0x89, 0x7d, 0xc0, 0x48, 0x83, 0xec, 0x20, 0x48, 0x8b,
                0x7d, 0xf0, 0x85, 0xdb, 0x74, 0x15, 0x48, 0x89, 0xf9, 0x4c, 0x89, 0xe2, 0x44,
                0x8b, 0x42, 0x30, 0x4c, 0x8b, 0x4a, 0x38,
            ],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rtas_gfx_tlas_nop_rsi_0x24904a9",
        phase: "P0c-2",
        rva: 0x0249_04a9,
        expected: &[0x48, 0x8b, 0x35, 0xd8, 0x3a, 0x30, 0x04],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "rtas_gfx_tlas_batch1_0x24904c7",
        phase: "P0c-2",
        rva: 0x0249_04c7,
        expected: &[0x41, 0x83, 0xf8, 0x10],
        action: PatchAction::RawBytes(&[0x41, 0x83, 0xf8, 0x01]),
    },
    FnPatchSpec {
        label: "rtas_build_0x24904cd",
        phase: "P0c-2",
        rva: 0x0249_04cd,
        expected: &[
            0x48, 0x8b, 0x0d, 0xd4, 0xeb, 0x14, 0x05, 0x48, 0x83, 0xec, 0x20, 0x4c, 0x89, 0xd2,
            0x4d, 0x89, 0xe1, 0xc5, 0xf8, 0x77, 0xff, 0xd6,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_build_rtas",
            prefix: &[
                0x48, 0x83, 0xec, 0x20, 0x4c, 0x89, 0xd1, 0x4c, 0x89, 0xe2, 0x45, 0x31, 0xc0,
                0x45, 0x31, 0xc9,
            ],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rtas_build_0x24905fa",
        phase: "P0c-2",
        rva: 0x0249_05fa,
        expected: &[
            0x48, 0x8b, 0x0d, 0xa7, 0xea, 0x14, 0x05, 0x48, 0x83, 0xec, 0x20, 0x48, 0x8b, 0x55,
            0xf0, 0x41, 0x89, 0xd8, 0x4d, 0x89, 0xe1, 0xc5, 0xf8, 0x77, 0xff, 0x15, 0x70, 0x39,
            0x30, 0x04,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_build_rtas",
            prefix: &[
                0x48, 0x83, 0xec, 0x20, 0x48, 0x8b, 0x4d, 0xf0, 0x4c, 0x89, 0xe2, 0x44, 0x8b,
                0x42, 0x30, 0x4c, 0x8b, 0x4a, 0x38, 0xc5, 0xf8, 0x77,
            ],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rtas_build_0x24907ac",
        phase: "P0c-2",
        rva: 0x0249_07ac,
        expected: &[
            0x48, 0x8b, 0x0d, 0xf5, 0xe8, 0x14, 0x05, 0x48, 0x83, 0xec, 0x20, 0x4c, 0x89, 0xd2,
            0x4d, 0x89, 0xe1, 0xc5, 0xf8, 0x77, 0xff, 0x15, 0xc2, 0x37, 0x30, 0x04,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_build_rtas",
            prefix: &[
                0x48, 0x83, 0xec, 0x20, 0x4c, 0x89, 0xd1, 0x4c, 0x89, 0xe2, 0x45, 0x31, 0xc0,
                0x45, 0x31, 0xc9, 0xc5, 0xf8, 0x77,
            ],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rtas_copy_0xbd9709",
        phase: "P0c-2",
        rva: 0x00bd_9709,
        expected: &[0xff, 0x15, 0x81, 0xa8, 0xbb, 0x05],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_copy",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rtas_copy_0x2490959",
        phase: "P0c-2",
        rva: 0x0249_0959,
        expected: &[0xff, 0x15, 0x31, 0x36, 0x30, 0x04],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_copy",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rtas_prebuild_0x7595c",
        phase: "P0c-2",
        rva: 0x0007_595c,
        expected: &[0xff, 0x15, 0x36, 0xe6, 0x71, 0x06],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_get_prebuild_info",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rtas_prebuild_0x4ee2b31",
        phase: "P0c-2",
        rva: 0x04ee_2b31,
        expected: &[0xff, 0x15, 0x61, 0x14, 0x8b, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_get_prebuild_info",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rtas_prebuild_0x56ac171",
        phase: "P0c-2",
        rva: 0x056a_c171,
        expected: &[0xff, 0x15, 0x21, 0x7e, 0x0e, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_get_prebuild_info",
            prefix: &[],
            suffix: &[],
        },
    },
    // BD-011: Static prebaked Xbox BVH4 rehydration is dead behind `0x00291a97: je -> jmp`;
    // trap with `ud2` instead of keeping a fake return-0 export.
    FnPatchSpec {
        label: "rtas_rehyd_dead_0xea6d5a",
        phase: "P0c-2",
        rva: 0x00ea_6d5a,
        expected: &[0xff, 0x15, 0x40, 0xd2, 0x8e, 0x05],
        action: PatchAction::RawBytes(&[0x0f, 0x0b, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "rtas_rehyd_dead_0xea6e7c",
        phase: "P0c-2",
        rva: 0x00ea_6e7c,
        expected: &[0xff, 0x15, 0x1e, 0xd1, 0x8e, 0x05],
        action: PatchAction::RawBytes(&[0x0f, 0x0b, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "rtas_rehyd_dead_0x2490b1a",
        phase: "P0c-2",
        rva: 0x0249_0b1a,
        expected: &[0xff, 0x15, 0x80, 0x34, 0x30, 0x04],
        action: PatchAction::RawBytes(&[0x0f, 0x0b, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "rtas_rehyd_dead_0x2490c3c",
        phase: "P0c-2",
        rva: 0x0249_0c3c,
        expected: &[0xff, 0x15, 0x5e, 0x33, 0x30, 0x04],
        action: PatchAction::RawBytes(&[0x0f, 0x0b, 0x90, 0x90, 0x90, 0x90]),
    },
    // BD-011: Xbox-only 64-bit Morton code toggle has no PC DXR 1.1 equivalent -> NOP (6B).
    FnPatchSpec {
        label: "rtas_morton_nop_0x7579c",
        phase: "P0c-2",
        rva: 0x0007_579c,
        expected: &[0xff, 0x15, 0x06, 0xe8, 0x71, 0x06],
        action: PatchAction::RawBytes(&[0x90; 6]),
    },
    FnPatchSpec {
        label: "rtas_morton_nop_0x759eb",
        phase: "P0c-2",
        rva: 0x0007_59eb,
        expected: &[0xff, 0x15, 0xb7, 0xe5, 0x71, 0x06],
        action: PatchAction::RawBytes(&[0x90; 6]),
    },
    FnPatchSpec {
        label: "rtas_morton_nop_0xfe51db",
        phase: "P0c-2",
        rva: 0x00fe_51db,
        expected: &[0xff, 0x15, 0xc7, 0xed, 0x7a, 0x05],
        action: PatchAction::RawBytes(&[0x90; 6]),
    },
    FnPatchSpec {
        label: "rtas_morton_nop_0xfe5576",
        phase: "P0c-2",
        rva: 0x00fe_5576,
        expected: &[0xff, 0x15, 0x2c, 0xea, 0x7a, 0x05],
        action: PatchAction::RawBytes(&[0x90; 6]),
    },
    FnPatchSpec {
        label: "rtas_morton_nop_0x249049b",
        phase: "P0c-2",
        rva: 0x0249_049b,
        expected: &[0xff, 0x15, 0x07, 0x3b, 0x30, 0x04],
        action: PatchAction::RawBytes(&[0x90; 6]),
    },
    FnPatchSpec {
        label: "rtas_morton_nop_0x2490836",
        phase: "P0c-2",
        rva: 0x0249_0836,
        expected: &[0xff, 0x15, 0x6c, 0x37, 0x30, 0x04],
        action: PatchAction::RawBytes(&[0x90; 6]),
    },
    FnPatchSpec {
        label: "rtas_morton_nop_0x56ac119",
        phase: "P0c-2",
        rva: 0x056a_c119,
        expected: &[0xff, 0x15, 0x89, 0x7e, 0x0e, 0x01],
        action: PatchAction::RawBytes(&[0x90; 6]),
    },
    FnPatchSpec {
        label: "rtas_morton_nop_0x56ac18d",
        phase: "P0c-2",
        rva: 0x056a_c18d,
        expected: &[0xff, 0x15, 0x15, 0x7e, 0x0e, 0x01],
        action: PatchAction::RawBytes(&[0x90; 6]),
    },
    // WARP-only: disable RAGE's internal 30s heartbeat thread (`0x02215a20` -> `0x02215a60`);
    // real GPU hardware creates the thread identically.
    FnPatchSpec {
        label: "warp_rage_hang_thread_0x2215a20",
        phase: "P0",
        rva: 0x0221_5a20,
        expected: &[0x48, 0x83, 0xec, 0x38, 0x31, 0xc0],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rage_hang_thread_create",
        },
    },
    // Native PC Display Resolution & CSettings pre-apply (`frame_settings_mgr_apply` `0x01d70c40`):
    // Hooked once right after the untouched 19-byte prologue (`push r15..rbx; sub rsp, 0x718`, keeping
    // `.pdata` unwind `0x67a55e8` bit-exact and RSP 16-byte aligned) at `0x01d70c53` (`mov eax, [rcx+0x850]`,
    // 6B non-RIP-relative, 0 internal branch targets in `0x01d70c40..0x01d70c58`, 1634B before VIrage's
    // `settings:apply-current` check `0x01d712a2..0x01d7139c`). Replaces all 4 caller patches (`0x01eb9b23`,
    // `0x022429ee`, `0x05b56b3b`, `0x02246734`) so `settings:apply-pending` (`0x02246720..0x02246739`)
    // remains 100% vanilla Xbox bytes for VIrage's settings reader.
    FnPatchSpec {
        label: "apply_settings_pre_0x1d70c53",
        phase: "P3.2",
        rva: 0x01d7_0c53,
        expected: &[0x8b, 0x81, 0x50, 0x08, 0x00, 0x00],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_apply_settings",
            // sub rsp, 0x40; mov [rsp+0x20], rcx; mov [rsp+0x28], rdx; mov [rsp+0x30], r8
            prefix: &[
                0x48, 0x83, 0xec, 0x40,
                0x48, 0x89, 0x4c, 0x24, 0x20,
                0x48, 0x89, 0x54, 0x24, 0x28,
                0x4c, 0x89, 0x44, 0x24, 0x30,
            ],
            // mov rcx/rdx/r8, [rsp+...]; add rsp, 0x40; mov eax, dword ptr [rcx + 0x850]
            suffix: &[
                0x48, 0x8b, 0x4c, 0x24, 0x20,
                0x48, 0x8b, 0x54, 0x24, 0x28,
                0x4c, 0x8b, 0x44, 0x24, 0x30,
                0x48, 0x83, 0xc4, 0x40,
                0x8b, 0x81, 0x50, 0x08, 0x00, 0x00,
            ],
            resume_rva: 0x01d7_0c59,
        },
    },
    // Native PC Display Mode Enumeration (`0x05a38910`): replaces Xbox's hardcoded 5-entry 16:9
    // TV mode table (`.rdata 0x0615c0c0..0x0615c100`) with real Win32 display modes + active PC
    // resolution so `CVideoSettings::PopulateSgaInitParams` (`0x01e0fd1e -> 0x05c46eb0`) never
    // snaps 16:10 (2560x1600) / 21:9 / custom resolutions back to 16:9 (2560x1440).
    FnPatchSpec {
        label: "enum_display_modes_0x5a38910",
        phase: "P3.2",
        rva: 0x05a3_8910,
        expected: &[0x55, 0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x18],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_enum_display_modes",
        },
    },
    // Native 1:1 3D Render Scale (`g_taa2_upscaler` `vt+0x48` @ `0x028f1e70`):
    // `mov dword ptr [rcx + 0x90], 0x3f2aaaab` (`2.0f/3.0f`) -> `0x3f800000` (`1.0f`).
    // Locks both `min_scale` (`+0x90`) and `max_scale` (`+0x94`) to `1.0f` by default
    // (or default-OFF `GTA6_DIAG_RENDER_SCALE_PCT=50..99` to exercise T2 dynamic resolution).
    FnPatchSpec {
        label: "taa2_native_1to1_scale_0x28f1e70",
        phase: "P3.2",
        rva: 0x028f_1e70,
        expected: &[0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xce],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_taa2_init_scale",
        },
    },
    // PC Unlocked-FPS Min-dt Floor Fix (`0x02226040` & inlined `0x0a958364` at `0x0222683b..0x022268aa`):
    // Full-EXE RIP-relative scan confirms `0x0222605a` and `0x02226854` are the ONLY two readers of
    // `[0x06849844]` (`1.0 / settings.+0x660`). Redirect both lower-bound loads to RAGE's own built-in
    // `1/3000 s` floor `[0x06847660]` (`0x39aec33e`, written at `0x02226190`). Preserves `[0x07453cc0]=1`
    // update order, `1/15 s` upper clamp (`[0x06159ec0]`), and secondary scale!=1 clamp, while completely
    // decoupling minimum dt from settings `+0x660` so >60 fps never inflates dt or accelerates game time.
    FnPatchSpec {
        label: "fwtimer_min_dt_floor_1_3000_0x222605a",
        phase: "R16-Timing",
        rva: 0x0222_605a,
        expected: &[0xc5, 0xfa, 0x10, 0x25, 0xe2, 0x37, 0x62, 0x04],
        action: PatchAction::RawBytes(&[0xc5, 0xfa, 0x10, 0x25, 0xfe, 0x15, 0x62, 0x04]),
    },
    FnPatchSpec {
        label: "fwtimer_min_dt_floor_1_3000_0x2226854",
        phase: "R16-Timing",
        rva: 0x0222_6854,
        expected: &[0xc5, 0xfa, 0x10, 0x0d, 0xe8, 0x2f, 0x62, 0x04],
        action: PatchAction::RawBytes(&[0xc5, 0xfa, 0x10, 0x0d, 0x04, 0x0e, 0x62, 0x04]),
    },
    // Audio mix thread unlock fix (`0x05267747`: jump to `0x05267c7f` unlock epilogue instead of `0x05267cfb`)
    FnPatchSpec {
        label: "audio_mix_unlock_0x5267747",
        phase: "Plat",
        rva: 0x0526_7747,
        expected: &[0x0f, 0x84, 0xae, 0x05, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x0f, 0x84, 0x32, 0x05, 0x00, 0x00]),
    },

    // =========================================================================
    // Round 56: Native StrandMeshHair Per-Frame Variable-dt Time-Based Solver
    // (Build-Time EXE Patches; restores stock 1x `g_sim_buf`, removes fixed-30 Hz
    //  accumulator & hold frames, replaces linear damping with continuous exp damping)
    // =========================================================================
    // 1. Per-frame `g_inst_buf` (`[0x07c177c0]`) allocated at stock `1x` (`count * 0x150`) +
    //    `begin_frame()` (single-step `k = 1` across `[1/3000, 1/15] s` keeps `M_frame` strictly
    //    aligned with `t = 1.0` `g_pose_buf`, removing 5x SRV expansion).
    FnPatchSpec {
        label: "smh_begin_frame_1x_0xc1e9c5",
        phase: "R56-Hair",
        rva: 0x00c1_e9c5,
        expected: &[0x69, 0xce, 0x50, 0x01, 0x00, 0x00],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_smh_begin_frame",
            prefix: &[0x89, 0xf1], // mov ecx, esi
            suffix: &[0x89, 0xc1], // mov ecx, eax
            resume_rva: 0x00c1_e9cb,
        },
    },
    // 2. Eliminate Xbox 30 Hz 33-frame slow `dt` EMA (`0x0429d505..0x0429d5a5`) and `50 ms` clamp
    //    (`0x0429d5a6`) in `CPedHair::Update` (`0x0429d220`): set `[rdi + 0x1ec] = min(dt_raw, 1/15)`
    //    directly so `0x053d94f0` builds `M_frame.t` over real `dt_raw` (`[rbx+0x1ec] - dt_raw == 0`
    //    for all `>= 15 fps`), eliminating Galilean fictitious forward impulses on high-speed rides.
    FnPatchSpec {
        label: "cped_hair_dt_direct_0x429d505",
        phase: "R56-Hair",
        rva: 0x0429_d505,
        expected: &[
            0xc5, 0xf8, 0x2e, 0x35, 0xf3, 0x99, 0xd2, 0x01, 0x0f, 0x86, 0x93, 0x00, 0x00, 0x00,
            0xf6, 0x87, 0x05, 0x02, 0x00, 0x00, 0x02,
        ],
        action: PatchAction::RawBytes(&[
            0xb8, 0x89, 0x88, 0x88, 0x3d, // mov eax, 0x3d888889 (1.0f / 15.0f)
            0xc5, 0xf9, 0x6e, 0xc0,       // vmovd xmm0, eax
            0xc5, 0xf2, 0x5d, 0xc0,       // vminss xmm0, xmm1, xmm0 (xmm1 == xmm14 == dt_raw)
            0xe9, 0x97, 0x00, 0x00, 0x00, // jmp 0x0429d5ae
            0xcc, 0xcc, 0xcc,
        ]),
    },
    // 3. Align `parent_158[+0x8c]` `f32 -> f16` rounding in `0x051ee350` from truncate-toward-zero
    //    (`imm8 = 3`) to IEEE-754 round-to-nearest-even (`imm8 = 0`), matching `f32_to_f16`.
    FnPatchSpec {
        label: "cped_hair_f16_rne_0x51ee352",
        phase: "R56-Hair",
        rva: 0x051e_e352,
        expected: &[0xc4, 0xe3, 0x79, 0x1d, 0xc8, 0x03],
        action: PatchAction::RawBytes(&[0xc4, 0xe3, 0x79, 0x1d, 0xc8, 0x00]),
    },
    // 4. Synchronize `smh_inst[+0x3c]` (`f16(dt_game)`) when `smh_build_inst` (`0x02bd3820`) takes
    //    Path B (`r12b & 0x80 == 0`, raw render-bone `M_frame` fallback at `0x02bd39a9..0x02bd3b60`).
    FnPatchSpec {
        label: "smh_path_b_dt_sync_0x2bd3b5b",
        phase: "R56-Hair",
        rva: 0x02bd_3b5b,
        expected: &[0xe8, 0x70, 0xaf, 0x4c, 0x02, 0xeb, 0x4c],
        action: PatchAction::PcSmhPathBDtSync,
    },
    // 4. Keep Cut-Preroll iteration count FPS-invariant (`0x04ed92d0`):
    //    `vdivss xmm7, xmm2, xmm1` -> `vdivss xmm7, xmm2, xmm2` (= exact 1.0f, Console-30 parity).
    FnPatchSpec {
        label: "smh_fps_ratio_unity_0x4ed93f6",
        phase: "R56-Hair",
        rva: 0x04ed_93f6,
        expected: &[0xc5, 0xea, 0x5e, 0xf9],
        action: PatchAction::RawBytes(&[0xc5, 0xea, 0x5e, 0xfa]),
    },
    // 5. Replace linear damping `clamp(1 - k*dt, 1e-6, 1)` (`0x04ed93fa..0x04ed946b`) in
    //    `0x04ed92d0` with exact `dt0=1/30`-anchored continuous exponential damping
    //    `clamp(1 - k/30, 1e-6, 1)^(30*dt)` for both `[rdi+0x150]->[rdi+0xa6]` and `[rdi+0x152]->[rdi+0xc4]`.
    FnPatchSpec {
        label: "smh_exp_damping_0x4ed93fa",
        phase: "R56-Hair",
        rva: 0x04ed_93fa,
        expected: &[0xc5, 0xf9, 0x6e, 0xc0, 0xc4, 0xe2, 0x79, 0x13, 0xc0],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_smh_exp_damping",
            prefix: &[0x48, 0x89, 0xf9, 0xc5, 0xf8, 0x28, 0xce], // mov rcx, rdi; vmovaps xmm1, xmm6
            suffix: &[],
            resume_rva: 0x04ed_946b,
        },
    },
    // 6. Worker-job per-instance prep (`0x04ed8d15..0x04ed8d4d`): pass real variable `dt_step`
    //    (or `dt/k` equal split when `dt > 1/30 s`) into `smh_inst[+0x3c]`, run stock `0x04ed92d0`
    //    & `0x04ed9070` (native 1x `g_sim_buf`), write slot 0 (and substep slots 1..=k if `k >= 2`).
    FnPatchSpec {
        label: "smh_prep_instance_0x4ed8d15",
        phase: "R56-Hair",
        rva: 0x04ed_8d15,
        expected: &[
            0x48, 0x89, 0xd9, 0x48, 0x89, 0xfa, 0xe8, 0xb0, 0x05, 0x00, 0x00,
            0x48, 0x89, 0xd9, 0x48, 0x89, 0xfa, 0xe8, 0x45, 0x03, 0x00, 0x00,
            0x8b, 0x87, 0xac, 0x00, 0x00, 0x00, 0x41, 0xb8, 0x50, 0x01, 0x00, 0x00,
            0x48, 0x89, 0xda, 0x48, 0x69, 0xc8, 0x50, 0x01, 0x00, 0x00,
            0x48, 0x03, 0x0d, 0x78, 0xea, 0xd3, 0x02, 0xe8, 0x13, 0x78, 0x06, 0x01,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_smh_prep_instance",
            prefix: &[0x48, 0x89, 0xd9, 0x48, 0x89, 0xfa], // mov rcx, rbx; mov rdx, rdi
            suffix: &[],
        },
    },
    // 7 & 8. Per-frame variable-dt GPU simulation + preroll + native paused orchestrator
    //    (`0x02bd65c4 -> epilogue 0x02bd6fbd`), plus skip redundant standalone `disp2` (`0x03295cbc`).
    FnPatchSpec {
        label: "smh_dispatch_sim_0x2bd65c4",
        phase: "R56-Hair",
        rva: 0x02bd_65c4,
        expected: &[0x44, 0x8b, 0x35, 0x79, 0x11, 0x04, 0x05],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_smh_dispatch_sim",
            prefix: &[0x48, 0x89, 0xf1], // mov rcx, rsi (rage_cl)
            suffix: &[],
            resume_rva: 0x02bd_6fbd,
        },
    },
    FnPatchSpec {
        label: "smh_skip_standalone_disp2_0x3295cbc",
        phase: "R56-Hair",
        rva: 0x0329_5cbc,
        expected: &[0xe8, 0xcf, 0x1d, 0x94, 0xff],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90]),
    },

    // =========================================================================
    // Batch 4: Complete Build-Time Elimination of Xbox `acphal.dll`, `xcrdapi.dll`
    // (`IDStorage*X` fake COM vtables), and `xmem.dll` (`XMem*` attributes/hooks)
    // =========================================================================

    // 1. AcpHal.dll & IAcpHal COM elimination (zero ACP_VTABLE, zero APU_HEAP 32-bit VA table)
    FnPatchSpec {
        label: "acp_shape_alloc_0x43aec4b",
        phase: "Plat",
        rva: 0x043a_ec4b,
        expected: &[
            0x48, 0x8d, 0x0d, 0x7e, 0xac, 0x73, 0x05, 0xc5, 0xf8, 0x57, 0xc0, 0xc7, 0x05, 0x68,
            0xac, 0x73, 0x05, 0x00, 0x00, 0x00, 0x00, 0xc5, 0xf8, 0x11, 0x05, 0x68, 0xac, 0x73,
            0x05, 0x48, 0xc7, 0x05, 0x6d, 0xac, 0x73, 0x05, 0x5e, 0x01, 0x00, 0x00, 0xe8, 0xe8,
            0x14, 0xb9, 0x01,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_heap_alloc",
            prefix: &[
                0xc7, 0x05, 0x73, 0xac, 0x73, 0x05, 0x00, 0x00, 0x00, 0x00, 0xc7, 0x05, 0x81,
                0xac, 0x73, 0x05, 0x5e, 0x01, 0x00, 0x00, 0xb9, 0x00, 0x5e, 0x01, 0x00,
            ],
            suffix: &[0x48, 0x89, 0x05, 0x98, 0xac, 0x73, 0x05, 0x31, 0xc0],
        },
    },
    FnPatchSpec {
        label: "acp_create_connect_0x43aed91",
        phase: "Plat",
        rva: 0x043a_ed91,
        expected: &[
            0x48, 0x8d, 0x0d, 0x20, 0xab, 0x73, 0x05, 0xe8, 0xd3, 0x13, 0xb9, 0x01, 0x85, 0xc0,
            0x0f, 0x88, 0x95, 0x00, 0x00, 0x00, 0x48, 0x8b, 0x0d, 0x0c, 0xab, 0x73, 0x05, 0xba,
            0x00, 0x10, 0x00, 0x00, 0x41, 0xb8, 0x00, 0x10, 0x00, 0x00, 0x48, 0x8b, 0x01, 0xff,
            0x10, 0x85, 0xc0, 0x78, 0x7a,
        ],
        action: PatchAction::RawBytes(&[
            0x31, 0xc0, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
            0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
            0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
            0x90, 0x90, 0x90, 0x90, 0x90,
        ]),
    },
    FnPatchSpec {
        label: "acp_init_submit_0x43aee1f",
        phase: "Plat",
        rva: 0x043a_ee1f,
        expected: &[
            0x4c, 0x8b, 0x11, 0x48, 0x89, 0x44, 0x24, 0x20, 0xc7, 0x44, 0x24, 0x28, 0x00, 0x00,
            0x00, 0x00, 0x41, 0xff, 0x52, 0x10,
        ],
        action: PatchAction::RawBytes(&[
            0x31, 0xc0, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
            0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
        ]),
    },
    FnPatchSpec {
        label: "acp_disconnect_0x43ae845",
        phase: "Plat",
        rva: 0x043a_e845,
        expected: &[
            0x48, 0x8b, 0x0d, 0x6c, 0xb0, 0x73, 0x05, 0x48, 0x8b, 0x01, 0xff, 0x50, 0x08,
        ],
        action: PatchAction::RawBytes(&[0x90; 13]),
    },
    FnPatchSpec {
        label: "acp_release_0x43ae881",
        phase: "Plat",
        rva: 0x043a_e881,
        expected: &[
            0x48, 0x8b, 0x0d, 0x30, 0xb0, 0x73, 0x05, 0x48, 0x8b, 0x01, 0xff, 0x50, 0x28,
        ],
        action: PatchAction::RawBytes(&[0x90; 13]),
    },
    FnPatchSpec {
        label: "acp_submit2_0x78509",
        phase: "Plat",
        rva: 0x0007_8509,
        expected: &[
            0x48, 0x8b, 0x0d, 0xa8, 0x13, 0xa7, 0x09, 0x4c, 0x8b, 0x11, 0x48, 0x89, 0x54, 0x24,
            0x20, 0xba, 0x12, 0x00, 0x00, 0x00, 0x89, 0x44, 0x24, 0x28, 0x41, 0xff, 0x52, 0x10,
        ],
        action: PatchAction::RawBytes(&[0x90; 28]),
    },
    FnPatchSpec {
        label: "acp_submit3_0x92603",
        phase: "Plat",
        rva: 0x0009_2603,
        expected: &[
            0x48, 0x8b, 0x0d, 0xae, 0x72, 0xa5, 0x09, 0x41, 0xff, 0xc0, 0x4c, 0x8b, 0x11, 0x89,
            0x7c, 0x24, 0x28, 0x48, 0x89, 0x44, 0x24, 0x20, 0x41, 0xff, 0x52, 0x10,
        ],
        action: PatchAction::RawBytes(&[0x90; 26]),
    },
    FnPatchSpec {
        label: "acp_submit4_0x43a73ff",
        phase: "Plat",
        rva: 0x043a_73ff,
        expected: &[
            0x48, 0x8b, 0x0d, 0xb2, 0x24, 0x74, 0x05, 0x4c, 0x8b, 0x11, 0x48, 0x89, 0x44, 0x24,
            0x20, 0xc7, 0x44, 0x24, 0x28, 0x00, 0x00, 0x00, 0x00, 0x41, 0xff, 0x52, 0x10,
        ],
        action: PatchAction::RawBytes(&[0x90; 27]),
    },
    FnPatchSpec {
        label: "apu_alloc_wrap_0x43a6110",
        phase: "Plat",
        rva: 0x043a_6110,
        expected: &[0x48, 0x83, 0xec, 0x28, 0x89, 0xd0, 0x44, 0x89, 0x44, 0x24],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_aligned_alloc_out",
        },
    },
    FnPatchSpec {
        label: "apu_free_wrap_0x43aea10",
        phase: "Plat",
        rva: 0x043a_ea10,
        expected: &[0xe9, 0x9b, 0x17, 0xb9, 0x01, 0xcc],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_heap_free",
        },
    },
    // (P0 P-04: removed 7 proven-dead ACP thunks with 0 live callers in patched EXE:
    //  0x05f40160/170/190/1b0/1c0/1d0/1e0; retained 0x05f40180 [live caller 0x043ae899]
    //  and 0x05f401a0 [live caller 0x043ad933].)
    FnPatchSpec {
        label: "acp_thunk_shape_rel_0x5f40180",
        phase: "Plat",
        rva: 0x05f4_0180,
        expected: &[0xff, 0x25, 0xfa, 0x3f, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0),
    },
    FnPatchSpec {
        label: "acp_thunk_apu_create_0x5f401a0",
        phase: "Plat",
        rva: 0x05f4_01a0,
        expected: &[0xff, 0x25, 0xea, 0x3f, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0),
    },

    // 2. XCRDAPI.dll & IDStorage*X COM vtables elimination (direct opaque native handles)
    FnPatchSpec {
        label: "ds_init_0x1d8e4f0",
        phase: "Plat",
        rva: 0x01d8_e4f0,
        expected: &[
            0xe8, 0x8b, 0x1a, 0x1b, 0x04, 0x48, 0x8b, 0x0d, 0x7c, 0x79, 0xb6, 0x05, 0x48, 0x85,
            0xc9, 0x74, 0x04, 0x85, 0xc0, 0x74, 0x08, 0xcc, 0x48, 0x8b, 0x0d, 0x6b, 0x79, 0xb6,
            0x05, 0x48, 0x8b, 0x01, 0xba, 0x00, 0x00, 0x00, 0x02, 0xff, 0x50, 0x40, 0x85, 0xc0,
            0x79, 0x01, 0xcc,
        ],
        action: PatchAction::RawBytes(&[
            0x48, 0xc7, 0x05, 0x7d, 0x79, 0xb6, 0x05, 0x01, 0x00, 0x00, 0x00, 0x31, 0xc0, 0x90,
            0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
            0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
            0x90, 0x90, 0x90,
        ]),
    },
    FnPatchSpec {
        label: "ds_factory_rel_0x28cb1f0",
        phase: "Plat",
        rva: 0x028c_b1f0,
        expected: &[
            0x48, 0x8b, 0x0d, 0x81, 0xac, 0x02, 0x05, 0x48, 0x85, 0xc9, 0x74, 0x0b, 0x48, 0x8b,
            0x01, 0x48, 0x83, 0xc4, 0x28, 0x48, 0xff, 0x60, 0x10,
        ],
        action: PatchAction::RawBytes(&[
            0x48, 0xc7, 0x05, 0x7d, 0xac, 0x02, 0x05, 0x00, 0x00, 0x00, 0x00, 0x90, 0x90, 0x90,
            0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
        ]),
    },
    FnPatchSpec {
        label: "ds_open1_0x28c8c03",
        phase: "Plat",
        rva: 0x028c_8c03,
        expected: &[
            0x48, 0x8b, 0x0d, 0x6e, 0xd2, 0x02, 0x05, 0x4c, 0x8d, 0x05, 0xb7, 0x4e, 0xa3, 0x03,
            0x48, 0x8d, 0x54, 0x24, 0x30, 0x4c, 0x8d, 0x4c, 0x24, 0x28, 0x48, 0x8b, 0x01, 0xff,
            0x50, 0x20,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_ds_open_file",
            prefix: &[0x48, 0x8d, 0x4c, 0x24, 0x30, 0x48, 0x8d, 0x54, 0x24, 0x28],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "ds_open2_0x28c9d41",
        phase: "Plat",
        rva: 0x028c_9d41,
        expected: &[
            0x48, 0x8b, 0x0d, 0x30, 0xc1, 0x02, 0x05, 0x48, 0x89, 0xf2, 0x49, 0x89, 0xf8, 0x49,
            0x89, 0xd9, 0x48, 0x8b, 0x01, 0xff, 0x50, 0x20,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_ds_open_file",
            prefix: &[0x48, 0x89, 0xf1, 0x48, 0x89, 0xda],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "ds_create_status_0x28c9507",
        phase: "Plat",
        rva: 0x028c_9507,
        expected: &[
            0x48, 0x8d, 0x46, 0x30, 0x4c, 0x8d, 0x0d, 0xd6, 0x32, 0xa3, 0x03, 0xba, 0x01, 0x00,
            0x00, 0x00, 0x4d, 0x89, 0xf0, 0x4c, 0x8b, 0x11, 0x48, 0x89, 0x44, 0x24, 0x20, 0x41,
            0xff, 0x52, 0x28,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_ds_create_status",
            prefix: &[0xb9, 0x01, 0x00, 0x00, 0x00],
            suffix: &[0x48, 0x89, 0x46, 0x30],
        },
    },
    FnPatchSpec {
        label: "ds_create_queue_0x28c95ad",
        phase: "Plat",
        rva: 0x028c_95ad,
        expected: &[
            0x48, 0x8b, 0x0d, 0xc4, 0xc8, 0x02, 0x05, 0x66, 0x89, 0x7a, 0x08, 0x4c, 0x89, 0x72,
            0x10, 0x48, 0xc7, 0x42, 0x18, 0x01, 0x00, 0x00, 0x00, 0x48, 0x8b, 0x01, 0xff, 0x50,
            0x50,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_ds_create_queue",
            prefix: &[
                0x66, 0x89, 0x7a, 0x08, 0x4c, 0x89, 0x72, 0x10, 0x48, 0xc7, 0x42, 0x18, 0x01,
                0x00, 0x00, 0x00, 0x48, 0x89, 0xd1, 0x4c, 0x89, 0xca,
            ],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "ds_destroy_status_0x28c9615",
        phase: "Plat",
        rva: 0x028c_9615,
        expected: &[
            0x48, 0x8b, 0x4a, 0x30, 0x48, 0x89, 0xd6, 0x48, 0x8b, 0x01, 0xff, 0x50, 0x10,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_ds_destroy_status",
            prefix: &[0x48, 0x8b, 0x4a, 0x30, 0x48, 0x89, 0xd6],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "ds_destroy_queue_0x28c9630",
        phase: "Plat",
        rva: 0x028c_9630,
        expected: &[0x48, 0x8b, 0x4e, 0x18, 0x48, 0x8b, 0x01, 0xff, 0x50, 0x40],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_ds_destroy_queue",
            prefix: &[0x48, 0x8b, 0x4e, 0x18],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "ds_enq1_0x28c9a04",
        phase: "Plat",
        rva: 0x028c_9a04,
        expected: &[0x48, 0x8b, 0x4e, 0x18, 0x48, 0x8b, 0x01, 0xff, 0x50, 0x18],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_ds_enqueue_read",
            prefix: &[0x48, 0x8b, 0x4e, 0x18],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "ds_enq2_0x4ffd768",
        phase: "Plat",
        rva: 0x04ff_d768,
        expected: &[0x48, 0x8b, 0x4d, 0x18, 0x48, 0x8b, 0x01, 0xff, 0x50, 0x18],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_ds_enqueue_read",
            prefix: &[0x48, 0x8b, 0x4d, 0x18],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "ds_enq3_0x4ffd81b",
        phase: "Plat",
        rva: 0x04ff_d81b,
        expected: &[
            0x48, 0x8b, 0x4d, 0x18, 0x48, 0x8b, 0x01, 0xc5, 0xf8, 0x77, 0xff, 0x50, 0x18,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_ds_enqueue_read",
            prefix: &[0xc5, 0xf8, 0x77, 0x48, 0x8b, 0x4d, 0x18],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "ds_submit_0xe8932",
        phase: "Plat",
        rva: 0x000e_8932,
        expected: &[
            0x48, 0x8b, 0x4e, 0x18, 0x48, 0x8b, 0x56, 0x30, 0x45, 0x31, 0xc0, 0x48, 0x8b, 0x01,
            0xff, 0x50, 0x20, 0xff, 0x46, 0x64, 0x48, 0x8b, 0x4e, 0x18, 0x48, 0x8b, 0x01, 0xff,
            0x50, 0x30,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_ds_submit_and_status",
            prefix: &[0x48, 0x8b, 0x4e, 0x18, 0x48, 0x8b, 0x56, 0x30],
            suffix: &[0xff, 0x46, 0x64],
        },
    },
    FnPatchSpec {
        label: "ds_iscomp1_0xe8978",
        phase: "Plat",
        rva: 0x000e_8978,
        expected: &[
            0x48, 0x8b, 0x4e, 0x30, 0x31, 0xd2, 0x48, 0x8b, 0x01, 0xff, 0x50, 0x18,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_ds_is_complete",
            prefix: &[0x48, 0x8b, 0x4e, 0x30],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "ds_iscomp2_0x4f6583c",
        phase: "Plat",
        rva: 0x04f6_583c,
        expected: &[
            0x48, 0x8b, 0x4e, 0x30, 0x31, 0xd2, 0x31, 0xff, 0x48, 0x8b, 0x01, 0xff, 0x50, 0x18,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_ds_is_complete",
            prefix: &[0x31, 0xff, 0x48, 0x8b, 0x4e, 0x30],
            suffix: &[],
        },
    },
    // (P0 P-04: removed dead `ds_thunk_get_factory_0x5f3ff80` [0x05f3ff80]: sole caller 0x01d8e4f0
    //  was overwritten by `ds_init_0x1d8e4f0`; 0 callers/abs64/rip refs in patched EXE.)

    // 3. xmem.dll elimination (in-EXE direct jumps for __XMemAllocationHooks__,
    //    1-arg pure Windows heap alloc/free, build-time Xbox flag strip for VirtualAlloc)
    FnPatchSpec {
        label: "xmem_alloc_thunk_0x5f3fd90",
        phase: "Plat",
        rva: 0x05f3_fd90,
        expected: &[0xff, 0x25, 0x6a, 0x3c, 0x85, 0x00],
        action: PatchAction::RawBytes(&[0xe9, 0x8b, 0xb6, 0xea, 0xfe, 0xcc]),
    },
    FnPatchSpec {
        label: "xmem_free_thunk_0x5f3fda0",
        phase: "Plat",
        rva: 0x05f3_fda0,
        expected: &[0xff, 0x25, 0x72, 0x3c, 0x85, 0x00],
        action: PatchAction::RawBytes(&[0xe9, 0x1b, 0x91, 0xef, 0xfe, 0xcc]),
    },
    FnPatchSpec {
        label: "xmem_alloc_default_0x4deb540",
        phase: "Plat",
        rva: 0x04de_b540,
        expected: &[0xe9, 0xfb, 0x47, 0x15, 0x01, 0xcc],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_heap_alloc",
        },
    },
    FnPatchSpec {
        label: "xmem_free_default_0x4e38fa0",
        phase: "Plat",
        rva: 0x04e3_8fa0,
        expected: &[0xe9, 0xab, 0x6d, 0x10, 0x01, 0xcc],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_heap_free",
        },
    },
    FnPatchSpec {
        label: "xmem_valloc_thunk_0x5f3fcc0",
        phase: "Plat",
        rva: 0x05f3_fcc0,
        expected: &[
            0xff, 0x25, 0x92, 0x3d, 0x85, 0x00, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
        ],
        action: PatchAction::TailJumpExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_virtual_alloc",
            prefix: &[0x41, 0x81, 0xe0, 0x00, 0x30, 0x00, 0x00],
        },
    },
    FnPatchSpec {
        label: "xmem_wsstats_thunk_0x5f3fcf0",
        phase: "Plat",
        rva: 0x05f3_fcf0,
        expected: &[
            0xff, 0x25, 0x3a, 0x3d, 0x85, 0x00, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
        ],
        action: PatchAction::RawBytes(&[
            0x31, 0xc0, 0x48, 0x89, 0x02, 0x48, 0x89, 0x42, 0x08, 0xff, 0xc0, 0xc3,
        ]),
    },
    FnPatchSpec {
        label: "xmem_phys_alloc_thunk_0x5f3fcd0",
        phase: "Plat",
        rva: 0x05f3_fcd0,
        expected: &[0xff, 0x25, 0x3a, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0),
    },
    FnPatchSpec {
        label: "xmem_phys_map_thunk_0x5f3fce0",
        phase: "Plat",
        rva: 0x05f3_fce0,
        expected: &[0xff, 0x25, 0x5a, 0x3d, 0x85, 0x00],
        action: PatchAction::RawBytes(&[0x48, 0x89, 0xc8, 0xc3, 0xcc, 0xcc]),
    },
    FnPatchSpec {
        label: "xmem_tools_mem_thunk_0x5f3fd00",
        phase: "Plat",
        rva: 0x05f3_fd00,
        expected: &[0xff, 0x25, 0x32, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0),
    },
    // (P0 P-04: removed 4 proven-dead XMem thunks with 0 live callers in patched EXE:
    //  0x05f3fd10/fd20/fd40/fd50; retained 0x05f3fcd0 [live caller 0x02216493],
    //  0x05f3fd00 [live caller 0x02215fd7], and 0x05f3fd70 [live caller 0x0221608e].)
    FnPatchSpec {
        label: "xmem_transfer_thunk_0x5f3fd70",
        phase: "Plat",
        rva: 0x05f3_fd70,
        expected: &[0xff, 0x25, 0xda, 0x3c, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(1),
    },
    // =========================================================================
    // Step 13: Native Windows Input, Audio DSP/Opus & AppNotify (drop 5 Xbox DLLs:
    // gameinput.dll, chad.dll, xapu.dll, api-ms-win-core-psm-appnotify-l1-1-0/1.dll)
    // =========================================================================
    FnPatchSpec {
        label: "appnotify_reg_state1_0x1d10a49",
        phase: "Plat",
        rva: 0x01d1_0a49,
        expected: &[0xff, 0x15, 0xe9, 0x30, 0xa8, 0x04],
        action: PatchAction::RawBytes(&[0x4d, 0x89, 0x00, 0x31, 0xc0, 0x90]),
    },
    FnPatchSpec {
        label: "appnotify_reg_constr_0x1d10a68",
        phase: "Plat",
        rva: 0x01d1_0a68,
        expected: &[0xff, 0x15, 0xe2, 0x30, 0xa8, 0x04],
        action: PatchAction::RawBytes(&[0x4d, 0x89, 0x00, 0x31, 0xc0, 0x90]),
    },
    FnPatchSpec {
        label: "appnotify_unreg_state1_0x22182a0",
        phase: "Plat",
        rva: 0x0221_82a0,
        expected: &[0xff, 0x15, 0x9a, 0xb8, 0x57, 0x04],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "appnotify_unreg_constr_0x22182bd",
        phase: "Plat",
        rva: 0x0221_82bd,
        expected: &[0xff, 0x15, 0x95, 0xb8, 0x57, 0x04],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "appnotify_reg_state2_0x55f666c",
        phase: "Plat",
        rva: 0x055f_666c,
        expected: &[0xff, 0x15, 0xc6, 0xd4, 0x19, 0x01],
        action: PatchAction::RawBytes(&[0x4d, 0x89, 0x00, 0x31, 0xc0, 0x90]),
    },
    FnPatchSpec {
        label: "appnotify_unreg_state2_0x55f679b",
        phase: "Plat",
        rva: 0x055f_679b,
        expected: &[0xff, 0x15, 0x9f, 0xd3, 0x19, 0x01],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "kb_warmup_skip_0x43a0ec4",
        phase: "Plat",
        rva: 0x043a_0ec4,
        expected: &[0xe8, 0xd7, 0x49, 0x58, 0x01],
        action: PatchAction::RawBytes(&[0x90; 5]),
    },
    FnPatchSpec {
        label: "kb_reg_cb_skip_0x43a105d",
        phase: "Plat",
        rva: 0x043a_105d,
        expected: &[
            0xe8, 0x3e, 0x48, 0x58, 0x01, 0x4c, 0x8b, 0x10, 0x48, 0x8d, 0x0d, 0x34, 0x0b, 0x71,
            0x05, 0x31, 0xd2, 0x41, 0xb8, 0x10, 0x00, 0x00, 0x00, 0x41, 0xb9, 0x01, 0x00, 0x00,
            0x00, 0x48, 0xc7, 0x44, 0x24, 0x28, 0x00, 0x00, 0x00, 0x00, 0xc7, 0x44, 0x24, 0x20,
            0x02, 0x00, 0x00, 0x00, 0x48, 0x89, 0x4c, 0x24, 0x38, 0x48, 0x8d, 0x0d, 0x39, 0x01,
            0x00, 0x00, 0x48, 0x89, 0x4c, 0x24, 0x30, 0x48, 0x89, 0xc1, 0x41, 0xff, 0x52, 0x48,
        ],
        action: PatchAction::RawBytes(&[0x90; 70]),
    },
    FnPatchSpec {
        label: "kb_unreg_cb_skip_0x43a1bb3",
        phase: "Plat",
        rva: 0x043a_1bb3,
        expected: &[
            0xe8, 0xe8, 0x3c, 0x58, 0x01, 0x48, 0x8b, 0x15, 0xe1, 0xff, 0x70, 0x05, 0x4c, 0x8b,
            0x08, 0x48, 0x89, 0xc1, 0x49, 0xc7, 0xc0, 0xff, 0xff, 0xff, 0xff, 0x41, 0xff, 0x51,
            0x68,
        ],
        action: PatchAction::RawBytes(&[0x90; 29]),
    },
    FnPatchSpec {
        label: "kb_update_native_0x43a1c30",
        phase: "Plat",
        rva: 0x043a_1c30,
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81,
            0xec, 0x48,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kb_update",
        },
    },
    FnPatchSpec {
        label: "kbm_action_eval_0x41cb948",
        phase: "Plat",
        rva: 0x041c_b948,
        expected: &[0xe8, 0xd3, 0xf2, 0x27, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_eval_and_commit",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_cam_orbit_look_0x420a142",
        phase: "Plat",
        rva: 0x0420_a142,
        expected: &[0xe8, 0x89, 0x42, 0xc4, 0xfc],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_camera_look_update",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_cam_fp_look_0x3220cd3",
        phase: "Plat",
        rva: 0x0322_0cd3,
        expected: &[0xe8, 0xf8, 0xd6, 0xc2, 0xfd],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_camera_look_update",
            prefix: &[],
            suffix: &[],
        },
    },
    // Native Windows PC always has keyboard & mouse: disable Xbox TCR "Controller Disconnected"
    // modal/freeze (`0x02234800(uint32_t* out_hash)` -> `*out_hash = 0; ret`) so controller-free
    // KBM gameplay runs natively while `ioPad` stays genuinely disconnected.
    FnPatchSpec {
        label: "kbm_no_pad_disconnect_modal_0x2234800",
        phase: "Plat",
        rva: 0x0223_4800,
        expected: &[0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xce],
        action: PatchAction::RawBytes(&[0xc7, 0x01, 0x00, 0x00, 0x00, 0x00, 0xc3, 0x90]),
    },
    // 0439e093 still registers the original destructor. Its 0439e787 test skips
    // Release for the null singleton (0439e0da); no PC path calls 059258a0.
    FnPatchSpec {
        label: "pad_mgr_init_native_0x592582c",
        phase: "Plat",
        rva: 0x0592_582c,
        expected: &[
            0xe8, 0x6f, 0x00, 0x00, 0x00, 0x4c, 0x8b, 0x10, 0x48, 0x8d, 0x8e, 0x58, 0x05, 0x00,
            0x00, 0x31, 0xd2, 0x41, 0xb8, 0x00, 0x00, 0x04, 0x00, 0x41, 0xb9, 0x01, 0x00, 0x00,
            0x00, 0x48, 0x89, 0x74, 0x24, 0x28, 0xc7, 0x44, 0x24, 0x20, 0x02, 0x00, 0x00, 0x00,
            0x48, 0x89, 0x4c, 0x24, 0x38, 0x48, 0x8d, 0x0d, 0x5e, 0xc4, 0x8e, 0xfc, 0x48, 0x89,
            0x4c, 0x24, 0x30, 0x48, 0x89, 0xc1, 0x41, 0xff, 0x52, 0x48,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_pad_mgr_init",
            prefix: &[0x48, 0x89, 0xf1],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "pad_mgr_dtor_skip_0x2211018",
        phase: "Plat",
        rva: 0x0221_1018,
        expected: &[
            0xe8, 0x83, 0x48, 0x71, 0x03, 0x48, 0x8b, 0x96, 0x58, 0x05, 0x00, 0x00, 0x4c, 0x8b,
            0x08, 0x41, 0xb8, 0x88, 0x13, 0x00, 0x00, 0x48, 0x89, 0xc1, 0x41, 0xff, 0x51, 0x68,
        ],
        action: PatchAction::RawBytes(&[0x90; 28]),
    },
    // Both rumble sites, family and collection below replace all four callers
    // of 02212730, the sole caller of the original device lookup at 02212780.
    FnPatchSpec {
        label: "pad_check_active_0x6aece0",
        phase: "Plat",
        rva: 0x006a_ece0,
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83,
            0xec, 0x78,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_pad_check_active",
        },
    },
    FnPatchSpec {
        label: "pad_poll_state_0x7a4228",
        phase: "Plat",
        rva: 0x007a_4228,
        expected: &[
            0x48, 0x89, 0xd9, 0x4c, 0x89, 0xf2, 0xe8, 0x0d, 0xd9, 0xa6, 0x01, 0x4c, 0x8b, 0x64,
            0x24, 0x28, 0x4d, 0x85, 0xe4, 0x74, 0x7f, 0xc5, 0xf8, 0x11, 0x7c, 0x24, 0x3c, 0xc5,
            0xf8, 0x29, 0x7c, 0x24, 0x30, 0x4c, 0x89, 0xe1, 0x48, 0x8d, 0x54, 0x24, 0x30, 0x49,
            0x8b, 0x04, 0x24, 0xff, 0x90, 0xb0, 0x00, 0x00, 0x00,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_pad_poll_state",
            prefix: &[
                0xc5, 0xf8, 0x11, 0x7c, 0x24, 0x3c, 0xc5, 0xf8, 0x29, 0x7c, 0x24, 0x30, 0x48, 0x89,
                0xd9, 0x48, 0x8d, 0x54, 0x24, 0x30,
            ],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "pad_poll_rel_skip_0x7a42b2",
        phase: "Plat",
        rva: 0x007a_42b2,
        expected: &[0x49, 0x8b, 0x04, 0x24, 0x4c, 0x89, 0xe1, 0xff, 0x50, 0x10],
        action: PatchAction::RawBytes(&[0x90; 10]),
    },
    FnPatchSpec {
        label: "pad_family_xbox_0x298f7f",
        phase: "Plat",
        rva: 0x0029_8f7f,
        expected: &[
            0x48, 0x89, 0xf1, 0x48, 0x89, 0xfa, 0xe8, 0xa6, 0x97, 0xf7, 0x01, 0x48, 0x8b, 0x5c,
            0x24, 0x28, 0x48, 0x85, 0xdb, 0x74, 0x17, 0x48, 0x8b, 0x03, 0x48, 0x89, 0xd9, 0xff,
            0x50, 0x18, 0x48, 0x85, 0xc0, 0x75, 0x6a, 0x48, 0x8b, 0x03, 0x48, 0x89, 0xd9, 0xff,
            0x50, 0x10,
        ],
        action: PatchAction::RawBytes(&[
            0xbd, 0x04, 0x00, 0x00, 0x00, 0xeb, 0x2f, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
            0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
            0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
            0x90, 0x90,
        ]),
    },
    FnPatchSpec {
        label: "pad_collect_valid_0x2990cd",
        phase: "Plat",
        rva: 0x0029_90cd,
        expected: &[
            0x48, 0x89, 0xd1, 0x48, 0x89, 0xf2, 0x4c, 0x89, 0xc7, 0xe8, 0x55, 0x96, 0xf7, 0x01,
            0x4c, 0x8b, 0x74, 0x24, 0x28, 0x4d, 0x85, 0xf6, 0x74, 0x23, 0x49, 0x8b, 0x06, 0x4c,
            0x89, 0xf1, 0xff, 0x50, 0x18, 0xf6, 0x40, 0x6a, 0x04, 0x74, 0x0b, 0x48, 0x89, 0xf9,
            0x48, 0x89, 0xda, 0xe8, 0xb1, 0x85, 0xf7, 0x01, 0x49, 0x8b, 0x06, 0x4c, 0x89, 0xf1,
            0xff, 0x50, 0x10,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_pad_collect_if_valid",
            prefix: &[0x4c, 0x89, 0xc7, 0x48, 0x89, 0xd9, 0x4c, 0x89, 0xc2],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "pad_rumble1_0x53997e",
        phase: "Plat",
        rva: 0x0053_997e,
        expected: &[
            0x48, 0x89, 0xf1, 0x48, 0x89, 0xfa, 0xe8, 0xa7, 0x8d, 0xcd, 0x01, 0x4c, 0x8b, 0x74,
            0x24, 0x28, 0x48, 0x89, 0xda, 0x49, 0x8b, 0x06, 0x4c, 0x89, 0xf1, 0xff, 0x50, 0x50,
            0x49, 0x8b, 0x06, 0x4c, 0x89, 0xf1, 0xff, 0x50, 0x10,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_pad_set_rumble",
            prefix: &[0x48, 0x89, 0xf1, 0x48, 0x89, 0xda],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "pad_rumble2_0x7a4606",
        phase: "Plat",
        rva: 0x007a_4606,
        expected: &[
            0x48, 0x89, 0xf9, 0x48, 0x89, 0xda, 0xe8, 0x1f, 0xe1, 0xa6, 0x01, 0x4c, 0x8b, 0x7c,
            0x24, 0x28, 0x4c, 0x89, 0xf2, 0x49, 0x8b, 0x07, 0x4c, 0x89, 0xf9, 0xff, 0x50, 0x50,
            0x49, 0x8b, 0x07, 0x4c, 0x89, 0xf9, 0xff, 0x50, 0x10,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_pad_set_rumble",
            prefix: &[0x48, 0x89, 0xf9, 0x4c, 0x89, 0xf2],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dsp_init_native_0x5b52600",
        phase: "Plat",
        rva: 0x05b5_2600,
        expected: &[
            0x48, 0x83, 0xec, 0x38, 0x41, 0x89, 0xd0, 0x48, 0x8d, 0x81, 0x88, 0x04, 0x00, 0x00,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_dsp_init",
        },
    },
    FnPatchSpec {
        label: "dsp_shut_native_0x43aea00",
        phase: "Plat",
        rva: 0x043a_ea00,
        expected: &[0xe9, 0x1b, 0x15, 0xb9, 0x01, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_dsp_shutdown",
        },
    },
    FnPatchSpec {
        label: "dsp_act_native_0x11d4750",
        phase: "Plat",
        rva: 0x011d_4750,
        expected: &[
            0x48, 0x83, 0xec, 0x28, 0x4c, 0x89, 0xc0, 0x4d, 0x89, 0xc8, 0x49, 0x89, 0xc1,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_dsp_activate",
        },
    },
    FnPatchSpec {
        label: "dsp_deact_native_0x1166020",
        phase: "Plat",
        rva: 0x0116_6020,
        expected: &[0xe9, 0xeb, 0x9e, 0xdd, 0x04, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_dsp_deactivate",
        },
    },
    FnPatchSpec {
        label: "dsp_sub_native_0x4e5b200",
        phase: "Plat",
        rva: 0x04e5_b200,
        expected: &[
            0x48, 0x83, 0xec, 0x28, 0x48, 0x89, 0xc8, 0x48, 0x89, 0xd1, 0x48, 0x89, 0xc2,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_dsp_submit",
        },
    },
    FnPatchSpec {
        label: "opus_init_native_0x43aee50",
        phase: "Plat",
        rva: 0x043a_ee50,
        expected: &[
            0x48, 0x83, 0xec, 0x28, 0x48, 0x8d, 0x0d, 0x35, 0xaa, 0x73, 0x05, 0x48, 0x8d, 0x15,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_opus_init",
        },
    },
    FnPatchSpec {
        label: "opus_shut_native_0x43ae920",
        phase: "Plat",
        rva: 0x043a_e920,
        expected: &[
            0x48, 0x83, 0xec, 0x28, 0x48, 0x8b, 0x0d, 0x35, 0xa0, 0x73, 0x05, 0x48, 0x85, 0xc9,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_opus_shutdown",
        },
    },
    FnPatchSpec {
        label: "opus_poll_noop_0x4eaa840",
        phase: "Plat",
        rva: 0x04ea_a840,
        expected: &[
            0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x78, 0x48, 0x8b, 0x0d, 0x10, 0xe1,
        ],
        action: PatchAction::InlineRet,
    },
    FnPatchSpec {
        label: "opus_open_native_0x4ee9945",
        phase: "Plat",
        rva: 0x04ee_9945,
        expected: &[
            0x48, 0x8b, 0x0d, 0x14, 0xf0, 0xbf, 0x04, 0xc5, 0xf8, 0x57, 0xc0, 0x48, 0x8d, 0x54,
            0x24, 0x30, 0x45, 0x31, 0xc0, 0xc5, 0xfc, 0x11, 0x42, 0x18, 0xc5, 0xfc, 0x11, 0x42,
            0x0c, 0xc7, 0x02, 0x01, 0x00, 0x00, 0x00, 0x89, 0x42, 0x04, 0xc7, 0x42, 0x08, 0x00,
            0x00, 0x00, 0x00, 0x89, 0x72, 0x18, 0xc5, 0xf8, 0x77, 0xe8, 0xc3, 0x67, 0x05, 0x01,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_opus_open_stream",
            prefix: &[0x89, 0xc1, 0x89, 0xf2],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "opus_reset_native_0x48390",
        phase: "Plat",
        rva: 0x0004_8390,
        expected: &[
            0x56, 0x48, 0x83, 0xec, 0x60, 0xc5, 0xf8, 0x57, 0xc0, 0x48, 0x8d, 0x54, 0x24, 0x20,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_opus_reset_stream",
        },
    },
    FnPatchSpec {
        label: "opus_close_native_0x4f20900",
        phase: "Plat",
        rva: 0x04f2_0900,
        expected: &[
            0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0x8d, 0x54, 0x24, 0x28, 0x48, 0x89, 0xce, 0x45,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_opus_close_stream",
        },
    },
    FnPatchSpec {
        label: "opus_decode_native_0x4f20ad0",
        phase: "Plat",
        rva: 0x04f2_0ad0,
        expected: &[
            0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x60, 0x48, 0x63, 0x41, 0x14, 0x48, 0x8d, 0x1d,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_opus_decode_packet",
        },
    },
    // =========================================================================
    // Pure Windows Native XMA2 Decoder (`audDecoderXma2`, format == 5, vehicle
    // engine granular synthesis). Replaces the 6 Xbox AcpHal-backed methods at
    // build time using Windows OS built-in `WMADMOD.DLL` (0 AcpHal / 0 APU_HEAP).
    // =========================================================================
    FnPatchSpec {
        label: "xma2_init_0x78f00",
        phase: "Plat",
        rva: 0x0007_8f00,
        expected: &[
            0x31, 0xc0, 0x89, 0x51, 0x08, 0x48, 0x89, 0x81, 0x0c, 0x20, 0x00, 0x00, 0xc7, 0x81,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_xma2_init",
        },
    },
    FnPatchSpec {
        label: "xma2_shutdown_0x92580",
        phase: "Plat",
        rva: 0x0009_2580,
        expected: &[
            0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xce, 0x8b, 0x89, 0x68, 0x1f, 0x00, 0x00,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_xma2_shutdown",
        },
    },
    FnPatchSpec {
        label: "xma2_submit_0x785d0",
        phase: "Plat",
        rva: 0x0007_85d0,
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_xma2_submit_packet",
        },
    },
    FnPatchSpec {
        label: "xma2_update_0x78120",
        phase: "Plat",
        rva: 0x0007_8120,
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_xma2_update",
        },
    },
    FnPatchSpec {
        label: "xma2_abort_0x50f2ae0",
        phase: "Plat",
        rva: 0x050f_2ae0,
        expected: &[
            0x56, 0x48, 0x83, 0xec, 0x20, 0x8b, 0x81, 0x68, 0x1f, 0x00, 0x00, 0x85, 0xc0, 0x79,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_xma2_abort",
        },
    },
    FnPatchSpec {
        label: "xma2_clear_0x4ee89e0",
        phase: "Plat",
        rva: 0x04ee_89e0,
        expected: &[
            0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xce, 0x48, 0x83, 0xc1, 0x10, 0xe8, 0x8f,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_xma2_clear_buffer",
        },
    },
    // =========================================================================
    // Offline HTTP client (`libHttpClient.GDK.dll` — honest offline ERROR_NETWORK_UNREACHABLE
    // `0x800704CF` at HCInitialize and all HC entry points; zero fake S_OK / zero fake 0x2001 handle)
    // =========================================================================
    FnPatchSpec {
        label: "hc_trace_set_etw_0x5f400d0",
        phase: "Plat",
        rva: 0x05f4_00d0,
        expected: &[0xff, 0x25, 0x42, 0x40, 0x85, 0x00],
        action: PatchAction::InlineRet,
    },
    FnPatchSpec {
        label: "hc_trace_msg_0x5f400e0",
        phase: "Plat",
        rva: 0x05f4_00e0,
        expected: &[0xff, 0x25, 0x2a, 0x40, 0x85, 0x00],
        action: PatchAction::InlineRet,
    },
    FnPatchSpec {
        label: "hc_initialize_0x5f400f0",
        phase: "Plat",
        rva: 0x05f4_00f0,
        expected: &[0xff, 0x25, 0x0a, 0x40, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_cleanup_async_0x5f40100",
        phase: "Plat",
        rva: 0x05f4_0100,
        expected: &[0xff, 0x25, 0xea, 0x3e, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_get_trace_lvl_0x5f401f0",
        phase: "Plat",
        rva: 0x05f4_01f0,
        expected: &[0xff, 0x25, 0x12, 0x3f, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_call_create_0x5f40200",
        phase: "Plat",
        rva: 0x05f4_0200,
        expected: &[0xff, 0x25, 0xfa, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_perform_async_0x5f40210",
        phase: "Plat",
        rva: 0x05f4_0210,
        expected: &[0xff, 0x25, 0x02, 0x3e, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_dup_handle_0x5f40220",
        phase: "Plat",
        rva: 0x05f4_0220,
        expected: &[0xff, 0x25, 0xe2, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0),
    },
    FnPatchSpec {
        label: "hc_close_handle_0x5f40230",
        phase: "Plat",
        rva: 0x05f4_0230,
        expected: &[0xff, 0x25, 0xc2, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_set_tracing_0x5f40240",
        phase: "Plat",
        rva: 0x05f4_0240,
        expected: &[0xff, 0x25, 0xb2, 0x3e, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_get_req_url_0x5f40250",
        phase: "Plat",
        rva: 0x05f4_0250,
        expected: &[0xff, 0x25, 0xba, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_req_set_url_0x5f40260",
        phase: "Plat",
        rva: 0x05f4_0260,
        expected: &[0xff, 0x25, 0x42, 0x3e, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_req_set_body_b_0x5f40270",
        phase: "Plat",
        rva: 0x05f4_0270,
        expected: &[0xff, 0x25, 0xfa, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_req_set_body_s_0x5f40280",
        phase: "Plat",
        rva: 0x05f4_0280,
        expected: &[0xff, 0x25, 0xf2, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_req_set_hdr_0x5f40290",
        phase: "Plat",
        rva: 0x05f4_0290,
        expected: &[0xff, 0x25, 0xd2, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_req_set_retry_0x5f402a0",
        phase: "Plat",
        rva: 0x05f4_02a0,
        expected: &[0xff, 0x25, 0xda, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_req_set_rcid_0x5f402b0",
        phase: "Plat",
        rva: 0x05f4_02b0,
        expected: &[0xff, 0x25, 0xd2, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_req_set_tout_0x5f402c0",
        phase: "Plat",
        rva: 0x05f4_02c0,
        expected: &[0xff, 0x25, 0xd2, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_req_set_rdelay_0x5f402d0",
        phase: "Plat",
        rva: 0x05f4_02d0,
        expected: &[0xff, 0x25, 0xba, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_req_set_twin_0x5f402e0",
        phase: "Plat",
        rva: 0x05f4_02e0,
        expected: &[0xff, 0x25, 0xba, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_resp_get_str_0x5f402f0",
        phase: "Plat",
        rva: 0x05f4_02f0,
        expected: &[0xff, 0x25, 0xf2, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_resp_get_bsz_0x5f40300",
        phase: "Plat",
        rva: 0x05f4_0300,
        expected: &[0xff, 0x25, 0xda, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_resp_get_body_0x5f40310",
        phase: "Plat",
        rva: 0x05f4_0310,
        expected: &[0xff, 0x25, 0xc2, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_resp_get_code_0x5f40320",
        phase: "Plat",
        rva: 0x05f4_0320,
        expected: &[0xff, 0x25, 0xca, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_resp_get_nerr_0x5f40330",
        phase: "Plat",
        rva: 0x05f4_0330,
        expected: &[0xff, 0x25, 0x8a, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_resp_get_pmsg_0x5f40340",
        phase: "Plat",
        rva: 0x05f4_0340,
        expected: &[0xff, 0x25, 0x8a, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_resp_get_hdr_0x5f40350",
        phase: "Plat",
        rva: 0x05f4_0350,
        expected: &[0xff, 0x25, 0x5a, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_resp_get_nhdr_0x5f40360",
        phase: "Plat",
        rva: 0x05f4_0360,
        expected: &[0xff, 0x25, 0x62, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_resp_get_hdri_0x5f40370",
        phase: "Plat",
        rva: 0x05f4_0370,
        expected: &[0xff, 0x25, 0x42, 0x3d, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_req_get_url_0x5f40380",
        phase: "Plat",
        rva: 0x05f4_0380,
        expected: &[0xff, 0x25, 0xda, 0x3c, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_req_get_body_0x5f40390",
        phase: "Plat",
        rva: 0x05f4_0390,
        expected: &[0xff, 0x25, 0x9a, 0x3c, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_req_get_nhdr_0x5f403a0",
        phase: "Plat",
        rva: 0x05f4_03a0,
        expected: &[0xff, 0x25, 0x82, 0x3c, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_req_get_hdri_0x5f403b0",
        phase: "Plat",
        rva: 0x05f4_03b0,
        expected: &[0xff, 0x25, 0x6a, 0x3c, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_req_get_retry_0x5f403c0",
        phase: "Plat",
        rva: 0x05f4_03c0,
        expected: &[0xff, 0x25, 0x72, 0x3c, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_req_get_rcid_0x5f403d0",
        phase: "Plat",
        rva: 0x05f4_03d0,
        expected: &[0xff, 0x25, 0x6a, 0x3c, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_req_get_tout_0x5f403e0",
        phase: "Plat",
        rva: 0x05f4_03e0,
        expected: &[0xff, 0x25, 0x6a, 0x3c, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_req_get_rdelay_0x5f403f0",
        phase: "Plat",
        rva: 0x05f4_03f0,
        expected: &[0xff, 0x25, 0x52, 0x3c, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },
    FnPatchSpec {
        label: "hc_req_get_twin_0x5f40400",
        phase: "Plat",
        rva: 0x05f4_0400,
        expected: &[0xff, 0x25, 0x52, 0x3c, 0x85, 0x00],
        action: PatchAction::ReturnConstU32(0x8007_04CF),
    },

    // =========================================================================
    // Step 14A: VirtualFree `< 128 GiB` XMem commit-bitmap tracking (16 active sites)
    // =========================================================================
    FnPatchSpec {
        label: "vfree_wrap_0x22163c0",
        phase: "Plat",
        rva: 0x0221_63c0,
        expected: &[0x41, 0xb8, 0x00, 0x80, 0x00, 0x00, 0x48, 0xff, 0x25, 0xa3, 0xd6, 0x57, 0x04],
        action: PatchAction::TailJumpExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_virtual_free",
            prefix: &[0x41, 0xb8, 0x00, 0x80, 0x00, 0x00],
        },
    },
    FnPatchSpec {
        label: "vfree_0x221a948",
        phase: "Plat",
        rva: 0x0221_a948,
        expected: &[0xff, 0x15, 0x22, 0x91, 0x57, 0x04],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_virtual_free", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vfree_0x221a970",
        phase: "Plat",
        rva: 0x0221_a970,
        expected: &[0xff, 0x15, 0xfa, 0x90, 0x57, 0x04],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_virtual_free", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vfree_0x221a998",
        phase: "Plat",
        rva: 0x0221_a998,
        expected: &[0xff, 0x15, 0xd2, 0x90, 0x57, 0x04],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_virtual_free", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vfree_0x221a9c0",
        phase: "Plat",
        rva: 0x0221_a9c0,
        expected: &[0xff, 0x15, 0xaa, 0x90, 0x57, 0x04],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_virtual_free", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vfree_0x221a9e8",
        phase: "Plat",
        rva: 0x0221_a9e8,
        expected: &[0xff, 0x15, 0x82, 0x90, 0x57, 0x04],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_virtual_free", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vfree_0x221aa10",
        phase: "Plat",
        rva: 0x0221_aa10,
        expected: &[0xff, 0x15, 0x5a, 0x90, 0x57, 0x04],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_virtual_free", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vfree_0x221aa38",
        phase: "Plat",
        rva: 0x0221_aa38,
        expected: &[0xff, 0x15, 0x32, 0x90, 0x57, 0x04],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_virtual_free", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vfree_0x221aa60",
        phase: "Plat",
        rva: 0x0221_aa60,
        expected: &[0xff, 0x15, 0x0a, 0x90, 0x57, 0x04],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_virtual_free", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vfree_0x221aa8e",
        phase: "Plat",
        rva: 0x0221_aa8e,
        expected: &[0xff, 0x15, 0xdc, 0x8f, 0x57, 0x04],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_virtual_free", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vfree_0x247382d",
        phase: "Plat",
        rva: 0x0247_382d,
        expected: &[0xff, 0x15, 0x3d, 0x02, 0x32, 0x04],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_virtual_free", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vfree_0x248be0f",
        phase: "Plat",
        rva: 0x0248_be0f,
        expected: &[0xff, 0x15, 0x5b, 0x7c, 0x30, 0x04],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_virtual_free", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vfree_0x28b7ace",
        phase: "Plat",
        rva: 0x028b_7ace,
        expected: &[0xff, 0x15, 0x9c, 0xbf, 0xed, 0x03],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_virtual_free", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vfree_0x3e1a8c8",
        phase: "Plat",
        rva: 0x03e1_a8c8,
        expected: &[0xff, 0x15, 0xa2, 0x91, 0x97, 0x02],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_virtual_free", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vfree_0x3e1a8de",
        phase: "Plat",
        rva: 0x03e1_a8de,
        expected: &[0xff, 0x15, 0x8c, 0x91, 0x97, 0x02],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_virtual_free", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vfree_0x4fb0500",
        phase: "Plat",
        rva: 0x04fb_0500,
        expected: &[0xff, 0x15, 0x6a, 0x35, 0x7e, 0x01],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_virtual_free", prefix: &[], suffix: &[] },
    },

    // =========================================================================
    // Step 14B: Drop Bink2Scarlett.dll (43 sites -> native WMF gta6_pc_video_*)
    // =========================================================================
    FnPatchSpec {
        label: "vid_close1_0x442e8f5",
        phase: "Plat",
        rva: 0x0442_e8f5,
        expected: &[0xff, 0x15, 0xc5, 0x58, 0x36, 0x02],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_close", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_close2_0x442ec52",
        phase: "Plat",
        rva: 0x0442_ec52,
        expected: &[0xff, 0x15, 0x68, 0x55, 0x36, 0x02],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_close", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_doframe_0x2ef309",
        phase: "Plat",
        rva: 0x002e_f309,
        expected: &[0xff, 0x15, 0xb9, 0x4e, 0x4a, 0x06],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_do_frame", prefix: &[], suffix: &[] },
    },
    // These four RAGE movie branches pair DoFrameAsyncMulti with an
    // unconditional infinite wait. Decode the frame synchronously on this job.
    FnPatchSpec {
        label: "movie_decode_loop_0x2ef1f6",
        phase: "Plat",
        rva: 0x002ef1f6,
        expected: &[0x44, 0x8b, 0x46, 0x18, 0x48, 0x8b, 0x4e, 0x50, 0x48, 0x89, 0xfa, 0x41, 0xff, 0xd6, 0x48, 0x8b, 0x4e, 0x50, 0xba, 0xff, 0xff, 0xff, 0xff, 0x41, 0xff, 0xd7],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_do_frame", prefix: &[0x48, 0x8b, 0x4e, 0x50], suffix: &[] },
    },
    FnPatchSpec {
        label: "movie_decode_step_0x2ef259",
        phase: "Plat",
        rva: 0x002ef259,
        expected: &[0x44, 0x8b, 0x46, 0x18, 0x48, 0x8b, 0x4e, 0x50, 0x48, 0x8d, 0x56, 0x08, 0xff, 0x15, 0x65, 0x4f, 0x4a, 0x06, 0x48, 0x8b, 0x4e, 0x50, 0xba, 0xff, 0xff, 0xff, 0xff, 0xff, 0x15, 0x5e, 0x4f, 0x4a, 0x06],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_do_frame", prefix: &[0x48, 0x8b, 0x4e, 0x50], suffix: &[] },
    },
    FnPatchSpec {
        label: "movie_decode_seek_0x2ef2b8",
        phase: "Plat",
        rva: 0x002ef2b8,
        expected: &[0x44, 0x8b, 0x46, 0x18, 0x48, 0x8b, 0x4e, 0x50, 0x48, 0x89, 0xda, 0x41, 0xff, 0xd7, 0x48, 0x8b, 0x4e, 0x50, 0xba, 0xff, 0xff, 0xff, 0xff, 0x41, 0xff, 0xd4],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_do_frame", prefix: &[0x48, 0x8b, 0x4e, 0x50], suffix: &[] },
    },
    FnPatchSpec {
        label: "movie_decode_first_0x2ef3b2",
        phase: "Plat",
        rva: 0x002ef3b2,
        expected: &[0x44, 0x8b, 0x46, 0x18, 0x48, 0x8b, 0x4e, 0x50, 0x48, 0x8d, 0x56, 0x08, 0xff, 0x15, 0x0c, 0x4e, 0x4a, 0x06, 0x48, 0x8b, 0x4e, 0x50, 0xba, 0xff, 0xff, 0xff, 0xff, 0xff, 0x15, 0x05, 0x4e, 0x4a, 0x06],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_do_frame", prefix: &[0x48, 0x8b, 0x4e, 0x50], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_freeglob_0x442fdff",
        phase: "Plat",
        rva: 0x0442_fdff,
        expected: &[0xff, 0x15, 0xdb, 0x43, 0x36, 0x02],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "vid_fbinfo1_0x199f066",
        phase: "Plat",
        rva: 0x0199_f066,
        expected: &[0xff, 0x15, 0x7c, 0x51, 0xdf, 0x04],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_get_buffers_info", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_fbinfo2_0x20eedaa",
        phase: "Plat",
        rva: 0x020e_edaa,
        expected: &[0xff, 0x15, 0x38, 0x54, 0x6a, 0x04],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_get_buffers_info", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_fbinfo3_0x442ebfc",
        phase: "Plat",
        rva: 0x0442_ebfc,
        expected: &[0xff, 0x15, 0xe6, 0x55, 0x36, 0x02],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_get_buffers_info", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_keyframe_0x442f5d7",
        phase: "Plat",
        rva: 0x0442_f5d7,
        expected: &[0xff, 0x15, 0x13, 0x4c, 0x36, 0x02],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_get_key_frame", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_platinfo_0x577fa36",
        phase: "Plat",
        rva: 0x0577_fa36,
        expected: &[0x4c, 0x8b, 0x35, 0xbb, 0x47, 0x01, 0x01],
        action: PatchAction::LeaRegExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_get_platform_info", prefix: &[0x4c, 0x8d, 0x35] },
    },
    FnPatchSpec {
        label: "vid_goto_0x2ef28c",
        phase: "Plat",
        rva: 0x002e_f28c,
        expected: &[0x4c, 0x8b, 0x35, 0x6d, 0x4f, 0x4a, 0x06, 0x4c, 0x8b, 0x3d, 0x36, 0x4f, 0x4a, 0x06, 0x4c, 0x8b, 0x25, 0x37, 0x4f, 0x4a, 0x06, 0x48, 0x8d, 0x5e, 0x08],
        action: PatchAction::LeaRegExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_goto", prefix: &[0x4c, 0x8d, 0x35] },
    },
    FnPatchSpec {
        label: "vid_next_lea_0x2ef1c3",
        phase: "Plat",
        rva: 0x002e_f1c3,
        expected: &[0x48, 0x8b, 0x1d, 0x3e, 0x50, 0x4a, 0x06, 0x4c, 0x8b, 0x35, 0xff, 0x4f, 0x4a, 0x06, 0x4c, 0x8b, 0x3d, 0x00, 0x50, 0x4a, 0x06, 0x48, 0x8d, 0x7e, 0x08],
        action: PatchAction::LeaRegExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_next_frame", prefix: &[0x48, 0x8d, 0x1d] },
    },
    FnPatchSpec {
        label: "vid_next1_0x2ef253",
        phase: "Plat",
        rva: 0x002e_f253,
        expected: &[0xff, 0x15, 0xaf, 0x4f, 0x4a, 0x06],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_next_frame", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_next2_0x2ef2ff",
        phase: "Plat",
        rva: 0x002e_f2ff,
        expected: &[0xff, 0x15, 0x03, 0x4f, 0x4a, 0x06],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_next_frame", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_open1_0x442ebe6",
        phase: "Plat",
        rva: 0x0442_ebe6,
        expected: &[0xff, 0x15, 0x24, 0x56, 0x36, 0x02],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_open", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_open2_0x442f056",
        phase: "Plat",
        rva: 0x0442_f056,
        expected: &[0xff, 0x15, 0xb4, 0x51, 0x36, 0x02],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_open", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_pause1_0x11d8bd1",
        phase: "Plat",
        rva: 0x011d_8bd1,
        expected: &[0xff, 0x15, 0x41, 0xb6, 0x5b, 0x05],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_pause", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_pause2_0x442f30c",
        phase: "Plat",
        rva: 0x0442_f30c,
        expected: &[0xff, 0x15, 0x06, 0x4f, 0x36, 0x02],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_pause", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_pause3_0x442f398",
        phase: "Plat",
        rva: 0x0442_f398,
        expected: &[0xff, 0x15, 0x7a, 0x4e, 0x36, 0x02],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_pause", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_pause4_0x442f400",
        phase: "Plat",
        rva: 0x0442_f400,
        expected: &[0xff, 0x15, 0x12, 0x4e, 0x36, 0x02],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_pause", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_pause5_0x442f42a",
        phase: "Plat",
        rva: 0x0442_f42a,
        expected: &[0xff, 0x15, 0xe8, 0x4d, 0x36, 0x02],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_pause", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_pause6_0x5536ea6",
        phase: "Plat",
        rva: 0x0553_6ea6,
        expected: &[0xff, 0x15, 0x6c, 0xd3, 0x25, 0x01],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_pause", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_reg_planes_0x442f760",
        phase: "Plat",
        rva: 0x0442_f760,
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x78, 0xc5,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_video_register_movie_planes",
        },
    },
    FnPatchSpec {
        label: "vid_reqstop_0x442fdde",
        phase: "Plat",
        rva: 0x0442_fdde,
        expected: &[0xff, 0x15, 0x44, 0x44, 0x36, 0x02],
        action: PatchAction::RawBytes(&[0xb8, 0x01, 0x00, 0x00, 0x00, 0x90]),
    },
    FnPatchSpec {
        label: "vid_setmem_0x15e3c4f",
        phase: "Plat",
        rva: 0x015e_3c4f,
        expected: &[0xff, 0x15, 0xdb, 0x05, 0x1b, 0x05],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "vid_setcbs_0x15e3c3b",
        phase: "Plat",
        rva: 0x015e_3c3b,
        expected: &[0xff, 0x15, 0xf7, 0x05, 0x1b, 0x05],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_set_file_callbacks", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_setsnd_0x442fcf8",
        phase: "Plat",
        rva: 0x0442_fcf8,
        expected: &[0x48, 0xff, 0x25, 0x41, 0x45, 0x36, 0x02],
        action: PatchAction::RawBytes(&[0xb8, 0x01, 0x00, 0x00, 0x00, 0xc3, 0xcc]),
    },
    FnPatchSpec {
        label: "vid_setvol_0x18beaf8",
        phase: "Plat",
        rva: 0x018b_eaf8,
        expected: &[0x4c, 0x8b, 0x3d, 0x49, 0x57, 0xed, 0x04],
        action: PatchAction::LeaRegExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_set_volume", prefix: &[0x4c, 0x8d, 0x3d] },
    },
    FnPatchSpec {
        label: "vid_loop1_0x2ef109",
        phase: "Plat",
        rva: 0x002e_f109,
        expected: &[0xff, 0x15, 0x41, 0x51, 0x4a, 0x06],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_set_will_loop", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_loop2_0x442f3b9",
        phase: "Plat",
        rva: 0x0442_f3b9,
        expected: &[0xff, 0x15, 0x91, 0x4e, 0x36, 0x02],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_set_will_loop", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_loop3_0x5536eb7",
        phase: "Plat",
        rva: 0x0553_6eb7,
        expected: &[0xff, 0x15, 0x93, 0xd3, 0x25, 0x01],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_set_will_loop", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_skip_0x442fa4e",
        phase: "Plat",
        rva: 0x0442_fa4e,
        expected: &[0xff, 0x15, 0x04, 0x48, 0x36, 0x02],
        action: PatchAction::RawBytes(&[0x31, 0xc0, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "movie_init_mf_0x15e3c6d",
        phase: "Plat",
        rva: 0x015e3c6d,
        expected: &[0x85, 0xf6, 0x75, 0x08, 0xcc, 0xb8, 0x01, 0x00, 0x00, 0x00, 0xeb, 0x0b, 0x83, 0xfe, 0x04, 0xb8, 0x04, 0x00, 0x00, 0x00, 0x0f, 0x42, 0xc6, 0x48, 0x8b, 0x3d, 0xd5, 0x05, 0x1b, 0x05, 0x31, 0xf6, 0x48, 0x8d, 0x1d, 0xfc, 0x31, 0x7f, 0x08, 0x89, 0x05, 0x0a, 0x32, 0x7f, 0x08, 0x89, 0xf1, 0x31, 0xd2, 0xc5, 0xf8, 0x77, 0xff, 0xd7, 0x85, 0xc0, 0x74, 0x1f, 0x48, 0x63, 0x05, 0xf2, 0x31, 0x7f, 0x08, 0x8d, 0x48, 0x01, 0x89, 0x0d, 0xe9, 0x31, 0x7f, 0x08, 0x89, 0x34, 0x83, 0xff, 0xc6, 0x3b, 0x35, 0xe2, 0x31, 0x7f, 0x08, 0x72, 0xd6, 0xeb, 0x06, 0x89, 0x35, 0xd8, 0x31, 0x7f, 0x08],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_movie_init", prefix: &[0xc5, 0xf8, 0x77], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_wait1_0x442f3df",
        phase: "Plat",
        rva: 0x0442_f3df,
        expected: &[0xff, 0x15, 0x83, 0x4e, 0x36, 0x02],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_wait", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_wait2_0x442f9f1",
        phase: "Plat",
        rva: 0x0442_f9f1,
        expected: &[0xff, 0x15, 0x71, 0x48, 0x36, 0x02],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_video_wait", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "vid_waitstop_0x442fded",
        phase: "Plat",
        rva: 0x0442_fded,
        expected: &[0xff, 0x15, 0x7d, 0x44, 0x36, 0x02],
        action: PatchAction::RawBytes(&[0xb8, 0x01, 0x00, 0x00, 0x00, 0x90]),
    },

    // =========================================================================
    // Step 16: Build-Time Elimination of All 14 Fake XGameRuntime COM Vtables
    // & Dynamic QueryApiImpl Dispatch (164 GDK static wrappers -> direct PC C
    // functions / inline constants, zero COM objects, zero QueryApiImpl!)
    // =========================================================================
    FnPatchSpec { label: "xgr_xg_feat_0x55dca58", phase: "Plat", rva: 0x055dca58, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xg_feat" } },
    FnPatchSpec { label: "xgr_xa_get_status_0x55dcac0", phase: "Plat", rva: 0x055dcac0, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xa_get_status" } },
    FnPatchSpec { label: "xgr_xu_dup_0x55dcb38", phase: "Plat", rva: 0x055dcb38, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_dup" } },
    FnPatchSpec { label: "xgr_user_p_s4_0x55dcbb0", phase: "Plat", rva: 0x055dcbb0, expected: &[0x40, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::InlineRet },
    FnPatchSpec { label: "xgr_xu_reg_0x55dcd58", phase: "Plat", rva: 0x055dcd58, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_reg" } },
    FnPatchSpec { label: "xgr_hdr_p_s4_0x55dcdfc", phase: "Plat", rva: 0x055dcdfc, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x2) },
    FnPatchSpec { label: "xgr_unsup_s9_0x55dce7c", phase: "Plat", rva: 0x055dce7c, expected: &[0x40, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s8_0x55dcef0", phase: "Plat", rva: 0x055dcef0, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_uninit_0x55dcf80", phase: "Plat", rva: 0x055dcf80, expected: &[0x40, 0x53, 0x48, 0x83, 0xec, 0x20, 0x48, 0x8d, 0x0d, 0xf3, 0x7e, 0x82], action: PatchAction::InlineRet },
    FnPatchSpec { label: "xgr_xu_id_0x55dd04c", phase: "Plat", rva: 0x055dd04c, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_id" } },
    FnPatchSpec { label: "xgr_xu_local_id_0x55dd0c4", phase: "Plat", rva: 0x055dd0c4, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_local_id" } },
    FnPatchSpec { label: "xgr_xs_console_0x55dd13c", phase: "Plat", rva: 0x055dd13c, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xs_console" } },
    FnPatchSpec { label: "xgr_xs_devid_0x55dd1d0", phase: "Plat", rva: 0x055dd1d0, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xs_devid" } },
    FnPatchSpec { label: "xgr_xg_title_id_0x55dd264", phase: "Plat", rva: 0x055dd264, expected: &[0x40, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xg_title_id" } },
    FnPatchSpec { label: "xgr_unsup_s10_0x55dd2d8", phase: "Plat", rva: 0x055dd2d8, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_xq_create_0x55dd794", phase: "Plat", rva: 0x055dd794, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xq_create" } },
    FnPatchSpec { label: "xgr_xq_create_composite_0x55dd820", phase: "Plat", rva: 0x055dd820, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xq_create_composite" } },
    FnPatchSpec { label: "xgr_xq_get_port_0x55dd8b0", phase: "Plat", rva: 0x055dd8b0, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xq_get_port" } },
    FnPatchSpec { label: "xgr_xq_dup_0x55dd938", phase: "Plat", rva: 0x055dd938, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xq_dup" } },
    FnPatchSpec { label: "xgr_xq_dispatch_0x55dd9b0", phase: "Plat", rva: 0x055dd9b0, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xq_dispatch" } },
    FnPatchSpec { label: "xgr_xq_close_0x55dda38", phase: "Plat", rva: 0x055dda38, expected: &[0x40, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xq_close" } },
    FnPatchSpec { label: "xgr_xq_terminate_0x55dda98", phase: "Plat", rva: 0x055dda98, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xq_terminate" } },
    FnPatchSpec { label: "xgr_xq_submit_delayed_0x55ddb3c", phase: "Plat", rva: 0x055ddb3c, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x50, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xq_submit_delayed" } },
    FnPatchSpec { label: "xgr_xq_get_proc_0x55ddbe8", phase: "Plat", rva: 0x055ddbe8, expected: &[0x40, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xq_get_proc" } },
    FnPatchSpec { label: "xgr_xa_get_result_size_0x55ddc5c", phase: "Plat", rva: 0x055ddc5c, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xa_get_result_size" } },
    FnPatchSpec { label: "xgr_async_s5_0x55ddcd4", phase: "Plat", rva: 0x055ddcd4, expected: &[0x40, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::InlineRet },
    FnPatchSpec { label: "xgr_xa_run_0x55ddd30", phase: "Plat", rva: 0x055ddd30, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xa_run" } },
    FnPatchSpec { label: "xgr_xa_begin_0x55ddda8", phase: "Plat", rva: 0x055ddda8, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x50, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xa_begin" } },
    FnPatchSpec { label: "xgr_async_s9_0x55dde50", phase: "Plat", rva: 0x055dde50, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x0) },
    FnPatchSpec { label: "xgr_xa_complete_0x55ddec8", phase: "Plat", rva: 0x055ddec8, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xa_complete" } },
    FnPatchSpec { label: "xgr_xa_get_result_0x55ddf48", phase: "Plat", rva: 0x055ddf48, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x50, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xa_get_result" } },
    FnPatchSpec { label: "xgr_async_s29_0x55ddff0", phase: "Plat", rva: 0x055ddff0, expected: &[0x48, 0x83, 0xec, 0x38, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe, 0xff, 0xff], action: PatchAction::InlineRet },
    FnPatchSpec { label: "xgr_query_dead_0x55de048", phase: "Plat", rva: 0x055de048, expected: &[0x48, 0x89, 0x5c, 0x24, 0x08, 0x48, 0x89, 0x74, 0x24, 0x10, 0x57, 0x48], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_xu_cmp_0x55de0c8", phase: "Plat", rva: 0x055de0c8, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_cmp" } },
    FnPatchSpec { label: "xgr_xu_add_async_0x55de140", phase: "Plat", rva: 0x055de140, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_add_async" } },
    FnPatchSpec { label: "xgr_xu_add_res_0x55de1b8", phase: "Plat", rva: 0x055de1b8, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_add_res" } },
    FnPatchSpec { label: "xgr_xu_find_id_0x55de230", phase: "Plat", rva: 0x055de230, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_find_id" } },
    FnPatchSpec { label: "xgr_xu_find_local_0x55de2b0", phase: "Plat", rva: 0x055de2b0, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_find_local" } },
    FnPatchSpec { label: "xgr_xu_guest_0x55de330", phase: "Plat", rva: 0x055de330, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_guest" } },
    FnPatchSpec { label: "xgr_xu_state_0x55de3a8", phase: "Plat", rva: 0x055de3a8, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_state" } },
    FnPatchSpec { label: "xgr_xu_gamertag_0x55de420", phase: "Plat", rva: 0x055de420, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x50, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_gamertag" } },
    FnPatchSpec { label: "xgr_xu_age_0x55de4cc", phase: "Plat", rva: 0x055de4cc, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_age" } },
    FnPatchSpec { label: "xgr_xu_priv_0x55de548", phase: "Plat", rva: 0x055de548, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x50, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_priv" } },
    FnPatchSpec { label: "xgr_xu_res_priv_async_0x55de5f4", phase: "Plat", rva: 0x055de5f4, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_res_priv_async" } },
    FnPatchSpec { label: "xgr_user_p_s22_0x55de690", phase: "Plat", rva: 0x055de690, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x0) },
    FnPatchSpec { label: "xgr_xu_tok_async_0x55de6fc", phase: "Plat", rva: 0x055de6fc, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x70, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_tok_async" } },
    FnPatchSpec { label: "xgr_xu_tok_sz_0x55de7dc", phase: "Plat", rva: 0x055de7dc, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_tok_sz" } },
    FnPatchSpec { label: "xgr_user_p_s25_0x55de858", phase: "Plat", rva: 0x055de858, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x50, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_user_p_s34_0x55de904", phase: "Plat", rva: 0x055de904, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x1) },
    FnPatchSpec { label: "xgr_unsup_s5_0x55de988", phase: "Plat", rva: 0x055de988, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_xs_analytics_0x55dea0c", phase: "Plat", rva: 0x055dea0c, expected: &[0x40, 0x53, 0x48, 0x81, 0xec, 0xd0, 0x00, 0x00, 0x00, 0x48, 0xc7, 0x44], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xs_analytics" } },
    FnPatchSpec { label: "xgr_xs_sandbox_0x55deaf4", phase: "Plat", rva: 0x055deaf4, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xs_sandbox" } },
    FnPatchSpec { label: "xgr_unsup_s4_0x55dec88", phase: "Plat", rva: 0x055dec88, expected: &[0x40, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s5_0x55decf8", phase: "Plat", rva: 0x055decf8, expected: &[0x40, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::InlineRet },
    FnPatchSpec { label: "xgr_unsup_s10_0x55ded5c", phase: "Plat", rva: 0x055ded5c, expected: &[0x40, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s11_0x55dedd0", phase: "Plat", rva: 0x055dedd0, expected: &[0x40, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s12_0x55dee44", phase: "Plat", rva: 0x055dee44, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s13_0x55deec8", phase: "Plat", rva: 0x055deec8, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s21_0x55def5c", phase: "Plat", rva: 0x055def5c, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s14_0x55deff0", phase: "Plat", rva: 0x055deff0, expected: &[0x40, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s15_0x55df064", phase: "Plat", rva: 0x055df064, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s16_0x55df0e8", phase: "Plat", rva: 0x055df0e8, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s3_0x55df190", phase: "Plat", rva: 0x055df190, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_gs_init_async_0x55df210", phase: "Plat", rva: 0x055df210, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_init_async" } },
    FnPatchSpec { label: "xgr_gs_init_result_0x55df2b0", phase: "Plat", rva: 0x055df2b0, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_init_result" } },
    FnPatchSpec { label: "xgr_gs_close_provider_0x55df32c", phase: "Plat", rva: 0x055df32c, expected: &[0x40, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_close_provider" } },
    FnPatchSpec { label: "xgr_gs_quota_async_0x55df394", phase: "Plat", rva: 0x055df394, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_quota_async" } },
    FnPatchSpec { label: "xgr_gs_quota_result_0x55df410", phase: "Plat", rva: 0x055df410, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_quota_result" } },
    FnPatchSpec { label: "xgr_gs_del_container_async_0x55df48c", phase: "Plat", rva: 0x055df48c, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_del_container_async" } },
    FnPatchSpec { label: "xgr_gs_del_container_result_0x55df518", phase: "Plat", rva: 0x055df518, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_del_container_result" } },
    FnPatchSpec { label: "xgr_gs_enum_containers_by_name_0x55df588", phase: "Plat", rva: 0x055df588, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_enum_containers_by_name" } },
    FnPatchSpec { label: "xgr_gs_enum_containers_0x55df62c", phase: "Plat", rva: 0x055df62c, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_enum_containers" } },
    FnPatchSpec { label: "xgr_gs_create_container_0x55df6c0", phase: "Plat", rva: 0x055df6c0, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_create_container" } },
    FnPatchSpec { label: "xgr_gs_close_container_0x55df754", phase: "Plat", rva: 0x055df754, expected: &[0x40, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_close_container" } },
    FnPatchSpec { label: "xgr_gs_enum_blobs_by_name_0x55df7bc", phase: "Plat", rva: 0x055df7bc, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_enum_blobs_by_name" } },
    FnPatchSpec { label: "xgr_gs_read_blob_sync_0x55df864", phase: "Plat", rva: 0x055df864, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x50, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_read_blob_sync" } },
    FnPatchSpec { label: "xgr_gs_read_blob_async_0x55df918", phase: "Plat", rva: 0x055df918, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_read_blob_async" } },
    FnPatchSpec { label: "xgr_gs_read_blob_result_0x55df9bc", phase: "Plat", rva: 0x055df9bc, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_read_blob_result" } },
    FnPatchSpec { label: "xgr_gs_create_update_0x55dfa60", phase: "Plat", rva: 0x055dfa60, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_create_update" } },
    FnPatchSpec { label: "xgr_gs_close_update_0x55dfaf4", phase: "Plat", rva: 0x055dfaf4, expected: &[0x40, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_close_update" } },
    FnPatchSpec { label: "xgr_gs_submit_blob_write_0x55dfb5c", phase: "Plat", rva: 0x055dfb5c, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_submit_blob_write" } },
    FnPatchSpec { label: "xgr_gs_submit_update_async_0x55dfc04", phase: "Plat", rva: 0x055dfc04, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_submit_update_async" } },
    FnPatchSpec { label: "xgr_gs_submit_update_result_0x55dfc84", phase: "Plat", rva: 0x055dfc84, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_gs_submit_update_result" } },
    FnPatchSpec { label: "xgr_unsup_s7_0x55dfcf4", phase: "Plat", rva: 0x055dfcf4, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s8_0x55dfd80", phase: "Plat", rva: 0x055dfd80, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s17_0x55dfdf0", phase: "Plat", rva: 0x055dfdf0, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x50, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s18_0x55dfea8", phase: "Plat", rva: 0x055dfea8, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s19_0x55dff28", phase: "Plat", rva: 0x055dff28, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_xp_id_0x55dffc8", phase: "Plat", rva: 0x055dffc8, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xp_id" } },
    FnPatchSpec { label: "xgr_pkg_p_s4_0x55e0044", phase: "Plat", rva: 0x055e0044, expected: &[0x40, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::ReturnConstU32(0x1) },
    FnPatchSpec { label: "xgr_xp_create_mon_0x55e00a4", phase: "Plat", rva: 0x055e00a4, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x50, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xp_create_mon" } },
    FnPatchSpec { label: "xgr_pkg_p_s6_0x55e0160", phase: "Plat", rva: 0x055e0160, expected: &[0x40, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::InlineRet },
    FnPatchSpec { label: "xgr_xp_progress_0x55e01c0", phase: "Plat", rva: 0x055e01c0, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xp_progress" } },
    FnPatchSpec { label: "xgr_xu_reg_0x55e0230", phase: "Plat", rva: 0x055e0230, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_reg" } },
    FnPatchSpec { label: "xgr_xp_avail_0x55e02d0", phase: "Plat", rva: 0x055e02d0, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xp_avail" } },
    FnPatchSpec { label: "xgr_pkg_p_s14_0x55e0374", phase: "Plat", rva: 0x055e0374, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x0) },
    FnPatchSpec { label: "xgr_pkg_p_s16_0x55e0404", phase: "Plat", rva: 0x055e0404, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x50, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x0) },
    FnPatchSpec { label: "xgr_pkg_p_s17_0x55e04bc", phase: "Plat", rva: 0x055e04bc, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x0) },
    FnPatchSpec { label: "xgr_pkg_p_s18_0x55e053c", phase: "Plat", rva: 0x055e053c, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x50, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x0) },
    FnPatchSpec { label: "xgr_pkg_p_s19_0x55e05f0", phase: "Plat", rva: 0x055e05f0, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x0) },
    FnPatchSpec { label: "xgr_pkg_p_s39_0x55e0684", phase: "Plat", rva: 0x055e0684, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x0) },
    FnPatchSpec { label: "xgr_pkg_p_s37_0x55e072c", phase: "Plat", rva: 0x055e072c, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x0) },
    FnPatchSpec { label: "xgr_pkg_p_s38_0x55e07ac", phase: "Plat", rva: 0x055e07ac, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x0) },
    FnPatchSpec { label: "xgr_pkg_p_s25_0x55e082c", phase: "Plat", rva: 0x055e082c, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x0) },
    FnPatchSpec { label: "xgr_pkg_p_s26_0x55e08c0", phase: "Plat", rva: 0x055e08c0, expected: &[0x40, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::InlineRet },
    FnPatchSpec { label: "xgr_pkg_p_s34_0x55e0928", phase: "Plat", rva: 0x055e0928, expected: &[0x40, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::ReturnConstU32(0x0) },
    FnPatchSpec { label: "xgr_pls_path_0x55e09a0", phase: "Plat", rva: 0x055e09a0, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_pls_path" } },
    FnPatchSpec { label: "xgr_pls_space_0x55e0a34", phase: "Plat", rva: 0x055e0a34, expected: &[0x40, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_pls_space" } },
    FnPatchSpec { label: "xgr_xn_udp_0x55e0aa8", phase: "Plat", rva: 0x055e0aa8, expected: &[0x40, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xn_udp" } },
    FnPatchSpec { label: "xgr_xn_udp_async_0x55e0b1c", phase: "Plat", rva: 0x055e0b1c, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xn_udp_async" } },
    FnPatchSpec { label: "xgr_xn_udp_res_0x55e0b8c", phase: "Plat", rva: 0x055e0b8c, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xn_udp_res" } },
    FnPatchSpec { label: "xgr_xn_sec_async_0x55e0c08", phase: "Plat", rva: 0x055e0c08, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xn_sec_async" } },
    FnPatchSpec { label: "xgr_xn_sec_sz_0x55e0c84", phase: "Plat", rva: 0x055e0c84, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xn_sec_sz" } },
    FnPatchSpec { label: "xgr_net_p_s10_0x55e0d00", phase: "Plat", rva: 0x055e0d00, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x50, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x800704cf) },
    FnPatchSpec { label: "xgr_net_p_s14_0x55e0dac", phase: "Plat", rva: 0x055e0dac, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x800704cf) },
    FnPatchSpec { label: "xgr_xn_hint_0x55e0e30", phase: "Plat", rva: 0x055e0e30, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xn_hint" } },
    FnPatchSpec { label: "xgr_xu_reg_0x55e0ea0", phase: "Plat", rva: 0x055e0ea0, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::JumpToExport { dll: TargetDll::Gta6Platform, symbol: "gta6_pc_xu_reg" } },
    FnPatchSpec { label: "xgr_net_p_s17_0x55e0f44", phase: "Plat", rva: 0x055e0f44, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x1) },
    FnPatchSpec { label: "xgr_unsup_s3_0x55e0fcc", phase: "Plat", rva: 0x055e0fcc, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s4_0x55e1050", phase: "Plat", rva: 0x055e1050, expected: &[0x40, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::InlineRet },
    FnPatchSpec { label: "xgr_unsup_s5_0x55e10b0", phase: "Plat", rva: 0x055e10b0, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s6_0x55e1150", phase: "Plat", rva: 0x055e1150, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s9_0x55e11cc", phase: "Plat", rva: 0x055e11cc, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s15_0x55e126c", phase: "Plat", rva: 0x055e126c, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s16_0x55e12f8", phase: "Plat", rva: 0x055e12f8, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x0) },
    FnPatchSpec { label: "xgr_unsup_s17_0x55e1368", phase: "Plat", rva: 0x055e1368, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s18_0x55e13e8", phase: "Plat", rva: 0x055e13e8, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s19_0x55e1468", phase: "Plat", rva: 0x055e1468, expected: &[0x40, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::InlineRet },
    FnPatchSpec { label: "xgr_unsup_s20_0x55e14cc", phase: "Plat", rva: 0x055e14cc, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s21_0x55e155c", phase: "Plat", rva: 0x055e155c, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s22_0x55e15dc", phase: "Plat", rva: 0x055e15dc, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x0) },
    FnPatchSpec { label: "xgr_unsup_s23_0x55e164c", phase: "Plat", rva: 0x055e164c, expected: &[0x40, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x44, 0x24, 0x20, 0xfe], action: PatchAction::InlineRet },
    FnPatchSpec { label: "xgr_unsup_s28_0x55e16b0", phase: "Plat", rva: 0x055e16b0, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s29_0x55e1730", phase: "Plat", rva: 0x055e1730, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s33_0x55e17b0", phase: "Plat", rva: 0x055e17b0, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s34_0x55e1840", phase: "Plat", rva: 0x055e1840, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s35_0x55e18c0", phase: "Plat", rva: 0x055e18c0, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x60, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s37_0x55e197c", phase: "Plat", rva: 0x055e197c, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s38_0x55e1a20", phase: "Plat", rva: 0x055e1a20, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s39_0x55e1aa0", phase: "Plat", rva: 0x055e1aa0, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s40_0x55e1b30", phase: "Plat", rva: 0x055e1b30, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s41_0x55e1bd4", phase: "Plat", rva: 0x055e1bd4, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s42_0x55e1c54", phase: "Plat", rva: 0x055e1c54, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s49_0x55e1ce4", phase: "Plat", rva: 0x055e1ce4, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x50, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s75_0x55e1d94", phase: "Plat", rva: 0x055e1d94, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s53_0x55e1e24", phase: "Plat", rva: 0x055e1e24, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x50, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s55_0x55e1ee0", phase: "Plat", rva: 0x055e1ee0, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s56_0x55e1f60", phase: "Plat", rva: 0x055e1f60, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s57_0x55e1fe0", phase: "Plat", rva: 0x055e1fe0, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s60_0x55e2070", phase: "Plat", rva: 0x055e2070, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s61_0x55e2114", phase: "Plat", rva: 0x055e2114, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s62_0x55e2184", phase: "Plat", rva: 0x055e2184, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s63_0x55e2228", phase: "Plat", rva: 0x055e2228, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s64_0x55e22a8", phase: "Plat", rva: 0x055e22a8, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s65_0x55e2338", phase: "Plat", rva: 0x055e2338, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s66_0x55e23c8", phase: "Plat", rva: 0x055e23c8, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x50, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s67_0x55e2478", phase: "Plat", rva: 0x055e2478, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x0) },
    FnPatchSpec { label: "xgr_unsup_s68_0x55e2510", phase: "Plat", rva: 0x055e2510, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x50, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s69_0x55e25c0", phase: "Plat", rva: 0x055e25c0, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x0) },
    FnPatchSpec { label: "xgr_unsup_s71_0x55e2658", phase: "Plat", rva: 0x055e2658, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_unsup_s72_0x55e26e8", phase: "Plat", rva: 0x055e26e8, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x30, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::ReturnConstU32(0x80070032) },
    FnPatchSpec { label: "xgr_init_0x55e2a70", phase: "Plat", rva: 0x055e2a70, expected: &[0x48, 0x89, 0x5c, 0x24, 0x08, 0x48, 0x89, 0x6c, 0x24, 0x10, 0x48, 0x89], action: PatchAction::ReturnConstU32(0x0) },
    FnPatchSpec { label: "xgr_evt_s3_0x55e2d7c", phase: "Plat", rva: 0x055e2d7c, expected: &[0x48, 0x8b, 0xc4, 0x41, 0x56, 0x48, 0x83, 0xec, 0x50, 0x48, 0xc7, 0x40], action: PatchAction::ReturnConstU32(0x0) },
    FnPatchSpec { label: "xgr_title_p_s4_0x55e2e38", phase: "Plat", rva: 0x055e2e38, expected: &[0x48, 0x8b, 0xc4, 0x57, 0x48, 0x83, 0xec, 0x40, 0x48, 0xc7, 0x40, 0xe8], action: PatchAction::InlineRet },

    // =========================================================================
    // Round 2 (R2-01): Build-time PC Enhanced Barrier encoding (eliminates all
    // runtime Xbox->PC barrier layout/sync/access translation & `by_res` lookups)
    // =========================================================================
    // 1. `0x04dbffb0` state 22 (`LAYOUT_DISPLAYED = 31`) -> PC `D3D12_BARRIER_LAYOUT_COMMON (0)`
    FnPatchSpec {
        label: "bar_layout_displayed_0x4dc0016",
        phase: "R2-01",
        rva: 0x04dc_0016,
        expected: &[0xb8, 0x1f, 0x00, 0x00, 0x00, 0xc3],
        action: PatchAction::RawBytes(&[0x31, 0xc0, 0x90, 0x90, 0x90, 0xc3]),
    },
    // 2. `0x04e3a780` state 21 plane 1 & state 20 plane 0 (`Layout 19, Access 0xC0`):
    //    `SYNC_ALL_SHADING (0x1000)` -> `SYNC_ALL_SHADING | SYNC_DEPTH_STENCIL (0x1020)`
    FnPatchSpec {
        label: "bar_sync_state21_0x4e3a791",
        phase: "R2-01",
        rva: 0x04e3_a791,
        expected: &[0xb8, 0x00, 0x10, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xb8, 0x20, 0x10, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "bar_sync_state20_0x4e3a7d3",
        phase: "R2-01",
        rva: 0x04e3_a7d3,
        expected: &[0xb9, 0x00, 0x10, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xb9, 0x20, 0x10, 0x00, 0x00]),
    },
    // 3. `0x04e3a780` states 1, 5, 7, 11 (`SRV` / `UAV` / `CBV`): return `0x80` (`COMPUTE_SHADING`)
    //    when `dl == 0` (Compute queue) and `0x1000` (`ALL_SHADING`) when `dl != 0` (Direct queue)
    FnPatchSpec {
        label: "bar_sync_comp_stub_0x4e3a812",
        phase: "R2-01",
        rva: 0x04e3_a812,
        expected: &[
            0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
        ],
        action: PatchAction::RawBytes(&[
            0xb8, 0x80, 0x00, 0x00, 0x00, 0x84, 0xd2, 0x74, 0x03, 0xc1, 0xe0, 0x05, 0xc3,
        ]),
    },
    FnPatchSpec {
        label: "bar_sync_jt_st1_0x674e348",
        phase: "R2-01",
        rva: 0x0674_e348,
        expected: &[0x57, 0xc4, 0x6e, 0xfe],
        action: PatchAction::RawBytes(&[0xca, 0xc4, 0x6e, 0xfe]),
    },
    FnPatchSpec {
        label: "bar_sync_jt_st5_0x674e358",
        phase: "R2-01",
        rva: 0x0674_e358,
        expected: &[0x57, 0xc4, 0x6e, 0xfe],
        action: PatchAction::RawBytes(&[0xca, 0xc4, 0x6e, 0xfe]),
    },
    FnPatchSpec {
        label: "bar_sync_jt_st7_0x674e360",
        phase: "R2-01",
        rva: 0x0674_e360,
        expected: &[0x57, 0xc4, 0x6e, 0xfe],
        action: PatchAction::RawBytes(&[0xca, 0xc4, 0x6e, 0xfe]),
    },
    FnPatchSpec {
        label: "bar_sync_jt_st11_0x674e370",
        phase: "R2-01",
        rva: 0x0674_e370,
        expected: &[0x57, 0xc4, 0x6e, 0xfe],
        action: PatchAction::RawBytes(&[0xca, 0xc4, 0x6e, 0xfe]),
    },
    // 4. `0x04e3a610` Compute Ring BufferBarrier: map states 12/13 -> state 2 (Compute SRV) instead
    //    of Direct-only states 8/9 (IB/VB), and disable `vpor` merging across `SYNC_ALL`/`NO_ACCESS`.
    FnPatchSpec {
        label: "bar_comp_ring_st12a_0x4e3a737",
        phase: "R2-01",
        rva: 0x04e3_a737,
        expected: &[0x0f, 0x82, 0x08, 0xff, 0xff, 0xff],
        action: PatchAction::RawBytes(&[0xe9, 0x09, 0xff, 0xff, 0xff, 0x90]),
    },
    FnPatchSpec {
        label: "bar_comp_ring_st12b_0x4e3a75a",
        phase: "R2-01",
        rva: 0x04e3_a75a,
        expected: &[0x0f, 0x82, 0x01, 0xff, 0xff, 0xff],
        action: PatchAction::RawBytes(&[0xe9, 0x02, 0xff, 0xff, 0xff, 0x90]),
    },
    FnPatchSpec {
        label: "bar_comp_ring_noor_0x35ec4",
        phase: "R2-01",
        rva: 0x0003_5ec4,
        expected: &[0x4d, 0x89, 0x8b, 0xb0, 0xb1, 0x01, 0x00],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "bar_gfx_ring_noor_0x36a84",
        phase: "R2-01",
        rva: 0x0003_6a84,
        expected: &[0x4d, 0x89, 0x8b, 0xb0, 0xb1, 0x01, 0x00],
        action: PatchAction::RawBytes(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    // 5. `0x01f75ba0` (`RVA_IMG_INITIAL_LAYOUT`): non-transient `DSV | UAV` primary textures
    //    start in `D3D12_BARRIER_LAYOUT_COMMON (0)` on PC (matching upfront companion separation).
    FnPatchSpec {
        label: "img_init_lay_0x1f75ba0",
        phase: "R2-01",
        rva: 0x01f7_5ba0,
        expected: &[0x48, 0x83, 0xec, 0x28, 0x84, 0xd2],
        action: PatchAction::EmitStubJmpBack {
            code: &[
                0x84, 0xd2, 0x75, 0x11, 0x89, 0xc8, 0x25, 0xc0, 0x00, 0x00, 0x00, 0x3d, 0xc0, 0x00,
                0x00, 0x00, 0x75, 0x03, 0x31, 0xc0, 0xc3, 0x48, 0x83, 0xec, 0x28, 0x84, 0xd2,
            ],
            resume_rva: 0x01f7_5ba6,
        },
    },
    // 6. `0x04dbf3c0` (Gfx RG Barrier) & `0x04dc0070` (Comp RG Barrier):
    //    - skip null `[res+0x20]` and Case 2 1D staging buffers;
    //    - pass `stateAfter == 0x1c` (`D3D12_BARRIER_LAYOUT_UNDEFINED`, `SyncAfter = NONE`,
    //      `AccessAfter = NO_ACCESS`) straight through so RAGE emits genuine per-resource
    //      `D3D12_TEXTURE_BARRIER` / `D3D12_BUFFER_BARRIER` aliasing deactivation barriers
    //      (flushing AMD DCC/HTILE metadata), then at alias-loop exit (`0x04dbf714` Gfx /
    //      `0x04dc04cb` Comp) flush those barriers + emit a global sync before `B` activates;
    //    - for `DSV | UAV` textures (`([img+0x0e] & 0xC0) == 0xC0`) touching state 5 (`UAV`), emit
    //      a `D3D12_GLOBAL_BARRIER` into `[sub_ctx + 0x10a0]` and remap primary DSV state `5 -> 3 (COMMON)`;
    //    - on Compute queue (`0x04dc0070`), remap buffer IA states `8..11` -> `3 (COMMON)`.
    FnPatchSpec {
        label: "rg_bar_gfx_0x4dbf3c0",
        phase: "R2-01",
        rva: 0x04db_f3c0,
        expected: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
        action: PatchAction::EmitStubJmpBack {
            code: &[
                0x48, 0x85, 0xd2, 0x0f, 0x84, 0x28, 0x01, 0x00, 0x00, 0x48, 0x83, 0x7a, 0x20, 0x00, 0x0f, 0x84,
                0x1d, 0x01, 0x00, 0x00, 0x44, 0x0f, 0xb7, 0x52, 0x10, 0x44, 0x89, 0xd0, 0x25, 0x80, 0x1f, 0x00,
                0x00, 0x3d, 0x80, 0x09, 0x00, 0x00, 0x0f, 0x85, 0x06, 0x01, 0x00, 0x00, 0x44, 0x0f, 0xb7, 0x5a,
                0x0e, 0x44, 0x89, 0xd0, 0xc1, 0xe8, 0x03, 0x83, 0xe0, 0x03, 0xff, 0xc8, 0x83, 0xf8, 0x01, 0x0f,
                0x87, 0x1a, 0x00, 0x00, 0x00, 0x41, 0x81, 0xfb, 0x00, 0x01, 0x00, 0x00, 0x0f, 0x84, 0xdf, 0x00,
                0x00, 0x00, 0x41, 0xf7, 0xc3, 0x00, 0x02, 0x00, 0x00, 0x0f, 0x85, 0xd2, 0x00, 0x00, 0x00, 0x44,
                0x89, 0xd8, 0x25, 0xc0, 0x00, 0x00, 0x00, 0x3d, 0xc0, 0x00, 0x00, 0x00, 0x0f, 0x85, 0xc0, 0x00,
                0x00, 0x00, 0x45, 0x0f, 0xb7, 0xd0, 0x45, 0x0f, 0xb7, 0xd9, 0x41, 0x83, 0xfa, 0x05, 0x0f, 0x84,
                0x0a, 0x00, 0x00, 0x00, 0x41, 0x83, 0xfb, 0x05, 0x0f, 0x85, 0xa4, 0x00, 0x00, 0x00, 0x8b, 0x81,
                0xa0, 0xb1, 0x01, 0x00, 0x85, 0xc0, 0x0f, 0x84, 0x1a, 0x00, 0x00, 0x00, 0x4c, 0x8d, 0x91, 0xa0,
                0x00, 0x00, 0x00, 0x44, 0x8d, 0x58, 0xff, 0x49, 0xc1, 0xe3, 0x04, 0x43, 0x83, 0x3c, 0x1a, 0x00,
                0x0f, 0x84, 0x5e, 0x00, 0x00, 0x00, 0x3d, 0x00, 0x01, 0x00, 0x00, 0x0f, 0x83, 0x53, 0x00, 0x00,
                0x00, 0x4c, 0x8d, 0x91, 0xa0, 0x10, 0x00, 0x00, 0x41, 0xc7, 0x02, 0x00, 0x10, 0x00, 0x00, 0x41,
                0xc7, 0x42, 0x04, 0x00, 0x10, 0x00, 0x00, 0x41, 0xc7, 0x42, 0x08, 0x90, 0x00, 0x00, 0x00, 0x41,
                0xc7, 0x42, 0x0c, 0x90, 0x00, 0x00, 0x00, 0x41, 0x89, 0xc3, 0x49, 0xc1, 0xe3, 0x04, 0x4a, 0x8d,
                0x84, 0x19, 0xa0, 0x00, 0x00, 0x00, 0xc7, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc7, 0x40, 0x04, 0x01,
                0x00, 0x00, 0x00, 0x4c, 0x89, 0x50, 0x08, 0xff, 0x81, 0xa0, 0xb1, 0x01, 0x00, 0x80, 0x89, 0xa4,
                0xd8, 0xfe, 0xff, 0x02, 0x66, 0x41, 0x83, 0xf8, 0x05, 0x75, 0x05, 0x66, 0x41, 0xb8, 0x03, 0x00,
                0x66, 0x41, 0x83, 0xf9, 0x05, 0x75, 0x05, 0x66, 0x41, 0xb9, 0x03, 0x00, 0xe9, 0x01, 0x00, 0x00,
                0x00, 0xc3, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55,
            ],
            resume_rva: 0x04db_f3c6,
        },
    },
    // PC D3D12 Enhanced Barriers Aliasing Spec: leave `0x04e3a780`'s jump table (`0x0674e3b4`)
    // at original Xbox `SYNC_NONE (0)` for state `0x1c (UNDEFINED)` so all 8 `SyncBefore` sites
    // emit `SyncBefore = SYNC_NONE` on `UNDEFINED -> B (DISCARD)` activations (eliminating ~370/f
    // spurious `SYNC_ALL` full-GPU drains), while redirecting all 8 `SyncAfter` sites to a 17-byte
    // `.gta6pc` leaf stub that returns `SYNC_ALL (1)` for `stateAfter == 0x1c` (`A -> UNDEFINED`).
    FnPatchSpec {
        label: "rg_bar_sync_after_0x971e",
        phase: "RG-Alias",
        rva: 0x0000_971e,
        expected: &[0xe8, 0x5d, 0x10, 0xe3, 0x04],
        action: PatchAction::CallSyncAfterHelper,
    },
    FnPatchSpec {
        label: "rg_bar_sync_after_0x9d6e",
        phase: "RG-Alias",
        rva: 0x0000_9d6e,
        expected: &[0xe8, 0x0d, 0x0a, 0xe3, 0x04],
        action: PatchAction::CallSyncAfterHelper,
    },
    FnPatchSpec {
        label: "rg_bar_sync_after_0x365c4",
        phase: "RG-Alias",
        rva: 0x0003_65c4,
        expected: &[0xe8, 0xb7, 0x41, 0xe0, 0x04],
        action: PatchAction::CallSyncAfterHelper,
    },
    FnPatchSpec {
        label: "rg_bar_sync_after_0x4dbf465",
        phase: "RG-Alias",
        rva: 0x04db_f465,
        expected: &[0xe8, 0x16, 0xb3, 0x07, 0x00],
        action: PatchAction::CallSyncAfterHelper,
    },
    FnPatchSpec {
        label: "rg_bar_sync_after_0x4dbfcba",
        phase: "RG-Alias",
        rva: 0x04db_fcba,
        expected: &[0xe8, 0xc1, 0xaa, 0x07, 0x00],
        action: PatchAction::CallSyncAfterHelper,
    },
    FnPatchSpec {
        label: "rg_bar_sync_after_0x4dc0133",
        phase: "RG-Alias",
        rva: 0x04dc_0133,
        expected: &[0xe8, 0x48, 0xa6, 0x07, 0x00],
        action: PatchAction::CallSyncAfterHelper,
    },
    FnPatchSpec {
        label: "rg_bar_sync_after_0x4dc03c9",
        phase: "RG-Alias",
        rva: 0x04dc_03c9,
        expected: &[0xe8, 0xb2, 0xa3, 0x07, 0x00],
        action: PatchAction::CallSyncAfterHelper,
    },
    FnPatchSpec {
        label: "rg_bar_sync_after_0x4e3a68d",
        phase: "RG-Alias",
        rva: 0x04e3_a68d,
        expected: &[0xe8, 0xee, 0x00, 0x00, 0x00],
        action: PatchAction::CallSyncAfterHelper,
    },
    FnPatchSpec {
        label: "rg_bar_gfx_alias_flush_0x4dbf714",
        phase: "RG-Alias",
        rva: 0x04db_f714,
        expected: &[0xe9, 0x0c, 0xfd, 0xff, 0xff],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_flush_barriers_gfx",
            prefix: &[0x4c, 0x89, 0xf9], // mov rcx, r15
            suffix: &[],
            resume_rva: 0x04db_f425,
        },
    },
    // Always set D3D12_TEXTURE_BARRIER_FLAG_DISCARD (1) whenever LayoutBefore == UNDEFINED
    // (stateBefore == 0x1c), including RAGE states 0x1d (RT_NO_DISCARD) and 0x1e (DSV_NO_DISCARD),
    // so PC AMD RDNA 4 DCC/HTILE metadata is always initialized when activating an aliased RT/DSV.
    FnPatchSpec {
        label: "rg_bar_gfx_discard_0x4dbf4f9",
        phase: "RG-Alias",
        rva: 0x04db_f4f9,
        expected: &[
            0x83, 0xc1, 0xe1, 0x83, 0xf9, 0xfe, 0x0f, 0x92, 0xc1, 0x20, 0xc1, 0x0f, 0xb6, 0xd9,
        ],
        action: PatchAction::RawBytes(&[
            0x0f, 0xb6, 0xd8, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
        ]),
    },
    FnPatchSpec {
        label: "rg_bar_comp_discard_0x4dc01a9",
        phase: "RG-Alias",
        rva: 0x04dc_01a9,
        expected: &[0x83, 0xc0, 0xe1, 0x83, 0xf8, 0xfe, 0x0f, 0x92, 0xc0],
        action: PatchAction::RawBytes(&[0xb0, 0x01, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "rg_bar_comp_0x4dc0070",
        phase: "R2-01",
        rva: 0x04dc_0070,
        expected: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
        action: PatchAction::EmitStubJmpBack {
            code: &[
                0x48, 0x85, 0xd2, 0x0f, 0x84, 0x4f, 0x01, 0x00, 0x00, 0x48, 0x83, 0x7a, 0x20, 0x00, 0x0f, 0x84,
                0x44, 0x01, 0x00, 0x00, 0x44, 0x0f, 0xb7, 0x52, 0x10, 0x44, 0x89, 0xd0, 0x25, 0x80, 0x1f, 0x00,
                0x00, 0x3d, 0x80, 0x09, 0x00, 0x00, 0x0f, 0x85, 0x05, 0x01, 0x00, 0x00, 0x44, 0x0f, 0xb7, 0x5a,
                0x0e, 0x44, 0x89, 0xd0, 0xc1, 0xe8, 0x03, 0x83, 0xe0, 0x03, 0xff, 0xc8, 0x83, 0xf8, 0x01, 0x0f,
                0x87, 0x1a, 0x00, 0x00, 0x00, 0x41, 0x81, 0xfb, 0x00, 0x01, 0x00, 0x00, 0x0f, 0x84, 0x06, 0x01,
                0x00, 0x00, 0x41, 0xf7, 0xc3, 0x00, 0x02, 0x00, 0x00, 0x0f, 0x85, 0xf9, 0x00, 0x00, 0x00, 0x44,
                0x89, 0xd8, 0x25, 0xc0, 0x00, 0x00, 0x00, 0x3d, 0xc0, 0x00, 0x00, 0x00, 0x0f, 0x85, 0xe7, 0x00,
                0x00, 0x00, 0x45, 0x0f, 0xb7, 0xd0, 0x45, 0x0f, 0xb7, 0xd9, 0x41, 0x83, 0xfa, 0x05, 0x0f, 0x84,
                0x0a, 0x00, 0x00, 0x00, 0x41, 0x83, 0xfb, 0x05, 0x0f, 0x85, 0xcb, 0x00, 0x00, 0x00, 0x8b, 0x81,
                0xa0, 0xb1, 0x01, 0x00, 0x85, 0xc0, 0x0f, 0x84, 0x1a, 0x00, 0x00, 0x00, 0x4c, 0x8d, 0x91, 0xa0,
                0x00, 0x00, 0x00, 0x44, 0x8d, 0x58, 0xff, 0x49, 0xc1, 0xe3, 0x04, 0x43, 0x83, 0x3c, 0x1a, 0x00,
                0x0f, 0x84, 0x5e, 0x00, 0x00, 0x00, 0x3d, 0x00, 0x01, 0x00, 0x00, 0x0f, 0x83, 0x53, 0x00, 0x00,
                0x00, 0x4c, 0x8d, 0x91, 0xa0, 0x10, 0x00, 0x00, 0x41, 0xc7, 0x02, 0x80, 0x00, 0x00, 0x00, 0x41,
                0xc7, 0x42, 0x04, 0x80, 0x00, 0x00, 0x00, 0x41, 0xc7, 0x42, 0x08, 0x90, 0x00, 0x00, 0x00, 0x41,
                0xc7, 0x42, 0x0c, 0x90, 0x00, 0x00, 0x00, 0x41, 0x89, 0xc3, 0x49, 0xc1, 0xe3, 0x04, 0x4a, 0x8d,
                0x84, 0x19, 0xa0, 0x00, 0x00, 0x00, 0xc7, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc7, 0x40, 0x04, 0x01,
                0x00, 0x00, 0x00, 0x4c, 0x89, 0x50, 0x08, 0xff, 0x81, 0xa0, 0xb1, 0x01, 0x00, 0x80, 0x89, 0x24,
                0xdd, 0xfe, 0xff, 0x02, 0x66, 0x41, 0x83, 0xf8, 0x05, 0x75, 0x05, 0x66, 0x41, 0xb8, 0x03, 0x00,
                0x66, 0x41, 0x83, 0xf9, 0x05, 0x75, 0x05, 0x66, 0x41, 0xb9, 0x03, 0x00, 0xe9, 0x28, 0x00, 0x00,
                0x00, 0x41, 0x0f, 0xb7, 0xc0, 0x83, 0xe8, 0x08, 0x83, 0xf8, 0x03, 0x77, 0x05, 0x66, 0x41, 0xb8,
                0x03, 0x00, 0x41, 0x0f, 0xb7, 0xc1, 0x83, 0xe8, 0x08, 0x83, 0xf8, 0x03, 0x77, 0x05, 0x66, 0x41,
                0xb9, 0x03, 0x00, 0xe9, 0x01, 0x00, 0x00, 0x00, 0xc3, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55,
            ],
            resume_rva: 0x04dc_0076,
        },
    },
    FnPatchSpec {
        label: "rg_bar_comp_alias_flush_0x4dc04cb",
        phase: "RG-Alias",
        rva: 0x04dc_04cb,
        expected: &[0xe9, 0xe6, 0xfb, 0xff, 0xff],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_cl_flush_barriers_comp",
            prefix: &[0x4c, 0x89, 0xf1], // mov rcx, r14
            suffix: &[0x4c, 0x89, 0xf1], // restore rcx = r14 for 0x04dc00b6
            resume_rva: 0x04dc_00b6,
        },
    },
    // =========================================================================
    // Native GPU-to-CPU Readback (`docs/native/CPU_READBACK.md`):
    // Creation-time persistent-mapped `D3D12_HEAP_TYPE_READBACK` views +
    // build-time writer-CL `CopyTextureRegion` (ZERO runtime CL resource write tracking).
    // =========================================================================
    FnPatchSpec {
        label: "rb_water_uav_cpu_view_0x291347b",
        phase: "CPU-RB",
        rva: 0x0291_347b,
        expected: &[0xe8, 0xc0, 0xf4, 0x6b, 0x02],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_img_alloc_cpu_readback_view",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rb_ocean_region_cpu_view_0x1fe2ec5",
        phase: "CPU-RB",
        rva: 0x01fe_2ec5,
        expected: &[0xe8, 0x76, 0xfa, 0xfe, 0x02],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_img_alloc_cpu_readback_view",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rb_water_query_set_a_view0_0x4f41a04",
        phase: "CPU-RB",
        rva: 0x04f4_1a04,
        expected: &[0xe8, 0x37, 0x0f, 0x09, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_img_alloc_cpu_readback_view",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rb_water_query_set_a_view1_0x4f41a20",
        phase: "CPU-RB",
        rva: 0x04f4_1a20,
        expected: &[0xe8, 0x1b, 0x0f, 0x09, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_img_alloc_cpu_readback_view",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rb_water_query_item_cpu_ptr_0x1491356",
        phase: "CPU-RB",
        rva: 0x0149_1356,
        expected: &[0xe8, 0xe5, 0x15, 0xb4, 0x03],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_img_alloc_cpu_readback_view",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rb_water_query_item_create_0x2926120",
        phase: "CPU-RB",
        rva: 0x0292_6120,
        expected: &[0xe8, 0x8b, 0xd3, 0xfe, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_water_query_target_create_square",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rb_item_alloc_dest_0x979af9",
        phase: "CPU-RB",
        rva: 0x0097_9af9,
        expected: &[
            0x49, 0x8b, 0x7e, 0x18, 0x48, 0x85, 0xff, 0x75, 0x0d, 0x49, 0x8b, 0x4e, 0x20, 0x48,
            0x8b, 0x01, 0xff, 0x50, 0x58, 0x48, 0x89, 0xc7,
        ],
        action: PatchAction::TailJumpExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_readback_item_alloc_dest",
            // mov rcx, rsi; add rsp, 0x48; pop rbx; pop rbp; pop rdi; pop rsi; pop r14; pop r15
            prefix: &[
                0x48, 0x89, 0xf1, 0x48, 0x83, 0xc4, 0x48, 0x5b, 0x5d, 0x5f, 0x5e, 0x41, 0x5e, 0x41,
                0x5f,
            ],
        },
    },
    FnPatchSpec {
        label: "rb_item_free_dest_0x1f79130",
        phase: "CPU-RB",
        rva: 0x01f7_9130,
        expected: &[0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x8b, 0x41, 0x50],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_readback_item_free_dest",
        },
    },
    FnPatchSpec {
        label: "rb_water_set_a_clear0_0x501065",
        phase: "CPU-RB",
        rva: 0x0050_1065,
        expected: &[0xe8, 0x06, 0x54, 0x99, 0x04],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_clear_rt_and_readback",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rb_water_set_a_clear1_0x5010f4",
        phase: "CPU-RB",
        rva: 0x0050_10f4,
        expected: &[0xe8, 0x77, 0x53, 0x99, 0x04],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_clear_rt_and_readback",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rb_water_set_a_dispatch_0x5012bc",
        phase: "CPU-RB",
        rva: 0x0050_12bc,
        expected: &[0xe8, 0x7f, 0x03, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_water_set_a_dispatch_and_readback",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rb_water_set_b_clr1_0x2623f02",
        phase: "CPU-RB",
        rva: 0x0262_3f02,
        expected: &[0xe8, 0x29, 0xd8, 0x96, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_water_set_b_clear_note",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rb_water_set_b_clr2_0x2623fc1",
        phase: "CPU-RB",
        rva: 0x0262_3fc1,
        expected: &[0xe8, 0x6a, 0xd7, 0x96, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_water_set_b_clear_note",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rb_water_set_b_clr3_0x2625fc0",
        phase: "CPU-RB",
        rva: 0x0262_5fc0,
        expected: &[0xe8, 0x6b, 0xb7, 0x96, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_water_set_b_clear_note",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rb_water_set_b_post_write_0x2624014",
        phase: "CPU-RB",
        rva: 0x0262_4014,
        expected: &[0xe8, 0x57, 0x3a, 0x98, 0x02],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_water_set_b_post_write_marker",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rb_ocean_region_clear_0x2e79ea1",
        phase: "CPU-RB",
        rva: 0x02e7_9ea1,
        expected: &[0xe8, 0xca, 0xc5, 0x01, 0x02],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_clear_rt_and_readback",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "rb_ocean_region_dispatch_0x2e66947",
        phase: "CPU-RB",
        rva: 0x02e6_6947,
        expected: &[0xe9, 0x64, 0xe4, 0x42, 0xfd],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_ocean_region_dispatch_and_readback",
        },
    },
    FnPatchSpec {
        label: "rb_water_query_step_0x1491040",
        phase: "CPU-RB",
        rva: 0x0149_1040,
        expected: &[0xe9, 0x0b, 0x00, 0x00, 0x00],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_water_query_step",
        },
    },
    FnPatchSpec {
        label: "rb_water_query_post_dispatch_0x14917a4",
        phase: "CPU-RB",
        rva: 0x0149_17a4,
        expected: &[0xe8, 0x87, 0x4a, 0x49, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_water_query_post_dispatch",
            prefix: &[],
            suffix: &[],
        },
    },
    // HC-1 Genuine RPF9 TOC Verification at sole call site `0x008ec22c` (`0x028ce530` untouched):
    // - Offline-repacked PC archives listed in build-time `pc_rpf9_signatures.tsv` verify FIPS 180-4
    //   SHA-2048 signed TOC spans (`0x01fb2380`), refusing mount on mismatch.
    // - Unmodified original archives (not in manifest) invoke untouched `0x028ce530` RSA-2048 directly.
    FnPatchSpec {
        label: "rpf9_verify_pc_manifest_or_rsa_0x008ec22c",
        phase: "HC1-SIG",
        rva: 0x008e_c22c,
        expected: &[0xe8, 0xff, 0x22, 0xfe, 0x01],
        action: PatchAction::CallExportTrampPrefix {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rpf9_verify_toc_or_rsa",
            // `mov rdx, qword ptr [rsp + 0x38]` (`caller_packfile` = saved `rsi` from `0x008ec210: push rsi`)
            tramp_prefix: &[0x48, 0x8b, 0x54, 0x24, 0x38],
        },
    },
    // =========================================================================
    // Phase 4.2: Native PC DXR 1.1 Global Illumination (`docs/native/RT_NATIVE.md`, Option A)
    // =========================================================================
    // 1. Static drawables bypass Xbox prebaked BVH4 blobs (`RehydrateBatched2X`) -> build native PC BLAS
    FnPatchSpec {
        label: "dxr_static_bypass_prebaked_0x291a97",
        phase: "DXR-GI",
        rva: 0x0029_1a97,
        expected: &[0x74, 0x58],
        action: PatchAction::RawBytes(&[0xeb, 0x58]),
    },
    // 2. TLAS 64-byte `D3D12_RAYTRACING_INSTANCE_DESC` flags masked to PC DXR `0x0..0xF` at write site
    FnPatchSpec {
        label: "dxr_tlas_inst_flags_pc_0x55aceff",
        phase: "DXR-GI",
        rva: 0x055a_ceff,
        expected: &[
            0xf6, 0xc1, 0x10, 0x41, 0x8d, 0x40, 0xc0, 0x0f, 0xb6, 0xc0, 0x41, 0x0f, 0x44, 0xc0,
        ],
        action: PatchAction::RawBytes(&[
            0x44, 0x89, 0xc0, 0xc3, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
        ]),
    },
    // 3. Offline `.g6rg` geometry sidecar lifecycle (`0x009da86e` async `datResource` `str_index`, `grmGeometry::Place`, `~grmGeometry`)
    FnPatchSpec {
        label: "dxr_async_rsc_str_idx_0x9da86e",
        phase: "DXR-GI",
        rva: 0x009d_a86e,
        expected: &[0x45, 0x31, 0xc0],
        // `mov r8d, dword ptr [r15]` (passes `str_index` into `datResource::datResource` `[rsc + 0x08]`, matching sync `0x02593e75`)
        action: PatchAction::RawBytes(&[0x45, 0x8b, 0x07]),
    },
    FnPatchSpec {
        label: "dxr_grm_geom_place_0x4ec528b",
        phase: "DXR-GI",
        rva: 0x04ec_528b,
        expected: &[0xe9, 0x50, 0x00, 0x00, 0x00],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_grm_geometry_place",
        },
    },
    FnPatchSpec {
        label: "dxr_grm_geom_dtor1_0x260561b",
        phase: "DXR-GI",
        rva: 0x0260_561b,
        expected: &[0xe8, 0xd0, 0xa5, 0x9a, 0x02],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_grm_geometry_dtor",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dxr_grm_geom_dtor2_0x4fafbcb",
        phase: "DXR-GI",
        rva: 0x04fa_fbcb,
        expected: &[0xe8, 0x20, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_grm_geometry_dtor",
            prefix: &[],
            suffix: &[],
        },
    },
    // 4. Native drawable -> compact DXR geometry descriptor & native RTAS VRAM slab pool
    FnPatchSpec {
        label: "dxr_bvh_geom_from_drawable_0x4ee0430",
        phase: "DXR-GI",
        rva: 0x04ee_0430,
        expected: &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x28],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_bvh_geom_from_drawable",
        },
    },
    FnPatchSpec {
        label: "dxr_rtas_pool_alloc_0x75440",
        phase: "DXR-GI",
        rva: 0x0007_5440,
        expected: &[0x48, 0x83, 0xec, 0x28, 0x84, 0xd2, 0x74, 0x0c],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_pool_alloc",
        },
    },
    FnPatchSpec {
        label: "dxr_rtas_pool_free_0xbfafa0",
        phase: "DXR-GI",
        rva: 0x00bf_afa0,
        expected: &[0xe9, 0x0b, 0x00, 0x00, 0x00],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_pool_free",
        },
    },
    // Native PC RTAS budget gates (RT_BUDGET_GATE_PLAN.md Step yi-1: G1..G5 + R1/R2/R3 + W1)
    FnPatchSpec {
        label: "dxr_rtas_budget_ok_0x4ee28e0",
        phase: "DXR-GI",
        rva: 0x04ee_28e0,
        expected: &[0x56, 0x57, 0x48, 0x83, 0xec, 0x28],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_budget_ok",
        },
    },
    FnPatchSpec {
        label: "dxr_rtas_budget_gate2_0x291fe0",
        phase: "DXR-GI",
        rva: 0x0029_1fe0,
        expected: &[
            0x4c, 0x8b, 0x15, 0x09, 0xe8, 0x18, 0x08, 0x4c, 0x2b, 0x15, 0x12, 0xe8, 0x18, 0x08,
            0x4c, 0x01, 0xca, 0x48, 0x03, 0x15, 0x18, 0xbb, 0x17, 0x08, 0x4c, 0x39, 0xd2, 0x76,
            0x17, 0x41, 0xb9, 0x00, 0x06, 0x00, 0x00, 0x45, 0x23, 0x4e, 0x08, 0x41, 0x81, 0xf9,
            0x00, 0x02, 0x00, 0x00, 0x0f, 0x85, 0x9d, 0x03, 0x00, 0x00, 0x49, 0x09, 0xc8, 0x74,
            0x0b, 0x48, 0x89, 0x15, 0xf0, 0xba, 0x17, 0x08, 0x31, 0xd2, 0xeb, 0x47, 0x48, 0x8b,
            0x0d, 0xdd, 0xe7, 0x18, 0x08, 0x41, 0x8b, 0x76, 0x38, 0x48, 0x8b, 0x01, 0x48, 0x83,
            0xec, 0x20, 0xff, 0x90, 0x80, 0x00, 0x00, 0x00, 0x48, 0x83, 0xc4, 0x20, 0xb2, 0x01,
            0x48, 0x39, 0xf0, 0x73, 0x24,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_budget_gate2",
            // or rcx,r8; add rdx,r9; mov eax,[r14+0x38]; test rcx,rcx; cmove rdx,rax; mov r8d,[r14+8]; sub rsp,0x20
            prefix: &[
                0x4c, 0x09, 0xc1, 0x4c, 0x01, 0xca, 0x41, 0x8b, 0x46, 0x38, 0x48, 0x85, 0xc9,
                0x48, 0x0f, 0x44, 0xd0, 0x45, 0x8b, 0x46, 0x08, 0x48, 0x83, 0xec, 0x20,
            ],
            // add rsp,0x20; test eax,eax; js 0x292047; mov edx,eax; jmp 0x29206b
            suffix: &[0x48, 0x83, 0xc4, 0x20, 0x85, 0xc0, 0x78, 0x41, 0x89, 0xc2, 0xeb, 0x61],
        },
    },
    FnPatchSpec {
        label: "dxr_rtas_budget_w1_nop_0x292058",
        phase: "DXR-GI",
        rva: 0x0029_2058,
        expected: &[
            0x48, 0x8b, 0x05, 0x91, 0xe7, 0x18, 0x08, 0x48, 0x89, 0x05, 0xaa, 0xba, 0x17, 0x08,
        ],
        action: PatchAction::RawBytes(&[0x90; 14]),
    },
    FnPatchSpec {
        label: "dxr_rtas_compact_ok_0x293850",
        phase: "DXR-GI",
        rva: 0x0029_3850,
        expected: &[
            0x48, 0x8b, 0x0d, 0x99, 0xcf, 0x18, 0x08, 0x48, 0x03, 0x05, 0xb2, 0xa2, 0x17, 0x08,
            0x48, 0x2b, 0x0d, 0x9b, 0xcf, 0x18, 0x08, 0x48, 0x39, 0xc8, 0x0f, 0x87, 0xc0, 0xf8,
            0xff, 0xff,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_compact_ok",
            // mov rcx, rax; sub rsp, 0x20
            prefix: &[0x48, 0x89, 0xc1, 0x48, 0x83, 0xec, 0x20],
            // add rsp, 0x20; test al, al; je 0x29312e
            suffix: &[0x48, 0x83, 0xc4, 0x20, 0x84, 0xc0, 0x0f, 0x84, 0xc6, 0xf8, 0xff, 0xff],
        },
    },
    FnPatchSpec {
        label: "dxr_rtas_static_lru_0x4ee14ab",
        phase: "DXR-GI",
        rva: 0x04ee_14ab,
        expected: &[0x49, 0x89, 0x00, 0x49, 0x89, 0x01, 0xe8, 0x6a, 0x3d, 0x19, 0xfb],
        action: PatchAction::PcStaticBlasLruLookup,
    },
    FnPatchSpec {
        label: "dxr_rtas_budget_g4_0x4ee1536",
        phase: "DXR-GI",
        rva: 0x04ee_1536,
        expected: &[
            0x48, 0x8b, 0x15, 0xb3, 0xf2, 0x53, 0x03, 0x8b, 0x4e, 0x30, 0x48, 0x8b, 0x05, 0xc9,
            0xc5, 0x52, 0x03, 0x48, 0x2b, 0x15, 0xb2, 0xf2, 0x53, 0x03, 0x48, 0x01, 0xc8, 0x48,
            0x39, 0xd0, 0x0f, 0x87, 0x98, 0x00, 0x00, 0x00,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_build_budget_ok",
            // xor ecx, ecx; mov edx, [rsi + 0x30]; mov r8d, r13d (is_dyn); mov r9d, edi (scratch_bytes)
            prefix: &[
                0x31, 0xc9, 0x8b, 0x56, 0x30, 0x45, 0x89, 0xe8, 0x41, 0x89, 0xf9,
            ],
            // test al, al; je 0x4ee15f2 (+0xa4 from 0x4ee154e); mov ecx, [rsi + 0x30]
            suffix: &[
                0x84, 0xc0, 0x0f, 0x84, 0xa4, 0x00, 0x00, 0x00, 0x8b, 0x4e, 0x30,
            ],
        },
    },
    FnPatchSpec {
        label: "dxr_rtas_budget_g5_0x503c7cb",
        phase: "DXR-GI",
        rva: 0x0503_c7cb,
        expected: &[
            0x48, 0x8b, 0x05, 0x3e, 0x13, 0x3d, 0x03, 0x48, 0x8b, 0x15, 0x17, 0x40, 0x3e, 0x03,
            0x48, 0x2b, 0x15, 0x20, 0x40, 0x3e, 0x03, 0x48, 0x01, 0xc8, 0x48, 0x39, 0xd0, 0x0f,
            0x87, 0x36, 0xfe, 0xff, 0xff,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_build_budget_ok",
            // mov edx, ecx; xor ecx, ecx; mov r8d, 1 (is_dyn); mov r9d, dword ptr [rbx + 0x34] (scratch)
            prefix: &[
                0x89, 0xca, 0x31, 0xc9, 0x41, 0xb8, 0x01, 0x00, 0x00, 0x00, 0x44, 0x8b, 0x4b, 0x34,
            ],
            // test al, al; je 0x503c622 (-0x1c4); mov ecx, dword ptr [rbx + 0x30]
            suffix: &[0x84, 0xc0, 0x0f, 0x84, 0x3c, 0xfe, 0xff, 0xff, 0x8b, 0x4b, 0x30],
        },
    },
    FnPatchSpec {
        label: "dxr_rtas_dead_frag_nop_0x16f223b",
        phase: "DXR-GI",
        rva: 0x016f_223b,
        expected: &[
            0x48, 0x8b, 0x0d, 0xc6, 0xe5, 0xd2, 0x06, 0x48, 0x8b, 0x01, 0xff, 0x90, 0x28, 0x01,
            0x00, 0x00,
        ],
        action: PatchAction::RawBytes(&[0x90; 16]),
    },
    // Step yi-2: skip Xbox's unused 500 MiB RTAS pool creation (`0x05B1A6E0`) & size-cache write (`0x00BFB481`)
    FnPatchSpec {
        label: "dxr_rtas_skip_dead_500mb_pool_0xbfb477",
        phase: "DXR-GI",
        rva: 0x00bf_b477,
        expected: &[0x74, 0x0f],
        action: PatchAction::RawBytes(&[0xeb, 0x0f]),
    },
    FnPatchSpec {
        label: "dxr_static_null_prebaked_bvh_0x32631b2",
        phase: "DXR-GI",
        rva: 0x0326_31b2,
        expected: &[0x49, 0x8b, 0x87, 0x10, 0x01, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x31, 0xc0, 0x0f, 0x1f, 0x44, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "dxr_bvh_xform_prebuild_0x75683",
        phase: "DXR-GI",
        rva: 0x0007_5683,
        expected: &[0xe8, 0xa8, 0x77, 0x53, 0x05],
        action: PatchAction::CallExportTrampPrefix {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_bvh_write_transform3x4",
            // `mov r8, [rsp + 0x28]` (`bvh_record_base`); `lea r9, [r15 + 8]` (`&geom.Transform3x4`)
            tramp_prefix: &[0x4c, 0x8b, 0x44, 0x24, 0x28, 0x4d, 0x8d, 0x4f, 0x08],
        },
    },
    FnPatchSpec {
        label: "dxr_bvh_xform_blob_0xacfcbb",
        phase: "DXR-GI",
        rva: 0x00ac_fcbb,
        expected: &[0xe8, 0x70, 0xd1, 0xad, 0x04],
        action: PatchAction::CallExportTrampPrefix {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_bvh_write_transform3x4",
            // `mov r8, rdi` (`bvh_record_base`); `lea r9, [r14 + 8]` (`&geom.Transform3x4`)
            tramp_prefix: &[0x49, 0x89, 0xf8, 0x4d, 0x8d, 0x4e, 0x08],
        },
    },
    FnPatchSpec {
        label: "dxr_bvh_record_copy_0x4ee1870",
        phase: "DXR-GI",
        rva: 0x04ee_1870,
        expected: &[0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x28],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_bvh_record_copy",
        },
    },
    FnPatchSpec {
        label: "dxr_bvh_record_free_0xbfaf8a",
        phase: "DXR-GI",
        rva: 0x00bf_af8a,
        expected: &[0x48, 0x89, 0xf1, 0xe8, 0xae, 0xe3, 0x88, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_bvh_record_free",
            prefix: &[0x48, 0x89, 0xf1],
            suffix: &[],
        },
    },
    // Native PC `D3D12_HEAP_TYPE_UPLOAD` allocation-time pools for `bvh_record` & `Transform3x4`
    // (eliminates all runtime UMA shadow copies & mirrors across Pool A, Pool B, and Pool C).
    FnPatchSpec {
        label: "dxr_pool_a_alloc0_0x5bbd983",
        phase: "DXR-GI",
        rva: 0x05bb_d983,
        expected: &[0xe8, 0xb8, 0xe7, 0x1d, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_alloc_pool_a",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dxr_pool_a_alloc1_0x5bbd9b0",
        phase: "DXR-GI",
        rva: 0x05bb_d9b0,
        expected: &[0xe8, 0x8b, 0xe7, 0x1d, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_alloc_pool_a",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dxr_pool_a_free0_0x5bbd9da",
        phase: "DXR-GI",
        rva: 0x05bb_d9da,
        expected: &[0xe8, 0x51, 0xe7, 0x1d, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_free_pool_a",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dxr_pool_a_free1_0x5bbd9e1",
        phase: "DXR-GI",
        rva: 0x05bb_d9e1,
        expected: &[0xe8, 0x4a, 0xe7, 0x1d, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_free_pool_a",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dxr_pool_a_flip1_0xfe4ef1",
        phase: "DXR-GI",
        rva: 0x00fe_4ef1,
        expected: &[
            0x8b, 0x05, 0x2d, 0xf9, 0x5b, 0x06, 0x48, 0x8d, 0x0d, 0x12, 0xf9, 0x5b, 0x06, 0xf7,
            0xd0, 0x83, 0xe0, 0x01, 0x89, 0x05, 0x1b, 0xf9, 0x5b, 0x06, 0x48, 0xc7, 0x04, 0xc1,
            0x00, 0x00, 0x00, 0x00,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_pool_a_flip",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dxr_pool_a_flip2_0x24901b1",
        phase: "DXR-GI",
        rva: 0x0249_01b1,
        expected: &[
            0x8b, 0x05, 0x6d, 0x46, 0x11, 0x05, 0x48, 0x8d, 0x0d, 0x52, 0x46, 0x11, 0x05, 0xf7,
            0xd0, 0x83, 0xe0, 0x01, 0x89, 0x05, 0x5b, 0x46, 0x11, 0x05, 0x48, 0xc7, 0x04, 0xc1,
            0x00, 0x00, 0x00, 0x00,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_pool_a_flip",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dxr_pool_b_alloc0_0xbfba67",
        phase: "DXR-GI",
        rva: 0x00bf_ba67,
        expected: &[0xe8, 0x64, 0x8c, 0x87, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_alloc_pool_b",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dxr_pool_b_alloc1_0xbfba7f",
        phase: "DXR-GI",
        rva: 0x00bf_ba7f,
        expected: &[0xe8, 0x4c, 0x8c, 0x87, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_alloc_pool_b",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dxr_pool_b_free0_0x56f6db1",
        phase: "DXR-GI",
        rva: 0x056f_6db1,
        expected: &[0xe8, 0xba, 0x40, 0x50, 0xfb],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_free_pool_b",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dxr_pool_b_free1_0x56f6dc6",
        phase: "DXR-GI",
        rva: 0x056f_6dc6,
        expected: &[0xe8, 0xa5, 0x40, 0x50, 0xfb],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_free_pool_b",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dxr_pool_c_alloc0_0x75529",
        phase: "DXR-GI",
        rva: 0x0007_5529,
        expected: &[0xe8, 0x12, 0x6c, 0xd2, 0x04],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_alloc_pool_c",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dxr_pool_c_alloc1_0xacfbf3",
        phase: "DXR-GI",
        rva: 0x00ac_fbf3,
        expected: &[0xe8, 0x48, 0xc5, 0x2c, 0x04],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_alloc_pool_c",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "dxr_tlas_write_all_0x757fd",
        phase: "DXR-GI",
        rva: 0x0007_57fd,
        expected: &[
            0x4c, 0x8b, 0x64, 0x24, 0x70, 0x45, 0x31, 0xed, 0x31, 0xed, 0x31, 0xdb, 0xc5, 0xf8,
            0x57, 0xc0, 0xc5, 0xfc, 0x11, 0x44, 0x24, 0x40,
        ],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_tlas_write_all_instances",
            // `vzeroupper`; `mov rcx, rsi`; `lea rdx, [rsp + 0x70]` (`map_ctx`)
            prefix: &[0xc5, 0xf8, 0x77, 0x48, 0x89, 0xf1, 0x48, 0x8d, 0x54, 0x24, 0x70],
            // `mov ebx, eax`
            suffix: &[0x89, 0xc3],
            resume_rva: 0x0007_58db,
        },
    },
    // OI-017: reserve trailing `N * 4B` pre-assigned `(vb_rel, ib_rel)` array inside `bvh_record`
    // and populate it + `[bvh_record + 0x1c]` (`xf_rel`) at `bvh_build1`/`bvh_build2` exit.
    FnPatchSpec {
        label: "dxr_bvh_rec_size_0x4ee1840",
        phase: "DXR-GI",
        rva: 0x04ee_1840,
        expected: &[
            0x89, 0xc8, 0xc1, 0xe1, 0x04, 0x48, 0x6b, 0xc0, 0x38, 0x8d, 0x0c, 0x49, 0x48, 0x8d,
            0x4c, 0x08, 0x4f, 0x48, 0xb8, 0xf0, 0xff, 0xff, 0xff, 0x7f, 0x00, 0x00, 0x00, 0x48,
            0x21, 0xc8, 0xc3,
        ],
        action: PatchAction::RawBytes(&[
            0x89, 0xc8, 0x48, 0x6b, 0xc0, 0x6c, 0x48, 0x83, 0xc0, 0x5f, 0x48, 0x83, 0xe0, 0xf0,
            0xc3, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
            0xcc, 0xcc, 0xcc,
        ]),
    },
    FnPatchSpec {
        label: "dxr_bvh_b1_sz_0x754aa",
        phase: "DXR-GI",
        rva: 0x0007_54aa,
        expected: &[0xc1, 0xe0, 0x04, 0x8d, 0x04, 0x40],
        action: PatchAction::EmitStubJmpBack {
            // `imul eax, eax, 0x34`; `add eax, 0xf`; `and eax, -16`
            code: &[0x6b, 0xc0, 0x34, 0x83, 0xc0, 0x0f, 0x83, 0xe0, 0xf0],
            resume_rva: 0x0007_54b0,
        },
    },
    FnPatchSpec {
        label: "dxr_bvh_b2_sz_0xacfbae",
        phase: "DXR-GI",
        rva: 0x00ac_fbae,
        expected: &[0xc1, 0xe0, 0x04, 0x8d, 0x04, 0x40],
        action: PatchAction::EmitStubJmpBack {
            // `imul eax, eax, 0x34`; `add eax, 0xf`; `and eax, -16`
            code: &[0x6b, 0xc0, 0x34, 0x83, 0xc0, 0x0f, 0x83, 0xe0, 0xf0],
            resume_rva: 0x00ac_fbb4,
        },
    },
    FnPatchSpec {
        label: "dxr_bvh_b1_finish_0x759f1",
        phase: "DXR-GI",
        rva: 0x0007_59f1,
        expected: &[0x48, 0x89, 0xf8, 0x48, 0x81, 0xc4, 0xb8, 0x00, 0x00, 0x00],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_bvh_record_finish",
            // `sub rsp, 0x20`; `mov rcx, rdi`; `mov rdx, rsi`
            prefix: &[0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xf9, 0x48, 0x89, 0xf2],
            // `add rsp, 0x20`; `mov rax, rdi`; `add rsp, 0xb8`
            suffix: &[
                0x48, 0x83, 0xc4, 0x20, 0x48, 0x89, 0xf8, 0x48, 0x81, 0xc4, 0xb8, 0x00, 0x00, 0x00,
            ],
            resume_rva: 0x0007_59fb,
        },
    },
    FnPatchSpec {
        label: "dxr_bvh_b2_finish_0xacfdbf",
        phase: "DXR-GI",
        rva: 0x00ac_fdbf,
        expected: &[
            0xc5, 0xf8, 0x28, 0x74, 0x24, 0x20, 0x48, 0x89, 0xf8, 0x48, 0x83, 0xc4, 0x38,
        ],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_bvh_record_finish",
            // `sub rsp, 0x20`; `mov rcx, rdi`; `mov rdx, rsi`
            prefix: &[0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xf9, 0x48, 0x89, 0xf2],
            // `add rsp, 0x20`; `vmovaps xmm6, [rsp+0x20]`; `mov rax, rdi`; `add rsp, 0x38`
            suffix: &[
                0x48, 0x83, 0xc4, 0x20, 0xc5, 0xf8, 0x28, 0x74, 0x24, 0x20, 0x48, 0x89, 0xf8, 0x48,
                0x83, 0xc4, 0x38,
            ],
            resume_rva: 0x00ac_fdcc,
        },
    },
    FnPatchSpec {
        label: "dxr_dyn_rtas_tag_0x326c13e",
        phase: "DXR-GI",
        rva: 0x0326_c13e,
        expected: &[0xe8, 0x5d, 0x90, 0x3a, 0xfd],
        action: PatchAction::CallExportTrampPrefix {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dyn_rtas_tag_compact_geom",
            // `lea rcx, [r14 - 0x28]`; `mov rdx, r12`; `mov r8d, r13d`
            tramp_prefix: &[0x49, 0x8d, 0x4e, 0xd8, 0x4c, 0x89, 0xe2, 0x45, 0x89, 0xe8],
        },
    },
    // 5. Real PC GPU VA reads (`[sga::Buffer + 0x18] -> [sga::Buffer + 0x38]`) + OI-017 `compact_geom[1..4]` tagging
    FnPatchSpec {
        label: "dxr_buf_gpuva_0xfe5152",
        phase: "DXR-GI",
        rva: 0x00fe_5152,
        expected: &[0x4d, 0x03, 0x48, 0x18],
        action: PatchAction::RawBytes(&[0x4d, 0x03, 0x48, 0x38]),
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x16f169b",
        phase: "DXR-GI",
        rva: 0x016f_169b,
        expected: &[0x4c, 0x03, 0x40, 0x18],
        action: PatchAction::RawBytes(&[0x4c, 0x03, 0x40, 0x38]),
    },
    FnPatchSpec {
        label: "dxr_bvh_set_vb_buf_0x16f16a3",
        phase: "DXR-GI",
        rva: 0x016f_16a3,
        expected: &[0xe8, 0xe8, 0xb3, 0x94, 0x03],
        action: PatchAction::PcSetBvhRecordVb { site: 1 },
    },
    FnPatchSpec {
        label: "dxr_bvh_set_vb_cg_0x503c4f3",
        phase: "DXR-GI",
        rva: 0x0503_c4f3,
        expected: &[0xe8, 0x98, 0x05, 0x00, 0x00],
        action: PatchAction::PcSetBvhRecordVb { site: 2 },
    },
    FnPatchSpec {
        label: "dxr_cg_copy_mirror_0x536eca8",
        phase: "DXR-GI",
        rva: 0x0536_eca8,
        expected: &[0xc5, 0xfc, 0x10, 0x07, 0xc5, 0xfc, 0x10, 0x4f, 0x10],
        action: PatchAction::PcTagCompactGeom {
            site: 10,
            resume_rva: 0x0536_ecb1,
        },
    },
    FnPatchSpec {
        label: "dxr_cg_copy_stack_0x3269bc8",
        phase: "DXR-GI",
        rva: 0x0326_9bc8,
        expected: &[0xc5, 0xfe, 0x7f, 0x84, 0x24, 0xc8, 0x01, 0x00, 0x00],
        action: PatchAction::PcTagCompactGeom {
            site: 11,
            resume_rva: 0x0326_9bd1,
        },
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x2490412",
        phase: "DXR-GI",
        rva: 0x0249_0412,
        expected: &[0x4d, 0x03, 0x48, 0x18],
        action: PatchAction::RawBytes(&[0x4d, 0x03, 0x48, 0x38]),
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x3261883",
        phase: "DXR-GI",
        rva: 0x0326_1883,
        expected: &[0x48, 0x8b, 0x40, 0x18],
        action: PatchAction::RawBytes(&[0x48, 0x8b, 0x40, 0x38]),
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x3269914",
        phase: "DXR-GI",
        rva: 0x0326_9914,
        expected: &[0x4d, 0x8b, 0x49, 0x18, 0x4c, 0x89, 0x8c, 0x24, 0xa0, 0x00, 0x00, 0x00],
        action: PatchAction::PcTagCompactGeom {
            site: 1,
            resume_rva: 0x0326_9920,
        },
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x326995a",
        phase: "DXR-GI",
        rva: 0x0326_995a,
        expected: &[0x49, 0x8b, 0x42, 0x18],
        action: PatchAction::RawBytes(&[0x49, 0x8b, 0x42, 0x38]),
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x326b7f8",
        phase: "DXR-GI",
        rva: 0x0326_b7f8,
        expected: &[0x4c, 0x8b, 0x70, 0x18, 0x4c, 0x89, 0x35, 0xdd, 0x24, 0x1a, 0x05],
        action: PatchAction::PcTagCompactGeom {
            site: 2,
            resume_rva: 0x0326_b803,
        },
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x326b838",
        phase: "DXR-GI",
        rva: 0x0326_b838,
        expected: &[0x4d, 0x8b, 0x50, 0x18],
        action: PatchAction::RawBytes(&[0x4d, 0x8b, 0x50, 0x38]),
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x326b8e0",
        phase: "DXR-GI",
        rva: 0x0326_b8e0,
        expected: &[0x4c, 0x8b, 0x48, 0x18, 0x4c, 0x89, 0x0d, 0x25, 0x24, 0x1a, 0x05],
        action: PatchAction::PcTagCompactGeom {
            site: 3,
            resume_rva: 0x0326_b8eb,
        },
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x326b91d",
        phase: "DXR-GI",
        rva: 0x0326_b91d,
        expected: &[0x49, 0x8b, 0x48, 0x18],
        action: PatchAction::RawBytes(&[0x49, 0x8b, 0x48, 0x38]),
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x326ce0b",
        phase: "DXR-GI",
        rva: 0x0326_ce0b,
        expected: &[0x4d, 0x8b, 0x40, 0x18, 0x41, 0xc1, 0xea, 0x0a, 0x4c, 0x89, 0x41, 0x08],
        action: PatchAction::PcTagCompactGeom {
            site: 6,
            resume_rva: 0x0326_ce17,
        },
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x326ce36",
        phase: "DXR-GI",
        rva: 0x0326_ce36,
        expected: &[0x48, 0x8b, 0x52, 0x18],
        action: PatchAction::RawBytes(&[0x48, 0x8b, 0x52, 0x38]),
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x4ee031e",
        phase: "DXR-GI",
        rva: 0x04ee_0319,
        expected: &[
            0x49, 0x8d, 0x74, 0x10, 0x08, 0x4d, 0x8b, 0x5b, 0x18, 0x4d, 0x89, 0x5c, 0x10, 0x10,
        ],
        action: PatchAction::PcTagCompactGeom {
            site: 7,
            resume_rva: 0x04ee_0327,
        },
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x503be20",
        phase: "DXR-GI",
        rva: 0x0503_be20,
        expected: &[0x4d, 0x8b, 0x52, 0x18, 0x4e, 0x89, 0x54, 0x39, 0x10],
        action: PatchAction::PcTagCompactGeom {
            site: 8,
            resume_rva: 0x0503_be29,
        },
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x503be72",
        phase: "DXR-GI",
        rva: 0x0503_be72,
        expected: &[0x4c, 0x03, 0x4a, 0x18],
        action: PatchAction::RawBytes(&[0x4c, 0x03, 0x4a, 0x38]),
    },
    // Second 2-geom dynamic BLAS builder (`0x0552d4c0`, twin of `0x0326b1e0`): read PC GPU VA at
    // `[buf + 0x38]` instead of Xbox UMA `[buf + 0x18]` + OI-017 `compact_geom[1..4]` tagging.
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x552deb3",
        phase: "DXR-GI",
        rva: 0x0552_deb3,
        expected: &[0x4c, 0x8b, 0x59, 0x18, 0x4c, 0x89, 0x1d, 0x22, 0xfe, 0xed, 0x02],
        action: PatchAction::PcTagCompactGeom {
            site: 4,
            resume_rva: 0x0552_debe,
        },
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x552def0",
        phase: "DXR-GI",
        rva: 0x0552_def0,
        expected: &[0x48, 0x8b, 0x42, 0x18],
        action: PatchAction::RawBytes(&[0x48, 0x8b, 0x42, 0x38]),
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x552df8a",
        phase: "DXR-GI",
        rva: 0x0552_df8a,
        expected: &[0x4c, 0x8b, 0x59, 0x18, 0x4c, 0x89, 0x1d, 0x7b, 0xfd, 0xed, 0x02],
        action: PatchAction::PcTagCompactGeom {
            site: 5,
            resume_rva: 0x0552_df95,
        },
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x552dfc8",
        phase: "DXR-GI",
        rva: 0x0552_dfc8,
        expected: &[0x48, 0x8b, 0x42, 0x18],
        action: PatchAction::RawBytes(&[0x48, 0x8b, 0x42, 0x38]),
    },
    // `0x01eb72d0` (`0x01eb774f..0x01eb7857`): sole producer of dynamic RTAS mesh VB/IB pointers
    // (`[rbx + idx*8 + 0x70]` and `[rbx + idx*8 + 0xd0]`) consumed by `0x0326be60`. Allocate
    // directly from native `D3D12_HEAP_TYPE_UPLOAD` memory at birth and store real PC GPU VAs
    // into `+0x70`/`+0xd0` so `0x0326c13e`/`0x0326c180` stay unpatched (zero CPU->GPU VA translation).
    FnPatchSpec {
        label: "dxr_upload_dyn_mesh_0x1eb774f",
        phase: "DXR-GI",
        rva: 0x01eb_774f,
        expected: &[
            0x44, 0x0f, 0xb7, 0x7f, 0x48, // movzx r15d, word ptr [rdi + 0x48]
            0x44, 0x0f, 0xb7, 0x67, 0x58, // movzx r12d, word ptr [rdi + 0x58]
            0x41, 0xb8, 0x01, 0x00, 0x00, 0x00, // mov r8d, 1
            0xba, 0x04, 0x00, 0x00, 0x00, // mov edx, 4
            0x41, 0xb9, 0x01, 0x00, 0x00, 0x00, // mov r9d, 1
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_rtas_upload_dyn_mesh",
            // vzeroupper; mov rcx, rbx; mov rdx, rdi (9B) + call rel32 (5B)
            prefix: &[0xc5, 0xf8, 0x77, 0x48, 0x89, 0xd9, 0x48, 0x89, 0xfa],
            // mov ecx, eax (2B); jmp 0x01eb7857 (rel32 = 0x1eb7857 - 0x1eb7764 = 0xf3) (5B)
            suffix: &[0x89, 0xc1, 0xe9, 0xf3, 0x00, 0x00, 0x00],
        },
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x5c0c3dc",
        phase: "DXR-GI",
        rva: 0x05c0_c3dc,
        expected: &[0x48, 0x8b, 0x49, 0x18, 0x44, 0x8b, 0x42, 0x08],
        action: PatchAction::PcTagCompactGeom {
            site: 9,
            resume_rva: 0x05c0_c3e4,
        },
    },
    FnPatchSpec {
        label: "dxr_buf_gpuva_0x5c0c41a",
        phase: "DXR-GI",
        rva: 0x05c0_c41a,
        expected: &[0x48, 0x8b, 0x4a, 0x18],
        action: PatchAction::RawBytes(&[0x48, 0x8b, 0x4a, 0x38]),
    },
    // Build-time PC DXR winding-flip (`bit 2` -> `compact_geom + 0x04` `swap_delta`, `StrideInBytes & 0x7FFF`)
    // at RAGE's only two bit-15 `0x8000` stride-packing sites (`0x00acfd7a` & `0x000756d2..0x00075744`),
    // plus build-time `0x10` 16B-aligned `Transform3x4` prebuild sentinel at `0x04ee2a9f`.
    FnPatchSpec {
        label: "dxr_blas_winding_swap_0xacfd7a",
        phase: "DXR-GI",
        rva: 0x00ac_fd7a,
        expected: &[
            0x48, 0x8b, 0x06,
            0x43, 0x0f, 0xb7, 0x4c, 0x3d, 0x1a,
            0x42, 0x0f, 0xb6, 0x04, 0x38,
            0x81, 0xe1, 0xff, 0x7f, 0x00, 0x00,
            0xc1, 0xe8, 0x02,
            0xc1, 0xe0, 0x0f,
            0x0f, 0xb7, 0xc0,
            0x48, 0x09, 0xc8,
            0xb9, 0x30, 0x00, 0x00, 0x00,
        ],
        action: PatchAction::EmitStubJmpBack {
            code: &[
                0x48, 0x8b, 0x06,                         // mov rax, [rsi]
                0x42, 0xf6, 0x04, 0x38, 0x04,             // test byte ptr [rax+r15], 4
                0x74, 0x09,                               // jz +9
                0x43, 0x8b, 0x54, 0x3d, 0x04,             // mov edx, [r13+r15+4]
                0x49, 0x01, 0x56, 0x20,                   // add [r14+0x20], rdx
                0x43, 0x0f, 0xb7, 0x44, 0x3d, 0x1a,       // movzx eax, word ptr [r13+r15+0x1a]
                0x25, 0xff, 0x7f, 0x00, 0x00,             // and eax, 0x7fff
                0xb9, 0x30, 0x00, 0x00, 0x00,             // mov ecx, 0x30
            ],
            resume_rva: 0x00ac_fd9f,
        },
    },
    FnPatchSpec {
        label: "dxr_blas_stride_clean_0x756d2",
        phase: "DXR-GI",
        rva: 0x0007_56d2,
        expected: &[
            0x48, 0x8b, 0x0e,
            0x43, 0x0f, 0xb7, 0x44, 0x25, 0x1a,
            0x42, 0x0f, 0xb6, 0x0c, 0x21,
            0x25, 0xff, 0x7f, 0x00, 0x00,
            0xc1, 0xe9, 0x02,
            0xc1, 0xe1, 0x0f,
            0x0f, 0xb7, 0xc9,
            0x48, 0x09, 0xc1,
            0x49, 0x89, 0x4f, 0x30,
        ],
        action: PatchAction::RawBytes(&[
            0x43, 0x0f, 0xb7, 0x44, 0x25, 0x1a,           // movzx eax, word ptr [r13+r12+0x1a]
            0x25, 0xff, 0x7f, 0x00, 0x00,                 // and eax, 0x7fff
            0x49, 0x89, 0x47, 0x30,                       // mov [r15+0x30], rax
            0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
            0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
        ]),
    },
    FnPatchSpec {
        label: "dxr_blas_winding_swap_0x7573b",
        phase: "DXR-GI",
        rva: 0x0007_573b,
        expected: &[
            0x49, 0x89, 0x47, 0x20,
            0x43, 0x8b, 0x44, 0x25, 0x24,
        ],
        action: PatchAction::EmitStubJmpBack {
            code: &[
                0x48, 0x8b, 0x0e,                         // mov rcx, [rsi]
                0x42, 0xf6, 0x04, 0x21, 0x04,             // test byte ptr [rcx+r12], 4
                0x74, 0x08,                               // jz +8
                0x43, 0x8b, 0x54, 0x25, 0x04,             // mov edx, [r13+r12+4]
                0x48, 0x01, 0xd0,                         // add rax, rdx
                0x49, 0x89, 0x47, 0x20,                   // mov [r15+0x20], rax
                0x43, 0x8b, 0x44, 0x25, 0x24,             // mov eax, [r13+r12+0x24]
            ],
            resume_rva: 0x0007_5744,
        },
    },
    FnPatchSpec {
        label: "dxr_prebuild_xform_sentinel_0x4ee2a9f",
        phase: "DXR-GI",
        rva: 0x04ee_2a9f,
        expected: &[0x4c, 0x3b, 0x01, 0x48, 0x19, 0xdb],
        action: PatchAction::EmitStubJmpBack {
            code: &[
                0x4c, 0x3b, 0x01,                         // cmp r8, [rcx]
                0xbb, 0x10, 0x00, 0x00, 0x00,             // mov ebx, 0x10
                0x49, 0x0f, 0x44, 0xd8,                   // cmove rbx, r8
            ],
            resume_rva: 0x04ee_2aa5,
        },
    },
    // Round 24 Issue 1: fast-clear aliased half-res Specular Reflection radiance target
    // (`0x0876e210[mode]`: Opaque #324 / Water #300 / Alpha #312) to (0,0,0,0) at the top
    // of `sr_tracing_main` (`0x035915a0`) before `CS_RayPrePass_*` / `CS_DeferredFallbacks*`.
    FnPatchSpec {
        label: "sr_tracing_clear_radiance_0x35916d9",
        phase: "R24-SR",
        rva: 0x0359_16d9,
        expected: &[0x4c, 0x8d, 0xb0, 0xa0, 0x09, 0x00, 0x00, 0x41, 0x8b, 0x06],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_sr_clear_radiance",
            // `lea r14, [rax + 0x9a0]`; `mov rcx, rsi`; `mov edx, [r14]`; `sub rsp, 0x20`
            prefix: &[
                0x4c, 0x8d, 0xb0, 0xa0, 0x09, 0x00, 0x00,
                0x48, 0x89, 0xf1,
                0x41, 0x8b, 0x16,
                0x48, 0x83, 0xec, 0x20,
            ],
            // `add rsp, 0x20`; `mov eax, [r14]`
            suffix: &[0x48, 0x83, 0xc4, 0x20, 0x41, 0x8b, 0x06],
            resume_rva: 0x0359_16e3,
        },
    },
    // Round 25 Sec 3: default-OFF lightweight per-frame Main/Render thread boundary timing
    // (`GTA6_FRAME_TRACE=1`). When unset, forwards directly to `0x023cf6a0` / `0x043c38a0`.
    FnPatchSpec {
        label: "diag_main_sync_0x8126a2",
        phase: "R25-Diag",
        rva: 0x0081_26a2,
        expected: &[0xe8, 0xf9, 0xcf, 0xbb, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_diag_main_sync",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "diag_rt_exec_0x23cf4ed",
        phase: "R25-Diag",
        rva: 0x023c_f4ed,
        expected: &[0xe8, 0xae, 0x43, 0xff, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_diag_rt_exec",
            prefix: &[],
            suffix: &[],
        },
    },
    // Round 60 / F-15: pure x86-64 time-based `phVerletCloth` / `ropeInstance` solver rewrite.
    // Replaces Xbox 30 Hz fixed-step assumptions with real `dt_game`, conditional substepping,
    // exponential air/water damping, wind drag scaling, continuous XPBD stiffness relaxation,
    // and Q16.16 30 Hz-equivalent 3.0 s / 0.1 s sleep grace timers.
    FnPatchSpec {
        label: "f15_verlet_set_dt_0x476cc10",
        phase: "R60-F15",
        rva: 0x0476_cc10,
        expected: &[
            0xc7, 0x41, 0x10, 0x89, 0x88, 0x08, 0x3d, 0xc5, 0xfa, 0x11, 0x49, 0x14, 0xc7, 0x41,
            0x18, 0x00, 0x00, 0x00, 0x00, 0xc3,
        ],
        action: PatchAction::PcF15Cloth(f15_cloth_patches::F15ClothStub::VerletSetDt),
    },
    FnPatchSpec {
        label: "f15_verlet_substep_0x53c00a9",
        phase: "R60-F15",
        rva: 0x053c_00a9,
        expected: &[
            0xc5, 0xfa, 0x10, 0x56, 0x14, 0xc4, 0xe2, 0x79, 0x18, 0x46, 0x10, 0x48, 0x89, 0xd9,
            0x48, 0x89, 0xfa, 0xc5, 0xf8, 0x29, 0x44, 0x24, 0x20, 0xe8, 0x3b, 0x92, 0x3b, 0xfb,
        ],
        action: PatchAction::PcF15Cloth(f15_cloth_patches::F15ClothStub::VerletSubstep),
    },
    FnPatchSpec {
        label: "f15_verlet_wind_drag_0x476cf1b",
        phase: "R60-F15",
        rva: 0x0476_cf1b,
        expected: &[0xc5, 0x92, 0x59, 0x05, 0xb9, 0x9f, 0x85, 0x01],
        action: PatchAction::PcF15Cloth(f15_cloth_patches::F15ClothStub::VerletWindDrag),
    },
    FnPatchSpec {
        label: "f15_verlet_exp_damp_0x476d5b4",
        phase: "R60-F15",
        rva: 0x0476_d5b4,
        expected: &[0xc5, 0xd8, 0x58, 0xd2, 0xc5, 0xe0, 0x59, 0xde, 0xc5, 0xe8, 0x58, 0xd3],
        action: PatchAction::PcF15Cloth(f15_cloth_patches::F15ClothStub::VerletExpDamp),
    },
    FnPatchSpec {
        label: "f15_verlet_stiff_xpbd_0x507cdbd",
        phase: "R60-F15",
        rva: 0x0507_cdbd,
        expected: &[0xc4, 0xe2, 0x79, 0xa8, 0xf2],
        action: PatchAction::PcF15Cloth(f15_cloth_patches::F15ClothStub::VerletStiffXpbd),
    },
    FnPatchSpec {
        label: "f15_verlet_sleep_acc_0xc69f48",
        phase: "R60-F15",
        rva: 0x00c6_9f48,
        expected: &[
            0x8b, 0x81, 0xec, 0x00, 0x00, 0x00, 0x48, 0x89, 0xce, 0x83, 0xf8, 0x59, 0x77, 0x08,
            0xff, 0xc0, 0x89, 0x86, 0xec, 0x00, 0x00, 0x00,
        ],
        action: PatchAction::PcF15Cloth(f15_cloth_patches::F15ClothStub::VerletSleepAcc),
    },
    FnPatchSpec {
        label: "f15_verlet_sleep_cmp3_0xc6ac54",
        phase: "R60-F15",
        rva: 0x00c6_ac54,
        expected: &[
            0x83, 0xbe, 0xec, 0x00, 0x00, 0x00, 0x03, 0x0f, 0x82, 0x08, 0x01, 0x00, 0x00,
        ],
        action: PatchAction::PcF15Cloth(f15_cloth_patches::F15ClothStub::VerletSleepCmp3),
    },
    FnPatchSpec {
        label: "f15_verlet_sleep_cmp90_0x53c01fc",
        phase: "R60-F15",
        rva: 0x053c_01fc,
        expected: &[
            0x83, 0xbf, 0xec, 0x00, 0x00, 0x00, 0x5a, 0x0f, 0x82, 0x49, 0x02, 0x00, 0x00,
        ],
        action: PatchAction::PcF15Cloth(f15_cloth_patches::F15ClothStub::VerletSleepCmp90),
    },
    // R63 (`F-02`): continuous exponential time-scaling of `weathering:CS_Accumulate`
    // CB+48 (0.97) and CB+152 (0.80) per-frame decay factors in `weathering_CB_fill`.
    FnPatchSpec {
        label: "f02_weathering_cb_decay_0xa9d1ac",
        phase: "R63-F02",
        rva: 0x00a9_d1ac,
        expected: &[
            0xc5, 0xfa, 0x10, 0x05, 0x28, 0x27, 0xcd, 0x07, 0x0f, 0xb6, 0x05, 0x92, 0x27, 0xcd,
            0x07, 0xc5, 0xfa, 0x11, 0x84, 0x24, 0xc8, 0x00, 0x00, 0x00, 0xc5, 0xfb, 0x10, 0x05,
            0x18, 0x27, 0xcd, 0x07, 0xc5, 0xfb, 0x11, 0x44, 0x24, 0x60,
        ],
        action: PatchAction::PcF02WeatheringCbDecay,
    },
    // R64 (`F-03`): time-base `WindNew` Jacobi projection iteration loop (`0x0237_6511`,
    // `N_eff = clamp(floor(N_30 * min(30 * dt_this, 1.0) + 0.5), 1, N_30)`) and paired
    // `CS_PreProjection` initial pressure scale `pInit[0..1] * clamp(30 * dt_this, 0.0, 2.0)`
    // (`0x050b_9287`), preserving 0 ULP bit-exact 30 fps anchor.
    FnPatchSpec {
        label: "f03_windnew_proj_iters_0x2376511",
        phase: "R64-F03",
        rva: 0x0237_6511,
        expected: &[
            0x41, 0xff, 0xc6, 0x44, 0x3b, 0x77, 0x70, 0x0f, 0x82, 0x72, 0xff, 0xff, 0xff,
        ],
        action: PatchAction::PcF03WindNew(f03_windnew_patches::F03WindNewStub::ProjIters),
    },
    FnPatchSpec {
        label: "f03_windnew_pinit_scale_0x50b9287",
        phase: "R64-F03",
        rva: 0x050b_9287,
        expected: &[0x48, 0x8b, 0x41, 0x5c, 0x48, 0x89, 0x42, 0x38],
        action: PatchAction::PcF03WindNew(f03_windnew_patches::F03WindNewStub::PInitScale),
    },
    // R65 (`F-06` & `F-09` EXE targeted cleanup): pure x86-64 `.gta6pc` patches for proven
    // Class (a) gameplay / animation / AI / update-queue sites (`R65-F06` x1, `R65-F09` x5).
    FnPatchSpec {
        label: "f06_ped_dt_floor_0xb74de9",
        phase: "R65-F06",
        rva: 0x00b7_4de9,
        expected: &[
            0xc5, 0xfa, 0x10, 0x40, 0x54, 0xc5, 0xfa, 0x10, 0x0d, 0x2a, 0x22, 0x45, 0x05, 0xc4,
            0xe2, 0x79, 0x18, 0x15, 0x11, 0x50, 0x5e, 0x05, 0xc5, 0xf2, 0x5d, 0xc8, 0xc5, 0xfa,
            0xc2, 0x05, 0x04, 0x50, 0x5e, 0x05, 0x01, 0xc4, 0xe3, 0x71, 0x4a, 0xc2, 0x00,
        ],
        action: PatchAction::PcR65ExeCleanup(r65_exe_cleanup_patches::R65ExeCleanupStub::F06PedDtFloor),
    },
    FnPatchSpec {
        label: "f09a_anim_blend_win_0x590294c",
        phase: "R65-F09",
        rva: 0x0590_294c,
        expected: &[
            0x8b, 0x0d, 0xf2, 0xc5, 0x2b, 0x05, 0x2b, 0x48, 0x48, 0x81, 0xf9, 0x2c, 0x01, 0x00,
            0x00, 0x73, 0xdb,
        ],
        action: PatchAction::PcR65ExeCleanup(r65_exe_cleanup_patches::R65ExeCleanupStub::F09aAnimBlendWin),
    },
    FnPatchSpec {
        label: "f09b_ai_timeout_wr_0x31b2425",
        phase: "R65-F09",
        rva: 0x031b_2425,
        expected: &[
            0x8b, 0x05, 0x19, 0xcb, 0xa0, 0x07, 0x89, 0x86, 0x14, 0x02, 0x00, 0x00,
        ],
        action: PatchAction::PcR65ExeCleanup(r65_exe_cleanup_patches::R65ExeCleanupStub::F09bAiTimeoutWr),
    },
    FnPatchSpec {
        label: "f09b_ai_timeout_cmp_0x31b2489",
        phase: "R65-F09",
        rva: 0x031b_2489,
        expected: &[
            0x8b, 0x05, 0xb5, 0xca, 0xa0, 0x07, 0x2b, 0x86, 0x14, 0x02, 0x00, 0x00, 0x83, 0xf8,
            0x5a, 0x0f, 0x82, 0x47, 0xff, 0xff, 0xff,
        ],
        action: PatchAction::PcR65ExeCleanup(r65_exe_cleanup_patches::R65ExeCleanupStub::F09bAiTimeoutCmp),
    },
    FnPatchSpec {
        label: "f09d_queue_age_wr_0x1544cf6",
        phase: "R65-F09",
        rva: 0x0154_4cf6,
        expected: &[
            0x8b, 0x05, 0x48, 0xa2, 0x67, 0x09, 0x89, 0x81, 0x7c, 0x02, 0x00, 0x00,
        ],
        action: PatchAction::PcR65ExeCleanup(r65_exe_cleanup_patches::R65ExeCleanupStub::F09dQueueAgeWr),
    },
    FnPatchSpec {
        label: "f09d_queue_age_shl_0x1307164",
        phase: "R65-F09",
        rva: 0x0130_7164,
        expected: &[
            0x8b, 0x05, 0xda, 0x7d, 0x8b, 0x09, 0x2b, 0x86, 0x7c, 0x02, 0x00, 0x00, 0xb9, 0x01,
            0x00, 0x00, 0x00, 0xc4, 0xe2, 0x79, 0xf7, 0xc1, 0xc4, 0xe1, 0xea, 0x2a, 0xc8,
        ],
        action: PatchAction::PcR65ExeCleanup(r65_exe_cleanup_patches::R65ExeCleanupStub::F09dQueueAgeShl),
    },
    // R68-F10 (`F-10` TrailMap): continuous exp(-tm_dt/T_fade) decay + dt-scaled blur4_50 +
    // unused cb_params+44 per-frame seed (0 new CBs/descriptors) paired with generic DXIL pass.
    FnPatchSpec {
        label: "f10_mat_decay_exp_0x50ecccc",
        phase: "R68-F10",
        rva: 0x050e_cccc,
        expected: &[
            0xc5, 0xea, 0x5c, 0x22, 0xbf, 0x70, 0x08, 0x00, 0x00, 0xc4, 0xc1, 0x7a, 0x10, 0x5b,
            0x54, 0xc4, 0xc1, 0x7a, 0x11, 0x58, 0x04, 0xc5, 0xe0, 0x57, 0xdb, 0xc5, 0xea, 0x5d,
            0xec, 0xc5, 0xda, 0xc2, 0xe3, 0x01, 0xc5, 0xd8, 0x55, 0xe5, 0xc4, 0xc1, 0x7a, 0x11,
            0x60, 0x08,
        ],
        action: PatchAction::PcR68P2Tail(r68_p2_tail_patches::R68P2TailStub::F10MatDecayExp),
    },
    FnPatchSpec {
        label: "f10_mat_blur4_dt_0x50ecd5f",
        phase: "R68-F10",
        rva: 0x050e_cd5f,
        expected: &[
            0xc4, 0xc1, 0x7a, 0x10, 0x63, 0x50, 0xc4, 0xc1, 0x7a, 0x11, 0x60, 0x3c,
        ],
        action: PatchAction::PcR68P2Tail(r68_p2_tail_patches::R68P2TailStub::F10MatBlur4Dt),
    },
    FnPatchSpec {
        label: "f10_cb_frame_seed_0x35bc526",
        phase: "R68-F10",
        rva: 0x035b_c526,
        expected: &[0xc5, 0xfa, 0x11, 0x4c, 0x24, 0x44, 0x89, 0x44, 0x24, 0x60],
        action: PatchAction::PcR68P2Tail(r68_p2_tail_patches::R68P2TailStub::F10CbFrameSeed),
    },
    // R68-F17 (`F-17` `F17-1` `PedDirtUpdate 0x02969620` 2.0 s throttled branch): pass accumulated
    // elapsed time `min(xmm7, 10.0f)` (filtering `1e8f` init sentinel & NaN) instead of single-frame `xmm6`.
    FnPatchSpec {
        label: "f17_ped_dirt_throttle_dt_0x2969670",
        phase: "R68-F17",
        rva: 0x0296_9670,
        expected: &[
            0xc5, 0xfa, 0x10, 0x05, 0x5c, 0x05, 0x7f, 0x03, 0xc5, 0xf8, 0x2e, 0xc7, 0x0f, 0x87,
            0x1b, 0x01, 0x00, 0x00,
        ],
        action: PatchAction::PcR68P2Tail(r68_p2_tail_patches::R68P2TailStub::F17PedDirtThrottleDt),
    },
    // R68-F01 (`F-01` accessory `CS_CreateDisturberTrailMap` at `0x00aa2c97`): gate ONLY the
    // `Dispatch` call (post-barriers & post-grid-shift) on per-grid `swe_30hz_seq` step change
    // or reset flags (`R8_UNORM` format + shared `CB+0x20` with `CS_ApplyDisturb`).
    FnPatchSpec {
        label: "f01_disturber_trail_30hz_gate_0xaa2c97",
        phase: "R68-F01",
        rva: 0x00aa_2c97,
        expected: &[
            0x48, 0x8b, 0x06, 0x48, 0x89, 0xf1, 0x89, 0xfa, 0x41, 0x89, 0xf8, 0x41, 0xb9, 0x01,
            0x00, 0x00, 0x00, 0x48, 0x8b, 0x80, 0x60, 0x01, 0x00, 0x00,
        ],
        action: PatchAction::PcR68P2Tail(
            r68_p2_tail_patches::R68P2TailStub::F01DisturberTrail30HzGate,
        ),
    },
    // R68-F15 (`F-15` `SecMotion` outer layer — §8.5 Proposals 1 & 2):
    // 1) `0.5 ms/tick` keepalive (`init=198 = 99 ms`, decrement `clamp(round(sys_dt*2000),1,198)`);
    // 2) continuous-time EMA weight `alpha = 1 - exp2(-30*clamp(sys_dt, 1/3000, 0.1))`.
    FnPatchSpec {
        label: "f15_secmo_ka3_init_0x27bfb70",
        phase: "R68-F15",
        rva: 0x027b_fb70,
        expected: &[0xc6, 0x81, 0xa3, 0x03, 0x00, 0x00, 0x03],
        action: PatchAction::RawBytes(&[0xc6, 0x81, 0xa3, 0x03, 0x00, 0x00, 0xc6]),
    },
    FnPatchSpec {
        label: "f15_secmo_ka4_init_0x522dec6",
        phase: "R68-F15",
        rva: 0x0522_dec6,
        expected: &[0xc6, 0x83, 0xa4, 0x03, 0x00, 0x00, 0x03],
        action: PatchAction::RawBytes(&[0xc6, 0x83, 0xa4, 0x03, 0x00, 0x00, 0xc6]),
    },
    FnPatchSpec {
        label: "f15_secmo_ka3_reset_0x522df47",
        phase: "R68-F15",
        rva: 0x0522_df47,
        expected: &[0xb1, 0x03],
        action: PatchAction::RawBytes(&[0xb1, 0xc6]),
    },
    FnPatchSpec {
        label: "f15_secmo_ka4_dec_0x522df67",
        phase: "R68-F15",
        rva: 0x0522_df67,
        expected: &[
            0x8a, 0x8b, 0xa4, 0x03, 0x00, 0x00, 0x84, 0xc9, 0x74, 0x3a, 0xfe, 0xc9, 0x88, 0x8b,
            0xa4, 0x03, 0x00, 0x00, 0xe9, 0x52, 0xff, 0xff, 0xff,
        ],
        action: PatchAction::PcR68P2Tail(r68_p2_tail_patches::R68P2TailStub::F15SecMoKa4Dec),
    },
    FnPatchSpec {
        label: "f15_secmo_ka3_dec_0x522df7e",
        phase: "R68-F15",
        rva: 0x0522_df7e,
        expected: &[
            0x8a, 0x8b, 0xa3, 0x03, 0x00, 0x00, 0x84, 0xc9, 0x74, 0x04, 0xfe, 0xc9, 0xeb, 0xc5,
        ],
        action: PatchAction::PcR68P2Tail(r68_p2_tail_patches::R68P2TailStub::F15SecMoKa3Dec),
    },
    FnPatchSpec {
        label: "f15_secmo_ema_dt_0x522de38",
        phase: "R68-F15",
        rva: 0x0522_de38,
        expected: &[
            0xc4, 0xe2, 0x79, 0x18, 0x1d, 0x9b, 0x90, 0xd9, 0x00, 0xc4, 0xe2, 0x79, 0x18, 0x25,
            0x8e, 0x90, 0xd9, 0x00, 0xc5, 0xe8, 0x57, 0xd2, 0x80, 0x3d, 0x43, 0xe7, 0x7b, 0x05,
            0x00, 0xc5, 0xf2, 0x5f, 0xc8, 0xc5, 0xfa, 0x5e, 0xc1, 0xc5, 0xfa, 0x10, 0x0d, 0x1f,
            0xbb, 0x67, 0x02, 0xc5, 0xf2, 0xc2, 0xd2, 0x04, 0xc4, 0xe3, 0x59, 0x4a, 0xd3, 0x20,
            0xc5, 0xfa, 0x5c, 0xc1, 0xc4, 0xe2, 0x69, 0xa9, 0xc1, 0xc5, 0xfa, 0x11, 0x05, 0x03,
            0xbb, 0x67, 0x02,
        ],
        action: PatchAction::PcR68P2Tail(r68_p2_tail_patches::R68P2TailStub::F15SecMoEmaDt),
    },
    // R68-F04 (`F-04` `OceanWaveSim` refresh gate `0x01fe49b0`): remove `sys_seq & 1` parity skip
    // (`0x0020cc20` & `0x008d1cb0` are pure read-only queries; sole caller `0x008d0fc9` sets
    // `[rdi+0x855] = al`), eliminating frame-rate-dependent odd/even refresh cadence.
    FnPatchSpec {
        label: "f04_ocean_refresh_no_parity_0x1fe49b0",
        phase: "R68-F04",
        rva: 0x01fe_49b0,
        expected: &[
            0x48, 0x83, 0xec, 0x28, 0xe8, 0x67, 0x82, 0x22, 0xfe, 0x48, 0x89, 0xc1, 0xe8, 0xef,
            0xd2, 0x8e, 0xfe, 0x8b, 0x0d, 0xc5, 0xed, 0x95, 0x08, 0xf6, 0xc1, 0x01, 0x0f, 0x94,
            0xc1, 0x34, 0x01, 0x08, 0xc8, 0x48, 0x83, 0xc4, 0x28, 0xc3,
        ],
        action: PatchAction::ReturnConstU32(1),
    },
    // R68-F15 (`F-15` `SecMotion` outer refcount-release `0x00b7d030 @ 0x00b7d0a8`): 4th and final
    // keepalive init write `mov byte ptr [rsi + 0x3a3], 3` -> `198` (`0xC6` = `99.0 ms` in 0.5 ms/tick)
    // caught by live RX 9070 `ka3==3` self-audit & exhaustive `.text` `+0x3a3` scan.
    FnPatchSpec {
        label: "f15_secmo_ka3_release_0xb7d0a8",
        phase: "R68-F15",
        rva: 0x00b7_d0a8,
        expected: &[0xc6, 0x86, 0xa3, 0x03, 0x00, 0x00, 0x03],
        action: PatchAction::RawBytes(&[0xc6, 0x86, 0xa3, 0x03, 0x00, 0x00, 0xc6]),
    },
    // Native PC firearm trigger pull (`0x01736ef0`, `CWeaponFiringComponent::GetWeaponTriggerPull`,
    // vtable+0x98): bypass Xbox-only `ioTriggerBinding` path at `0x01736f45..0x01737005` so on-foot
    // firearms read `ActionNode 51` (`INPUT_ATTACK`) uniformly for both KBM LMB and XInput RT.
    FnPatchSpec {
        label: "kbm_weapon_trigger_action51_0x1736f45",
        phase: "Plat",
        rva: 0x0173_6f45,
        expected: &[0x83, 0xf8, 0x33, 0x0f, 0x85, 0x9d, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xe9, 0xa1, 0x00, 0x00, 0x00, 0x90, 0x90, 0x90, 0x90]),
    },
    // Big Map native PC mouse drag-pan (`0x02322ea0` -> `call 0x02324020` at `0x02322ec3`):
    // wraps map-camera getter and feeds LMB-drag deltas directly to `0x022daac0`.
    FnPatchSpec {
        label: "kbm_map_get_cam_0x2322ec3",
        phase: "Plat",
        rva: 0x0232_2ec3,
        expected: &[0xe8, 0x58, 0x11, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_map_get_cam",
            prefix: &[],
            suffix: &[],
        },
    },
    // Big Map native PC mouse cursor position (`0x02323392` -> `call 0x023246d0`):
    // overrides screen-center default `(0.5, 0.5)` with normalized Win32 client cursor coords.
    FnPatchSpec {
        label: "kbm_map_set_cursor_0x2323392",
        phase: "Plat",
        rva: 0x0232_3392,
        expected: &[0xe8, 0x39, 0x13, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_map_set_cursor",
            prefix: &[],
            suffix: &[],
        },
    },
    // Prompt icon token resolver (`0x05b6ca64`, sole caller of `0x01d87150` via vtable[0]):
    // resolves `~INPUT_*~` / `~ACTION_*~` to live PC keycap IDs (`100..=199`) when PC active.
    FnPatchSpec {
        label: "kbm_prompt_resolve_token_0x5b6ca64",
        phase: "Plat",
        rva: 0x05b6_ca64,
        expected: &[0xc6, 0x44, 0x24, 0x28, 0x01, 0xff, 0x10],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_resolve_prompt_token",
            prefix: &[0xc6, 0x44, 0x24, 0x28, 0x01],
            suffix: &[],
            resume_rva: 0x05b6_ca6b,
        },
    },
    // Action-ID prompt icon resolver (all 3 callers of `0x022d97d0`).
    FnPatchSpec {
        label: "kbm_prompt_action_id_0x2271dad",
        phase: "Plat",
        rva: 0x0227_1dad,
        expected: &[0xe8, 0x1e, 0x7a, 0x06, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_resolve_action_id_icon",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_prompt_action_id_0x2272103",
        phase: "Plat",
        rva: 0x0227_2103,
        expected: &[0xe8, 0xc8, 0x76, 0x06, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_resolve_action_id_icon",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_prompt_action_id_0x227220e",
        phase: "Plat",
        rva: 0x0227_220e,
        expected: &[0xe8, 0xbd, 0x75, 0x06, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_resolve_action_id_icon",
            prefix: &[],
            suffix: &[],
        },
    },
    // Action-hash prompt icon resolver (sole caller of `0x022d98a0`).
    FnPatchSpec {
        label: "kbm_prompt_action_hash_0x2271d2d",
        phase: "Plat",
        rva: 0x0227_1d2d,
        expected: &[0xe8, 0x6e, 0x7b, 0x06, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_resolve_action_hash_icon",
            prefix: &[],
            suffix: &[],
        },
    },
    // Action-group-hash prompt icon resolver (2 external callers of `0x022d9d20`).
    FnPatchSpec {
        label: "kbm_prompt_group_hash_0x2260922",
        phase: "Plat",
        rva: 0x0226_0922,
        expected: &[0xe8, 0xf9, 0x93, 0x07, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_resolve_group_hash_icon",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_prompt_group_hash_0x2271d6d",
        phase: "Plat",
        rva: 0x0227_1d6d,
        expected: &[0xe8, 0xae, 0x7f, 0x06, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_resolve_group_hash_icon",
            prefix: &[],
            suffix: &[],
        },
    },
    // Action-handle & handle-list prompt icon resolvers (last 3 external callers of `0x01b4e3d0`
    // and `0x022d9920`: `0x02260941`, `0x02271cf5`, and `0x02271cd9`).
    FnPatchSpec {
        label: "kbm_prompt_handle_0x2260941",
        phase: "Plat",
        rva: 0x0226_0941,
        expected: &[0xe8, 0x8a, 0xda, 0x8e, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_resolve_handle_icon",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_prompt_handle_0x2271cf5",
        phase: "Plat",
        rva: 0x0227_1cf5,
        expected: &[0xe8, 0xd6, 0xc6, 0x8d, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_resolve_handle_icon",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_prompt_handle_list_0x2271cd9",
        phase: "Plat",
        rva: 0x0227_1cd9,
        expected: &[0xe8, 0x42, 0x7c, 0x06, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_resolve_handle_list_icon",
            prefix: &[],
            suffix: &[],
        },
    },
    // Scaleform icon symbol formatter (`0x02a52f7d` -> `call 0x00bb7840`):
    // emits `"pc.input_icons.<Sym>"` for PC icon IDs (`>= 100`), preserving `"platform_xbsx.input_icons.Main_Button_%d"` for Xbox (`< 100`).
    FnPatchSpec {
        label: "kbm_prompt_format_sym_0x2a52f7d",
        phase: "Plat",
        rva: 0x02a5_2f7d,
        expected: &[0xe8, 0xbe, 0x48, 0x16, 0xfe],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_format_icon_symbol",
            prefix: &[],
            suffix: &[],
        },
    },
    // Native GTA VI Settings Menu integration for PC Keyboard & Mouse (`Settings -> Controls -> Input Device`).
    // All 4 call/jmp sites of `CText::Get (0x00b85cf0)` for disjoint `0x7F00_0001..=0x7F0F_FFFF` UTF-8 text labels:
    FnPatchSpec {
        label: "kbm_settings_ctext_0x0b856a4",
        phase: "Plat",
        rva: 0x00b8_56a4,
        expected: &[0xe9, 0x47, 0x06, 0x00, 0x00],
        action: PatchAction::TailJumpExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_ctext_get",
            prefix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_settings_ctext_0x10fbf9b",
        phase: "Plat",
        rva: 0x010f_bf9b,
        expected: &[0xe8, 0x50, 0x9d, 0xa8, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_ctext_get",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_settings_ctext_0x375e66f",
        phase: "Plat",
        rva: 0x0375_e66f,
        expected: &[0xe8, 0x7c, 0x76, 0x42, 0xfd],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_ctext_get",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_settings_ctext_0x375e692",
        phase: "Plat",
        rva: 0x0375_e692,
        expected: &[0xe8, 0x59, 0x76, 0x42, 0xfd],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_ctext_get",
            prefix: &[],
            suffix: &[],
        },
    },
    // Immediately before sole `call 0x00c3fa80` (`0x00c3f4ec`) inside `LocalizedText::Resolve
    // (0x00c3f3e0)`: filters `rdi`/`rdx` so KBM mode receives the native Hold-`R` Car Hotwire help
    // string (preserving all native `al==0` borrowed/pool-copy & `al==1` ownership paths), while
    // Xbox Gamepad & all other text pass bit-identically untouched.
    FnPatchSpec {
        label: "kbm_settings_expand_tokens_0x0c3f4e6",
        phase: "Plat",
        rva: 0x00c3_f4e6,
        expected: &[0x48, 0x89, 0xf1, 0x48, 0x89, 0xfa],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_expand_tokens",
            prefix: &[0x48, 0x89, 0xf1, 0x48, 0x89, 0xfa], // mov rcx, rsi; mov rdx, rdi
            suffix: &[0x48, 0x89, 0xc7, 0x48, 0x89, 0xf1, 0x48, 0x89, 0xc2], // mov rdi, rax; mov rcx, rsi; mov rdx, rax
            resume_rva: 0x00c3_f4ec,
        },
    },
    // All 4 call/jmp sites of `SettingsDP_PopulateCat (0x0239d1b0)`:
    FnPatchSpec {
        label: "kbm_settings_dp_pop_0x239d19e",
        phase: "Plat",
        rva: 0x0239_d19e,
        expected: &[0xe8, 0x0d, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_dp_populate_cat",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_settings_dp_pop_0x23acf93",
        phase: "Plat",
        rva: 0x023a_cf93,
        expected: &[0xe8, 0x18, 0x02, 0xff, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_dp_populate_cat",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_settings_dp_pop_0x23ad0ff",
        phase: "Plat",
        rva: 0x023a_d0ff,
        expected: &[0xe9, 0xac, 0x00, 0xff, 0xff],
        action: PatchAction::TailJumpExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_dp_populate_cat",
            prefix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_settings_dp_pop_0x23ad1a5",
        phase: "Plat",
        rva: 0x023a_d1a5,
        expected: &[0xe9, 0x06, 0x00, 0xff, 0xff],
        action: PatchAction::TailJumpExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_dp_populate_cat",
            prefix: &[],
        },
    },
    // All 3 call sites of `ItemSource_PopulateForCategory (0x0239d470)`:
    FnPatchSpec {
        label: "kbm_settings_itemsrc_pop_0x239d3de",
        phase: "Plat",
        rva: 0x0239_d3de,
        expected: &[0xe8, 0x8d, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_item_src_populate",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_settings_itemsrc_pop_0x23aceb5",
        phase: "Plat",
        rva: 0x023a_ceb5,
        expected: &[0xe8, 0xb6, 0x05, 0xff, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_item_src_populate",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_settings_itemsrc_pop_0x23acf63",
        phase: "Plat",
        rva: 0x023a_cf63,
        expected: &[0xe8, 0x08, 0x05, 0xff, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_item_src_populate",
            prefix: &[],
            suffix: &[],
        },
    },
    // Sole caller of `OnRadioTogglePressed (0x023accd0)`:
    FnPatchSpec {
        label: "kbm_settings_on_radio_0x2350cd9",
        phase: "Plat",
        rva: 0x0235_0cd9,
        expected: &[0xe8, 0xf2, 0xbf, 0x05, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_on_radio_pressed",
            prefix: &[],
            suffix: &[],
        },
    },
    // All 2 call sites of `RestoreDefaultSingleOption (0x023a70b0)`:
    FnPatchSpec {
        label: "kbm_settings_restore_single_0x131d0a3",
        phase: "Plat",
        rva: 0x0131_d0a3,
        expected: &[0xe8, 0x08, 0xa0, 0x08, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_restore_single",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_settings_restore_single_0x2350c98",
        phase: "Plat",
        rva: 0x0235_0c98,
        expected: &[0xe8, 0x13, 0x64, 0x05, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_restore_single",
            prefix: &[],
            suffix: &[],
        },
    },
    // Sole caller of `RestoreAllDefaults (0x023a6f10)`:
    FnPatchSpec {
        label: "kbm_settings_restore_all_0x131d0b3",
        phase: "Plat",
        rva: 0x0131_d0b3,
        expected: &[0xe8, 0x58, 0x9e, 0x08, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_restore_all",
            prefix: &[],
            suffix: &[],
        },
    },
    // Native Unapplied Changes checks (`0x0239abd0` x2 + `0x022476b0` x1):
    FnPatchSpec {
        label: "kbm_settings_has_unapplied_0x239d185",
        phase: "Plat",
        rva: 0x0239_d185,
        expected: &[0xe8, 0x46, 0xda, 0xff, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_has_unapplied_dp",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_settings_has_unapplied_0x27d91e7",
        phase: "Plat",
        rva: 0x027d_91e7,
        expected: &[0xe8, 0xe4, 0x19, 0xbc, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_has_unapplied_dp",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_settings_has_unapplied_gen_0x27d9434",
        phase: "Plat",
        rva: 0x027d_9434,
        expected: &[0xe8, 0x77, 0xe2, 0xa6, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_has_unapplied_gen",
            prefix: &[],
            suffix: &[],
        },
    },
    // Native Apply / Restore Previous (`0x023a5ed0`, `0x023a71c0`, `0x023a7250`, `0x023a7180`):
    FnPatchSpec {
        label: "kbm_settings_apply_0x131d0ff",
        phase: "Plat",
        rva: 0x0131_d0ff,
        expected: &[0xe8, 0xcc, 0x8d, 0x08, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_apply",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_settings_apply_ctrl_0x131d0d5",
        phase: "Plat",
        rva: 0x0131_d0d5,
        expected: &[0xe8, 0xe6, 0xa0, 0x08, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_apply_ctrl_scheme",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_settings_restore_prev_0x131d149",
        phase: "Plat",
        rva: 0x0131_d149,
        expected: &[0xe8, 0x02, 0xa1, 0x08, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_restore_prev",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_settings_restore_prev2_0x131d0c4",
        phase: "Plat",
        rva: 0x0131_d0c4,
        expected: &[0xe8, 0xb7, 0xa0, 0x08, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_restore_prev2",
            prefix: &[],
            suffix: &[],
        },
    },
    // Native Settings Open & Close (`0x023a5a50` x2, `0x023a5b90` x2):
    FnPatchSpec {
        label: "kbm_settings_dp_open_0x131d0f1",
        phase: "Plat",
        rva: 0x0131_d0f1,
        expected: &[0xe8, 0x5a, 0x89, 0x08, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_dp_open",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_settings_dp_open_0x23a59eb",
        phase: "Plat",
        rva: 0x023a_59eb,
        expected: &[0xe8, 0x60, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_dp_open",
            prefix: &[],
            suffix: &[],
        },
    },
    // NOTE: Do NOT patch `0x0185_d4c4` — its bytes `e8 c7 86 b4 00` are a mid-instruction false
    // positive (`75 e8` = `jne 0x185d4ad` followed by `c7 86 b4 00 00 00 00 00 00 00` = `mov [rsi+0xb4], 0`).
    FnPatchSpec {
        label: "kbm_settings_dp_close_0x2350fc9",
        phase: "Plat",
        rva: 0x0235_0fc9,
        expected: &[0xe9, 0xc2, 0x4b, 0x05, 0x00],
        action: PatchAction::TailJumpExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_dp_close",
            prefix: &[],
        },
    },
    // P0 Fix (`standard_vehicle_2lyr_compute` allocator concurrency & invariant hardening):
    // Close split-lock TOCTOU in `Vehicle2LyrUpdate` (0x00bc0380), `FreeEntry` refcount/unlock
    // race (0x00ad5066), double-alloc / `nodes[0]` free-list corruption in `AllocFromFreeList`
    // (0x02626830), `AllocFromFreeListBack` (0x02626930), `UnlinkFreeNode` (0x026268f0), and
    // `FreeBlock` exhaustion/`0xFFFF` phys_prev walk (0x00ad5100).
    FnPatchSpec {
        label: "veh_2lyr_update_lock_0xbc0380",
        phase: "P0-2Lyr",
        rva: 0x00bc_0380,
        expected: &[0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x28],
        action: PatchAction::PcVeh2LyrPool(veh_2lyr_pool_patches::Veh2LyrPoolStub::Vehicle2LyrUpdate),
    },
    FnPatchSpec {
        label: "veh_2lyr_free_entry_order_0xad5066",
        phase: "P0-2Lyr",
        rva: 0x00ad_5066,
        expected: &[
            0x48, 0x89, 0xf1, 0xe8, 0x42, 0x8a, 0x2c, 0x04, 0x48, 0x8b, 0x3d, 0x7b, 0x9f, 0x5b,
            0x08, 0x42, 0x8a, 0x44, 0x37, 0x18,
        ],
        action: PatchAction::PcVeh2LyrPool(veh_2lyr_pool_patches::Veh2LyrPoolStub::FreeEntryOrder),
    },
    FnPatchSpec {
        label: "veh_2lyr_alloc_front_0x2626830",
        phase: "P0-2Lyr",
        rva: 0x0262_6830,
        expected: &[
            0x56, 0x48, 0x83, 0xec, 0x20, 0x0f, 0xb7, 0x05, 0xf4, 0x87, 0xa6, 0x06,
        ],
        action: PatchAction::PcVeh2LyrPool(
            veh_2lyr_pool_patches::Veh2LyrPoolStub::AllocFromFreeFront,
        ),
    },
    FnPatchSpec {
        label: "veh_2lyr_alloc_back_0x2626930",
        phase: "P0-2Lyr",
        rva: 0x0262_6930,
        expected: &[
            0x56, 0x48, 0x83, 0xec, 0x20, 0x0f, 0xb7, 0x05, 0xf6, 0x86, 0xa6, 0x06,
        ],
        action: PatchAction::PcVeh2LyrPool(
            veh_2lyr_pool_patches::Veh2LyrPoolStub::AllocFromFreeBack,
        ),
    },
    FnPatchSpec {
        label: "veh_2lyr_unlink_free_0x26268f0",
        phase: "P0-2Lyr",
        rva: 0x0262_68f0,
        expected: &[0x48, 0x8b, 0x05, 0x29, 0x87, 0xa6, 0x06, 0x0f, 0xb7, 0xc9],
        action: PatchAction::PcVeh2LyrPool(veh_2lyr_pool_patches::Veh2LyrPoolStub::UnlinkFreeNode),
    },
    FnPatchSpec {
        label: "veh_2lyr_free_block_0xad5100",
        phase: "P0-2Lyr",
        rva: 0x00ad_5100,
        expected: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54],
        action: PatchAction::PcVeh2LyrPool(veh_2lyr_pool_patches::Veh2LyrPoolStub::FreeBlock),
    },
    // P0-2 Audio Mixer Native Scheduling & Timing Fix:
    // 1. Inline `MixBuffers` (0x006d8da0) on `TIME_CRITICAL` `audMixerThreadLoop` by setting
    //    `g_MixWorkerMode` (`[0x09ae9988]`) init from `2 -> 0` (eliminating `W#1` offload +
    //    `Sleep(2)` 2.5-3.0 ms waste per tick), and raise `audMixerThreadLoop` stack from
    //    32 KiB (`0x8000`) to 512 KiB (`0x80000`) to exceed `W#1`'s 350 KiB (`0x57800`) stack.
    // 2. Replace Mode 1 `Sleep(trunc(clamp(4.333 - elapsed, 0, 5.333)))` (`0x01e95166..0x01e951bb`)
    //    with native PC high-resolution Bresenham QPC deadline pacer (`gta6_pc_audio_mixer_pace`).
    // 3. Clamp out-of-range Xbox 14-thread affinity masks (`0x3f00`/`0x1f00`) at the only 2
    //    `SetThreadGroupAffinity` call sites (`0x019afcea`, `0x01ad10ef`).
    // 4. Default-OFF `GTA6_DIAG_AUDIO=1` underrun/margin taps at BOTH `audSpatialFill` paths
    //    (`0x043ae04b` dedicated spatial thread + `0x043ae49d` single-thread path).
    // 5. Expand RAGE `audSpatialDriver::m_NumRingBlocks` (`0x01e7f5bd`, `[rcx+0xe10]`) from
    //    `4` (`4,096 B` = 21.33 ms, only 0.52 ms margin above 1,920 B WASAPI reads) to `12`
    //    (`12,288 B` = 64.00 ms) so RAGE's native ring absorbs 44.1 kHz USB SRC & scheduler
    //    jitter without runtime translation or audio drops.
    FnPatchSpec {
        label: "audio_spatial_ring_12blk_01e7f5bd",
        phase: "Plat",
        rva: 0x01e7_f5bd,
        expected: &[0xc7, 0x81, 0x10, 0x0e, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[
            0xc7, 0x81, 0x10, 0x0e, 0x00, 0x00, 0x0c, 0x00, 0x00, 0x00,
        ]),
    },
    FnPatchSpec {
        label: "audio_mixer_inline_043a64dd",
        phase: "Plat",
        rva: 0x043a_64dd,
        expected: &[0xc7, 0x05, 0xa1, 0x34, 0x74, 0x05, 0x02, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[
            0xc7, 0x05, 0xa1, 0x34, 0x74, 0x05, 0x00, 0x00, 0x00, 0x00,
        ]),
    },
    FnPatchSpec {
        label: "audio_mixer_stack_512k_043adb63",
        phase: "Plat",
        rva: 0x043a_db63,
        expected: &[0x41, 0xb8, 0x00, 0x80, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x00, 0x00, 0x08, 0x00]),
    },
    FnPatchSpec {
        label: "audio_mixer_mode1_skipflag_01e95166",
        phase: "Plat",
        rva: 0x01e9_5166,
        expected: &[0xbd, 0x01, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x31, 0xed, 0x90, 0x90, 0x90]),
    },
    FnPatchSpec {
        label: "audio_mixer_mode1_didtick_01e95177",
        phase: "Plat",
        rva: 0x01e9_5177,
        expected: &[
            0x4c, 0x89, 0xf1, 0x41, 0xff, 0xd4, 0x48, 0x8b, 0x44, 0x24, 0x28, 0x4c, 0x29, 0xf8,
            0xc4, 0xe1, 0xea, 0x2a, 0xc0, 0xc5, 0xfa, 0x59, 0xc7, 0xc4, 0xe2, 0x39, 0x99, 0x05,
            0x2d, 0xa4, 0xfb, 0x07, 0xc5, 0xb2, 0x5d, 0xc8, 0xc4, 0xc1, 0x7a, 0xc2, 0xc2, 0x01,
            0xc5, 0xf8, 0x55, 0xc1, 0xc5, 0xfa, 0x2c, 0xe8,
        ],
        action: PatchAction::RawBytes(&[
            0xbd, 0x01, 0x00, 0x00, 0x00, 0xeb, 0x2b,
            0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
            0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
            0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
            0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90,
            0x90, 0x90, 0x90,
        ]),
    },
    FnPatchSpec {
        label: "audio_mixer_mode1_pace_01e951a9",
        phase: "Plat",
        rva: 0x01e9_51a9,
        expected: &[
            0x4c, 0x89, 0xf1, 0x41, 0xff, 0xd4, 0x4c, 0x8b, 0x6c, 0x24, 0x28, 0x89, 0xe9, 0xe8,
            0xe5, 0x9a, 0xa9, 0xfe,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_audio_mixer_pace",
            prefix: &[0x89, 0xe9, 0x4c, 0x89, 0xfa],
            suffix: &[0x49, 0x89, 0xc5],
        },
    },
    FnPatchSpec {
        label: "affinity_clamp_helper_019afcea",
        phase: "Plat",
        rva: 0x019a_fcea,
        expected: &[0xff, 0x15, 0x98, 0x3e, 0xde, 0x04],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_set_thread_group_affinity",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "affinity_clamp_create_thread_01ad10ef",
        phase: "Plat",
        rva: 0x01ad_10ef,
        expected: &[0xff, 0x15, 0x93, 0x2a, 0xcc, 0x04],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_set_thread_group_affinity",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "audio_diag_spatial_fill_043ae04b",
        phase: "Plat",
        rva: 0x043a_e04b,
        expected: &[
            0x4a, 0x8d, 0x0c, 0x85, 0x00, 0x00, 0x00, 0x00, 0x48, 0x39, 0xc1,
        ],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_diag_spatial_fill",
            prefix: &[0x44, 0x89, 0xc1, 0x89, 0xc2],
            suffix: &[0x44, 0x8b, 0x44, 0x24, 0x24, 0x83, 0xf8, 0x01],
            resume_rva: 0x043a_e056,
        },
    },
    FnPatchSpec {
        label: "audio_diag_spatial_fill_p2_043ae49d",
        phase: "Plat",
        rva: 0x043a_e49d,
        expected: &[
            0x4a, 0x8d, 0x0c, 0x85, 0x00, 0x00, 0x00, 0x00, 0x48, 0x39, 0xc1,
        ],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_diag_spatial_fill_p2",
            prefix: &[0x44, 0x89, 0xc1, 0x89, 0xc2],
            suffix: &[0x44, 0x8b, 0x44, 0x24, 0x24, 0x83, 0xf8, 0x01],
            resume_rva: 0x043a_e4a8,
        },
    },
    // Native PC KBM Lockpick & Car Hotwire state machine (replaces `0x036f1a1a`, `0x036f1a2d`,
    // `0x036f1a67`, `0x036f1a76`, `0x036f3f8d` inside `Lockpick::Update` / `Lockpick::Init`):
    // - Car Hotwire (`type 5/6`, `CTaskHotwireVehicle 0x036f4b00`): pure native Hold-R progress
    //   state machine + single centered `[R]` Hold-Button HUD ring (`0x02271f20(351)`), legacy
    //   LMB/Space/Enter and fake stick synthesis removed; Xbox Gamepad mode runs original RAGE
    //   dual-stick logic and HUD 100% untouched.
    // - Non-hotwire single-stick Lockpick (`type 1..4, 7..10`): preserves single-stick support.
    FnPatchSpec {
        label: "kbm_lockpick_read_sticks_0x36f1a1a",
        phase: "Plat",
        rva: 0x036f_1a1a,
        expected: &[0xe8, 0xf1, 0x03, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_lockpick_read_sticks",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_lockpick_update_progress_0x36f1a2d",
        phase: "Plat",
        rva: 0x036f_1a2d,
        expected: &[0xe8, 0xee, 0x0e, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_lockpick_update_progress",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_lockpick_show_hud_0x36f1a67",
        phase: "Plat",
        rva: 0x036f_1a67,
        expected: &[0xe8, 0xf4, 0x1b, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_lockpick_show_hud",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "kbm_lockpick_update_hud_0x36f1a76",
        phase: "Plat",
        rva: 0x036f_1a76,
        expected: &[0xe9, 0x35, 0x1c, 0x00, 0x00],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_lockpick_update_hud",
        },
    },
    FnPatchSpec {
        label: "kbm_lockpick_show_hud_init_0x36f3f8d",
        phase: "Plat",
        rva: 0x036f_3f8d,
        expected: &[0xe9, 0xce, 0xf6, 0xff, 0xff],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_lockpick_show_hud",
        },
    },
    // Native PC Mip streaming record retention (A1): replaces RAGE's 500 ms out-of-frustum expiry
    // checks (`0x04e467d0` in `tex_stream_records_expire_q` for Maps 1/2 and `0x021f9640` for Map 3)
    // with pressure-aware PC retention (default 6000 ms under Normal VRAM pressure; instant revert
    // to vanilla timeout under Moderate/High/Critical pressure, zero quality/mip downgrade).
    FnPatchSpec {
        label: "tex_stream_record_is_expired_0x4e467d0",
        phase: "P0",
        rva: 0x04e4_67d0,
        expected: &[0x66, 0x39, 0xd1, 0x0f, 0x93, 0xc0, 0xc3],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_tex_stream_is_expired",
        },
    },
    FnPatchSpec {
        label: "tex_stream_map3_is_expired_0x21f9640",
        phase: "P0",
        rva: 0x021f_9640,
        expected: &[0x81, 0xf9, 0xf4, 0x01, 0x00, 0x00, 0x0f, 0x93, 0xc0, 0xc3],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_tex_stream_map3_is_expired",
        },
    },
    FnPatchSpec {
        label: "tex_stream_can_process_0xfcf00",
        phase: "P0",
        rva: 0x000f_cf00,
        expected: &[
            0x56, 0x57, 0x81, 0xe1, 0xff, 0x0f, 0x00, 0x00, 0x4c, 0x8d, 0x15, 0xc1, 0x12, 0xb4,
            0x09, 0xb8,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_tex_stream_can_process",
        },
    },
    // Package B (default OFF, gated behind `GTA6_EXP_INFLIGHT_2=1`):
    // 4-slot frame fence ring + 3+/4-slot per-frame resource rings + frame-lag-3 guards.
    FnPatchSpec {
        label: "frame_fence_tick_0x2474740",
        phase: "P0",
        rva: 0x0247_4740,
        expected: &[0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x28],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_frame_fence_tick",
        },
    },
    FnPatchSpec {
        label: "swapchain_buf_count_0x22435f2",
        phase: "P0",
        rva: 0x0224_35f2,
        expected: &[
            0x0f, 0xb6, 0x86, 0x0c, 0x02, 0x00, 0x00, 0x83, 0xc8, 0x02, 0x89, 0x05, 0x0a, 0x03,
            0x70, 0x08,
        ],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_swapchain_buf_count",
            prefix: &[0x48, 0x83, 0xec, 0x20, 0x0f, 0xb6, 0x8e, 0x0c, 0x02, 0x00, 0x00],
            suffix: &[0x48, 0x83, 0xc4, 0x20],
            resume_rva: 0x0224_3602,
        },
    },
    FnPatchSpec {
        label: "deferred_rel_init_0x247b4c8",
        phase: "P0",
        rva: 0x0247_b4c8,
        expected: &[0xe8, 0x43, 0xfb, 0x77, 0xfe],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_deferred_rel_init_sentinel",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "breadcrumb_clear_0x2484204",
        phase: "P0",
        rva: 0x0248_4204,
        expected: &[
            0x89, 0xf0, 0x48, 0x8d, 0x0d, 0x33, 0x34, 0x16, 0x05, 0xc5, 0xfd, 0x76, 0xc0, 0x83,
            0xe0, 0x01, 0xc1, 0xe0, 0x07, 0x48, 0x8d, 0x14, 0x01, 0xc5, 0xfe, 0x7f, 0x44, 0x08,
            0x60, 0xc5, 0xfe, 0x7f, 0x44, 0x08, 0x40, 0xc5, 0xfe, 0x7f, 0x44, 0x08, 0x20, 0xc5,
            0xfe, 0x7f, 0x04, 0x08,
        ],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_breadcrumb_clear",
            prefix: &[0x48, 0x83, 0xec, 0x20, 0x89, 0xf1],
            suffix: &[0x48, 0x89, 0xc2, 0x48, 0x83, 0xc4, 0x20],
            resume_rva: 0x0248_4232,
        },
    },
    FnPatchSpec {
        label: "breadcrumb_query_0x2483e50",
        phase: "P0",
        rva: 0x0248_3e50,
        expected: &[0x89, 0xca, 0x83, 0xe1, 0x01, 0x4c, 0x8d, 0x05, 0xe4, 0x37, 0x16, 0x05],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_breadcrumb_query",
        },
    },
    FnPatchSpec {
        label: "deferred_view_drain_0x6991e0",
        phase: "P0",
        rva: 0x0069_91e0,
        expected: &[0x56, 0x48, 0x83, 0xec, 0x20, 0x8b, 0x05, 0xc1, 0xa5, 0x2a, 0x0a],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_deferred_view_drain",
        },
    },
    FnPatchSpec {
        label: "deferred_view_write_0x33a3ee0",
        phase: "P0",
        rva: 0x033a_3ee0,
        expected: &[
            0xc5, 0xf8, 0x28, 0x05, 0x18, 0x60, 0x3b, 0x05, 0x8b, 0x05, 0xbe, 0xf8, 0x59, 0x07,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_deferred_view_write",
        },
    },
    FnPatchSpec {
        label: "big0_publish_r1r2_0x5eb2480",
        phase: "P0",
        rva: 0x05eb_2480,
        expected: &[
            0x48, 0x8b, 0x05, 0xc1, 0xcc, 0x72, 0x01, 0x48, 0x89, 0x05, 0x7a, 0xc6, 0x8f, 0x01,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_big0_publish_r1r2",
        },
    },
    FnPatchSpec {
        label: "big0_subpool_init_counts_0xcc8232",
        phase: "P0",
        rva: 0x00cc_8232,
        expected: &[
            0xc5, 0xf8, 0x29, 0x0d, 0x46, 0x60, 0xae, 0x06, 0x48, 0x89, 0x0d, 0x4f, 0x60, 0xae,
            0x06,
        ],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_big0_subpool_init_counts",
            prefix: &[0x50, 0x52, 0x41, 0x50, 0x41, 0x51, 0x48, 0x83, 0xec, 0x20],
            suffix: &[0x48, 0x83, 0xc4, 0x20, 0x41, 0x59, 0x41, 0x58, 0x5a, 0x58],
            resume_rva: 0x00cc_8241,
        },
    },
    FnPatchSpec {
        label: "big0_subpool_write_slots_0xcc8640",
        phase: "P0",
        rva: 0x00cc_8640,
        expected: &[
            0x48, 0x85, 0xc0, 0x74, 0x18, 0x31, 0xc9, 0x4d, 0x89, 0xcd, 0x4a, 0x8d, 0x14, 0x2b,
            0x49, 0x01, 0xfd, 0x48, 0x89, 0x14, 0xce, 0x48, 0xff, 0xc1, 0x48, 0x39, 0xc8, 0x75,
            0xed,
        ],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_big0_subpool_write_slots",
            prefix: &[
                0x41, 0x50, 0x41, 0x51, 0x48, 0x83, 0xec, 0x30, 0x48, 0x89, 0x44, 0x24, 0x20,
                0x48, 0x89, 0x74, 0x24, 0x28, 0x4c, 0x89, 0xc1, 0x48, 0x89, 0xda, 0x4d, 0x89,
                0xc8, 0x49, 0x89, 0xf9,
            ],
            suffix: &[0x49, 0x89, 0xc5, 0x48, 0x83, 0xc4, 0x30, 0x41, 0x59, 0x41, 0x58],
            resume_rva: 0x00cc_865d,
        },
    },
    FnPatchSpec {
        label: "big0_r1r2_flip_0x26784b0",
        phase: "P0",
        rva: 0x0267_84b0,
        expected: &[
            0x0f, 0xb6, 0x05, 0x4d, 0x5e, 0x13, 0x05, 0x31, 0xd2, 0x48, 0x8d, 0x0d, 0x10, 0x5d,
            0x13, 0x05,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_big0_r1r2_flip",
        },
    },
    FnPatchSpec {
        label: "up_uav_ring_init_0x35ddb10",
        phase: "P0",
        rva: 0x035d_db10,
        expected: &[0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x20],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_up_uav_ring_init",
        },
    },
    FnPatchSpec {
        label: "dynbuf_adjust_flags_0x24959dd",
        phase: "P0",
        rva: 0x0249_59dd,
        expected: &[0x89, 0x51, 0x18, 0x83, 0xe2, 0x02],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dynbuf_adjust_flags",
            prefix: &[0x51, 0x41, 0x50, 0x48, 0x83, 0xec, 0x20, 0x89, 0xd1],
            suffix: &[
                0x48, 0x83, 0xc4, 0x20, 0x41, 0x58, 0x59, 0x89, 0xc2, 0x89, 0x51, 0x18, 0x83,
                0xe2, 0x02,
            ],
            resume_rva: 0x0249_59e3,
        },
    },
    FnPatchSpec {
        label: "dynbuf_update_fence_guard_0x5121597",
        phase: "P0",
        rva: 0x0512_1597,
        expected: &[0x48, 0x8d, 0x05, 0xfe, 0xcc, 0xaa, 0x05],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_dynbuf_update_fence_guard",
            prefix: &[0x51, 0x52, 0x48, 0x83, 0xec, 0x20],
            suffix: &[0x48, 0x83, 0xc4, 0x20, 0x5a, 0x59],
            resume_rva: 0x0512_159e,
        },
    },
    FnPatchSpec {
        label: "lag_tex1_0x122141",
        phase: "P0",
        rva: 0x0012_2141,
        expected: &[0x8b, 0x05, 0x65, 0x16, 0x82, 0x0a, 0x83, 0xc0, 0x02],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_frame_counter_plus_lag",
            prefix: &[
                0x51, 0x52, 0x41, 0x50, 0x41, 0x51, 0x41, 0x52, 0x41, 0x53, 0x48, 0x83, 0xec, 0x20,
            ],
            suffix: &[
                0x48, 0x83, 0xc4, 0x20, 0x41, 0x5b, 0x41, 0x5a, 0x41, 0x59, 0x41, 0x58, 0x5a, 0x59,
            ],
            resume_rva: 0x0012_214a,
        },
    },
    FnPatchSpec {
        label: "lag_tex2_0x43c5403",
        phase: "P0",
        rva: 0x043c_5403,
        expected: &[0x8b, 0x05, 0xa3, 0xe3, 0x57, 0x06, 0x83, 0xc0, 0x02],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_frame_counter_plus_lag",
            prefix: &[
                0x51, 0x52, 0x41, 0x50, 0x41, 0x51, 0x41, 0x52, 0x41, 0x53, 0x48, 0x83, 0xec, 0x20,
            ],
            suffix: &[
                0x48, 0x83, 0xc4, 0x20, 0x41, 0x5b, 0x41, 0x5a, 0x41, 0x59, 0x41, 0x58, 0x5a, 0x59,
            ],
            resume_rva: 0x043c_540c,
        },
    },
    FnPatchSpec {
        label: "lag_add_0x2a65af4",
        phase: "P0",
        rva: 0x02a6_5af4,
        expected: &[0x83, 0xc6, 0x02, 0x89, 0xb7, 0xf8, 0x99, 0x01, 0x00],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_add_frame_lag",
            prefix: &[0x48, 0x83, 0xec, 0x20, 0x89, 0xf1],
            suffix: &[0x48, 0x83, 0xc4, 0x20, 0x89, 0x87, 0xf8, 0x99, 0x01, 0x00],
            resume_rva: 0x02a6_5afd,
        },
    },
    FnPatchSpec {
        label: "lag_cmp_0x25f1eae",
        phase: "P0",
        rva: 0x025f_1eae,
        expected: &[
            0x8b, 0x15, 0xf8, 0x18, 0x35, 0x08, 0x2b, 0x90, 0x18, 0x02, 0x00, 0x00, 0x83, 0xfa,
            0x02,
        ],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_frame_elapsed_ge_lag",
            prefix: &[
                0x50, 0x51, 0x41, 0x50, 0x41, 0x51, 0x41, 0x52, 0x41, 0x53, 0x48, 0x83, 0xec,
                0x20, 0x8b, 0x88, 0x18, 0x02, 0x00, 0x00,
            ],
            suffix: &[
                0x89, 0xc2, 0x48, 0x83, 0xc4, 0x20, 0x41, 0x5b, 0x41, 0x5a, 0x41, 0x59, 0x41,
                0x58, 0x59, 0x58, 0x83, 0xfa, 0x01,
            ],
            resume_rva: 0x025f_1ebd,
        },
    },
    FnPatchSpec {
        label: "lag_cmp_0x26278ac",
        phase: "P0",
        rva: 0x0262_78ac,
        expected: &[
            0x8b, 0x05, 0xfa, 0xbe, 0x31, 0x08, 0x89, 0xc1, 0x2b, 0x0d, 0xde, 0x15, 0x09, 0x05,
            0x83, 0xf9, 0x02,
        ],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_frame_elapsed_rva_ge_lag",
            prefix: &[
                0x52, 0x41, 0x50, 0x41, 0x51, 0x41, 0x52, 0x48, 0x83, 0xec, 0x20, 0xb9, 0x98,
                0x8e, 0x6b, 0x07,
            ],
            suffix: &[
                0x48, 0x89, 0xc1, 0x48, 0xc1, 0xe9, 0x20, 0x89, 0xc0, 0x48, 0x83, 0xc4, 0x20,
                0x41, 0x5a, 0x41, 0x59, 0x41, 0x58, 0x5a, 0x83, 0xf9, 0x01,
            ],
            resume_rva: 0x0262_78bd,
        },
    },
    FnPatchSpec {
        label: "lag_cmp_0x2627946",
        phase: "P0",
        rva: 0x0262_7946,
        expected: &[
            0x8b, 0x05, 0x60, 0xbe, 0x31, 0x08, 0x2b, 0x05, 0x46, 0x15, 0x09, 0x05, 0x83, 0xf8,
            0x02,
        ],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_frame_elapsed_rva_ge_lag",
            prefix: &[
                0x51, 0x52, 0x41, 0x50, 0x41, 0x51, 0x48, 0x83, 0xec, 0x20, 0xb9, 0x98, 0x8e,
                0x6b, 0x07,
            ],
            suffix: &[
                0x48, 0xc1, 0xe8, 0x20, 0x48, 0x83, 0xc4, 0x20, 0x41, 0x59, 0x41, 0x58, 0x5a,
                0x59, 0x83, 0xf8, 0x01,
            ],
            resume_rva: 0x0262_7955,
        },
    },
    FnPatchSpec {
        label: "lag_cmp_0x32be16e",
        phase: "P0",
        rva: 0x032b_e16e,
        expected: &[
            0x8b, 0x05, 0x38, 0x56, 0x68, 0x07, 0x8b, 0x0d, 0x96, 0xb8, 0x39, 0x04, 0x48, 0x29,
            0xc8, 0x48, 0x83, 0xf8, 0x02,
        ],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_frame_elapsed_rva_ge_lag_signed",
            prefix: &[
                0x52, 0x41, 0x50, 0x41, 0x51, 0x41, 0x52, 0x48, 0x83, 0xec, 0x20, 0xb9, 0x10,
                0x9a, 0x65, 0x07,
            ],
            suffix: &[
                0x48, 0x83, 0xc4, 0x20, 0x41, 0x5a, 0x41, 0x59, 0x41, 0x58, 0x5a, 0x83, 0xf8, 0x01,
            ],
            resume_rva: 0x032b_e181,
        },
    },
    FnPatchSpec {
        label: "lag_cmp_0x32be727",
        phase: "P0",
        rva: 0x032b_e727,
        expected: &[
            0x44, 0x8b, 0x05, 0x7e, 0x50, 0x68, 0x07, 0x44, 0x2b, 0x05, 0xeb, 0xb2, 0x39, 0x04,
            0x41, 0x83, 0xf8, 0x02,
        ],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_frame_elapsed_rva_ge_lag",
            prefix: &[
                0x50, 0x51, 0x52, 0x41, 0x51, 0x41, 0x52, 0x41, 0x53, 0x48, 0x83, 0xec, 0x20,
                0xb9, 0x20, 0x9a, 0x65, 0x07,
            ],
            suffix: &[
                0x48, 0xc1, 0xe8, 0x20, 0x41, 0x89, 0xc0, 0x48, 0x83, 0xc4, 0x20, 0x41, 0x5b,
                0x41, 0x5a, 0x41, 0x59, 0x5a, 0x59, 0x58, 0x41, 0x83, 0xf8, 0x01,
            ],
            resume_rva: 0x032b_e739,
        },
    },
    // Round 10 KBM P1: Native vehicle follow-cam auto-center control (`0x007c5ee1 -> 0x00b69900`).
    // In PC KBM gameplay inside a vehicle (gameplay director dominant), passes `dl = 1` to RAGE's
    // native `0x00b69900` so player free-look `(yaw, pitch)` stays untouched and springs reset cleanly;
    // Xbox gamepad, on-foot cameras, cutscenes/cinematics, and UI states pass through 100% verbatim.
    FnPatchSpec {
        label: "kbm_cam_auto_center_0x7c5ee1",
        phase: "Plat",
        rva: 0x007c_5ee1,
        expected: &[0xe8, 0x1a, 0x3a, 0x3a, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_kbm_cam_auto_center_update",
            prefix: &[],
            suffix: &[],
        },
    },
    // Native Settings Menu "Mod 管理" top-level category tab (Phase 2, shared by Main Menu & Pause Menu):
    // Sole caller of `SettingsDP_BuildCategories (0x023a5590)` at `0x023a551c`:
    FnPatchSpec {
        label: "mods_settings_build_cats_0x23a551c",
        phase: "Plat",
        rva: 0x023a_551c,
        expected: &[0xe8, 0x6f, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_build_categories",
            prefix: &[],
            suffix: &[],
        },
    },
    // Native Settings UI ValueConverter registry (`fwuiValueConversionRegistry::Find 0x018748b0`)
    // All 3 lookup sites so native `Stepper (0xe87016bd)` and `Toggle (0x21fd55a2)` controls render
    // dynamic right-aligned UTF-8 option labels and `Button (0xb45c2d5a)` bottom-bar hints cleanly:
    FnPatchSpec {
        label: "pc_settings_vc_find_0x100ba31",
        phase: "Plat",
        rva: 0x0100_ba31,
        expected: &[0xe9, 0x7a, 0x8e, 0x86, 0x00],
        action: PatchAction::TailJumpExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_find_value_converter",
            prefix: &[],
        },
    },
    FnPatchSpec {
        label: "pc_settings_vc_find_0x1874806",
        phase: "Plat",
        rva: 0x0187_4806,
        expected: &[0xe8, 0x95, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_find_value_converter",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "pc_settings_vc_find_0x22e4c0e",
        phase: "Plat",
        rva: 0x022e_4c0e,
        expected: &[0xe8, 0x8d, 0xfc, 0x58, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_find_value_converter",
            prefix: &[],
            suffix: &[],
        },
    },
    // Native Settings UI `Button (0xb45c2d5a)` click dispatch: ALL 4 callers of
    // `rage__fwuiFlowOp::Execute (0x0230bb90)` (`0x02329e8d`, `0x02332c2d`, `0x02339555`, `0x02a261d5`)
    // for zero-radio-circle action & keybind rows:
    FnPatchSpec {
        label: "pc_settings_flow_op_0x2329e8d",
        phase: "Plat",
        rva: 0x0232_9e8d,
        expected: &[0xe8, 0xfe, 0x1c, 0xfe, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_on_flow_op",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "pc_settings_flow_op_0x2332c2d",
        phase: "Plat",
        rva: 0x0233_2c2d,
        expected: &[0xe8, 0x5e, 0x8f, 0xfd, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_on_flow_op",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "pc_settings_flow_op_0x2339555",
        phase: "Plat",
        rva: 0x0233_9555,
        expected: &[0xe8, 0x36, 0x26, 0xfd, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_on_flow_op",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "pc_settings_flow_op_0x2a261d5",
        phase: "Plat",
        rva: 0x02a2_61d5,
        expected: &[0xe8, 0xb6, 0x59, 0x8e, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_on_flow_op",
            prefix: &[],
            suffix: &[],
        },
    },
    // =========================================================================
    // Phase 1 Upscaling: PC Native AMD FidelityFX FSR 3.1+ & Render Scale
    // =========================================================================
    // 1. Switch FFX backend header from BACKEND_XBOX (0x0100_0002) to BACKEND_DX12 (0x0000_0002).
    FnPatchSpec {
        label: "fsr_backend_dx12_0x28ef287",
        phase: "P3.2",
        rva: 0x028e_f287,
        expected: &[0x48, 0xc7, 0x02, 0x02, 0x00, 0x00, 0x01],
        action: PatchAction::RawBytes(&[0x48, 0xc7, 0x02, 0x02, 0x00, 0x00, 0x00]),
    },
    // 2. Unlock PC upscaler selection inside 0x007e93f0 (defaults to TAA2=6; selects FSR=7 only
    //    when explicitly configured, advertised in avail_mask bit 0x40, and official FFX DLLs load).
    FnPatchSpec {
        label: "upscaler_select_mode_0x7e9411",
        phase: "P3.2",
        rva: 0x007e_9411,
        expected: &[
            0x80, 0xe1, 0x40, 0x80, 0xf9, 0x01, 0xb9, 0x07, 0x00, 0x00, 0x00, 0x83, 0xd9, 0x00,
            0x84, 0xc0, 0xb8, 0x06, 0x00, 0x00, 0x00, 0x0f, 0x45, 0xc1,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_select_upscaler_mode",
            prefix: &[0x0f, 0xb6, 0xc9], // movzx ecx, cl
            suffix: &[],
        },
    },
    // 3. Replace FSR::vt[10] (0x028ef680) so PC FSR honors unified render-scale config and
    //    writes native RAGE RCAS sharpness into [fsr_obj + 0x130] (instead of IsLockhart 1.0 vs 2/3).
    FnPatchSpec {
        label: "fsr_get_render_res_0x28ef680",
        phase: "P3.2",
        rva: 0x028e_f680,
        expected: &[0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x28],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_fsr_get_render_res",
        },
    },
    // =========================================================================
    // Phase 4 Frame Generation: Explicit Dispatch (NO_SWAPCHAIN_CONTEXT_NOTIFY)
    // =========================================================================
    // Wrap the single universal Upscaler::Dispatch call site (`0x017be982: call 0x0290b0a0`) so
    // explicit FFX Frame Generation PrepareV2 (`0x0002_000c`) captures native Depth, Motion Vectors,
    // Jitter, Near/Far, FOV, DeltaTime, Reset, and World Camera Basis uniformly for both TAA2 and FSR
    // (0-cost single AtomicBool fast path when FG is OFF).
    FnPatchSpec {
        label: "upscaler_dispatch_fg_prepare_0x17be982",
        phase: "P3.2",
        rva: 0x017b_e982,
        expected: &[0xe8, 0x19, 0xc7, 0x14, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_upscaler_dispatch_hook",
            prefix: &[],
            suffix: &[],
        },
    },
    // Phase 3 Native Phone "Mod" Entry (Scheme C-1b) & Default-OFF Probe:
    // 1. `BindScriptClassToUI (0x059d4340)` sole caller `0x044ccf63` (`UiHomeScreenApp` registration)
    // 2. `uiFocusedScriptEventBehavior::SendFocusEvent (0x0233a700)` -> `fwuiScriptEventQueue::PushEvent (0x01b96760)` at `0x0233a7bf`
    // 3. `ScriptEventOp::Execute (0x022f8eb0)` -> `fwuiScriptEventQueue::PushEvent (0x01b96760)` at `0x022f8f90` (`LaunchFocusedApp`)
    FnPatchSpec {
        label: "phone_bind_script_class_0x44ccf63",
        phase: "Plat",
        rva: 0x044c_cf63,
        expected: &[0xe8, 0xd8, 0x73, 0x50, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_phone_bind_script_class",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "phone_focus_script_event_0x233a7bf",
        phase: "Plat",
        rva: 0x0233_a7bf,
        expected: &[0xe8, 0x9c, 0xbf, 0x85, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_phone_evq_push_event",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "phone_script_event_op_0x22f8f90",
        phase: "Plat",
        rva: 0x022f_8f90,
        expected: &[0xe8, 0xcb, 0xd7, 0x89, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_phone_evq_push_script_event",
            prefix: &[],
            suffix: &[],
        },
    },
    // Native CText label-existence checks (`DoesTextLabelExist*` inner calls to `0x0375d280`):
    // Ensures `fwui` text measurement/visibility (`0x02a90d71`, `0x02a9d446`) recognizes our
    // disjoint PC Settings & Mod Management CText ranges (`0x7F00_0001..` / `0x7F20_0001..`).
    FnPatchSpec {
        label: "ctext_lookup_inner_0x12b7d28",
        phase: "Plat",
        rva: 0x012b_7d28,
        expected: &[0xe8, 0x53, 0x55, 0x4a, 0x02],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_ctext_lookup_inner",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "ctext_lookup_inner_0x1cd529f",
        phase: "Plat",
        rva: 0x01cd_529f,
        expected: &[0xe8, 0xdc, 0x7f, 0xa8, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_ctext_lookup_inner",
            prefix: &[],
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "ctext_lookup_inner_0x375e623",
        phase: "Plat",
        rva: 0x0375_e623,
        expected: &[0xe8, 0x58, 0xec, 0xff, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_settings_ctext_lookup_inner",
            prefix: &[],
            suffix: &[],
        },
    },
    // Native PC Heat Haze toggle (`HeatHaze_Check 0x00aa1290`, 2 callers `0x00aa1241`/`0x017bd8b4`):
    // Replaces the pure-float check directly with `gta6_native_heat_haze_check` (default ON =
    // bit-exact Xbox Series X behavior; live OFF immediately returns 0 to skip Heat Haze passes).
    FnPatchSpec {
        label: "heat_haze_check_0xaa1290",
        phase: "Plat",
        rva: 0x00aa_1290,
        expected: &[
            0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xce, 0x48, 0x83, 0xc1, 0x44, 0xe8, 0x4f,
            0x00, 0x00, 0x00,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_heat_haze_check",
        },
    },
    // Package 3-CBV: PC D3D12 native 256-byte alignment for `BIG0_R1/R2` linear sub-pool
    // CBV allocations (`usage_type == 1` in `.rdata @ 0x062085c0`, read solely by `0x00031e30`).
    // Guarantees `(ptr - BIG0_VBASE) % 256 == 0` at allocation time with zero runtime copies.
    FnPatchSpec {
        label: "cbv_align256_big0_r1r2_tbl1_0x62085c8",
        phase: "P1.2",
        rva: 0x0620_85c8,
        expected: &[0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
    },
    // Package 3-CBV: PC D3D12 native 256-byte alignment for `BIG0_R0` downward bump allocator
    // (`0x04d9d9a0`, single funnel for all Gfx/Comp `BIG0_R0` allocations including 64B facial
    // blendshape CBVs at `0x0541058b`). Clamps `r8d = max(r8d, 0x100)` before `dec r8d; andn`
    // so every `BIG0_R0` dynamic CBV is natively 256B-aligned at allocation time (zero copies).
    FnPatchSpec {
        label: "cbv_align256_big0_r0_alloc_0x4d9d9a0",
        phase: "P1.2",
        rva: 0x04d9_d9a0,
        expected: &[0x4c, 0x8b, 0x91, 0x90, 0x00, 0x00, 0x00],
        action: PatchAction::EmitStubJmpBack {
            code: &[
                0x41, 0x81, 0xf8, 0x00, 0x01, 0x00, 0x00, // cmp r8d, 0x100
                0x73, 0x06,                               // jae +6
                0x41, 0xb8, 0x00, 0x01, 0x00, 0x00,       // mov r8d, 0x100
                0x4c, 0x8b, 0x91, 0x90, 0x00, 0x00, 0x00, // mov r10, qword ptr [rcx + 0x90]
            ],
            resume_rva: 0x04d9_d9a7,
        },
    },
    // Package 1C-CPU: Native Windows `WaitOnAddress` / `WakeByAddressSingle` scheduler backend for
    // RAGE's `sysDependency` thread pools (replaces Win32 Event `SetEvent`/`WaitForSingleObject`
    // storm at `0x04da4240`, `0x0221c398..0x0221c3c2`, and `0x0221c412..0x0221c41c`).
    FnPatchSpec {
        label: "sysdep_signal_0x4da4240",
        phase: "Plat",
        rva: 0x04da_4240,
        expected: &[0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x20],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_sysdep_signal",
        },
    },
    FnPatchSpec {
        label: "sysdep_wait_0x221c398",
        phase: "Plat",
        rva: 0x0221_c398,
        expected: &[
            0x31, 0xc0, 0x87, 0x46, 0x10, 0x48, 0x89, 0xf9, 0xe8, 0x4b, 0x16, 0xb8, 0x02, 0x48,
            0x85, 0xc0, 0x74, 0x0f, 0x48, 0x89, 0xc3, 0xc7, 0x46, 0x10, 0x01, 0x00, 0x00, 0x00,
            0xe9, 0x9b, 0xfe, 0xff, 0xff, 0x48, 0x8b, 0x4e, 0x18, 0xe8, 0x0e, 0xc1, 0xf5, 0xfd,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_sysdep_wait",
            prefix: &[
                0x48, 0x89, 0xf1, // mov rcx, rsi (worker*)
                0x48, 0x89, 0xfa, // mov rdx, rdi (sched*)
            ],
            suffix: &[
                0x48, 0x85, 0xc0,                   // test rax, rax
                0x74, 0x1a,                         // je 0x0221c3c2 (check running & loop)
                0x48, 0x89, 0xc3,                   // mov rbx, rax (popped job)
                0xe9, 0xa4, 0xfe, 0xff, 0xff,       // jmp 0x0221c254 (execute immediately)
            ],
        },
    },
    FnPatchSpec {
        label: "sysdep_shutdown_wake_0x221c412",
        phase: "Plat",
        rva: 0x0221_c412,
        expected: &[0x48, 0x8b, 0x4c, 0x18, 0x18, 0xe8, 0x14, 0x95, 0xde, 0xfd],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_sysdep_shutdown_wake",
            prefix: &[0x48, 0x8d, 0x0c, 0x18], // lea rcx, [rax + rbx] (worker*)
            suffix: &[],
        },
    },
    FnPatchSpec {
        label: "job1_drain_bucket_0x4eea9a0",
        phase: "Plat",
        rva: 0x04ee_a9a0,
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x28, 0xb8,
            0x01, 0x00,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_job1_drain_bucket",
        },
    },
    // Default-OFF Deterministic Benchmark v2 (Route 1A) main-thread script tick (`0x022a2370 -> 0x051f20f0`).
    // Immediately forwards to original `scrThread::Tick (0x051f20f0)` and returns on a single relaxed atomic
    // load when `GTA6_BENCH_SCENE` is unset (zero overhead on normal gameplay).
    FnPatchSpec {
        label: "bench_v2_script_tick_0x22a2374",
        phase: "Plat",
        rva: 0x022a_2374,
        expected: &[0xe8, 0x77, 0xfd, 0xf4, 0x02],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_bench_script_tick",
            prefix: &[],
            suffix: &[],
        },
    },
    // Pure-native RAGE movie audio slot lookup (`0x00a104b0`, sole callee of `0x00a104a0` thunk
    // used by `CVideoPlayerAudio::Start` `0x009f00f3` and `CVideoPlayerAudio::Update` `0x009efdb0`).
    // Returns our permanently-allocated `RageMovieAudioSlot` backed by RAGE's native `audRingBuffer`,
    // avoiding `BINKSND` (`0x1c0`), `0x01a9b300`, `BinkAlloc`/`BinkFree`, and `Bink2Scarlett.dll`.
    FnPatchSpec {
        label: "movie_audio_lookup_0xa104b0",
        phase: "Plat",
        rva: 0x00a1_04b0,
        expected: &[
            0x48, 0x85, 0xc9, 0x0f, 0x84, 0x8c, 0x00, 0x00, 0x00, 0x48, 0x39, 0x0d, 0x68, 0x5e,
            0x3b, 0x09,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_movie_audio_lookup",
        },
    },
    // Native PC fix in `CViewport::PropagateCamFrame` (`0x00874e80`):
    // Skip the console-era rotation-only `prevCamMtx` slerp clamp (`0x00874f7d..0x008752d4` +
    // `0x00875600..0x00875965`, tunable `0x2f93c366` = `330.0 deg/s` at `[0x092c7668]`).
    // That block clamped ONLY the 3x3 rotation of `prevCamMtx` (`[rsi+0x830..0x850]`) while leaving
    // `prevCamMtx.pos` (`[rsi+0x860]`) unclamped, breaking orbit rotation/translation cancellation on
    // fast PC mouse turns (>330 deg/s) and feeding `-470..-509 px` bogus motion vectors on the
    // stationary player character into GBuffer RT4 -> Motion Blur, FSR 4, DLSS, XeSS, TAA2, FSR FG,
    // XeFG, DLSS-G, RTGI, and RT Shadows. Replacing `jne 0x008752da` (`0f 85 5d 03 00 00`) with
    // `jmp 0x008752da; nop` (`e9 5e 03 00 00 90`) preserves first-frame init (`0x00874f55`),
    // camera-cut reset (`0x00874f5d`), and Xbox's `CMotionBlur::Update` (`0x00ca4873`) behavior
    // while keeping `prevViewProj` 100% geometrically true.
    FnPatchSpec {
        label: "cam_prev_mtx_no_rot_clamp_0x874f77",
        phase: "Native",
        rva: 0x0087_4f77,
        expected: &[0x0f, 0x85, 0x5d, 0x03, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xe9, 0x5e, 0x03, 0x00, 0x00, 0x90]),
    },
    // Native PC Generic Add-on Pack Boot Order (`0x02756D90`, `CContentPackMgr::RunGroup`) &
    // ItemDB Catalog Priority (`0x058A5DF0`, `ItemDB::SetCatalogActive`).
    // Driven by `assets/pc_addon_packs.tsv`; 0-addon sessions take a single relaxed atomic load
    // fast path (~1 ns) straight to `orig_tramp` with zero behavior change.
    FnPatchSpec {
        label: "addon_pack_run_group_0x2756d90",
        phase: "Plat",
        rva: 0x0275_6d90,
        expected: &[0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20],
        action: PatchAction::WrapFunctionPrologue {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_addon_run_group",
            orig_arg_reg: 3, // r9 = orig_tramp (3-arg fn: rcx=mgr, edx=pack_hash, r8=group_ptr)
        },
    },
    FnPatchSpec {
        label: "addon_pack_itemdb_set_catalog_0x58a5df0",
        phase: "Plat",
        rva: 0x058a_5df0,
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20,
        ],
        action: PatchAction::WrapFunctionPrologue {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_addon_itemdb_set_catalog",
            orig_arg_reg: 2, // r8 = orig_tramp (2-arg fn: rcx=slot, rdx=load)
        },
    },
    FnPatchSpec {
        label: "pc_path_macro_root_0x5ba57d0",
        phase: "Plat",
        rva: 0x05ba_57d0,
        expected: &[0x56, 0x48, 0x83, 0xec, 0x30],
        action: PatchAction::WrapFunctionPrologue {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_register_path_macros",
            orig_arg_reg: 2, // r8 = orig_tramp (0-arg void fn)
        },
    },
];

mod agility_exports;
mod f02_weathering_patches;
mod f03_windnew_patches;
mod f15_cloth_patches;
mod in_image_arena;
mod r2_09_pc_v2_patches;
mod r65_exe_cleanup_patches;
mod r68_p2_tail_patches;
mod veh_2lyr_pool_patches;
mod gi3_fullres_sr_patches;
mod rt_local_shadows_patches;
mod taa2_entitymask_patches;
mod tree_handoff_patches;
mod dlss_native_patches;
mod rr_denoiser_patches;

#[derive(Debug, Clone, Copy)]
struct Section {
    vsize: u32,
    vaddr: u32,
    raw_size: u32,
    raw_ptr: u32,
}

fn rva_to_off(secs: &[Section], rva: u32) -> Option<usize> {
    for s in secs {
        let span = s.vsize.max(s.raw_size);
        if rva >= s.vaddr && rva < s.vaddr + span {
            let d = rva - s.vaddr;
            if d < s.raw_size {
                return Some((s.raw_ptr + d) as usize);
            }
        }
    }
    None
}

fn read_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}
fn read_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn write_u16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn write_u32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn write_u64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

fn read_cstr(b: &[u8], o: usize) -> String {
    let end = b[o..].iter().position(|&c| c == 0).unwrap_or(0);
    String::from_utf8_lossy(&b[o..o + end]).into_owned()
}

fn align_up(v: u32, align: u32) -> u32 {
    (v + align - 1) & !(align - 1)
}

fn all_patches(
    profile: ResolvedCpuProfile,
    test_harness: bool,
    pc_ttpf_v2: bool,
) -> Vec<&'static FnPatchSpec> {
    let mut out: Vec<&'static FnPatchSpec> =
        Vec::with_capacity(patch_count(profile, test_harness, pc_ttpf_v2));
    out.extend(FN_PATCH_TABLE.iter());
    out.extend(r2_03_patches::R2_03_PATCHES.iter());
    out.extend(r2_04_patches::R2_04_PATCHES.iter());
    out.extend(r2_08_patches::R2_08_PATCHES.iter());
    out.extend(r2_10_patches::R2_10_PATCHES.iter());
    out.extend(gi3_fullres_sr_patches::GI3_FULLRES_SR_PATCHES.iter());
    out.extend(rt_local_shadows_patches::RT_LOCAL_SHADOWS_PATCHES.iter());
    out.extend(taa2_entitymask_patches::TAA2_ENTITYMASK_PATCHES.iter());
    out.extend(tree_handoff_patches::TREE_HANDOFF_PATCHES.iter());
    out.extend(dlss_native_patches::DLSS_NATIVE_PATCHES.iter());
    out.extend(rr_denoiser_patches::RR_DENOISER_PATCHES.iter());
    if test_harness {
        out.extend(test_harness_patches::TEST_HARNESS_PATCHES.iter());
    }
    if pc_ttpf_v2 {
        out.extend(r2_09_pc_v2_patches::R2_09_PC_V2_PATCHES.iter());
    }
    if profile == ResolvedCpuProfile::Compat {
        out.extend(cpu_compat_patches::CPU_COMPAT_PATCHES.iter());
    }
    out
}

fn patch_count(profile: ResolvedCpuProfile, test_harness: bool, pc_ttpf_v2: bool) -> usize {
    FN_PATCH_TABLE.len()
        + r2_03_patches::R2_03_PATCHES.len()
        + r2_04_patches::R2_04_PATCHES.len()
        + r2_08_patches::R2_08_PATCHES.len()
        + r2_10_patches::R2_10_PATCHES.len()
        + gi3_fullres_sr_patches::GI3_FULLRES_SR_PATCHES.len()
        + rt_local_shadows_patches::RT_LOCAL_SHADOWS_PATCHES.len()
        + taa2_entitymask_patches::TAA2_ENTITYMASK_PATCHES.len()
        + tree_handoff_patches::TREE_HANDOFF_PATCHES.len()
        + dlss_native_patches::DLSS_NATIVE_PATCHES.len()
        + rr_denoiser_patches::RR_DENOISER_PATCHES.len()
        + if test_harness {
            test_harness_patches::TEST_HARNESS_PATCHES.len()
        } else {
            0
        }
        + if pc_ttpf_v2 {
            r2_09_pc_v2_patches::R2_09_PC_V2_PATCHES.len()
        } else {
            0
        }
        + if profile == ResolvedCpuProfile::Compat {
            cpu_compat_patches::CPU_COMPAT_PATCHES.len()
        } else {
            0
        }
}

fn validate_patch_table() -> Result<()> {
    // Always validate the full superset (Compat + test-harness + pc_ttpf_v2) so overlap / HC-1 / length invariants hold for every build mode.
    let patches = all_patches(ResolvedCpuProfile::Compat, true, true);
    let mut ranges: Vec<(u32, u32, &str)> = Vec::with_capacity(patches.len());
    for p in patches {
        let min_len = match p.action {
            PatchAction::JumpToExport { .. } => 5,
            PatchAction::CallExport { prefix, suffix, .. } => prefix.len() + 5 + suffix.len(),
            PatchAction::CallExportTrampPrefix { .. } => 5,
            PatchAction::TailJumpExport { prefix, .. } => prefix.len() + 5,
            PatchAction::WrapFunctionPrologue { .. } => 5,
            PatchAction::LeaRegExport { prefix, .. } => prefix.len() + 4,
            PatchAction::InlineRet => 1,
            PatchAction::ReturnConstU32(_) => 6,
            PatchAction::RawBytes(b) => {
                anyhow::ensure!(
                    b.len() == p.expected.len(),
                    "RawBytes patch '{}' len {} != expected len {}",
                    p.label,
                    b.len(),
                    p.expected.len()
                );
                b.len()
            }
            PatchAction::EmitStub(b) => {
                anyhow::ensure!(!b.is_empty(), "EmitStub patch '{}' empty", p.label);
                5
            }
            PatchAction::EmitStubJmpBack { code, .. } => {
                anyhow::ensure!(!code.is_empty(), "EmitStubJmpBack patch '{}' empty", p.label);
                5
            }
            PatchAction::CallExportJmpBack { .. }
            | PatchAction::FinishVertexCopy { .. }
            | PatchAction::PcGetDeviceRouter
            | PatchAction::CallSyncAfterHelper
            | PatchAction::CallNonDsvTargetHelper
            | PatchAction::PcBig0RawSrv { .. }
            | PatchAction::PcBig0Srv { .. }
            | PatchAction::PcBig0Uav { .. }
            | PatchAction::PcBindInline { .. }
            | PatchAction::PcStartupNullCbv { .. }
            | PatchAction::PcStructToRaw { .. }
            | PatchAction::PcTagCompactGeom { .. }
            | PatchAction::PcSetBvhRecordVb { .. }
            | PatchAction::PcStaticBlasLruLookup
            | PatchAction::PcR210DsNorm
            | PatchAction::PcR210StreamFixup
            | PatchAction::PcR210ZeroAlloc { .. }
            | PatchAction::PcR210DepthBoundsCall
            | PatchAction::PcR203DrawTriFanIndexed
            | PatchAction::PcR203DrawQuadListIndexed
            | PatchAction::PcF15Cloth(_)
            | PatchAction::PcF02WeatheringCbDecay
            | PatchAction::PcF03WindNew(_)
            | PatchAction::PcR65ExeCleanup(_)
            | PatchAction::PcR68P2Tail(_)
            | PatchAction::PcVeh2LyrPool(_)
            | PatchAction::PcGi3FullResSr(_)
            | PatchAction::PcTaa2EntityMask(_)
            | PatchAction::PcTreeHandoff(_)
            | PatchAction::PcDlssNative(_)
            | PatchAction::PcRrDenoiser(_)
            | PatchAction::PcSmhPathBDtSync => 5,
            PatchAction::PcR210EmbeddedSh { .. } => 13,
            PatchAction::LeaTempPathW { prefix } => prefix.len() + 4,
        };
        anyhow::ensure!(
            p.expected.len() >= min_len,
            "patch '{}' expected_bytes len {} < required {}",
            p.label,
            p.expected.len(),
            min_len
        );
        // HC-1 hard guard (add-only): reject any patch targeting RSA/TOC integrity functions.
        // `0x028ce530` (VerifyRsa), `0x006bd040`, `0x008ec350`, and `0x00c63230` are unconditionally protected;
        // sole call site `0x008ec22c` only permits `rpf9_verify_pc_manifest_or_rsa_0x008ec22c` (never RawBytes/InlineRet).
        for forbidden in [0x028c_e530u32, 0x008e_c22c, 0x006b_d040, 0x008e_c350, 0x00c6_3230] {
            let end = p.rva.saturating_add(p.expected.len() as u32);
            if p.rva <= forbidden && forbidden < end {
                let allowed_callsite_verifier = forbidden == 0x008e_c22c
                    && p.rva == 0x008e_c22c
                    && p.expected.len() == 5
                    && p.label == "rpf9_verify_pc_manifest_or_rsa_0x008ec22c"
                    && matches!(
                        p.action,
                        PatchAction::CallExportTrampPrefix {
                            dll: TargetDll::Gta6Native,
                            symbol: "gta6_native_rpf9_verify_toc_or_rsa",
                            ..
                        }
                    );
                anyhow::ensure!(
                    allowed_callsite_verifier,
                    "HC-1 VIOLATION: patch '{}' overlaps forbidden integrity RVA {forbidden:#x}",
                    p.label
                );
            }
        }
        ranges.push((p.rva, p.rva + p.expected.len() as u32, p.label));
    }
    ranges.sort_by_key(|r| r.0);
    for w in ranges.windows(2) {
        anyhow::ensure!(
            w[0].1 <= w[1].0,
            "overlapping patches: '{}' ({:#x}..{:#x}) and '{}' ({:#x}..{:#x})",
            w[0].2, w[0].0, w[0].1, w[1].2, w[1].0, w[1].1
        );
    }
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let (cpu_profile, host_caps) = cpu_compat_patches::resolve_profile(cli.cpu_profile);
    println!(
        "CPU_PROFILE selected={} (arg={:?}, host_zen2_bits: {})",
        cpu_profile.as_str(),
        cli.cpu_profile,
        host_caps.summary()
    );
    validate_patch_table()?;

    let mut pe = std::fs::read(&cli.src)
        .with_context(|| format!("reading {}", cli.src.display()))?;

    if &pe[0..2] != b"MZ" {
        bail!("not a PE file");
    }
    let pe_off = read_u32(&pe, 0x3c) as usize;
    if &pe[pe_off..pe_off + 4] != b"PE\0\0" {
        bail!("invalid PE signature");
    }

    let coff_off = pe_off + 4;
    let num_sec = read_u16(&pe, coff_off + 2) as usize;
    let opt_size = read_u16(&pe, coff_off + 16) as usize;
    let opt_off = coff_off + 20;
    let sec_tbl_off = opt_off + opt_size;

    let magic = read_u16(&pe, opt_off);
    anyhow::ensure!(magic == 0x20b, "expected PE32+ (0x20b), got {magic:#x}");

    let orig_entry_rva = read_u32(&pe, opt_off + 16);
    let orig_size_of_image = read_u32(&pe, opt_off + 56);
    let sec_align = read_u32(&pe, opt_off + 32);
    let file_align = read_u32(&pe, opt_off + 36);

    let mut sections = Vec::with_capacity(num_sec);
    let mut sec_names = Vec::with_capacity(num_sec);
    let mut sec_chars = Vec::with_capacity(num_sec);
    for i in 0..num_sec {
        let so = sec_tbl_off + i * 40;
        let name_end = pe[so..so + 8].iter().position(|&b| b == 0).unwrap_or(8);
        let name = String::from_utf8_lossy(&pe[so..so + name_end]).into_owned();
        let s = Section {
            vsize: read_u32(&pe, so + 8),
            vaddr: read_u32(&pe, so + 12),
            raw_size: read_u32(&pe, so + 16),
            raw_ptr: read_u32(&pe, so + 20),
        };
        sec_names.push(name);
        sec_chars.push(read_u32(&pe, so + 36));
        sections.push(s);
    }

    let dd_import_off = opt_off + 112 + 8;
    let orig_imp_rva = read_u32(&pe, dd_import_off);
    let orig_imp_size = read_u32(&pe, dd_import_off + 4);
    let orig_imp_file_off = rva_to_off(&sections, orig_imp_rva).context("import dir RVA unmapped")?;

    let mut orig_descs: Vec<[u8; 20]> = Vec::new();
    let mut orig_desc_names: Vec<String> = Vec::new();
    let mut pos = orig_imp_file_off;
    loop {
        let d: [u8; 20] = pe[pos..pos + 20].try_into()?;
        if d.iter().all(|&b| b == 0) {
            break;
        }
        let name_rva = u32::from_le_bytes(d[12..16].try_into()?);
        let name_off = rva_to_off(&sections, name_rva).context("import DLL name unmapped")?;
        orig_desc_names.push(read_cstr(&pe, name_off));
        orig_descs.push(d);
        pos += 20;
    }
    println!(
        "Parsed PE32+: {} sections, SizeOfImage={:#x}, {} import descriptors, orig_entry={:#x}",
        num_sec,
        orig_size_of_image,
        orig_descs.len(),
        orig_entry_rva
    );

    let active_patches = all_patches(cpu_profile, cli.test_harness, cli.pc_ttpf_v2);

    // Collect all extra imports needed per DLL (preserving deterministic ordering).
    let mut dll_syms: BTreeMap<TargetDll, Vec<&'static str>> = BTreeMap::new();
    dll_syms.entry(TargetDll::Gta6Native).or_default().push("gta6_native_early_init");
    dll_syms.entry(TargetDll::Gta6Platform).or_default().push("gta6_pc_early_init");
    dll_syms
        .entry(TargetDll::Gta6Platform)
        .or_default()
        .push("gta6_pc_mods_register_protected_rvas");
    dll_syms
        .entry(TargetDll::Gta6Platform)
        .or_default()
        .push("gta6_pc_unpack_emb_shaders");
    for &(_, pc_ro_sym) in FI_DEVICE_RO_FILE_REWIRE {
        let list = dll_syms.entry(TargetDll::Gta6Platform).or_default();
        if !list.contains(&pc_ro_sym) {
            list.push(pc_ro_sym);
        }
    }
    for p in &active_patches {
        if let PatchAction::JumpToExport { dll, symbol }
        | PatchAction::CallExport { dll, symbol, .. }
        | PatchAction::CallExportTrampPrefix { dll, symbol, .. }
        | PatchAction::CallExportJmpBack { dll, symbol, .. }
        | PatchAction::TailJumpExport { dll, symbol, .. }
        | PatchAction::WrapFunctionPrologue { dll, symbol, .. }
        | PatchAction::LeaRegExport { dll, symbol, .. } = p.action
        {
            let list = dll_syms.entry(dll).or_default();
            if !list.contains(&symbol) {
                list.push(symbol);
            }
        } else if matches!(p.action, PatchAction::PcBig0RawSrv { .. }) {
            let list = dll_syms.entry(TargetDll::Gta6Native).or_default();
            if !list.contains(&"gta6_native_big0_raw_srv") {
                list.push("gta6_native_big0_raw_srv");
            }
        } else if matches!(p.action, PatchAction::PcBig0Srv { .. }) {
            let list = dll_syms.entry(TargetDll::Gta6Native).or_default();
            if !list.contains(&"gta6_native_big0_raw_srv") {
                list.push("gta6_native_big0_raw_srv");
            }
            if !list.contains(&"gta6_native_clear_ctx_slot") {
                list.push("gta6_native_clear_ctx_slot");
            }
        } else if matches!(p.action, PatchAction::PcBig0Uav { .. }) {
            let list = dll_syms.entry(TargetDll::Gta6Native).or_default();
            if !list.contains(&"gta6_native_clear_ctx_slot") {
                list.push("gta6_native_clear_ctx_slot");
            }
        } else if matches!(p.action, PatchAction::PcTagCompactGeom { .. }) {
            let list = dll_syms.entry(TargetDll::Gta6Native).or_default();
            if !list.contains(&"gta6_native_compact_geom_tag_bufs") {
                list.push("gta6_native_compact_geom_tag_bufs");
            }
        } else if let PatchAction::PcSetBvhRecordVb { site } = p.action {
            let sym = if site == 1 {
                "gta6_native_bvh_record_set_vb_buf"
            } else {
                "gta6_native_bvh_record_set_vb_from_cg"
            };
            let list = dll_syms.entry(TargetDll::Gta6Native).or_default();
            if !list.contains(&sym) {
                list.push(sym);
            }
        } else if matches!(p.action, PatchAction::PcStaticBlasLruLookup) {
            let list = dll_syms.entry(TargetDll::Gta6Native).or_default();
            if !list.contains(&"gta6_native_rtas_static_lru_lookup") {
                list.push("gta6_native_rtas_static_lru_lookup");
            }
        } else if matches!(p.action, PatchAction::PcR210StreamFixup | PatchAction::PcR210DepthBoundsCall) {
            let list = dll_syms.entry(TargetDll::Gta6Native).or_default();
            if !list.contains(&"gta6_native_depth_bounds_supported") {
                list.push("gta6_native_depth_bounds_supported");
            }
        } else if let PatchAction::PcDlssNative(kind) = p.action {
            let sym = kind.symbol();
            let list = dll_syms.entry(TargetDll::Gta6Native).or_default();
            if !list.contains(&sym) {
                list.push(sym);
            }
        } else if let PatchAction::PcRrDenoiser(kind) = p.action {
            let sym = kind.symbol();
            let list = dll_syms.entry(TargetDll::Gta6Native).or_default();
            if !list.contains(&sym) {
                list.push(sym);
            }
        }
    }

    // =========================================================================
    // W^X In-Image Relinking (ZERO `.gta6pc` section, SizeOfImage == 0x0b06d000)
    // =========================================================================
    // 0. Discover dead `.text` caves & dropped Xbox DLL `.rdata` caves on pristine PE first.
    let rx_caves = in_image_arena::discover_dead_text_caves(
        &pe,
        opt_off,
        &sections,
        &active_patches,
        orig_entry_rva,
    )?;
    let rdata_drop_caves =
        in_image_arena::discover_dropped_import_rdata_caves(&pe, opt_off, &sections, &orig_descs)?;

    // Locate unused Xbox/linker metadata sections (verified 0 LOAD_CONFIG/runtime refs).
    let find_sec = |target: &str, which: usize| -> Result<usize> {
        sec_names
            .iter()
            .enumerate()
            .filter(|(_, n)| n.as_str() == target)
            .nth(which)
            .map(|(i, _)| i)
            .with_context(|| format!("missing PE section '{target}' #{which}"))
    };
    let retplne_idx = find_sec(".retplne", 0)?;
    let voltbl_idx = find_sec(".voltbl", 0)?;
    let xbld1_idx = find_sec(".xbld", 0)?;
    let xbld2_idx = find_sec(".xbld", 1)?;

    // Validate `.xbld` #2 is the exact last section on disk and ends at `orig_size_of_image`.
    anyhow::ensure!(
        xbld2_idx == num_sec - 1
            && align_up(sections[xbld2_idx].vaddr + 0x1000, sec_align) == orig_size_of_image,
        ".xbld #2 layout mismatch (idx={xbld2_idx}/{num_sec}, va={:#x}, img={orig_size_of_image:#x})",
        sections[xbld2_idx].vaddr
    );
    let xbld2_new_raw_end = align_up(sections[xbld2_idx].raw_ptr + 0x1000, file_align) as usize;
    if pe.len() < xbld2_new_raw_end {
        pe.resize(xbld2_new_raw_end, 0);
    }

    // Update section headers in-place for strict W^X permissions (zero discardable/RWX flags!)
    // and rename the 4 repurposed Xbox PE sections to clean standard PC COFF names (P0 P-01),
    // preserving exact NumberOfSections == 10, SizeOfImage == 0x0b06d000, and all section RVAs:
    //   `.retplne` -> `.edata`  (512B RO Agility SDK export directory + RO tail)
    //   `.voltbl`  -> `.rdata2` (2048B RO static relinker data)
    //   `.xbld` #1 -> `.data2`  (2048B init + 2048B zero-BSS RW globals)
    //   `.xbld` #2 -> `.idata2` (4096B RW relinker IAT arrays)
    // `.retplne` -> `.edata`: 512B RO initialized (`0x4000_0040`)
    {
        let so = sec_tbl_off + retplne_idx * 40;
        let rs = sections[retplne_idx].raw_size;
        sections[retplne_idx].vsize = rs;
        pe[so..so + 8].copy_from_slice(PC_SEC_NAME_EDATA);
        write_u32(&mut pe, so + 8, rs);
        write_u32(&mut pe, so + 36, 0x4000_0040);
        let rp = sections[retplne_idx].raw_ptr as usize;
        pe[rp..rp + rs as usize].fill(0);
    }
    // `.voltbl` -> `.rdata2`: 2048B RO initialized (`0x4000_0040`)
    {
        let so = sec_tbl_off + voltbl_idx * 40;
        let rs = sections[voltbl_idx].raw_size;
        sections[voltbl_idx].vsize = rs;
        pe[so..so + 8].copy_from_slice(PC_SEC_NAME_RDATA2);
        write_u32(&mut pe, so + 8, rs);
        write_u32(&mut pe, so + 36, 0x4000_0040);
        let rp = sections[voltbl_idx].raw_ptr as usize;
        pe[rp..rp + rs as usize].fill(0);
    }
    // `.xbld` #1 -> `.data2`: 2048B initialized RW + 2048B zero-BSS RW (`vsize=0x1000`, `0xC000_0040`)
    {
        let so = sec_tbl_off + xbld1_idx * 40;
        let rs = sections[xbld1_idx].raw_size;
        anyhow::ensure!(rs == 0x800, "unexpected .xbld #1 raw_size {rs:#x}");
        sections[xbld1_idx].vsize = 0x1000;
        pe[so..so + 8].copy_from_slice(PC_SEC_NAME_DATA2);
        write_u32(&mut pe, so + 8, 0x1000);
        write_u32(&mut pe, so + 36, 0xC000_0040);
        let rp = sections[xbld1_idx].raw_ptr as usize;
        pe[rp..rp + rs as usize].fill(0);
    }
    // `.xbld` #2 -> `.idata2`: extended in-place to 4096B initialized RW (`vsize=0x1000, raw_size=0x1000`, `0xC000_0040`, non-discardable!)
    {
        let so = sec_tbl_off + xbld2_idx * 40;
        sections[xbld2_idx].vsize = 0x1000;
        sections[xbld2_idx].raw_size = 0x1000;
        pe[so..so + 8].copy_from_slice(PC_SEC_NAME_IDATA2);
        write_u32(&mut pe, so + 8, 0x1000);
        write_u32(&mut pe, so + 16, 0x1000);
        write_u32(&mut pe, so + 36, 0xC000_0040);
        let rp = sections[xbld2_idx].raw_ptr as usize;
        pe[rp..rp + 0x1000].fill(0);
    }

    // Build W^X arenas:
    // - `rx_arena`: clean `.text` dead function caves (`0xCC` pad)
    // - `rw_init_arena`: `.xbld` #2 (4096B RW initialized, holds new IATs)
    // - `rw_bss_arena`: `.xbld` #1 BSS tail (`0x0af40800..0x0af41000`, 2048B RW zero-init)
    let mut rx_arena = in_image_arena::CavePool::new("rx_text", rx_caves, 0xCC);
    let mut rw_init_arena = in_image_arena::CavePool::new(
        "rw_init_xbld2",
        vec![in_image_arena::Cave::disk(
            "xbld2",
            sections[xbld2_idx].vaddr,
            sections[xbld2_idx].raw_ptr as usize,
            0x1000,
        )],
        0x00,
    );
    let mut rw_bss_arena = in_image_arena::CavePool::new(
        "rw_bss_xbld1",
        vec![in_image_arena::Cave::bss(
            "xbld1_bss",
            sections[xbld1_idx].vaddr + 0x800,
            0x800,
        )],
        0x00,
    );

    // 1. Allocate zero-initialized RW globals in `.xbld` #1 BSS (`0x0af40800..0x0af41000`)
    let temp_path_w_rva = rw_bss_arena.alloc_bss(512, 8)?;
    let big0_meta_rva = rw_bss_arena.alloc_bss(64, 8)?;
    let f01_trail_cache_rva = rw_bss_arena.alloc_bss(64, 8)?;
    let db_state_rva = rw_bss_arena.alloc_bss(8, 8)?;
    let emb_sh0_ptr_rva = rw_bss_arena.alloc_bss(8, 8)?;
    let emb_sh1_ptr_rva = rw_bss_arena.alloc_bss(8, 8)?;

    // 2. Reserve IAT arrays in `.xbld` #2 (`rw_init_arena`) FIRST so executable stubs know every IAT slot RVA!
    let mut iat_slot_rvas: BTreeMap<(TargetDll, &'static str), u32> = BTreeMap::new();
    let mut dll_iat_allocs: Vec<(TargetDll, u32, usize)> = Vec::new();
    for (&dll, syms) in &dll_syms {
        let table_bytes = ((syms.len() + 1) * 8) as u32;
        let (iat_rva, iat_off) = rw_init_arena.reserve_bytes(&mut pe, table_bytes, 8)?;
        for (idx, &sym) in syms.iter().enumerate() {
            iat_slot_rvas.insert((dll, sym), iat_rva + (idx as u32) * 8);
        }
        dll_iat_allocs.push((dll, iat_rva, iat_off));
    }

    // 2b. Build-time PE32+ rewiring of fiDeviceLocal Win32 read-only file-API callsites
    //     (`CreateFileW/A`, `GetFileAttributesW/A/ExW`, `FindFirstFileW/ExW`) from
    //     `api-ms-win-core-file-*` / `kernel32.dll` IAT slots to `snap_platform.dll!gta6_pc_ro_*`.
    //     Zero runtime hooks/trampolines; skips all declarative patch sites and dead caves.
    let ro_file_iat_map = collect_win32_file_iat_slots(
        &pe,
        &sections,
        &orig_descs,
        &orig_desc_names,
        &iat_slot_rvas,
    )?;
    let mut ro_file_excluded: Vec<(u32, u32)> = Vec::with_capacity(active_patches.len() + rx_arena.caves.len());
    for p in &active_patches {
        ro_file_excluded.push((p.rva, (p.expected.len() as u32).max(1)));
    }
    for c in &rx_arena.caves {
        ro_file_excluded.push((c.rva, c.len));
    }
    let ro_file_rewired_sites = rewire_fidevice_ro_file_callsites(
        &mut pe,
        opt_off,
        &sections,
        &sec_chars,
        &ro_file_iat_map,
        &ro_file_excluded,
    )?;
    if !ro_file_rewired_sites.is_empty() {
        let mut by_api: BTreeMap<&'static str, usize> = BTreeMap::new();
        for &(_, _, api, _) in &ro_file_rewired_sites {
            *by_api.entry(api).or_default() += 1;
        }
        println!(
            "  Build-time fiDeviceLocal RO-file IAT rewiring: {} callsite(s) across {} Win32 API(s): {:?}",
            ro_file_rewired_sites.len(),
            by_api.len(),
            by_api
        );
    }

    // 3. Reserve exact 70-byte EntryPoint trampoline slot in `rx_arena` (filled once `prot_rvas` & `emb_desc` are finalized).
    const ENTRY_TRAMP_LEN: u32 = 70;
    let (new_entry_rva, new_entry_off) = rx_arena.reserve_bytes(&mut pe, ENTRY_TRAMP_LEN, 16)?;

    // 4. Emit all executable IAT trampolines & x64 stubs into `rx_arena` (verified dead `.text` caves, strictly RX!).
    let mut tramp_rvas: BTreeMap<(TargetDll, &'static str), u32> = BTreeMap::new();
    let mut stub_rvas: BTreeMap<u32, u32> = BTreeMap::new();
    let mut sync_after_helper_rva: Option<u32> = None;
    let mut tree_extra_lod_helper_rva: Option<u32> = None;
    let mut non_dsv_helper_rva: Option<u32> = None;
    let mut r203_trifan_helper_rva: Option<u32> = None;
    let mut r203_quadlist_helper_rva: Option<u32> = None;
    let mut pc_big0_raw_srv_rva: Option<u32> = None;
    let mut pc_big0_srv_rva: Option<u32> = None;
    let mut pc_big0_uav_rva: Option<u32> = None;
    let mut pc_bind_inline_rva: Option<u32> = None;
    let mut pc_tag_cg_helper_rva: Option<u32> = None;
    for &p in &active_patches {
        match p.action {
            PatchAction::PcBig0RawSrv { kind, resume_rva } => {
                let helper_rva = match pc_big0_raw_srv_rva {
                    Some(r) => r,
                    None => {
                        let big0_raw_iat =
                            iat_slot_rvas[&(TargetDll::Gta6Native, "gta6_native_big0_raw_srv")];
                        let r = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                            r2_05_desc_helpers::emit_pc_create_big0_raw_srv(
                                rva,
                                big0_meta_rva,
                                big0_raw_iat,
                            )
                        })?;
                        pc_big0_raw_srv_rva = Some(r);
                        r
                    }
                };
                let is_4d9f34e = p.rva == 0x04d9f34e;
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    if kind == 5 {
                        r2_05_desc_helpers::emit_big0_lazy_srv_call_stub(
                            rva, helper_rva, resume_rva, is_4d9f34e,
                        )
                    } else {
                        r2_05_desc_helpers::emit_cbv_inline_call_stub(
                            rva, helper_rva, resume_rva, kind,
                        )
                    }
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcBig0Srv {
                size_in_rax,
                resume_rva,
            } => {
                let helper_rva = match pc_big0_srv_rva {
                    Some(r) => r,
                    None => {
                        let big0_raw_iat =
                            iat_slot_rvas[&(TargetDll::Gta6Native, "gta6_native_big0_raw_srv")];
                        let clr_iat =
                            iat_slot_rvas[&(TargetDll::Gta6Native, "gta6_native_clear_ctx_slot")];
                        let r = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                            r2_05_desc_helpers::emit_pc_create_big0_srv(
                                rva,
                                big0_meta_rva,
                                big0_raw_iat,
                                clr_iat,
                            )
                        })?;
                        pc_big0_srv_rva = Some(r);
                        r
                    }
                };
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    r2_05_desc_helpers::emit_big0_srv_call_stub(
                        rva,
                        helper_rva,
                        resume_rva,
                        size_in_rax,
                    )
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcBig0Uav { is_gfx, resume_rva } => {
                let helper_rva = match pc_big0_uav_rva {
                    Some(r) => r,
                    None => {
                        let clr_iat =
                            iat_slot_rvas[&(TargetDll::Gta6Native, "gta6_native_clear_ctx_slot")];
                        let r = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                            r2_05_desc_helpers::emit_pc_create_big0_uav(
                                rva,
                                big0_meta_rva,
                                clr_iat,
                            )
                        })?;
                        pc_big0_uav_rva = Some(r);
                        r
                    }
                };
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    r2_05_desc_helpers::emit_big0_uav_call_stub(rva, helper_rva, resume_rva, is_gfx)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcBindInline {
                prefix,
                suffix,
                resume_rva,
            } => {
                let helper_rva = match pc_bind_inline_rva {
                    Some(r) => r,
                    None => {
                        let r = rx_arena
                            .alloc_code_fn(&mut pe, 16, r2_05_desc_helpers::emit_pc_bind_inline)?;
                        pc_bind_inline_rva = Some(r);
                        r
                    }
                };
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    r2_05_desc_helpers::emit_pc_bind_inline_stub(
                        rva, helper_rva, prefix, suffix, resume_rva,
                    )
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcStartupNullCbv { resume_rva } => {
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    r2_05_desc_helpers::emit_startup_null_cbv_stub(rva, resume_rva)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcStructToRaw { site, resume_rva } => {
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    r2_05_desc_helpers::emit_persistent_struct_to_raw_stub(rva, resume_rva, site)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcTagCompactGeom { site, resume_rva } => {
                let helper_rva = match pc_tag_cg_helper_rva {
                    Some(r) => r,
                    None => {
                        let iat = iat_slot_rvas
                            [&(TargetDll::Gta6Native, "gta6_native_compact_geom_tag_bufs")];
                        let r = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                            oi_017_helpers::emit_pc_call_tag_compact_geom(rva, iat)
                        })?;
                        pc_tag_cg_helper_rva = Some(r);
                        r
                    }
                };
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    oi_017_helpers::emit_tag_compact_geom_stub(rva, helper_rva, resume_rva, site)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcSetBvhRecordVb { site } => {
                let sym = if site == 1 {
                    "gta6_native_bvh_record_set_vb_buf"
                } else {
                    "gta6_native_bvh_record_set_vb_from_cg"
                };
                let iat = iat_slot_rvas[&(TargetDll::Gta6Native, sym)];
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    oi_017_helpers::emit_set_bvh_record_vb_stub(rva, iat, site)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcStaticBlasLruLookup => {
                let iat = iat_slot_rvas
                    [&(TargetDll::Gta6Native, "gta6_native_rtas_static_lru_lookup")];
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    oi_017_helpers::emit_static_blas_lru_lookup_stub(rva, iat)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcR210DsNorm => {
                let stub_rva =
                    rx_arena.alloc_code_fn(&mut pe, 16, r2_10_patches::emit_ds_norm_stub)?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcR210StreamFixup => {
                let iat = iat_slot_rvas
                    [&(TargetDll::Gta6Native, "gta6_native_depth_bounds_supported")];
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    r2_10_patches::emit_stream_fixup_stub(rva, db_state_rva, iat)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcR210ZeroAlloc { bytes, resume_rva } => {
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    r2_10_patches::emit_zero_alloc_stub(rva, bytes, resume_rva)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcR210DepthBoundsCall => {
                let iat = iat_slot_rvas
                    [&(TargetDll::Gta6Native, "gta6_native_depth_bounds_supported")];
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    r2_10_patches::emit_depth_bounds_call_stub(rva, db_state_rva, iat)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcR210EmbeddedSh { .. } => {}
            PatchAction::PcR203DrawTriFanIndexed => {
                if r203_trifan_helper_rva.is_none() {
                    let helper_rva = rx_arena.alloc_code_fn(
                        &mut pe,
                        16,
                        r2_03_patches::emit_draw_trifan_indexed_helper,
                    )?;
                    r203_trifan_helper_rva = Some(helper_rva);
                }
            }
            PatchAction::PcR203DrawQuadListIndexed => {
                if r203_quadlist_helper_rva.is_none() {
                    let helper_rva = rx_arena.alloc_code_fn(
                        &mut pe,
                        16,
                        r2_03_patches::emit_draw_quadlist_indexed_helper,
                    )?;
                    r203_quadlist_helper_rva = Some(helper_rva);
                }
            }
            PatchAction::PcF15Cloth(kind) => {
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    f15_cloth_patches::emit_f15_cloth_stub(rva, kind)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcF02WeatheringCbDecay => {
                let stub_rva = rx_arena.alloc_code_fn(
                    &mut pe,
                    16,
                    f02_weathering_patches::emit_f02_weathering_cb_decay,
                )?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcF03WindNew(kind) => {
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    f03_windnew_patches::emit_f03_windnew_stub(rva, kind)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcR65ExeCleanup(kind) => {
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    r65_exe_cleanup_patches::emit_r65_exe_cleanup_stub(rva, kind)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcR68P2Tail(kind) => {
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    r68_p2_tail_patches::emit_r68_p2_tail_stub(rva, kind, f01_trail_cache_rva)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcVeh2LyrPool(kind) => {
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    veh_2lyr_pool_patches::emit_veh_2lyr_pool_stub(rva, kind)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcGi3FullResSr(kind) => {
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    gi3_fullres_sr_patches::emit_gi3_fullres_sr_stub(rva, kind)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcTaa2EntityMask(kind) => {
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    taa2_entitymask_patches::emit_taa2_entitymask_stub(rva, kind)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcSmhPathBDtSync => {
                let stub_rva = rx_arena.alloc_code_fn(
                    &mut pe,
                    16,
                    smh_hair_patches::emit_smh_path_b_dt_sync_stub,
                )?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcTreeHandoff(kind) => {
                let helper_rva = match tree_extra_lod_helper_rva {
                    Some(r) => r,
                    None => {
                        let r = rx_arena.alloc_code_fn(
                            &mut pe,
                            16,
                            tree_handoff_patches::emit_tree_extra_lod_helper,
                        )?;
                        tree_extra_lod_helper_rva = Some(r);
                        r
                    }
                };
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    tree_handoff_patches::emit_tree_handoff_stub(rva, kind, helper_rva)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcDlssNative(kind) => {
                let iat = iat_slot_rvas[&(TargetDll::Gta6Native, kind.symbol())];
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    dlss_native_patches::emit_dlss_native_stub(rva, kind, iat)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcRrDenoiser(kind) => {
                let iat = iat_slot_rvas[&(TargetDll::Gta6Native, kind.symbol())];
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    rr_denoiser_patches::emit_rr_denoiser_stub(rva, kind, iat)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::CallSyncAfterHelper => {
                if sync_after_helper_rva.is_none() {
                    let helper_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                        let mut b = Vec::with_capacity(17);
                        b.extend_from_slice(&[0x66, 0x83, 0xF9, 0x1C, 0x74, 0x05]);
                        let next_jmp = rva + b.len() as u32 + 5;
                        let rel = i32::try_from(0x04e3_a780i64 - i64::from(next_jmp))?;
                        b.push(0xE9);
                        b.extend_from_slice(&rel.to_le_bytes());
                        b.extend_from_slice(&[0xB8, 0x01, 0x00, 0x00, 0x00, 0xC3]);
                        Ok(b)
                    })?;
                    sync_after_helper_rva = Some(helper_rva);
                }
            }
            PatchAction::CallNonDsvTargetHelper => {
                if non_dsv_helper_rva.is_none() {
                    let helper_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                        let mut b = Vec::with_capacity(96);
                        b.extend_from_slice(&[
                            0x48, 0x83, 0xec, 0x58,
                            0x45, 0x0f, 0xb6, 0x51, 0x0d,
                            0x4c, 0x8b, 0x9c, 0x24, 0x80, 0x00, 0x00, 0x00,
                            0x48, 0x8d, 0x44, 0x24, 0x50,
                            0xc6, 0x44, 0x24, 0x40, 0x00,
                            0xc6, 0x44, 0x24, 0x28, 0x01,
                            0x48, 0x89, 0x10,
                            0x31, 0xd2,
                            0x48, 0x89, 0x54, 0x24, 0x48,
                            0x48, 0x89, 0x54, 0x24, 0x30,
                            0x48, 0x89, 0xc2,
                            0x41, 0x83, 0xe2, 0x10,
                            0x4c, 0x89, 0x5c, 0x24, 0x20,
                            0x41, 0xc1, 0xe2, 0x03,
                            0x44, 0x0b, 0x94, 0x24, 0x88, 0x00, 0x00, 0x00,
                            0x41, 0x83, 0xca, 0x08,
                            0x44, 0x89, 0x54, 0x24, 0x38,
                        ]);
                        let next_call = rva + b.len() as u32 + 5;
                        let rel = i32::try_from(0x00cc_2520i64 - i64::from(next_call))?;
                        b.push(0xE8);
                        b.extend_from_slice(&rel.to_le_bytes());
                        b.extend_from_slice(&[0x48, 0x83, 0xc4, 0x58, 0xc3]);
                        Ok(b)
                    })?;
                    non_dsv_helper_rva = Some(helper_rva);
                }
            }
            PatchAction::JumpToExport { dll, symbol }
            | PatchAction::CallExport { dll, symbol, .. }
            | PatchAction::TailJumpExport { dll, symbol, .. }
            | PatchAction::LeaRegExport { dll, symbol, .. } => {
                if !tramp_rvas.contains_key(&(dll, symbol)) {
                    let slot_rva = iat_slot_rvas[&(dll, symbol)];
                    let tramp_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                        let disp = (slot_rva as i64 - (rva as i64 + 6)) as i32;
                        let mut b = Vec::with_capacity(6);
                        b.extend_from_slice(&[0xFF, 0x25]);
                        b.extend_from_slice(&disp.to_le_bytes());
                        Ok(b)
                    })?;
                    tramp_rvas.insert((dll, symbol), tramp_rva);
                }
            }
            PatchAction::CallExportTrampPrefix {
                dll,
                symbol,
                tramp_prefix,
            } => {
                let slot_rva = iat_slot_rvas[&(dll, symbol)];
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    let mut b = Vec::with_capacity(tramp_prefix.len() + 6);
                    b.extend_from_slice(tramp_prefix);
                    let jmp_rva = rva + b.len() as u32;
                    let disp = (slot_rva as i64 - (jmp_rva as i64 + 6)) as i32;
                    b.extend_from_slice(&[0xFF, 0x25]);
                    b.extend_from_slice(&disp.to_le_bytes());
                    Ok(b)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::WrapFunctionPrologue {
                dll,
                symbol,
                orig_arg_reg,
            } => {
                let slot_rva = iat_slot_rvas[&(dll, symbol)];
                let expected = p.expected;
                let resume_rva = p.rva + expected.len() as u32;
                let modrm: u8 = match orig_arg_reg {
                    2 => 0x05, // lea r8, [rip + disp32]
                    3 => 0x0D, // lea r9, [rip + disp32]
                    other => anyhow::bail!(
                        "patch '{}' WrapFunctionPrologue unsupported orig_arg_reg={other} (expected 2 or 3)",
                        p.label
                    ),
                };
                let orig_tramp_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    let mut b = Vec::with_capacity(expected.len() + 5);
                    b.extend_from_slice(expected);
                    let jmp_next = rva + b.len() as u32 + 5;
                    let rel = i32::try_from(i64::from(resume_rva) - i64::from(jmp_next))?;
                    b.push(0xE9);
                    b.extend_from_slice(&rel.to_le_bytes());
                    Ok(b)
                })?;
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    let mut b = Vec::with_capacity(13);
                    let lea_next = rva + 7;
                    let disp_orig =
                        i32::try_from(i64::from(orig_tramp_rva) - i64::from(lea_next))?;
                    b.extend_from_slice(&[0x4C, 0x8D, modrm]);
                    b.extend_from_slice(&disp_orig.to_le_bytes());
                    let jmp_next = rva + 7 + 6;
                    let disp_iat = i32::try_from(i64::from(slot_rva) - i64::from(jmp_next))?;
                    b.extend_from_slice(&[0xFF, 0x25]);
                    b.extend_from_slice(&disp_iat.to_le_bytes());
                    Ok(b)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::FinishVertexCopy { load, failure } => {
                let expected = p.expected;
                let site_rva = p.rva;
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    let mut b = Vec::with_capacity(64);
                    for (bytes, branch, dest) in [
                        (load, &[0xe8][..], 0x00f83bd0u32),
                        (&[0x84, 0xc0][..], &[0x0f, 0x84][..], failure),
                        (expected, &[0xe9][..], site_rva + expected.len() as u32),
                    ] {
                        b.extend_from_slice(bytes);
                        b.extend_from_slice(branch);
                        let rel =
                            i32::try_from(i64::from(dest) - i64::from(rva) - b.len() as i64 - 4)?;
                        b.extend_from_slice(&rel.to_le_bytes());
                    }
                    Ok(b)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::EmitStub(code) => {
                let stub_rva = rx_arena.alloc_bytes(&mut pe, code, 16)?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::EmitStubJmpBack { code, resume_rva } => {
                let label = p.label;
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    let mut b = Vec::with_capacity(code.len() + 5);
                    b.extend_from_slice(code);
                    let jmp_rva = rva + b.len() as u32;
                    let back_rel = (resume_rva as i64) - ((jmp_rva as i64) + 5);
                    anyhow::ensure!(
                        back_rel >= i32::MIN as i64 && back_rel <= i32::MAX as i64,
                        "patch '{label}' resume rel32 out of range: {back_rel:#x}"
                    );
                    b.push(0xE9);
                    b.extend_from_slice(&(back_rel as i32).to_le_bytes());
                    Ok(b)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::CallExportJmpBack {
                dll,
                symbol,
                prefix,
                suffix,
                resume_rva,
            } => {
                let slot_rva = iat_slot_rvas[&(dll, symbol)];
                let label = p.label;
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    let mut b = Vec::with_capacity(prefix.len() + 6 + suffix.len() + 5);
                    b.extend_from_slice(prefix);
                    let call_rva = rva + b.len() as u32;
                    let disp = (slot_rva as i64 - (call_rva as i64 + 6)) as i32;
                    b.extend_from_slice(&[0xFF, 0x15]);
                    b.extend_from_slice(&disp.to_le_bytes());
                    b.extend_from_slice(suffix);
                    let jmp_rva = rva + b.len() as u32;
                    let back_rel = (resume_rva as i64) - ((jmp_rva as i64) + 5);
                    anyhow::ensure!(
                        back_rel >= i32::MIN as i64 && back_rel <= i32::MAX as i64,
                        "patch '{label}' resume rel32 out of range: {back_rel:#x}"
                    );
                    b.push(0xE9);
                    b.extend_from_slice(&(back_rel as i32).to_le_bytes());
                    Ok(b)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            PatchAction::PcGetDeviceRouter => {
                const PREFIX_MATCH_LEAF: &[u8] = &[
                    0x0f, 0xb6, 0x02, 0x84, 0xc0, 0x74, 0x55, 0x0f, 0xb6, 0x02, 0x84, 0xc0, 0x74,
                    0x4b, 0x44, 0x0f, 0xb6, 0x01, 0x3c, 0x5c, 0x75, 0x02, 0xb0, 0x2f, 0x41, 0x80,
                    0xf8, 0x5c, 0x75, 0x03, 0x41, 0xb0, 0x2f, 0x45, 0x84, 0xc0, 0x75, 0x0c, 0x3c,
                    0x2f, 0x75, 0x32, 0x80, 0x7a, 0x01, 0x00, 0x74, 0x29, 0xeb, 0x2a, 0x44, 0x8d,
                    0x48, 0xbf, 0x41, 0x80, 0xf9, 0x19, 0x77, 0x02, 0x0c, 0x20, 0x45, 0x8d, 0x48,
                    0xbf, 0x41, 0x80, 0xf9, 0x19, 0x77, 0x04, 0x41, 0x80, 0xc8, 0x20, 0x44, 0x38,
                    0xc0, 0x75, 0x0b, 0x48, 0xff, 0xc1, 0x48, 0xff, 0xc2, 0xeb, 0xae, 0xb0, 0x01,
                    0xc3, 0x31, 0xc0, 0xc3,
                ];
                let helper_rva = rx_arena.alloc_bytes(&mut pe, PREFIX_MATCH_LEAF, 16)?;
                let stub_rva = rx_arena.alloc_code_fn(&mut pe, 16, |rva| {
                    let mut b = Vec::with_capacity(96);
                    b.extend_from_slice(&[0x48, 0x89, 0xC7]);
                    for (prefix_rva, match_target_rva) in [
                        (0x0745_30b0u32, 0x0096_866au32),
                        (0x06cb_4ba0u32, 0x0096_864du32),
                        (0x078d_5690u32, 0x0096_864du32),
                    ] {
                        b.extend_from_slice(&[0x48, 0x89, 0xF1]);
                        let next_lea = rva + b.len() as u32 + 7;
                        let disp_p = i32::try_from(i64::from(prefix_rva) - i64::from(next_lea))?;
                        b.extend_from_slice(&[0x48, 0x8D, 0x15]);
                        b.extend_from_slice(&disp_p.to_le_bytes());
                        let next_call = rva + b.len() as u32 + 5;
                        let disp_c = i32::try_from(i64::from(helper_rva) - i64::from(next_call))?;
                        b.push(0xE8);
                        b.extend_from_slice(&disp_c.to_le_bytes());
                        b.extend_from_slice(&[0x84, 0xC0, 0x0F, 0x85]);
                        let next_jnz = rva + b.len() as u32 + 4;
                        let disp_j =
                            i32::try_from(i64::from(match_target_rva) - i64::from(next_jnz))?;
                        b.extend_from_slice(&disp_j.to_le_bytes());
                    }
                    let next_jmp = rva + b.len() as u32 + 5;
                    let disp_m = i32::try_from(0x0096_8633i64 - i64::from(next_jmp))?;
                    b.push(0xE9);
                    b.extend_from_slice(&disp_m.to_le_bytes());
                    Ok(b)
                })?;
                stub_rvas.insert(p.rva, stub_rva);
            }
            _ => {}
        }
    }

    // 5. Emit Agility SDK exports into `.retplne` (`0x0af3c000`, 512B RO) + in-place `.reloc` DIR64.
    let retplne_rva = sections[retplne_idx].vaddr;
    let retplne_off = sections[retplne_idx].raw_ptr as usize;
    let retplne_raw_size = sections[retplne_idx].raw_size;
    let mut agility_buf: Vec<u8> = Vec::with_capacity(256);
    let agility_exp = agility_exports::emit_agility_sdk_exports(
        &mut pe,
        opt_off,
        sec_tbl_off,
        &sections,
        retplne_rva,
        &mut agility_buf,
    )?;
    anyhow::ensure!(
        agility_exp.reloc_in_place,
        "Agility SDK DIR64 relocation did not fit in .reloc slack"
    );
    anyhow::ensure!(
        agility_buf.len() <= retplne_raw_size as usize,
        "Agility SDK exports ({}B) exceeded .retplne ({retplne_raw_size}B)",
        agility_buf.len()
    );
    pe[retplne_off..retplne_off + agility_buf.len()].copy_from_slice(&agility_buf);
    println!(
        "  Agility SDK exports: D3D12SDKVersion={} (@ {:#x}), D3D12SDKPath='.\\d3d12\\' (ptr @ {:#x} -> str @ {:#x}), export_dir={:#x} ({}B, {} funcs / {} names), reloc=in-place ({:#x}, {}B)",
        agility_exports::D3D12_AGILITY_SDK_VERSION,
        agility_exp.sdk_ver_rva,
        agility_exp.sdk_path_ptr_rva,
        agility_exp.sdk_path_str_rva,
        agility_exp.export_dir_rva,
        agility_exp.export_dir_size,
        agility_exp.num_functions,
        agility_exp.num_names,
        agility_exp.reloc_dir_rva,
        agility_exp.reloc_dir_size,
    );

    // 6. Build `ro_arena` from dead Xbox Sh#2, `.voltbl`, `.xbld` #1 raw, dropped `.rdata` caves,
    //    unused tails of `.retplne` / `.xbld` #2, and unused tails of `rx_arena` (~44+ KiB total!).
    let mut ro_caves: Vec<in_image_arena::Cave> = Vec::new();
    let dead_sh1_off = rva_to_off(&sections, in_image_arena::DEAD_XBOX_SH1_RVA)
        .context("dead Xbox Sh#2 RVA unmapped")?;
    pe[dead_sh1_off..dead_sh1_off + in_image_arena::DEAD_XBOX_SH1_LEN as usize].fill(0);
    ro_caves.push(in_image_arena::Cave::disk(
        "dead_sh2",
        in_image_arena::DEAD_XBOX_SH1_RVA,
        dead_sh1_off,
        in_image_arena::DEAD_XBOX_SH1_LEN,
    ));
    ro_caves.push(in_image_arena::Cave::disk(
        "voltbl",
        sections[voltbl_idx].vaddr,
        sections[voltbl_idx].raw_ptr as usize,
        sections[voltbl_idx].raw_size,
    ));
    ro_caves.push(in_image_arena::Cave::disk(
        "xbld1_raw",
        sections[xbld1_idx].vaddr,
        sections[xbld1_idx].raw_ptr as usize,
        sections[xbld1_idx].raw_size,
    ));
    let retplne_tail_start = align_up(agility_buf.len() as u32, 4);
    if retplne_raw_size.saturating_sub(retplne_tail_start) >= 16 {
        ro_caves.push(in_image_arena::Cave::disk(
            "retplne_tail",
            retplne_rva + retplne_tail_start,
            retplne_off + retplne_tail_start as usize,
            retplne_raw_size - retplne_tail_start,
        ));
    }
    // Keep `.rdata` (`sections[1]`) VirtualAddress and VirtualSize verbatim (`0x05f41000` / `0x008a0c0c`):
    // do NOT reclaim `.rdata` trailing file-alignment padding (`rdata_zero_tail`), because community
    // `.asi` / VISE / ViceHook plugins verify the original 1.0.2.1 first-three-section layout
    // (`.text`, `.rdata`, `.data` VA + VirtualSize) alongside RSDS GUID+Age, TimeDateStamp, and SizeOfImage.
    let orig_first3_layout: [(u32, u32); 3] = [
        (sections[0].vaddr, sections[0].vsize),
        (sections[1].vaddr, sections[1].vsize),
        (sections[2].vaddr, sections[2].vsize),
    ];
    ro_caves.extend(rw_init_arena.drain_remaining_tails(&mut pe, 4, 16));
    ro_caves.extend(rdata_drop_caves);
    ro_caves.extend(rx_arena.drain_remaining_tails(&mut pe, 4, 16));
    let mut ro_arena = in_image_arena::CavePool::new("ro_in_image", ro_caves, 0x00);

    // 7. Allocate DLL names, Hint/Name strings, and ILTs in `ro_arena`, populating both ILT and IAT.
    let gta6_native_name_rva = ro_arena.alloc_bytes(&mut pe, TargetDll::Gta6Native.filename(), 4)?;
    let gta6_platform_name_rva =
        ro_arena.alloc_bytes(&mut pe, TargetDll::Gta6Platform.filename(), 4)?;
    let user32_name_rva = ro_arena.alloc_bytes(&mut pe, b"USER32.dll\0", 4)?;

    let mut extra_descriptors: Vec<[u8; 20]> = Vec::new();
    for (dll, iat_rva, iat_off) in &dll_iat_allocs {
        let syms = &dll_syms[dll];
        let mut ibn_rvas = Vec::with_capacity(syms.len());
        for &sym in syms {
            let mut ibn = Vec::with_capacity(2 + sym.len() + 1);
            ibn.extend_from_slice(&[0u8, 0u8]);
            ibn.extend_from_slice(sym.as_bytes());
            ibn.push(0);
            ibn_rvas.push(ro_arena.alloc_bytes(&mut pe, &ibn, 2)?);
        }

        let mut ilt_bytes = vec![0u8; (syms.len() + 1) * 8];
        for (idx, &ibn_rva) in ibn_rvas.iter().enumerate() {
            write_u64(&mut ilt_bytes, idx * 8, ibn_rva as u64);
            write_u64(&mut pe, iat_off + idx * 8, ibn_rva as u64);
        }
        write_u64(&mut pe, iat_off + syms.len() * 8, 0);
        let ilt_rva = ro_arena.alloc_bytes(&mut pe, &ilt_bytes, 8)?;

        let name_rva = match dll {
            TargetDll::Gta6Native => gta6_native_name_rva,
            TargetDll::Gta6Platform => gta6_platform_name_rva,
        };
        let mut desc = [0u8; 20];
        desc[0..4].copy_from_slice(&ilt_rva.to_le_bytes());
        desc[12..16].copy_from_slice(&name_rva.to_le_bytes());
        desc[16..20].copy_from_slice(&iat_rva.to_le_bytes());
        extra_descriptors.push(desc);
    }

    // 8. Rewrite existing import descriptors IN-PLACE at `orig_imp_rva` using pre-read pristine DLL names
    //    (dropping 14 Xbox DLLs frees 280B; must NOT re-read dropped DLL names after `ro_arena` reuses `.rdata`).
    let mut relinked_native = 0usize;
    let mut relinked_platform = 0usize;
    let mut relinked_user32 = 0usize;
    let mut kept_descs: Vec<[u8; 20]> =
        Vec::with_capacity(orig_descs.len() + extra_descriptors.len() + 1);
    for (mut d, dll_name) in orig_descs.into_iter().zip(orig_desc_names.into_iter()) {
        let lower = dll_name.to_ascii_lowercase();

        if XBOX_DLLS_DROPPED.iter().any(|&x| x == lower) {
            println!("  Dropped eliminated Xbox import DLL: {dll_name}");
            continue;
        }
        if XBOX_DLLS_TO_GTA6_NATIVE.iter().any(|&x| x == lower) {
            d[12..16].copy_from_slice(&gta6_native_name_rva.to_le_bytes());
            relinked_native += 1;
        } else if XBOX_DLLS_TO_GTA6_PLATFORM.iter().any(|&x| x == lower) {
            d[12..16].copy_from_slice(&gta6_platform_name_rva.to_le_bytes());
            relinked_platform += 1;
        } else if USER32_FORWARD_DLLS.iter().any(|&x| x == lower) {
            d[12..16].copy_from_slice(&user32_name_rva.to_le_bytes());
            relinked_user32 += 1;
        }
        kept_descs.push(d);
    }
    for desc in extra_descriptors {
        kept_descs.push(desc);
    }
    kept_descs.push([0u8; 20]);

    let new_imp_rva = orig_imp_rva;
    let new_imp_size = (kept_descs.len() * 20) as u32;
    anyhow::ensure!(
        new_imp_size <= orig_imp_size,
        "rewritten import directory ({new_imp_size}B) exceeds in-place slot ({orig_imp_size}B)"
    );
    pe[orig_imp_file_off..orig_imp_file_off + orig_imp_size as usize].fill(0);
    for (idx, d) in kept_descs.iter().enumerate() {
        let o = orig_imp_file_off + idx * 20;
        pe[o..o + 20].copy_from_slice(d);
    }

    // Post-write import table integrity self-check (catches any cave overlap before emitting EXE).
    {
        let mut saw_native = false;
        let mut saw_platform = false;
        for idx in 0..(kept_descs.len() - 1) {
            let o = orig_imp_file_off + idx * 20;
            let name_rva = read_u32(&pe, o + 12);
            let name_off = rva_to_off(&sections, name_rva)
                .with_context(|| format!("final import[{idx}] name RVA {name_rva:#x} unmapped"))?;
            let nm = read_cstr(&pe, name_off);
            let low = nm.to_ascii_lowercase();
            anyhow::ensure!(
                low.ends_with(".dll"),
                "final import[{idx}] corrupted DLL name '{nm}' (rva={name_rva:#x})"
            );
            anyhow::ensure!(
                !XBOX_DLLS_DROPPED.iter().any(|&x| x == low),
                "final import[{idx}] retained dropped Xbox DLL '{nm}'"
            );
            if low == "snap_native.dll" {
                saw_native = true;
            } else if low == "snap_platform.dll" {
                saw_platform = true;
            }
        }
        anyhow::ensure!(
            saw_native && saw_platform,
            "final import directory missing snap_native.dll ({saw_native}) or snap_platform.dll ({saw_platform})"
        );
    }

    // 9. Compress & store cooked PC embedded Sh#1 & Sh#2 chunked in `ro_arena` + emit `EmbShPackDesc`.
    let emb_dir = std::env::var_os("GTA6_EMB_SH_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("build/r41"));
    let emb_sh0 = std::fs::read(emb_dir.join("embedded_sh0_w64.bin"))
        .with_context(|| format!("reading {}/embedded_sh0_w64.bin", emb_dir.display()))?;
    let emb_sh1 = std::fs::read(emb_dir.join("embedded_sh1_w64.bin"))
        .with_context(|| format!("reading {}/embedded_sh1_w64.bin", emb_dir.display()))?;
    let emb_sh0_len = emb_sh0.len() as u32;
    let emb_sh1_len = emb_sh1.len() as u32;
    let emb_sh0_packed = in_image_arena::lz77_compress(&emb_sh0);
    let emb_sh1_packed = in_image_arena::lz77_compress(&emb_sh1);
    anyhow::ensure!(
        in_image_arena::lz77_decompress(&emb_sh0_packed, emb_sh0.len()).as_deref()
            == Some(emb_sh0.as_slice()),
        "LZ77 self-check failed for embedded Sh#1"
    );
    anyhow::ensure!(
        in_image_arena::lz77_decompress(&emb_sh1_packed, emb_sh1.len()).as_deref()
            == Some(emb_sh1.as_slice()),
        "LZ77 self-check failed for embedded Sh#2"
    );
    // Reserve the 36-byte fixed descriptor before chunked payload placement so it never fragments.
    let (emb_desc_rva, emb_desc_off) = ro_arena.reserve_bytes(&mut pe, 36, 4)?;
    let sh0_chunks = ro_arena.alloc_chunked(&mut pe, &emb_sh0_packed, 4)?;
    let sh1_chunks = ro_arena.alloc_chunked(&mut pe, &emb_sh1_packed, 4)?;
    let encode_chunks = |chunks: &[(u32, u32)]| -> Vec<u8> {
        let mut b = Vec::with_capacity(chunks.len() * 8);
        for &(rva, len) in chunks {
            b.extend_from_slice(&rva.to_le_bytes());
            b.extend_from_slice(&len.to_le_bytes());
        }
        b
    };
    let sh0_chunks_rva = ro_arena.alloc_bytes(&mut pe, &encode_chunks(&sh0_chunks), 4)?;
    let sh1_chunks_rva = ro_arena.alloc_bytes(&mut pe, &encode_chunks(&sh1_chunks), 4)?;
    let mut desc_bytes = Vec::with_capacity(36);
    for w in [
        in_image_arena::EMB_SH_PACK_MAGIC,
        emb_sh0_len,
        sh0_chunks.len() as u32,
        sh0_chunks_rva,
        emb_sh0_ptr_rva,
        emb_sh1_len,
        sh1_chunks.len() as u32,
        sh1_chunks_rva,
        emb_sh1_ptr_rva,
    ] {
        desc_bytes.extend_from_slice(&w.to_le_bytes());
    }
    pe[emb_desc_off..emb_desc_off + 36].copy_from_slice(&desc_bytes);
    println!(
        "  Embedded cooked PC Sh#1 ({emb_sh0_len}B -> {}B LZ77 in {} chunks, ptr @ {emb_sh0_ptr_rva:#x}) & Sh#2 ({emb_sh1_len}B -> {}B LZ77 in {} chunks, ptr @ {emb_sh1_ptr_rva:#x}), desc @ {emb_desc_rva:#x}",
        emb_sh0_packed.len(),
        sh0_chunks.len(),
        emb_sh1_packed.len(),
        sh1_chunks.len()
    );

    // 10. Shrink `.pdata` `EndAddress` to `fn_begin + 1` for every used dead-`.text` cave so
    //     emitted stubs unwind as leaf frames (no stale `__GSHandlerCheck` / `UNWIND_INFO`).
    let pdata_shrunk = rx_arena.shrink_used_pdata(&mut pe) + ro_arena.shrink_used_pdata(&mut pe);
    {
        let dd_exc_off = opt_off + 112 + 3 * 8;
        let pd_rva = read_u32(&pe, dd_exc_off);
        let pd_sz = read_u32(&pe, dd_exc_off + 4) as usize;
        let pd_off = rva_to_off(&sections, pd_rva).context(".pdata RVA unmapped")?;
        let mut prev_begin = 0u32;
        let mut prev_end = 0u32;
        let mut o = pd_off;
        while o + 12 <= pd_off + pd_sz {
            let b = read_u32(&pe, o);
            let e = read_u32(&pe, o + 4);
            if b != 0 {
                anyhow::ensure!(
                    e > b && b >= prev_begin && b >= prev_end,
                    "invalid .pdata ordering at off={o:#x}: [{b:#x}, {e:#x}) after [{prev_begin:#x}, {prev_end:#x})"
                );
                prev_begin = b;
                prev_end = e;
            }
            o += 12;
        }
    }

    // 11. Emit sorted, merged protected-RVA denylist contiguously into dead Xbox Sh#1 (`0x0688e110`, 14,532B):
    //     covers PE headers [0, 0x1000), every declarative patch site, and every in-image W^X cave used.
    let mut raw_prot: Vec<(u32, u32)> = Vec::with_capacity(2048);
    raw_prot.push((0u32, 0x1000u32));
    for p in &active_patches {
        let len = (p.expected.len() as u32).max(1);
        raw_prot.push((p.rva, len));
    }
    for &(rva, len, _, _) in &ro_file_rewired_sites {
        raw_prot.push((rva, len));
    }
    raw_prot.extend(rx_arena.used_ranges());
    raw_prot.extend(rw_init_arena.used_ranges());
    raw_prot.extend(rw_bss_arena.used_ranges());
    raw_prot.extend(ro_arena.used_ranges());
    raw_prot.push((retplne_rva, agility_buf.len() as u32));
    raw_prot.push((new_imp_rva, new_imp_size));
    raw_prot.push((
        in_image_arena::DEAD_XBOX_SH0_RVA,
        in_image_arena::DEAD_XBOX_SH0_LEN,
    ));
    raw_prot.sort_unstable_by_key(|&(rva, len)| (rva, std::cmp::Reverse(len)));
    let mut merged_prot: Vec<(u32, u32)> = Vec::with_capacity(raw_prot.len());
    for (rva, len) in raw_prot {
        if len == 0 {
            continue;
        }
        let end = rva.saturating_add(len);
        if let Some(last) = merged_prot.last_mut() {
            let last_end = last.0.saturating_add(last.1);
            if rva <= last_end {
                let new_end = last_end.max(end);
                last.1 = new_end.saturating_sub(last.0);
                continue;
            }
        }
        merged_prot.push((rva, len));
    }
    let mut prot_bytes = Vec::with_capacity(merged_prot.len() * 8);
    for &(rva, len) in &merged_prot {
        prot_bytes.extend_from_slice(&rva.to_le_bytes());
        prot_bytes.extend_from_slice(&len.to_le_bytes());
    }
    anyhow::ensure!(
        prot_bytes.len() <= in_image_arena::DEAD_XBOX_SH0_LEN as usize,
        "g_pc_protected_rvas ({}B) exceeds dead Xbox Sh#1 cave ({}B)",
        prot_bytes.len(),
        in_image_arena::DEAD_XBOX_SH0_LEN
    );
    let dead_sh0_off = rva_to_off(&sections, in_image_arena::DEAD_XBOX_SH0_RVA)
        .context("dead Xbox Sh#1 RVA unmapped")?;
    pe[dead_sh0_off..dead_sh0_off + in_image_arena::DEAD_XBOX_SH0_LEN as usize].fill(0);
    pe[dead_sh0_off..dead_sh0_off + prot_bytes.len()].copy_from_slice(&prot_bytes);
    let prot_rvas_rva = in_image_arena::DEAD_XBOX_SH0_RVA;
    let prot_rvas_count = merged_prot.len() as u32;
    println!(
        "  Embedded Mod SDK protected-RVA table: {} merged ranges ({}B / {}B @ {prot_rvas_rva:#x})",
        prot_rvas_count,
        prot_bytes.len(),
        in_image_arena::DEAD_XBOX_SH0_LEN
    );

    // 11. Populate the reserved 70-byte EntryPoint trampoline in `rx_arena`:
    //     sub rsp, 0x28
    //     lea rcx, [rip + big0_meta_rva] ; call gta6_native_early_init
    //     lea rcx, [rip + prot_rvas_rva] ; mov edx, prot_rvas_count ; call gta6_pc_mods_register_protected_rvas
    //     lea rcx, [rip + temp_path_w_rva] ; call gta6_pc_early_init
    //     lea rcx, [rip + emb_desc_rva] ; call gta6_pc_unpack_emb_shaders
    //     add rsp, 0x28
    //     jmp orig_entry_rva
    {
        let mut eb = Vec::with_capacity(ENTRY_TRAMP_LEN as usize);
        eb.extend_from_slice(&[0x48, 0x83, 0xEC, 0x28]); // sub rsp, 0x28
        let emit_lea_rcx = |buf: &mut Vec<u8>, target: u32| {
            let next_rva = new_entry_rva + buf.len() as u32 + 7;
            let disp = (target as i64 - next_rva as i64) as i32;
            buf.extend_from_slice(&[0x48, 0x8D, 0x0D]);
            buf.extend_from_slice(&disp.to_le_bytes());
        };
        let emit_call_iat = |buf: &mut Vec<u8>, slot: u32| {
            let next_rva = new_entry_rva + buf.len() as u32 + 6;
            let disp = (slot as i64 - next_rva as i64) as i32;
            buf.extend_from_slice(&[0xFF, 0x15]);
            buf.extend_from_slice(&disp.to_le_bytes());
        };
        emit_lea_rcx(&mut eb, big0_meta_rva);
        emit_call_iat(
            &mut eb,
            iat_slot_rvas[&(TargetDll::Gta6Native, "gta6_native_early_init")],
        );
        emit_lea_rcx(&mut eb, prot_rvas_rva);
        eb.push(0xBA);
        eb.extend_from_slice(&prot_rvas_count.to_le_bytes());
        emit_call_iat(
            &mut eb,
            iat_slot_rvas[&(TargetDll::Gta6Platform, "gta6_pc_mods_register_protected_rvas")],
        );
        emit_lea_rcx(&mut eb, temp_path_w_rva);
        emit_call_iat(
            &mut eb,
            iat_slot_rvas[&(TargetDll::Gta6Platform, "gta6_pc_early_init")],
        );
        emit_lea_rcx(&mut eb, emb_desc_rva);
        emit_call_iat(
            &mut eb,
            iat_slot_rvas[&(TargetDll::Gta6Platform, "gta6_pc_unpack_emb_shaders")],
        );
        eb.extend_from_slice(&[0x48, 0x83, 0xC4, 0x28]); // add rsp, 0x28
        let jmp_next_rva = new_entry_rva + eb.len() as u32 + 5;
        let disp_orig = (orig_entry_rva as i64 - jmp_next_rva as i64) as i32;
        eb.push(0xE9);
        eb.extend_from_slice(&disp_orig.to_le_bytes());
        anyhow::ensure!(
            eb.len() == ENTRY_TRAMP_LEN as usize,
            "EntryPoint trampoline length mismatch: {} != {ENTRY_TRAMP_LEN}",
            eb.len()
        );
        pe[new_entry_off..new_entry_off + eb.len()].copy_from_slice(&eb);
    }

    println!(
        "  W^X In-Image Arenas (0 new sections, SizeOfImage={orig_size_of_image:#x}): rx_text={}/{}B rw_iat={}/{}B rw_bss={}/{}B ro={}/{}B pdata_shrunk={pdata_shrunk}",
        rx_arena.total_used(),
        rx_arena.total_capacity(),
        rw_init_arena.total_used(),
        rw_init_arena.total_capacity(),
        rw_bss_arena.total_used(),
        rw_bss_arena.total_capacity(),
        ro_arena.total_used(),
        ro_arena.total_capacity(),
    );

    // 6. Apply declarative table-driven `.text` / `.rdata` patches with exact original-byte verification
    println!(
        "Applying {} declarative build-time function patches (cpu_profile={}, test_harness={}, pc_ttpf_v2={}):",
        patch_count(cpu_profile, cli.test_harness, cli.pc_ttpf_v2),
        cpu_profile.as_str(),
        cli.test_harness,
        cli.pc_ttpf_v2
    );
    for p in all_patches(cpu_profile, cli.test_harness, cli.pc_ttpf_v2) {
        let off = rva_to_off(&sections, p.rva)
            .with_context(|| format!("patch '{}' RVA {:#x} unmapped", p.label, p.rva))?;
        let n = p.expected.len();
        anyhow::ensure!(
            &pe[off..off + n] == p.expected,
            "BYTE VERIFICATION FAILED for '{}' ({:#x}): expected {:02x?}, actual {:02x?}",
            p.label,
            p.rva,
            p.expected,
            &pe[off..off + n]
        );
        match p.action {
            PatchAction::JumpToExport { dll, symbol } => {
                let target_rva = tramp_rvas[&(dll, symbol)];
                let rel = (target_rva as i64) - ((p.rva as i64) + 5);
                anyhow::ensure!(
                    rel >= i32::MIN as i64 && rel <= i32::MAX as i64,
                    "patch '{}' rel32 out of range: {rel:#x}",
                    p.label
                );
                pe[off] = 0xE9;
                write_u32(&mut pe, off + 1, (rel as i32) as u32);
                pe[off + 5..off + n].fill(0xCC);
                println!(
                    "  [{}] {:#010x} {:<28} -> {}!{} (tramp {:#x})",
                    p.phase,
                    p.rva,
                    p.label,
                    dll.display(),
                    symbol,
                    target_rva
                );
            }
            PatchAction::CallExport {
                dll,
                symbol,
                prefix,
                suffix,
            } => {
                let used = prefix.len() + 5 + suffix.len();
                anyhow::ensure!(
                    used <= n,
                    "patch '{}' CallExport needs {used}B > expected {n}B",
                    p.label
                );
                let target_rva = tramp_rvas[&(dll, symbol)];
                let call_rva = p.rva + prefix.len() as u32;
                let rel = (target_rva as i64) - ((call_rva as i64) + 5);
                anyhow::ensure!(
                    rel >= i32::MIN as i64 && rel <= i32::MAX as i64,
                    "patch '{}' call rel32 out of range: {rel:#x}",
                    p.label
                );
                pe[off..off + prefix.len()].copy_from_slice(prefix);
                pe[off + prefix.len()] = 0xE8;
                write_u32(&mut pe, off + prefix.len() + 1, (rel as i32) as u32);
                pe[off + prefix.len() + 5..off + used].copy_from_slice(suffix);
                pe[off + used..off + n].fill(0x90);
                println!(
                    "  [{}] {:#010x} {:<28} -> call {}!{} (tramp {:#x}, {}B+{} nop)",
                    p.phase,
                    p.rva,
                    p.label,
                    dll.display(),
                    symbol,
                    target_rva,
                    used,
                    n - used
                );
            }
            PatchAction::CallExportTrampPrefix { dll, symbol, .. } => {
                anyhow::ensure!(
                    n == 5,
                    "patch '{}' CallExportTrampPrefix expects 5B call site, got {n}B",
                    p.label
                );
                let target_rva = stub_rvas[&p.rva];
                let rel = (target_rva as i64) - ((p.rva as i64) + 5);
                anyhow::ensure!(
                    rel >= i32::MIN as i64 && rel <= i32::MAX as i64,
                    "patch '{}' call rel32 out of range: {rel:#x}",
                    p.label
                );
                pe[off] = 0xE8;
                write_u32(&mut pe, off + 1, (rel as i32) as u32);
                println!(
                    "  [{}] {:#010x} {:<28} -> call {}!{} (prefixed tramp {:#x})",
                    p.phase,
                    p.rva,
                    p.label,
                    dll.display(),
                    symbol,
                    target_rva
                );
            }
            PatchAction::TailJumpExport {
                dll,
                symbol,
                prefix,
            } => {
                let used = prefix.len() + 5;
                anyhow::ensure!(
                    used <= n,
                    "patch '{}' TailJumpExport needs {used}B > expected {n}B",
                    p.label
                );
                let target_rva = tramp_rvas[&(dll, symbol)];
                let jmp_rva = p.rva + prefix.len() as u32;
                let rel = (target_rva as i64) - ((jmp_rva as i64) + 5);
                anyhow::ensure!(
                    rel >= i32::MIN as i64 && rel <= i32::MAX as i64,
                    "patch '{}' tail-jmp rel32 out of range: {rel:#x}",
                    p.label
                );
                pe[off..off + prefix.len()].copy_from_slice(prefix);
                pe[off + prefix.len()] = 0xE9;
                write_u32(&mut pe, off + prefix.len() + 1, (rel as i32) as u32);
                pe[off + used..off + n].fill(0xCC);
                println!(
                    "  [{}] {:#010x} {:<28} -> tailjmp {}!{} (tramp {:#x}, {}B+{} cc)",
                    p.phase,
                    p.rva,
                    p.label,
                    dll.display(),
                    symbol,
                    target_rva,
                    used,
                    n - used
                );
            }
            PatchAction::WrapFunctionPrologue {
                dll,
                symbol,
                orig_arg_reg,
            } => {
                anyhow::ensure!(
                    n >= 5,
                    "patch '{}' WrapFunctionPrologue needs >=5B prologue, got {n}B",
                    p.label
                );
                let target_rva = stub_rvas[&p.rva];
                let rel = (target_rva as i64) - ((p.rva as i64) + 5);
                anyhow::ensure!(
                    rel >= i32::MIN as i64 && rel <= i32::MAX as i64,
                    "patch '{}' wrap-prologue jmp rel32 out of range: {rel:#x}",
                    p.label
                );
                pe[off] = 0xE9;
                write_u32(&mut pe, off + 1, (rel as i32) as u32);
                pe[off + 5..off + n].fill(0xCC);
                println!(
                    "  [{}] {:#010x} {:<28} -> wrap-prologue {}!{} (stub {:#x}, orig_reg=r{}, {}B cc)",
                    p.phase,
                    p.rva,
                    p.label,
                    dll.display(),
                    symbol,
                    target_rva,
                    if orig_arg_reg == 2 { 8 } else { 9 },
                    n - 5
                );
            }
            PatchAction::LeaRegExport {
                dll,
                symbol,
                prefix,
            } => {
                let used = prefix.len() + 4;
                anyhow::ensure!(
                    used <= n,
                    "patch '{}' LeaRegExport needs {used}B > expected {n}B",
                    p.label
                );
                let target_rva = tramp_rvas[&(dll, symbol)];
                let next_rva = p.rva + used as u32;
                let rel = (target_rva as i64) - (next_rva as i64);
                anyhow::ensure!(
                    rel >= i32::MIN as i64 && rel <= i32::MAX as i64,
                    "patch '{}' lea rel32 out of range: {rel:#x}",
                    p.label
                );
                pe[off..off + prefix.len()].copy_from_slice(prefix);
                write_u32(&mut pe, off + prefix.len(), (rel as i32) as u32);
                pe[off + used..off + n].fill(0x90);
                println!(
                    "  [{}] {:#010x} {:<28} -> lea {}!{} (tramp {:#x}, {}B)",
                    p.phase,
                    p.rva,
                    p.label,
                    dll.display(),
                    symbol,
                    target_rva,
                    used
                );
            }
            PatchAction::InlineRet => {
                pe[off] = 0xC3;
                pe[off + 1..off + n].fill(0xCC);
                println!("  [{}] {:#010x} {:<28} -> inline ret (0xC3)", p.phase, p.rva, p.label);
            }
            PatchAction::ReturnConstU32(val) => {
                pe[off] = 0xB8; // mov eax, imm32
                write_u32(&mut pe, off + 1, val);
                pe[off + 5] = 0xC3;
                pe[off + 6..off + n].fill(0xCC);
                println!(
                    "  [{}] {:#010x} {:<28} -> return {val:#x}",
                    p.phase, p.rva, p.label
                );
            }
            PatchAction::RawBytes(bytes) => {
                pe[off..off + n].copy_from_slice(bytes);
                println!(
                    "  [{}] {:#010x} {:<28} -> raw {}B ({:02x?})",
                    p.phase, p.rva, p.label, n, bytes
                );
            }
            PatchAction::EmitStub(_)
            | PatchAction::FinishVertexCopy { .. }
            | PatchAction::PcGetDeviceRouter
            | PatchAction::PcBig0RawSrv { .. }
            | PatchAction::PcBig0Srv { .. }
            | PatchAction::PcBig0Uav { .. }
            | PatchAction::PcBindInline { .. }
            | PatchAction::PcStartupNullCbv { .. }
            | PatchAction::PcStructToRaw { .. }
            | PatchAction::PcTagCompactGeom { .. }
            | PatchAction::PcStaticBlasLruLookup
            | PatchAction::PcR210DsNorm
            | PatchAction::PcR210StreamFixup
            | PatchAction::PcR210ZeroAlloc { .. }
            | PatchAction::PcR210DepthBoundsCall
            | PatchAction::PcF15Cloth(_)
            | PatchAction::PcF02WeatheringCbDecay
            | PatchAction::PcF03WindNew(_)
            | PatchAction::PcR65ExeCleanup(_)
            | PatchAction::PcR68P2Tail(_)
            | PatchAction::PcVeh2LyrPool(_)
            | PatchAction::PcGi3FullResSr(_)
            | PatchAction::PcTaa2EntityMask(_)
            | PatchAction::PcDlssNative(_)
            | PatchAction::PcRrDenoiser(_)
            | PatchAction::PcSmhPathBDtSync => {
                let target_rva = stub_rvas[&p.rva];
                let rel = (target_rva as i64) - ((p.rva as i64) + 5);
                anyhow::ensure!(
                    rel >= i32::MIN as i64 && rel <= i32::MAX as i64,
                    "patch '{}' stub rel32 out of range: {rel:#x}",
                    p.label
                );
                pe[off] = 0xE9;
                write_u32(&mut pe, off + 1, (rel as i32) as u32);
                pe[off + 5..off + n].fill(0xCC);
                println!(
                    "  [{}] {:#010x} {:<28} -> .gta6pc stub {:#x}",
                    p.phase, p.rva, p.label, target_rva
                );
            }
            PatchAction::PcTreeHandoff(kind) => {
                let target_rva = stub_rvas[&p.rva];
                let rel = (target_rva as i64) - ((p.rva as i64) + 5);
                anyhow::ensure!(
                    rel >= i32::MIN as i64 && rel <= i32::MAX as i64,
                    "patch '{}' PcTreeHandoff rel32 out of range: {rel:#x}",
                    p.label
                );
                if kind.is_call() {
                    anyhow::ensure!(
                        n == 5,
                        "patch '{}' PcTreeHandoff call site expects 5B, got {n}B",
                        p.label
                    );
                    pe[off] = 0xE8;
                    write_u32(&mut pe, off + 1, (rel as i32) as u32);
                    println!(
                        "  [{}] {:#010x} {:<28} -> call .gta6pc stub {:#x}",
                        p.phase, p.rva, p.label, target_rva
                    );
                } else {
                    pe[off] = 0xE9;
                    write_u32(&mut pe, off + 1, (rel as i32) as u32);
                    pe[off + 5..off + n].fill(0xCC);
                    println!(
                        "  [{}] {:#010x} {:<28} -> .gta6pc stub {:#x}",
                        p.phase, p.rva, p.label, target_rva
                    );
                }
            }
            PatchAction::PcSetBvhRecordVb { .. } => {
                anyhow::ensure!(
                    n == 5,
                    "patch '{}' PcSetBvhRecordVb expects 5B, got {n}B",
                    p.label
                );
                let target_rva = stub_rvas[&p.rva];
                let rel = (target_rva as i64) - ((p.rva as i64) + 5);
                anyhow::ensure!(
                    rel >= i32::MIN as i64 && rel <= i32::MAX as i64,
                    "patch '{}' PcSetBvhRecordVb rel32 out of range: {rel:#x}",
                    p.label
                );
                pe[off] = 0xE8;
                write_u32(&mut pe, off + 1, (rel as i32) as u32);
                println!(
                    "  [{}] {:#010x} {:<28} -> call .gta6pc stub ({:#x})",
                    p.phase, p.rva, p.label, target_rva
                );
            }
            PatchAction::CallSyncAfterHelper => {
                anyhow::ensure!(
                    n == 5,
                    "patch '{}' CallSyncAfterHelper expects 5B, got {n}B",
                    p.label
                );
                let target_rva = sync_after_helper_rva.expect("sync_after_helper_rva emitted");
                let rel = (target_rva as i64) - ((p.rva as i64) + 5);
                anyhow::ensure!(
                    rel >= i32::MIN as i64 && rel <= i32::MAX as i64,
                    "patch '{}' CallSyncAfterHelper rel32 out of range: {rel:#x}",
                    p.label
                );
                pe[off] = 0xE8;
                write_u32(&mut pe, off + 1, (rel as i32) as u32);
                println!(
                    "  [{}] {:#010x} {:<28} -> call .gta6pc sync_after_helper ({:#x})",
                    p.phase, p.rva, p.label, target_rva
                );
            }
            PatchAction::CallNonDsvTargetHelper => {
                anyhow::ensure!(
                    n == 5,
                    "patch '{}' CallNonDsvTargetHelper expects 5B, got {n}B",
                    p.label
                );
                let target_rva = non_dsv_helper_rva.expect("non_dsv_helper_rva emitted");
                let rel = (target_rva as i64) - ((p.rva as i64) + 5);
                anyhow::ensure!(
                    rel >= i32::MIN as i64 && rel <= i32::MAX as i64,
                    "patch '{}' CallNonDsvTargetHelper rel32 out of range: {rel:#x}",
                    p.label
                );
                pe[off] = 0xE8;
                write_u32(&mut pe, off + 1, (rel as i32) as u32);
                println!(
                    "  [{}] {:#010x} {:<28} -> call .gta6pc non_dsv_target_helper ({:#x})",
                    p.phase, p.rva, p.label, target_rva
                );
            }
            PatchAction::PcR203DrawTriFanIndexed => {
                anyhow::ensure!(
                    n == 5,
                    "patch '{}' PcR203DrawTriFanIndexed expects 5B, got {n}B",
                    p.label
                );
                let target_rva = r203_trifan_helper_rva.expect("r203_trifan_helper_rva emitted");
                let rel = (target_rva as i64) - ((p.rva as i64) + 5);
                anyhow::ensure!(
                    rel >= i32::MIN as i64 && rel <= i32::MAX as i64,
                    "patch '{}' PcR203DrawTriFanIndexed rel32 out of range: {rel:#x}",
                    p.label
                );
                pe[off] = 0xE8;
                write_u32(&mut pe, off + 1, (rel as i32) as u32);
                println!(
                    "  [{}] {:#010x} {:<28} -> call .gta6pc r203_trifan_helper ({:#x})",
                    p.phase, p.rva, p.label, target_rva
                );
            }
            PatchAction::PcR203DrawQuadListIndexed => {
                anyhow::ensure!(
                    n == 5,
                    "patch '{}' PcR203DrawQuadListIndexed expects 5B, got {n}B",
                    p.label
                );
                let target_rva = r203_quadlist_helper_rva.expect("r203_quadlist_helper_rva emitted");
                let rel = (target_rva as i64) - ((p.rva as i64) + 5);
                anyhow::ensure!(
                    rel >= i32::MIN as i64 && rel <= i32::MAX as i64,
                    "patch '{}' PcR203DrawQuadListIndexed rel32 out of range: {rel:#x}",
                    p.label
                );
                pe[off] = 0xE8;
                write_u32(&mut pe, off + 1, (rel as i32) as u32);
                println!(
                    "  [{}] {:#010x} {:<28} -> call .gta6pc r203_quadlist_helper ({:#x})",
                    p.phase, p.rva, p.label, target_rva
                );
            }
            PatchAction::PcR210EmbeddedSh { which } => {
                let (ptr_slot_rva, len) = if which == 0 {
                    (emb_sh0_ptr_rva, emb_sh0_len)
                } else {
                    (emb_sh1_ptr_rva, emb_sh1_len)
                };
                let disp = i32::try_from(i64::from(ptr_slot_rva) - (i64::from(p.rva) + 7))?;
                // mov r8, qword ptr [rip + disp32] (loads static unpacked buffer ptr from .xbld #1 BSS)
                pe[off..off + 3].copy_from_slice(&[0x4c, 0x8b, 0x05]);
                write_u32(&mut pe, off + 3, disp as u32);
                pe[off + 7..off + 9].copy_from_slice(&[0x41, 0xb9]);
                write_u32(&mut pe, off + 9, len);
                println!(
                    "  [{}] {:#010x} {:<28} -> embedded Sh#{} ({len}B via ptr @ {ptr_slot_rva:#x})",
                    p.phase, p.rva, p.label, which + 1
                );
            }
            PatchAction::LeaTempPathW { prefix } => {
                let used = prefix.len() + 4;
                anyhow::ensure!(
                    used == n,
                    "patch '{}' LeaTempPathW expects {used}B == {n}B",
                    p.label
                );
                let next_rva = p.rva + used as u32;
                let rel = (temp_path_w_rva as i64) - (next_rva as i64);
                anyhow::ensure!(
                    rel >= i32::MIN as i64 && rel <= i32::MAX as i64,
                    "patch '{}' LeaTempPathW rel32 out of range: {rel:#x}",
                    p.label
                );
                pe[off..off + prefix.len()].copy_from_slice(prefix);
                write_u32(&mut pe, off + prefix.len(), (rel as i32) as u32);
                println!(
                    "  [{}] {:#010x} {:<28} -> lea .gta6pc g_TempPathW ({:#x})",
                    p.phase, p.rva, p.label, temp_path_w_rva
                );
            }
            PatchAction::EmitStubJmpBack { code, resume_rva } => {
                let target_rva = stub_rvas[&p.rva];
                let rel = (target_rva as i64) - ((p.rva as i64) + 5);
                anyhow::ensure!(
                    rel >= i32::MIN as i64 && rel <= i32::MAX as i64,
                    "patch '{}' stub rel32 out of range: {rel:#x}",
                    p.label
                );
                pe[off] = 0xE9;
                write_u32(&mut pe, off + 1, (rel as i32) as u32);
                pe[off + 5..off + n].fill(0xCC);
                println!(
                    "  [{}] {:#010x} {:<28} -> .gta6pc stub {:#x} ({}B -> {:#x})",
                    p.phase,
                    p.rva,
                    p.label,
                    target_rva,
                    code.len() + 5,
                    resume_rva
                );
            }
            PatchAction::CallExportJmpBack {
                dll,
                symbol,
                resume_rva,
                ..
            } => {
                let target_rva = stub_rvas[&p.rva];
                let rel = (target_rva as i64) - ((p.rva as i64) + 5);
                anyhow::ensure!(
                    rel >= i32::MIN as i64 && rel <= i32::MAX as i64,
                    "patch '{}' stub rel32 out of range: {rel:#x}",
                    p.label
                );
                pe[off] = 0xE9;
                write_u32(&mut pe, off + 1, (rel as i32) as u32);
                pe[off + 5..off + n].fill(0xCC);
                println!(
                    "  [{}] {:#010x} {:<28} -> .gta6pc call {}!{} -> {:#x} (stub {:#x})",
                    p.phase,
                    p.rva,
                    p.label,
                    dll.display(),
                    symbol,
                    resume_rva,
                    target_rva
                );
            }
        }
    }

    // 7. Sanitize CodeView RSDS PDB path in-place (P0 P-02) & update PE Optional Header IN-PLACE
    //    (ZERO new sections; SizeOfImage preserved verbatim!)
    let rsds_sanitized = sanitize_codeview_pdb_path(&mut pe, opt_off, &sections)?;
    println!(
        "  Sanitized {} CodeView RSDS debug record(s) -> '{}' (GUID & Age preserved)",
        rsds_sanitized,
        std::str::from_utf8(&PC_RSDS_PDB_PATH[..PC_RSDS_PDB_PATH.len() - 1]).unwrap_or("snap.pdb")
    );
    verify_pc_section_table_clean(&pe, sec_tbl_off, num_sec)?;
    for (idx, (exp_va, exp_vsz)) in orig_first3_layout.iter().enumerate() {
        let so = sec_tbl_off + idx * 40;
        let act_vsz = read_u32(&pe, so + 8);
        let act_va = read_u32(&pe, so + 12);
        anyhow::ensure!(
            act_va == *exp_va && act_vsz == *exp_vsz,
            "first-3-section layout invariant violated on sec[{idx}]: expected VA={exp_va:#x} VSz={exp_vsz:#x}, got VA={act_va:#x} VSz={act_vsz:#x}"
        );
    }

    write_u32(&mut pe, opt_off + 16, new_entry_rva);
    write_u32(&mut pe, opt_off + 56, orig_size_of_image);
    write_u32(&mut pe, opt_off + 64, 0);
    write_u32(&mut pe, dd_import_off, new_imp_rva);
    write_u32(&mut pe, dd_import_off + 4, new_imp_size);
    let dd_bound_off = opt_off + 112 + 11 * 8;
    write_u32(&mut pe, dd_bound_off, 0);
    write_u32(&mut pe, dd_bound_off + 4, 0);

    anyhow::ensure!(
        read_u16(&pe, coff_off + 2) as usize == num_sec
            && read_u32(&pe, opt_off + 56) == orig_size_of_image,
        "in-image PE header invariant violated"
    );

    if let Some(parent) = cli.dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&cli.dst, &pe)
        .with_context(|| format!("writing {}", cli.dst.display()))?;
    if let Some(ref extra) = cli.also_copy {
        if let Some(parent) = extra.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(extra, &pe)
            .with_context(|| format!("copying {}", extra.display()))?;
    }

    println!(
        "Wrote {} ({:.2} MB): relinked {} gfx DLLs -> snap_native.dll, {} platform DLLs -> snap_platform.dll, {} NTUser DLLs -> USER32.dll, {} fn patches, entry {:#x} -> {:#x}",
        cli.dst.display(),
        pe.len() as f64 / (1024.0 * 1024.0),
        relinked_native,
        relinked_platform,
        relinked_user32,
        patch_count(cpu_profile, cli.test_harness, cli.pc_ttpf_v2),
        orig_entry_rva,
        new_entry_rva
    );
    Ok(())
}

const PC_SEC_NAME_EDATA: &[u8; 8] = b".edata\0\0";
const PC_SEC_NAME_RDATA2: &[u8; 8] = b".rdata2\0";
const PC_SEC_NAME_DATA2: &[u8; 8] = b".data2\0\0";
const PC_SEC_NAME_IDATA2: &[u8; 8] = b".idata2\0";
const PC_RSDS_PDB_PATH: &[u8] = b"snap.pdb\0";
const IMAGE_DEBUG_TYPE_CODEVIEW: u32 = 2;

const WIN32_FILE_IMPORT_DLLS: &[&str] = &[
    "api-ms-win-core-file-l1-1-0.dll",
    "api-ms-win-core-file-l1-2-0.dll",
    "api-ms-win-core-file-l2-1-0.dll",
    "api-ms-win-core-handle-l1-1-0.dll",
    "kernel32.dll",
    "kernelbase.dll",
];

const FI_DEVICE_RO_FILE_REWIRE: &[(&str, &str)] = &[
    ("CreateFileW", "gta6_pc_ro_create_file_w"),
    ("CreateFileA", "gta6_pc_ro_create_file_a"),
    ("GetFileAttributesW", "gta6_pc_ro_get_file_attrs_w"),
    ("GetFileAttributesA", "gta6_pc_ro_get_file_attrs_a"),
    ("GetFileAttributesExW", "gta6_pc_ro_get_file_attrs_ex_w"),
    ("FindFirstFileW", "gta6_pc_ro_find_first_file_w"),
    ("FindFirstFileExW", "gta6_pc_ro_find_first_file_ex_w"),
    ("ReadFile", "gta6_pc_ro_read_file"),
    ("SetFilePointerEx", "gta6_pc_ro_set_file_pointer_ex"),
    ("GetFileSizeEx", "gta6_pc_ro_get_file_size_ex"),
    ("GetFileTime", "gta6_pc_ro_get_file_time"),
    ("CloseHandle", "gta6_pc_ro_close_handle"),
];

/// Walks original PE32+ import descriptors for `api-ms-win-core-file-*` / `kernel32.dll` /
/// `kernelbase.dll` and maps each target Win32 read-path API's exact original IAT slot RVA to
/// its corresponding `snap_platform.dll!gta6_pc_ro_*` IAT slot RVA.
/// Mutating APIs (`WriteFile`, `DeleteFileW`, `SetFileAttributesW`, etc.) are never included.
fn collect_win32_file_iat_slots(
    pe: &[u8],
    sections: &[Section],
    orig_descs: &[[u8; 20]],
    orig_desc_names: &[String],
    iat_slot_rvas: &BTreeMap<(TargetDll, &'static str), u32>,
) -> Result<BTreeMap<u32, (&'static str, &'static str, u32)>> {
    let mut map = BTreeMap::new();
    for (desc, dll_name) in orig_descs.iter().zip(orig_desc_names.iter()) {
        let lower = dll_name.to_ascii_lowercase();
        if !WIN32_FILE_IMPORT_DLLS.iter().any(|&d| d == lower) {
            continue;
        }
        let ilt_rva = u32::from_le_bytes(desc[0..4].try_into()?);
        let iat_rva = u32::from_le_bytes(desc[16..20].try_into()?);
        let lookup_rva = if ilt_rva != 0 { ilt_rva } else { iat_rva };
        if lookup_rva == 0 || iat_rva == 0 {
            continue;
        }
        let Some(lookup_off) = rva_to_off(sections, lookup_rva) else {
            continue;
        };
        let mut idx = 0usize;
        while lookup_off + idx * 8 + 8 <= pe.len() {
            let thunk = u64::from_le_bytes(
                pe[lookup_off + idx * 8..lookup_off + idx * 8 + 8].try_into()?,
            );
            if thunk == 0 {
                break;
            }
            // Skip import-by-ordinal entries (bit 63 set in PE32+).
            if (thunk & (1u64 << 63)) == 0 {
                let ibn_rva = thunk as u32;
                if let Some(ibn_off) = rva_to_off(sections, ibn_rva) {
                    if ibn_off + 2 < pe.len() {
                        let fn_name = read_cstr(pe, ibn_off + 2);
                        if let Some(&(win32_api, pc_sym)) = FI_DEVICE_RO_FILE_REWIRE
                            .iter()
                            .find(|&&(w, _)| w == fn_name)
                        {
                            if let Some(&new_slot) =
                                iat_slot_rvas.get(&(TargetDll::Gta6Platform, pc_sym))
                            {
                                let old_slot = iat_rva.wrapping_add((idx as u32) * 8);
                                map.insert(old_slot, (win32_api, pc_sym, new_slot));
                            }
                        }
                    }
                }
            }
            idx += 1;
        }
    }
    Ok(map)
}

fn ranges_overlap_any(sorted_merged: &[(u32, u32)], rva: u32, len: u32) -> bool {
    let end = rva.saturating_add(len);
    let pos = sorted_merged.partition_point(|&(s, l)| s.saturating_add(l) <= rva);
    if let Some(&(s, _)) = sorted_merged.get(pos) {
        s < end
    } else {
        false
    }
}

fn rva_inside_pdata(pdata_ranges: &[(u32, u32)], rva: u32, len: u32) -> bool {
    let end = rva.saturating_add(len);
    let pos = pdata_ranges.partition_point(|&(b, _)| b <= rva);
    if let Some(prev) = pos.checked_sub(1) {
        let (b, e) = pdata_ranges[prev];
        rva >= b && end <= e
    } else {
        false
    }
}

/// Deterministically rewrites build-time x64 RIP-relative IAT references in executable sections
/// (`FF 15 [rip+disp32]`, `FF 25 [rip+disp32]`, and `.pdata`-bounded `48/4C 8B [rip+disp32]`)
/// whose exact target matches an original Win32 read-path file API IAT slot, redirecting the
/// 4-byte displacement to `snap_platform.dll!gta6_pc_ro_*`.
fn rewire_fidevice_ro_file_callsites(
    pe: &mut [u8],
    opt_off: usize,
    sections: &[Section],
    sec_chars: &[u32],
    old_to_new_iat: &BTreeMap<u32, (&'static str, &'static str, u32)>,
    excluded_ranges: &[(u32, u32)],
) -> Result<Vec<(u32, u32, &'static str, &'static str)>> {
    const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
    if old_to_new_iat.is_empty() {
        return Ok(Vec::new());
    }

    // Parse `.pdata` RUNTIME_FUNCTION ranges if present.
    let mut pdata_ranges: Vec<(u32, u32)> = Vec::new();
    let dd_exc_off = opt_off + 112 + 3 * 8;
    if dd_exc_off + 8 <= pe.len() {
        let pd_rva = read_u32(pe, dd_exc_off);
        let pd_sz = read_u32(pe, dd_exc_off + 4) as usize;
        if pd_rva != 0 && pd_sz >= 12 {
            if let Some(pd_off) = rva_to_off(sections, pd_rva) {
                let mut o = pd_off;
                while o + 12 <= pd_off + pd_sz && o + 12 <= pe.len() {
                    let b = read_u32(pe, o);
                    let e = read_u32(pe, o + 4);
                    if b != 0 && e > b {
                        pdata_ranges.push((b, e));
                    }
                    o += 12;
                }
            }
        }
    }
    pdata_ranges.sort_unstable_by_key(|&(b, _)| b);

    // Sort & merge excluded ranges (declarative patch sites + dead rx_caves).
    let mut excl = excluded_ranges.to_vec();
    excl.sort_unstable_by_key(|&(r, l)| (r, std::cmp::Reverse(l)));
    let mut merged_excl: Vec<(u32, u32)> = Vec::with_capacity(excl.len());
    for (rva, len) in excl {
        if len == 0 {
            continue;
        }
        let end = rva.saturating_add(len);
        if let Some(last) = merged_excl.last_mut() {
            let last_end = last.0.saturating_add(last.1);
            if rva <= last_end {
                last.1 = last_end.max(end).saturating_sub(last.0);
                continue;
            }
        }
        merged_excl.push((rva, len));
    }

    let mut rewritten: Vec<(u32, u32, &'static str, &'static str)> = Vec::new();
    for (sec, &chars) in sections.iter().zip(sec_chars.iter()) {
        if (chars & IMAGE_SCN_MEM_EXECUTE) == 0 || sec.raw_size < 6 {
            continue;
        }
        let sec_off = sec.raw_ptr as usize;
        let sec_len = (sec.raw_size as usize).min(pe.len().saturating_sub(sec_off));
        let sec_end = sec_off + sec_len;
        let mut i = sec_off;
        while i + 6 <= sec_end {
            let inst_rva = sec.vaddr + (i - sec_off) as u32;
            let b0 = pe[i];
            let b1 = pe[i + 1];

            // Form 1 & 2: `FF 15 disp32` (`call [rip+disp32]`) or `FF 25 disp32` (`jmp [rip+disp32]`)
            if b0 == 0xFF && (b1 == 0x15 || b1 == 0x25) {
                let disp = i32::from_le_bytes(pe[i + 2..i + 6].try_into()?);
                let target_i64 = (inst_rva as i64) + 6 + (disp as i64);
                if let Ok(target_rva) = u32::try_from(target_i64) {
                    if let Some(&(win32_api, pc_sym, new_slot)) = old_to_new_iat.get(&target_rva) {
                        let in_pdata = rva_inside_pdata(&pdata_ranges, inst_rva, 6);
                        let is_msvc_jmp_thunk = b1 == 0x25
                            && (i == sec_off || matches!(pe[i - 1], 0xCC | 0x90 | 0xC3))
                            && (i + 6 == sec_end || matches!(pe[i + 6], 0xCC | 0x90 | 0xFF));
                        if (in_pdata || is_msvc_jmp_thunk)
                            && !ranges_overlap_any(&merged_excl, inst_rva, 6)
                        {
                            let new_disp = i32::try_from(
                                (new_slot as i64) - ((inst_rva as i64) + 6),
                            )
                            .with_context(|| {
                                format!(
                                    "RO-file IAT disp32 out of range at {inst_rva:#x} -> {new_slot:#x}"
                                )
                            })?;
                            write_u32(pe, i + 2, new_disp as u32);
                            rewritten.push((inst_rva, 6, win32_api, pc_sym));
                            i += 6;
                            continue;
                        }
                    }
                }
            }

            // Form 3: `48/4C 8B modrm disp32` (`mov r64, qword ptr [rip+disp32]`, modrm & 0xC7 == 0x05) inside `.pdata`
            if i + 7 <= sec_end
                && (b0 == 0x48 || b0 == 0x4C)
                && b1 == 0x8B
                && (pe[i + 2] & 0xC7) == 0x05
            {
                let disp = i32::from_le_bytes(pe[i + 3..i + 7].try_into()?);
                let target_i64 = (inst_rva as i64) + 7 + (disp as i64);
                if let Ok(target_rva) = u32::try_from(target_i64) {
                    if let Some(&(win32_api, pc_sym, new_slot)) = old_to_new_iat.get(&target_rva) {
                        if rva_inside_pdata(&pdata_ranges, inst_rva, 7)
                            && !ranges_overlap_any(&merged_excl, inst_rva, 7)
                        {
                            let new_disp = i32::try_from(
                                (new_slot as i64) - ((inst_rva as i64) + 7),
                            )
                            .with_context(|| {
                                format!(
                                    "RO-file mov IAT disp32 out of range at {inst_rva:#x} -> {new_slot:#x}"
                                )
                            })?;
                            write_u32(pe, i + 3, new_disp as u32);
                            rewritten.push((inst_rva, 7, win32_api, pc_sym));
                            i += 7;
                            continue;
                        }
                    }
                }
            }

            i += 1;
        }
    }
    Ok(rewritten)
}

/// Replaces Xbox Scarlett CodeView RSDS PDB paths in `DataDirectory[6]` in-place with
/// `PC_RSDS_PDB_PATH` (`"snap.pdb\0"`), zeroing all trailing bytes of the original string
/// and updating `IMAGE_DEBUG_DIRECTORY::SizeOfData` while preserving RSDS signature, GUID, and Age.
fn sanitize_codeview_pdb_path(pe: &mut [u8], opt_off: usize, sections: &[Section]) -> Result<usize> {
    let dd_debug_off = opt_off + 112 + 6 * 8;
    let dbg_rva = read_u32(pe, dd_debug_off);
    let dbg_size = read_u32(pe, dd_debug_off + 4) as usize;
    if dbg_rva == 0 || dbg_size == 0 {
        bail!("PE missing IMAGE_DIRECTORY_ENTRY_DEBUG");
    }
    anyhow::ensure!(
        dbg_size % 28 == 0,
        "unexpected IMAGE_DEBUG_DIRECTORY size {dbg_size:#x}"
    );
    let dbg_off = rva_to_off(sections, dbg_rva).context("debug directory RVA unmapped")?;
    let mut sanitized = 0usize;
    let mut cur = dbg_off;
    while cur + 28 <= dbg_off + dbg_size {
        let dbg_type = read_u32(pe, cur + 12);
        let size_of_data = read_u32(pe, cur + 16) as usize;
        let addr_of_raw = read_u32(pe, cur + 20);
        let ptr_to_raw = read_u32(pe, cur + 24) as usize;
        if dbg_type == IMAGE_DEBUG_TYPE_CODEVIEW {
            anyhow::ensure!(
                size_of_data >= 25 && ptr_to_raw + size_of_data <= pe.len(),
                "invalid CodeView RSDS record (ptr={ptr_to_raw:#x}, size={size_of_data})"
            );
            if addr_of_raw != 0 {
                let mapped = rva_to_off(sections, addr_of_raw)
                    .context("CodeView AddressOfRawData unmapped")?;
                anyhow::ensure!(
                    mapped == ptr_to_raw,
                    "CodeView RVA offset {mapped:#x} != PointerToRawData {ptr_to_raw:#x}"
                );
            }
            anyhow::ensure!(
                &pe[ptr_to_raw..ptr_to_raw + 4] == b"RSDS",
                "expected RSDS CodeView signature at {ptr_to_raw:#x}"
            );
            let old_path_cap = size_of_data - 24;
            anyhow::ensure!(
                PC_RSDS_PDB_PATH.len() <= old_path_cap,
                "PC PDB path ({}B) exceeds RSDS slot ({old_path_cap}B)",
                PC_RSDS_PDB_PATH.len()
            );
            pe[ptr_to_raw + 24..ptr_to_raw + size_of_data].fill(0);
            pe[ptr_to_raw + 24..ptr_to_raw + 24 + PC_RSDS_PDB_PATH.len()]
                .copy_from_slice(PC_RSDS_PDB_PATH);
            let new_size = (24 + PC_RSDS_PDB_PATH.len()) as u32;
            write_u32(pe, cur + 16, new_size);
            sanitized += 1;
        }
        cur += 28;
    }
    anyhow::ensure!(sanitized > 0, "no CodeView RSDS entry found in debug directory");
    Ok(sanitized)
}

/// Verifies the output PE section table contains zero Xbox-specific section names and zero RWX sections.
fn verify_pc_section_table_clean(pe: &[u8], sec_tbl_off: usize, num_sec: usize) -> Result<()> {
    const IMAGE_SCN_MEM_WRITE: u32 = 0x8000_0000;
    const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
    for i in 0..num_sec {
        let so = sec_tbl_off + i * 40;
        let name_end = pe[so..so + 8].iter().position(|&b| b == 0).unwrap_or(8);
        let name = std::str::from_utf8(&pe[so..so + name_end]).unwrap_or("");
        anyhow::ensure!(
            !matches!(name, ".xbld" | ".retplne" | ".voltbl"),
            "legacy Xbox PE section '{name}' remained at section[{i}]"
        );
        let chars = read_u32(pe, so + 36);
        anyhow::ensure!(
            (chars & (IMAGE_SCN_MEM_WRITE | IMAGE_SCN_MEM_EXECUTE))
                != (IMAGE_SCN_MEM_WRITE | IMAGE_SCN_MEM_EXECUTE),
            "RWX section '{name}' forbidden (chars={chars:#x})"
        );
    }
    Ok(())
}

#[cfg(test)]
mod pe_metadata_tests {
    use super::*;

    #[test]
    fn sanitizes_rsds_pdb_path_preserving_guid_and_age() {
        let mut pe = vec![0u8; 0x1000];
        let opt_off = 0x100usize;
        let sections = vec![Section {
            vsize: 0x400,
            vaddr: 0x1000,
            raw_size: 0x400,
            raw_ptr: 0x400,
        }];
        // DataDirectory[6] -> debug dir at RVA 0x1000 (file 0x400), size 28
        write_u32(&mut pe, opt_off + 112 + 6 * 8, 0x1000);
        write_u32(&mut pe, opt_off + 112 + 6 * 8 + 4, 28);
        // IMAGE_DEBUG_DIRECTORY[0]: Type=2, Size=129, RVA=0x1020, Raw=0x420
        let old_pdb = b"X:/americas/src/sub_story/game/vs_project/Gaming.Xbox.Scarlett.x64/Build/master/game_scarlett_master.pdb\0";
        assert_eq!(old_pdb.len(), 105);
        write_u32(&mut pe, 0x400 + 12, IMAGE_DEBUG_TYPE_CODEVIEW);
        write_u32(&mut pe, 0x400 + 16, (24 + old_pdb.len()) as u32);
        write_u32(&mut pe, 0x400 + 20, 0x1020);
        write_u32(&mut pe, 0x400 + 24, 0x420);
        // RSDS record at 0x420
        pe[0x420..0x424].copy_from_slice(b"RSDS");
        let guid = [0xba, 0x12, 0x69, 0x2a, 0x4f, 0xeb, 0x7f, 0x42, 0x4c, 0x4c, 0x44, 0x20, 0x50, 0x44, 0x42, 0x2e];
        pe[0x424..0x434].copy_from_slice(&guid);
        write_u32(&mut pe, 0x434, 1); // Age = 1
        pe[0x438..0x438 + old_pdb.len()].copy_from_slice(old_pdb);

        let count = sanitize_codeview_pdb_path(&mut pe, opt_off, &sections).expect("sanitize");
        assert_eq!(count, 1);
        assert_eq!(read_u32(&pe, 0x400 + 16), 24 + PC_RSDS_PDB_PATH.len() as u32);
        assert_eq!(&pe[0x420..0x424], b"RSDS");
        assert_eq!(&pe[0x424..0x434], &guid);
        assert_eq!(read_u32(&pe, 0x434), 1);
        assert_eq!(&pe[0x438..0x438 + PC_RSDS_PDB_PATH.len()], PC_RSDS_PDB_PATH);
        // All trailing bytes wiped to 0 (zero Scarlet/americas residue)
        assert!(pe[0x438 + PC_RSDS_PDB_PATH.len()..0x438 + old_pdb.len()].iter().all(|&b| b == 0));
    }

    #[test]
    fn rejects_legacy_xbox_sections_and_rwx() {
        let mut pe = vec![0u8; 0x400];
        let sec_tbl_off = 0x100;
        let names: [&[u8; 8]; 4] = [PC_SEC_NAME_EDATA, PC_SEC_NAME_RDATA2, PC_SEC_NAME_DATA2, PC_SEC_NAME_IDATA2];
        let chars: [u32; 4] = [0x4000_0040, 0x4000_0040, 0xC000_0040, 0xC000_0040];
        for i in 0..4 {
            let so = sec_tbl_off + i * 40;
            pe[so..so + 8].copy_from_slice(names[i]);
            write_u32(&mut pe, so + 36, chars[i]);
        }
        verify_pc_section_table_clean(&pe, sec_tbl_off, 4).expect("clean PC sections pass");

        pe[sec_tbl_off..sec_tbl_off + 8].copy_from_slice(b".xbld\0\0\0");
        assert!(verify_pc_section_table_clean(&pe, sec_tbl_off, 4).is_err());

        pe[sec_tbl_off..sec_tbl_off + 8].copy_from_slice(PC_SEC_NAME_EDATA);
        write_u32(&mut pe, sec_tbl_off + 36, 0xE000_0020);
        assert!(verify_pc_section_table_clean(&pe, sec_tbl_off, 4).is_err());
    }

    #[test]
    fn rewires_fidevice_ro_file_imports_leaving_writefile_and_excluded_sites_untouched() {
        // Synthetic PE32+:
        //   .text  : vaddr=0x1000, raw=0x400, size=0x200 (RX)
        //   .rdata : vaddr=0x2000, raw=0x600, size=0x400 (RO) -- holds ILT, Hint/Name, original IAT, .pdata
        let mut pe = vec![0xCCu8; 0xA00];
        let opt_off = 0x100usize;
        let sections = vec![
            Section {
                vsize: 0x200,
                vaddr: 0x1000,
                raw_size: 0x200,
                raw_ptr: 0x400,
            },
            Section {
                vsize: 0x400,
                vaddr: 0x2000,
                raw_size: 0x400,
                raw_ptr: 0x600,
            },
        ];
        let sec_chars = vec![0x6000_0020u32, 0x4000_0040u32];

        // Build Hint/Name entries in .rdata (vaddr 0x2100.., raw 0x700..)
        let names = ["CreateFileW", "GetFileAttributesExW", "FindFirstFileExW", "WriteFile"];
        let mut ibn_rvas = Vec::new();
        let mut cursor_rva = 0x2100u32;
        for nm in names {
            let off = rva_to_off(&sections, cursor_rva).unwrap();
            pe[off] = 0;
            pe[off + 1] = 0;
            pe[off + 2..off + 2 + nm.len()].copy_from_slice(nm.as_bytes());
            pe[off + 2 + nm.len()] = 0;
            ibn_rvas.push(cursor_rva);
            cursor_rva += (2 + nm.len() + 2) as u32;
        }
        // ILT at RVA 0x2000 (raw 0x600), original IAT at RVA 0x2040 (raw 0x640)
        let ilt_rva = 0x2000u32;
        let orig_iat_rva = 0x2040u32;
        for (i, &ibn) in ibn_rvas.iter().enumerate() {
            write_u64(&mut pe, 0x600 + i * 8, ibn as u64);
            write_u64(&mut pe, 0x640 + i * 8, ibn as u64);
        }
        write_u64(&mut pe, 0x600 + 4 * 8, 0);
        write_u64(&mut pe, 0x640 + 4 * 8, 0);

        let mut desc = [0u8; 20];
        desc[0..4].copy_from_slice(&ilt_rva.to_le_bytes());
        desc[16..20].copy_from_slice(&orig_iat_rva.to_le_bytes());
        let orig_descs = vec![desc];
        let orig_desc_names = vec!["api-ms-win-core-file-l1-1-0.dll".to_string()];

        // New snap_platform.dll IAT slots at 0x3000..0x3038
        let mut new_iat_rvas = BTreeMap::new();
        for (i, &(_, pc_sym)) in FI_DEVICE_RO_FILE_REWIRE.iter().enumerate() {
            new_iat_rvas.insert((TargetDll::Gta6Platform, pc_sym), 0x3000u32 + (i as u32) * 8);
        }

        let map = collect_win32_file_iat_slots(
            &pe,
            &sections,
            &orig_descs,
            &orig_desc_names,
            &new_iat_rvas,
        )
        .unwrap();
        assert_eq!(map.len(), 3, "WriteFile must NOT be in RO rewire map");
        assert!(map.contains_key(&(orig_iat_rva)));
        assert!(map.contains_key(&(orig_iat_rva + 8)));
        assert!(map.contains_key(&(orig_iat_rva + 16)));
        assert!(!map.contains_key(&(orig_iat_rva + 24)));

        // .pdata at RVA 0x2200 (raw 0x800): 1 function covering [0x1000, 0x1080)
        write_u32(&mut pe, opt_off + 112 + 3 * 8, 0x2200);
        write_u32(&mut pe, opt_off + 112 + 3 * 8 + 4, 12);
        write_u32(&mut pe, 0x800, 0x1000);
        write_u32(&mut pe, 0x804, 0x1080);
        write_u32(&mut pe, 0x808, 0);

        let emit_ff = |buf: &mut [u8], rva: u32, op2: u8, target: u32| {
            let off = rva_to_off(&sections, rva).unwrap();
            buf[off] = 0xFF;
            buf[off + 1] = op2;
            let disp = (target as i64 - (rva as i64 + 6)) as i32;
            write_u32(buf, off + 2, disp as u32);
        };
        // Inside .pdata [0x1000, 0x1080):
        //   0x1000: call [CreateFileW]          -> MUST rewire
        //   0x1010: call [GetFileAttributesExW] -> MUST rewire
        //   0x1020: call [FindFirstFileExW]     -> MUST rewire
        //   0x1030: call [WriteFile]            -> MUST STAY UNTOUCHED
        //   0x1040: mov rax, [CreateFileW]      -> MUST rewire
        //   0x1050: call [CreateFileW] (excluded patch site!) -> MUST STAY UNTOUCHED
        // Outside .pdata:
        //   0x1100: jmp [CreateFileW] (MSVC import thunk surrounded by 0xCC) -> MUST rewire
        emit_ff(&mut pe, 0x1000, 0x15, orig_iat_rva);
        emit_ff(&mut pe, 0x1010, 0x15, orig_iat_rva + 8);
        emit_ff(&mut pe, 0x1020, 0x15, orig_iat_rva + 16);
        emit_ff(&mut pe, 0x1030, 0x15, orig_iat_rva + 24);
        {
            let off = rva_to_off(&sections, 0x1040).unwrap();
            pe[off] = 0x48;
            pe[off + 1] = 0x8B;
            pe[off + 2] = 0x05;
            let disp = (orig_iat_rva as i64 - (0x1040i64 + 7)) as i32;
            write_u32(&mut pe, off + 3, disp as u32);
        }
        emit_ff(&mut pe, 0x1050, 0x15, orig_iat_rva);
        emit_ff(&mut pe, 0x1100, 0x25, orig_iat_rva);

        let excluded = vec![(0x1050u32, 6u32)];
        let sites = rewire_fidevice_ro_file_callsites(
            &mut pe,
            opt_off,
            &sections,
            &sec_chars,
            &map,
            &excluded,
        )
        .unwrap();
        assert_eq!(sites.len(), 5);

        let resolved_ff = |buf: &[u8], rva: u32| -> u32 {
            let off = rva_to_off(&sections, rva).unwrap();
            let disp = i32::from_le_bytes(buf[off + 2..off + 6].try_into().unwrap());
            (rva as i64 + 6 + disp as i64) as u32
        };
        assert_eq!(
            resolved_ff(&pe, 0x1000),
            new_iat_rvas[&(TargetDll::Gta6Platform, "gta6_pc_ro_create_file_w")]
        );
        assert_eq!(
            resolved_ff(&pe, 0x1010),
            new_iat_rvas[&(TargetDll::Gta6Platform, "gta6_pc_ro_get_file_attrs_ex_w")]
        );
        assert_eq!(
            resolved_ff(&pe, 0x1020),
            new_iat_rvas[&(TargetDll::Gta6Platform, "gta6_pc_ro_find_first_file_ex_w")]
        );
        assert_eq!(resolved_ff(&pe, 0x1030), orig_iat_rva + 24, "WriteFile must stay untouched");
        {
            let off = rva_to_off(&sections, 0x1040).unwrap();
            let disp = i32::from_le_bytes(pe[off + 3..off + 7].try_into().unwrap());
            assert_eq!(
                (0x1040i64 + 7 + disp as i64) as u32,
                new_iat_rvas[&(TargetDll::Gta6Platform, "gta6_pc_ro_create_file_w")]
            );
        }
        assert_eq!(resolved_ff(&pe, 0x1050), orig_iat_rva, "excluded patch site must stay untouched");
        assert_eq!(
            resolved_ff(&pe, 0x1100),
            new_iat_rvas[&(TargetDll::Gta6Platform, "gta6_pc_ro_create_file_w")]
        );
    }

    #[test]
    fn patches_never_overlap_virage_settings_reader_or_patched_ranges() {
        // VIrage 1.1.2 byte-verified `settings:*` sites (any 1-byte mismatch disables the
        // entire settings reader and forces every benchmark run to SETTINGS UNKNOWN / NON-COMPLIANT)
        // plus VIrage's official `sdk/virage-patched-ranges.txt` (build 1.0.2.1).
        const VIRAGE_PROTECTED_RANGES: &[(&str, u32, u32)] = &[
            ("settings:holder-thunk", 0x00ca_b240, 0x00ca_b252),
            ("settings:manager-ctor", 0x0581_2900, 0x0581_2948),
            ("settings:current-getter", 0x0507_3a10, 0x0507_3a18),
            ("settings:update", 0x00ca_b44d, 0x00ca_b474),
            ("settings:apply-pending", 0x0224_6720, 0x0224_6739),
            ("settings:set", 0x0224_4c28, 0x0224_4c4e),
            ("settings:base-profile", 0x05b5_6bc0, 0x05b5_6bf8),
            ("settings:output-writer", 0x0247_8130, 0x0247_813d),
            ("settings:scaling-writer", 0x05eb_77a0, 0x05eb_77a7),
            ("settings:render-size", 0x01de_40c1, 0x01de_4105),
            ("settings:apply-current", 0x01d7_12a2, 0x01d7_139c),
            ("settings:apply-system", 0x0224_34a0, 0x0224_359a),
            // virage-patched-ranges.txt (14 ranges)
            ("virage:CommitRenderedFrame", 0x00f5_1cb0, 0x00f5_1cb9),
            ("virage:HUD_render", 0x00fd_ad31, 0x00fd_ad36),
            ("virage:phase3_wait", 0x021b_7097, 0x021b_709b),
            ("virage:phase13_wait", 0x021b_75bd, 0x021b_75c1),
            ("virage:frontend_graph", 0x021b_8e70, 0x021b_8e75),
            ("virage:save_catalogue", 0x028d_12fb, 0x028d_1300),
            ("virage:xbox_worker", 0x028d_1f49, 0x028d_1f59),
            ("virage:file_worker", 0x028d_2219, 0x028d_2238),
            ("virage:start_script_writer", 0x029d_ef1c, 0x029d_ef23),
            ("virage:script_fade_out", 0x03ce_15f0, 0x03ce_15f7),
            ("virage:scrThread::UpdateAll", 0x03de_c110, 0x03de_c11e),
            ("virage:file_helper", 0x055f_f285, 0x055f_f2bf),
            ("virage:xbox_helper", 0x055f_fd08, 0x055f_fd3e),
            ("virage:entry_gate", 0x056a_1ec8, 0x056a_1ecd),
        ];

        let patches = all_patches(ResolvedCpuProfile::Compat, true, true);
        let mut conflicts = Vec::new();
        for p in patches {
            let p_lo = p.rva;
            let p_hi = p.rva + p.expected.len() as u32;
            for &(vname, v_lo, v_hi) in VIRAGE_PROTECTED_RANGES {
                if p_lo < v_hi && p_hi > v_lo {
                    conflicts.push(format!(
                        "patch '{}' [{p_lo:#010x}..{p_hi:#010x}) overlaps VIrage '{}' [{v_lo:#010x}..{v_hi:#010x})",
                        p.label, vname
                    ));
                }
            }
        }
        assert!(
            conflicts.is_empty(),
            "EXE patches overlap VIrage protected ranges:\n{}",
            conflicts.join("\n")
        );
    }
}
