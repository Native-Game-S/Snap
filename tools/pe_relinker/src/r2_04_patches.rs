//! R2-04 / OI-011 Build-Time EXE Patches: Eliminate Runtime `run_cs211_guard` / `CS_GUARD_EI`.
//!
//! Authoritative consumer/producer mapping: `docs/native/OI_011_D3_AUDIT.md` §2.1 & §2.2.
//!
//! 1. **8 Pass-Specific `ExecuteIndirect` `arg_offset` Patches (`off -> off + 16`)** for Mode A
//!    dual-slot indirect-arg buffers (`+0` preserves exact 1D atomic count `N` for tile-list
//!    indexing and tail-group guard; `+16` holds `(ceil(N/4), 4, 1)`):
//!    - GI `GI_buf_C` (`0x0356faaa`: `0x00->0x10`, `0x0356fc33`: `0x20->0x30`)
//!    - SR Opaque `SR_buf_B_0` + Alpha `SR_buf_B_alpha` (shared `0x004d78e0`: `0x00->0x10`)
//!    - Water `SR_buf_B_1` pass=11 (`0x02916f02`: `0x00->0x10`)
//!    - ProjDecal Reduce (`0x039e5f93`: `0x00->0x10`, `0x039e6203`: `0x20->0x30`)
//!    - ProjDecal Resolve (`0x0151022a`: `0x00->0x10`, `0x01510553`: `0x20->0x30`)
//!    - Shadowmask (`6d233646`, `6497e158`): **0 EXE `arg_offset` patches** (Mode B in-place).
//!    - Direct `Dispatch`: **0 EXE patches** (`direct_dispatch_fold_hits = 0`).
//!
//! 2. **2 Enhanced Barrier `state 0x06` (`INDIRECT_ARGUMENT`) Patches** (`0x04e3a7a0`, `0x04e3a846`):
//!    - Include `SYNC_COMPUTE_SHADING (0x80)` and `ACCESS_SHADER_RESOURCE (0x80)` alongside
//!      `SYNC_EXECUTE_INDIRECT (0x800)` / `ACCESS_INDIRECT_ARGUMENT (0x200)` (both read-only,
//!      valid on Direct & Compute queues) so the 11 folded consumers can legally read exact `N`
//!      from native PC Root SRV `t244, space1` during `ExecuteIndirect` with 0 extra barriers.

use crate::{FnPatchSpec, PatchAction};

