//! Fixed-World Test Harness Layers 1 & 2 build-time EXE patches (`docs/native/TEST_HARNESS.md`).
//!
//! ONLY applied when `pe_relinker --test-harness` is passed (producing a separate test EXE such as
//! `build/gta6pc_testharness.exe`). Default `pe_relinker` release builds omit this entire table and
//! stay byte-for-byte identical to `master` with zero test-harness code in the EXE.
//!
//! Inside the `--test-harness` EXE, all switches remain strictly opt-in via environment variables
//! inside `gta6_platform.dll` (`runtime/platform/src/diag_test_harness.rs`) and default to OFF:
//! when the environment variables are unset, each trampoline forwards to the original RAGE / Win32 /
//! CRT target with identical arguments and return values.
//!
//! Switches (all default OFF):
//! - `GTA6_FREEZE_WORLD=1`      : Layer 1 native simulation pause (`PauseA` 0x02226a50, or
//!                                `PauseB` 0x02226a70 with `GTA6_FREEZE_MODE=b`) while keeping
//!                                the full render pipeline running every frame.
//! - `GTA6_FREEZE_ALLOW_CAM=1`  : Optional camera pause-override (`[0x098c14e6] = 1`); default 0
//!                                locks gameplay camera against stick/mouse drift while frozen.
//! - `GTA6_FREEZE_AFTER_MS=<ms>`: Optional delay after 3D anchor when `GTA6_TELEPORT` is unset.
//! - `GTA6_PED_DENSITY=<0..1>`  : Layer 2 `CPedPopulation` density override (primary/secondary
//!                                budget `0x06d31b54/58`, 7 ped categories `0x09274020..38`,
//!                                and road/spawner density slots `0x06dd5880..94`).
//! - `GTA6_VEH_DENSITY=<0..1>`  : Layer 2 `CVehiclePopulation` density override (driving/random/
//!                                parked `ThisFrame` + cap slots `0x0a4a7d14..24`).
//! - `GTA6_FIXED_SEED=<u64>`    : Layer 2 deterministic RNG seed override across all verified
//!                                non-crypto entropy seed sites (RAGE `mthRandom`, CRT `srand`,
//!                                `std::mt19937` `_Random_device`, and xorshift32 `GetTickCount64`).

use crate::{FnPatchSpec, PatchAction, TargetDll};