pub(crate) const R2_04_PATCHES: &[FnPatchSpec] = &[
    // 1. GI `GI_buf_C` +0x00 -> +0x10: `ff325958` `CS_FinalGather_0_1_1_0_a1d0fa7d` (call @0x0356faaa)
    FnPatchSpec {
        label: "r2_04_ei_off_gi_fg0_0x356faa0",
        phase: "R2-04",
        rva: 0x0356_faa0,
        // 0x0356faa0: xor r8d, r8d; mov byte ptr [rsi+0x121a4], 1 (before 0x0356faaa: call 0x248ca90)
        expected: &[0x45, 0x31, 0xc0, 0xc6, 0x86, 0xa4, 0x21, 0x01, 0x00, 0x01],
        action: PatchAction::EmitStubJmpBack {
            // mov r8d, 0x10; mov byte ptr [rsi+0x121a4], 1; jmp 0x0356faaa
            code: &[
                0x41, 0xb8, 0x10, 0x00, 0x00, 0x00, 0xc6, 0x86, 0xa4, 0x21, 0x01, 0x00, 0x01,
            ],
            resume_rva: 0x0356_faaa,
        },
    },
    // 2. GI `GI_buf_C` +0x20 -> +0x30: `f75c3d45` `CS_FinalGather_1_1_1_0_a1d0fa7d` (call @0x0356fc33)
    FnPatchSpec {
        label: "r2_04_ei_off_gi_fg1_0x356fc26",
        phase: "R2-04",
        rva: 0x0356_fc26,
        // 0x0356fc26: mov r8d, 0x20 -> mov r8d, 0x30
        expected: &[0x41, 0xb8, 0x20, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x30, 0x00, 0x00, 0x00]),
    },
    // 3. SR Opaque `SR_buf_B_0` + Alpha `SR_buf_B_alpha` +0x00 -> +0x10:
    //    `2b53ca68` `CS_TemporalResolve2_Opaque_FrameStatistics` & `751492ca` `CS_TemporalResolve1_Alpha`
    //    (shared call @0x004d78e0, verified 100% exclusive in D3 across all 4 routes)
    FnPatchSpec {
        label: "r2_04_ei_off_sr_op_alpha_0x4d78cf",
        phase: "R2-04",
        rva: 0x004d_78cf,
        // 0x004d78cf: xor r8d, r8d; mov rdx, qword ptr [rcx + rax*8] (before 0x004d78e0: call 0x248ca90)
        expected: &[0x45, 0x31, 0xc0, 0x48, 0x8b, 0x14, 0xc1],
        action: PatchAction::EmitStubJmpBack {
            // mov r8d, 0x10; mov rdx, qword ptr [rcx + rax*8]; jmp 0x004d78d6
            code: &[0x41, 0xb8, 0x10, 0x00, 0x00, 0x00, 0x48, 0x8b, 0x14, 0xc1],
            resume_rva: 0x004d_78d6,
        },
    },
    // 4. Water `SR_buf_B_1` pass=11 +0x00 -> +0x10: `1f20c5a4` `water_shading:CS_Transmission_ce7846c1`
    //    (rgComputeContext vcall @0x02916f02)
    FnPatchSpec {
        label: "r2_04_ei_off_water_p11_0x2916eff",
        phase: "R2-04",
        rva: 0x0291_6eff,
        // 0x02916eff: xor r8d, r8d; call qword ptr [r9 + 0x168]
        expected: &[0x45, 0x31, 0xc0, 0x41, 0xff, 0x91, 0x68, 0x01, 0x00, 0x00],
        action: PatchAction::EmitStubJmpBack {
            // mov r8d, 0x10; call qword ptr [r9 + 0x168]; jmp 0x02916f09
            code: &[
                0x41, 0xb8, 0x10, 0x00, 0x00, 0x00, 0x41, 0xff, 0x91, 0x68, 0x01, 0x00, 0x00,
            ],
            resume_rva: 0x0291_6f09,
        },
    },
    // 5. ProjDecal Reduce Scalarized +0x00 -> +0x10: `4998aad0` (call @0x039e5f93)
    FnPatchSpec {
        label: "r2_04_ei_off_pd_red_s_0x39e5f85",
        phase: "R2-04",
        rva: 0x039e_5f85,
        // 0x039e5f85: xor r8d, r8d; mov rdx, qword ptr [rax + 8] (before 0x039e5f93: call 0x248ca90)
        expected: &[0x45, 0x31, 0xc0, 0x48, 0x8b, 0x50, 0x08],
        action: PatchAction::EmitStubJmpBack {
            // mov r8d, 0x10; mov rdx, qword ptr [rax + 8]; jmp 0x039e5f8c
            code: &[0x41, 0xb8, 0x10, 0x00, 0x00, 0x00, 0x48, 0x8b, 0x50, 0x08],
            resume_rva: 0x039e_5f8c,
        },
    },
    // 6. ProjDecal Reduce Vectorized +0x20 -> +0x30: `4e13aa94` (call @0x039e6203)
    FnPatchSpec {
        label: "r2_04_ei_off_pd_red_v_0x39e61f2",
        phase: "R2-04",
        rva: 0x039e_61f2,
        // 0x039e61f2: mov r8d, 0x20 -> mov r8d, 0x30
        expected: &[0x41, 0xb8, 0x20, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x30, 0x00, 0x00, 0x00]),
    },
    // 7. ProjDecal Resolve Scalarized +0x00 -> +0x10: `489fa603` (call @0x0151022a)
    FnPatchSpec {
        label: "r2_04_ei_off_pd_res_s_0x151021c",
        phase: "R2-04",
        rva: 0x0151_021c,
        // 0x0151021c: xor r8d, r8d; mov rdx, qword ptr [rax + 8] (before 0x0151022a: call 0x248ca90)
        expected: &[0x45, 0x31, 0xc0, 0x48, 0x8b, 0x50, 0x08],
        action: PatchAction::EmitStubJmpBack {
            // mov r8d, 0x10; mov rdx, qword ptr [rax + 8]; jmp 0x01510223
            code: &[0x41, 0xb8, 0x10, 0x00, 0x00, 0x00, 0x48, 0x8b, 0x50, 0x08],
            resume_rva: 0x0151_0223,
        },
    },
    // 8. ProjDecal Resolve Vectorized +0x20 -> +0x30: `40b353b4` (call @0x01510553)
    FnPatchSpec {
        label: "r2_04_ei_off_pd_res_v_0x1510542",
        phase: "R2-04",
        rva: 0x0151_0542,
        // 0x01510542: mov r8d, 0x20 -> mov r8d, 0x30
        expected: &[0x41, 0xb8, 0x20, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x30, 0x00, 0x00, 0x00]),
    },
    // 9. Enhanced Barrier state 0x06 (`INDIRECT_ARGUMENT`) Sync:
    //    `SYNC_EXECUTE_INDIRECT (0x800)` -> `SYNC_EXECUTE_INDIRECT | SYNC_COMPUTE_SHADING (0x880)`
    FnPatchSpec {
        label: "r2_04_bar_sync_st6_0x4e3a7a0",
        phase: "R2-04",
        rva: 0x04e3_a7a0,
        expected: &[0xb8, 0x00, 0x08, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xb8, 0x80, 0x08, 0x00, 0x00]),
    },
    // 10. Enhanced Barrier state 0x06 (`INDIRECT_ARGUMENT`) Access:
    //     `ACCESS_INDIRECT_ARGUMENT (0x200)` -> `ACCESS_INDIRECT_ARGUMENT | ACCESS_SHADER_RESOURCE (0x280)`
    FnPatchSpec {
        label: "r2_04_bar_acc_st6_0x4e3a846",
        phase: "R2-04",
        rva: 0x04e3_a846,
        expected: &[0xb8, 0x00, 0x02, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xb8, 0x80, 0x02, 0x00, 0x00]),
    },
    // =========================================================================
    // 4K (>65,535 ThreadGroups) Offline 2D Folding EXE Patches (GI / Scat / SR)
    // =========================================================================
    // 11. GI `GI_buf_A` +0x00 -> +0x10: 4 `CS_ScreenProbes_TraceRays_RayBinning_BVH_*` variants (call @0x0356bc68)
    FnPatchSpec {
        label: "r2_04_ei_off_gi_buf_a_0x356bc5e",
        phase: "R2-04",
        rva: 0x0356_bc5e,
        // 0x0356bc5e: xor r8d, r8d; mov byte ptr [rsi+0x121a4], 1 (before 0x0356bc68: call 0x248ca90)
        expected: &[0x45, 0x31, 0xc0, 0xc6, 0x86, 0xa4, 0x21, 0x01, 0x00, 0x01],
        action: PatchAction::EmitStubJmpBack {
            // mov r8d, 0x10; mov byte ptr [rsi+0x121a4], 1; jmp 0x0356bc68
            code: &[
                0x41, 0xb8, 0x10, 0x00, 0x00, 0x00, 0xc6, 0x86, 0xa4, 0x21, 0x01, 0x00, 0x01,
            ],
            resume_rva: 0x0356_bc68,
        },
    },
    // 12. Scattering Reconstruct Full +0x00 -> +0x10: `e6494554` (vcall @0x032774ed)
    FnPatchSpec {
        label: "r2_04_ei_off_scat_full_0x32774ea",
        phase: "R2-04",
        rva: 0x0327_74ea,
        // 0x032774ea: xor r8d, r8d; call qword ptr [rax + 0x168]
        expected: &[0x45, 0x31, 0xc0, 0xff, 0x90, 0x68, 0x01, 0x00, 0x00],
        action: PatchAction::EmitStubJmpBack {
            // mov r8d, 0x10; call qword ptr [rax + 0x168]; jmp 0x032774f3
            code: &[
                0x41, 0xb8, 0x10, 0x00, 0x00, 0x00, 0xff, 0x90, 0x68, 0x01, 0x00, 0x00,
            ],
            resume_rva: 0x0327_74f3,
        },
    },
    // 13. Scattering Reconstruct NoAlpha +0x20 -> +0x30: `39f4c2a2` (vcall @0x03277548)
    FnPatchSpec {
        label: "r2_04_ei_off_scat_noalpha_0x3277542",
        phase: "R2-04",
        rva: 0x0327_7542,
        // 0x03277542: mov r8d, 0x20 -> mov r8d, 0x30
        expected: &[0x41, 0xb8, 0x20, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x30, 0x00, 0x00, 0x00]),
    },
    // 14. SR `SR_buf_A` BilateralBlur +0x00 -> +0x10: `79c4fc6d` (call @0x004d6195)
    FnPatchSpec {
        label: "r2_04_ei_off_sr_blur_0x4d618b",
        phase: "R2-04",
        rva: 0x004d_618b,
        // 0x004d618b: xor r8d, r8d; mov byte ptr [rsi+0x121a4], 1 (before 0x004d6195: call 0x248ca90)
        expected: &[0x45, 0x31, 0xc0, 0xc6, 0x86, 0xa4, 0x21, 0x01, 0x00, 0x01],
        action: PatchAction::EmitStubJmpBack {
            code: &[
                0x41, 0xb8, 0x10, 0x00, 0x00, 0x00, 0xc6, 0x86, 0xa4, 0x21, 0x01, 0x00, 0x01,
            ],
            resume_rva: 0x004d_6195,
        },
    },
    // 15. SR `SR_buf_A` UpdateHistory +0x00 -> +0x10: `cf641f46` (call @0x004d647c)
    FnPatchSpec {
        label: "r2_04_ei_off_sr_hist_0x4d6472",
        phase: "R2-04",
        rva: 0x004d_6472,
        // 0x004d6472: xor r8d, r8d; mov byte ptr [rsi+0x121a4], 1 (before 0x004d647c: call 0x248ca90)
        expected: &[0x45, 0x31, 0xc0, 0xc6, 0x86, 0xa4, 0x21, 0x01, 0x00, 0x01],
        action: PatchAction::EmitStubJmpBack {
            code: &[
                0x41, 0xb8, 0x10, 0x00, 0x00, 0x00, 0xc6, 0x86, 0xa4, 0x21, 0x01, 0x00, 0x01,
            ],
            resume_rva: 0x004d_647c,
        },
    },
    // 16. GI direct `EvaluateRayRequests` / `_RayBinning` (`33ee1143`/`97a2f12b` @0x0356a607):
    //     X = (eax * ebp) << 2 is an exact multiple of 4 -> Dispatch(X/4, 4, 1), 0 tail groups.
    FnPatchSpec {
        label: "r2_04_dir_gi_eval_y_0x356a5ec",
        phase: "R2-04",
        rva: 0x0356_a5ec,
        // 0x0356a5ec: mov r8d, 1 -> mov r8d, 4
        expected: &[0x41, 0xb8, 0x01, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x04, 0x00, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "r2_04_dir_gi_eval_x_0x356a5ff",
        phase: "R2-04",
        rva: 0x0356_a5ff,
        // 0x0356a5ff: shl eax, 7; shr eax, 5 -> and eax, 0x01ffffff; nop (exact X / 4)
        expected: &[0xc1, 0xe0, 0x07, 0xc1, 0xe8, 0x05],
        action: PatchAction::RawBytes(&[0x25, 0xff, 0xff, 0xff, 0x01, 0x90]),
    },
    // 17. GI direct `GenerateRayBins` (`8f8078d6` @0x0356b014):
    //     X = ((ebp * eax) << 2) & 0x7fffffc is an exact multiple of 4 -> Dispatch(X/4, 4, 1),
    //     preserving ebp unchanged for any downstream use.
    FnPatchSpec {
        label: "r2_04_dir_gi_genbins_y_0x356aff6",
        phase: "R2-04",
        rva: 0x0356_aff6,
        // 0x0356aff6: mov r8d, 1 -> mov r8d, 4
        expected: &[0x41, 0xb8, 0x01, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x04, 0x00, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "r2_04_dir_gi_genbins_x_0x356b009",
        phase: "R2-04",
        rva: 0x0356_b009,
        // 0x0356b009: shl ebp, 2; and ebp, 0x7fffffc; mov edx, ebp (11B before 0x0356b014: call 0x56a20)
        expected: &[0xc1, 0xe5, 0x02, 0x81, 0xe5, 0xfc, 0xff, 0xff, 0x07, 0x89, 0xea],
        action: PatchAction::EmitStubJmpBack {
            // shl ebp, 2; and ebp, 0x7fffffc; mov edx, ebp; shr edx, 2; jmp 0x0356b014
            code: &[
                0xc1, 0xe5, 0x02, 0x81, 0xe5, 0xfc, 0xff, 0xff, 0x07, 0x89, 0xea, 0xc1, 0xea, 0x02,
            ],
            resume_rva: 0x0356_b014,
        },
    },
    // 18. GI direct `GenerateShaderBins` (`ee754d94` @0x035726b3, technique pass +0x300):
    //     X = ((probe_w * probe_h * layers) << 2) & 0x7fffffc (130,560 at 4K > 65,535) is an exact
    //     multiple of 4 -> Dispatch(X/4, 4, 1), 0 tail groups, preserving edi unchanged.
    FnPatchSpec {
        label: "r2_04_dir_gi_genshdbins_y_0x3572692",
        phase: "R2-04",
        rva: 0x0357_2692,
        // 0x03572692: mov r8d, 1 -> mov r8d, 4
        expected: &[0x41, 0xb8, 0x01, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x41, 0xb8, 0x04, 0x00, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "r2_04_dir_gi_genshdbins_x_0x35726a8",
        phase: "R2-04",
        rva: 0x0357_26a8,
        // 0x035726a8: shl edi, 2; and edi, 0x7fffffc; mov edx, edi (11B before 0x035726b3: call 0x56a20)
        expected: &[0xc1, 0xe7, 0x02, 0x81, 0xe7, 0xfc, 0xff, 0xff, 0x07, 0x89, 0xfa],
        action: PatchAction::EmitStubJmpBack {
            // shl edi, 2; and edi, 0x7fffffc; mov edx, edi; shr edx, 2; jmp 0x035726b3
            code: &[
                0xc1, 0xe7, 0x02, 0x81, 0xe7, 0xfc, 0xff, 0xff, 0x07, 0x89, 0xfa, 0xc1, 0xea, 0x02,
            ],
            resume_rva: 0x0357_26b3,
        },
    },
];