pub(crate) const TEST_HARNESS_PATCHES: &[FnPatchSpec] = &[
    // =========================================================================
    // Layer 1 & Layer 2 Main-Loop Boundary (`CApp::RunUpdate` @ 0x00812620)
    // =========================================================================
    // Replaces `0x0081267b: call 0x02246930` (right before early `fwTimer::Update` and
    // `CGame::Process` 0x021b6ca0). Applies `GTA6_PED_DENSITY`, `GTA6_VEH_DENSITY`, and
    // `GTA6_FREEZE_WORLD` before forwarding to original `0x02246930`.
    FnPatchSpec {
        phase: "TH-L1",
        rva: 0x0081_267b,
        expected: &[0xe8, 0xb0, 0x42, 0xa3, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_frame_tick",
            prefix: &[],
            suffix: &[],
        },
        label: "th_frame_tick_before_timer",
    },

    // =========================================================================
    // Layer 2 `CVehiclePopulation` Per-Frame Reset (`0x0095c690 -> 0x0095c700`)
    // =========================================================================
    // `0x0095c700` resets `0x0a4a7d14` (VehicleDensityThisFrame), `0x0a4a7d18`
    // (RandomVehicleDensityThisFrame), and `0x0a4a7d20` (ParkedVehicleDensityThisFrame)
    // to 1.0f every frame. Calls original `0x0095c700`, then reapplies `GTA6_VEH_DENSITY`
    // (and caps `0x0a4a7d1c` / `0x0a4a7d24`) if configured.
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x0095_c69a,
        expected: &[0xe8, 0x61, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_veh_density_reset",
            prefix: &[],
            suffix: &[],
        },
        label: "th_veh_density_after_reset",
    },

    // =========================================================================
    // Layer 2 RNG Group 1 — RAGE `mthRandom` (`MWC 0x5cdcfaa7`) Seed Init Sites
    // =========================================================================
    // 1a. `CGame::Init` (`0x021b7680`): QPC -> `mthRandom::Reset(&0x06df5b88, lo32)` (master
    //     gameplay RNG, 1,431 funcs / 3,605 refs) and `mthRandom::Reset(&0x098f8270, lo32)`.
    //     Uses dedicated thread-race-free export `gta6_pc_th_seed_qpc_master`.
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x021b_76a3,
        expected: &[0xff, 0x15, 0xa7, 0xbe, 0x5d, 0x04],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_qpc_master",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_qpc_cgame_master",
    },
    // 1a-reseed1. `0x036e91c0`: loads variable-dt game ms `[0x0abbef40]` and calls
    //     `mthRandom::Reset(&0x06df5b88, edx)` WITHOUT saving/restoring `0x06df5b88`.
    //     When `GTA6_FIXED_SEED` is set, replaces `edx` with a deterministic derived seed.
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x036e_91d5,
        expected: &[0xe8, 0x26, 0x92, 0x76, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_mth_reset_reseed",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_mth_reseed_036e91c0",
    },
    // 1a-reseed2. `0x036f3fc0`: loads variable-dt game ms `[0x0abbef40]` and calls
    //     `mthRandom::Reset(&0x06df5b88, edx)` WITHOUT saving/restoring `0x06df5b88`.
    //     When `GTA6_FIXED_SEED` is set, replaces `edx` with a deterministic derived seed.
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x036f_4002,
        expected: &[0xe8, 0xf9, 0xe3, 0x75, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_mth_reset_reseed",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_mth_reseed_036f3fc0",
    },
    // 1b. `0x05cb1710`: `sysTimer::GetSystemMsTime` (`0x04e4ba80`) -> `mthRandom::Reset(&0x0ab7ef38)`
    //     (#2 global `mthRandom`, 232 funcs / 355 refs).
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x05cb_1714,
        expected: &[0xe8, 0x67, 0xa3, 0x19, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_systime_ms",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_ms_0ab7ef38",
    },
    // 1c. `0x03dec830`: QPC -> `mthRandom::Reset(&0x098c1808, lo32)`.
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x03de_ca14,
        expected: &[0xff, 0x15, 0x36, 0x6b, 0x9a, 0x02],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_qpc",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_qpc_098c1808",
    },
    // 1d. `0x05c8f590`: `sysTimer::GetTicks` (`0x04e4bad0`) -> `mthRandom::Reset(&0x071b6388, lo32)`
    //     (caller loops while lo32 == 0; fixed seed is guaranteed non-zero).
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x05c8_f59d,
        expected: &[0xe8, 0x2e, 0xc5, 0x1b, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_systime_ticks",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_ticks_071b6388",
    },
    // 1e. `0x02ee1930`: QPC -> `mthRandom::ctor(&0x07ed5298, lo32)`.
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x02ee_19b1,
        expected: &[0xff, 0x15, 0x99, 0x1b, 0x8b, 0x03],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_qpc",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_qpc_07ed5298",
    },
    // 1f. `0x05cd2620`: QPC -> `mthRandom::SetFullSeed(&0x078d3d08, qpc)`.
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x05cd_2632,
        expected: &[0xff, 0x15, 0x18, 0x0f, 0xac, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_qpc",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_qpc_078d3d08",
    },
    // 1g. `0x04b99840`: `sysTimer::GetSystemMsTime` -> `mthRandom::Reset(r14, eax)`.
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x04b9_98b1,
        expected: &[0xe8, 0xca, 0x21, 0x2b, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_systime_ms",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_ms_04b99840",
    },
    // 1h. `0x0594b040`: `sysTimer::GetSystemMsTime` -> `mthRandom::ctor(r15, eax)`.
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x0594_b06b,
        expected: &[0xe8, 0x10, 0x0a, 0x50, 0xff],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_systime_ms",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_ms_0594b040",
    },
    // 1i..1t. All 12 local/per-object `QPC -> mthRandom::SetFullSeed(0x04ea3f00)` sites.
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x0128_5dd1,
        expected: &[0xff, 0x15, 0x79, 0xd7, 0x50, 0x05],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_qpc",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_qpc_01285cd0_a",
    },
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x0128_5eae,
        expected: &[0xff, 0x15, 0x9c, 0xd6, 0x50, 0x05],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_qpc",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_qpc_01285cd0_b",
    },
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x012c_44b0,
        expected: &[0xff, 0x15, 0x9a, 0xf0, 0x4c, 0x05],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_qpc",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_qpc_012c4340",
    },
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x0144_1faf,
        expected: &[0xff, 0x15, 0x9b, 0x15, 0x35, 0x05],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_qpc",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_qpc_01441ef0",
    },
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x0148_8f10,
        expected: &[0xff, 0x15, 0x3a, 0xa6, 0x30, 0x05],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_qpc",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_qpc_01488e20",
    },
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x0285_d099,
        expected: &[0xff, 0x15, 0xb1, 0x64, 0xf3, 0x03],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_qpc",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_qpc_0285d040",
    },
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x0285_d6d6,
        expected: &[0xff, 0x15, 0x74, 0x5e, 0xf3, 0x03],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_qpc",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_qpc_0285d5e0",
    },
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x02e4_7309,
        expected: &[0xff, 0x15, 0x41, 0xc2, 0x94, 0x03],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_qpc",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_qpc_02e47260",
    },
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x0464_036f,
        expected: &[0xff, 0x15, 0xdb, 0x31, 0x15, 0x02],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_qpc",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_qpc_046401e0",
    },
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x0489_05af,
        expected: &[0xff, 0x15, 0x9b, 0x2f, 0xf0, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_qpc",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_qpc_048904f0",
    },
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x059b_b9e1,
        expected: &[0xff, 0x15, 0x69, 0x7b, 0xdd, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_qpc",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_qpc_059bb9a0",
    },
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x05a9_4fb3,
        expected: &[0xff, 0x15, 0x97, 0xe5, 0xcf, 0x00],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_qpc",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_qpc_05a94ec0",
    },

    // =========================================================================
    // Layer 2 RNG Group 2 — Render Thread CRT `srand(_time64(NULL))` (`0x023cefb0`)
    // =========================================================================
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x023c_efba,
        expected: &[0xff, 0x15, 0xf8, 0x55, 0x3c, 0x04],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_crt_time64",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_crt_render_thread",
    },

    // =========================================================================
    // Layer 2 RNG Group 3 — `std::mt19937` `std::_Random_device` (`0x0415dc00`)
    // =========================================================================
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x0415_e794,
        expected: &[0xe8, 0x27, 0x16, 0xde, 0x01],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_std_random_device",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_mt19937_random_device",
    },

    // =========================================================================
    // Layer 2 RNG Group 4 — 8-Word xorshift32 `GetTickCount64` (`0x05b57a80`)
    // =========================================================================
    FnPatchSpec {
        phase: "TH-L2",
        rva: 0x05b5_7a96,
        expected: &[0xe8, 0x95, 0xe8, 0xbc, 0xfb],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Platform,
            symbol: "gta6_pc_th_seed_tick_count64",
            prefix: &[],
            suffix: &[],
        },
        label: "th_seed_xorshift32_tick64",
    },
];
