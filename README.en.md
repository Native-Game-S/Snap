# Snap — Native Windows D3D12 Port Public Repository

[简体中文](README.md) | **English**

> **What this is**: `Snap` is an in-progress **native Windows D3D12 port**. No runtime compatibility layer or translator, no engine function hooks: the game executable is re-linked into a native program at build time, the console graphics platform layer is replaced wholesale with a native D3D12 implementation, and Xbox GFX10 shaders are translated offline by our own shader compiler to SM 6.6 DXIL (both Wave64 and Wave32 targets). Nothing is forwarded, translated, or emulated at runtime.
>
> **Status (`0.1.6a`)**: **Hotfix: Opt-in "GPU Crash Diagnostics (Troubleshoot)" toggle in `SnapLauncher.exe` (default OFF, zero overhead; `0.1.6` users skip ~290 GB Steps 1–6 & Step 8 prewarm, running only ~2s Step 7)** — adds a one-click Config toggle that enables GPU `WriteBufferImmediate` breadcrumbs (`GTA6_DIAG_HANG=1`), cross-queue fence sync ring (`GTA6_DIAG_SYNC_RING=1`), `DRED` (`GTA6_DRED=1`), and 12s TDR wait (`GTA6_TDR_WAIT_MS=12000`) for gameplay only (strictly isolated from Step 8 PSO prewarm) so players experiencing `0xDEAD6900` / GPU hangs can reproduce and click **Export Logs** to capture full GPU forensic telemetry; preserves everything in `0.1.6` (tri-vendor upscaling/FG/latency, 119 clean-room HLSL shaders, 5 major root-cause fixes & native VISE host) and reuses GPL-3.0 tag [`shader-compiler-e2f2973`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-e2f2973).
>
> **Previous Baseline (`0.1.6`)**: **Tri-Vendor Native Upscaling / Frame Gen / Low Latency + 119 Clean-Room HLSL & Offline Compiler Leap + 5 Major Visual/Hardware/Stability Root Fixes (`0.1.1–0.1.5a` users skip ~290 GB Steps 1–5; only Steps 6–8 run)** — (1) **Tri-Vendor Upscaling, Frame Generation & Low Latency**: bundles official signed **Intel XeSS 3 SDK v3.0.2** (`libxess.dll` / `libxess_fg.dll` / `libxell.dll`, cross-vendor AMD/NVIDIA/Intel), **AMD FidelityFX SDK v2.4.0** (FSR 4.1.2 / FG 4.0.2) + **AMD Radeon Anti-Lag 2.0**, and **NVIDIA Streamline v2.14.16** (DLSS / DLSS-G / Reflex), all `WinVerifyTrust`-verified and wired into the native Graphics Settings UI; (2) **Deep GPU & CPU Native Optimization**: native D3D12 `CreateConstantBufferView` + `cbufferLoadLegacy`, **119 active Clean-Room HLSL shaders** (+12 `nv_cs` shadow/material/cascade/irradiance shaders + low-VGPR foliage/grass/trunk MS), offline compiler BoolOp DAG (`-1.91M` DXIL insts) + Mesh output hoist + empty-edge diamond fold + FTZ `-0.0` + `lane_pairs` batching, plus `x86-64-v3` codegen & native `WaitOnAddress` `sysDependency`; (3) **5 Root-Cause Fixes & Mod Host**: fixed 146 console Wave32 PS (`PS_*_Eight*` blue tarp) `y % 8` 4-frame stripe flicker on AMD Wave64 hosts (`v_mbcnt_lo(-1, b)` preserves full host lane index); fixed non-ReBAR (`Resizable BAR = OFF`) `StagedDefault` `0x887A0007` race & cross-queue deadlock (RX 9070 `GTA6_TEST_NO_REBAR=1`: `67.62 fps`, `0` errors); fixed low-FPS & high-speed bike `StrandMeshHair` flicker/flip; added native VISE core lifecycle host & native hold-`R` vehicle lockpick/key cloner; (4) **Full Gate & Clean First-Run Benchmarks**: unit tests `pe_relinker 49/49`, `gta6_platform 147/147`, `gta6_native 213/213`, `gfx10_dxil 288/288`, launcher `443/443` + hidden-desktop `4/4` PASS; `25,906/25,906` dual-wave DXIL validated (`0` errors); `bridge_guard = 0` bridge markers; WARP 75s Debug+GBV (incl. `NoReBAR`) `0` errors; RX 9070 clean Step 8 (`96,581/96,581 failed=0, PASS_FAST`) -> clean first-run 1440p 1:1 Series X `downtown_night_rain` **`18.86 ms / 53.03 fps`** (`1% low 23.32 ms`, `>33.3 ms = 0`), `downtown_night_ave` **`19.83 ms / 50.43 fps`**, `mark_002` **`14.84 ms / 67.37 fps`**, all with `cold_compile = 0 / load_miss = 0 / fg_disk_hit = 0`; new GPL-3.0 tag [`shader-compiler-e2f2973`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-e2f2973).
>
> **Open-Source Release (GNU GPL v3.0)**: The **core native runtime source (`runtime/native/`, `runtime/platform/`) and full offline toolchain (`tools/pe_relinker/`, `tools/rpf9_cooker/`, `tools/bink_cooker/`, `tools/pso_prewarm/`, `tools/shader_compiler/`, `tools/arch_guard/`, etc.) are now open-source under GNU GPL v3.0**. Anyone can inspect the code, run `bridge_guard.py`, and build directly from source to independently verify our zero-forwarding, zero-translation native D3D12 architecture.
> - GitHub: https://github.com/Native-Game-S/Snap
> - GTA HUB Mirror: https://git.gtahub.st/doomsday-native/Snap
> - **Zero Game Assets**: This repository contains ONLY original source code and documentation — no original game binaries, copyrighted assets, keys, or cooked data.
>
> **Notice**: This project is not affiliated with Rockstar Games or Take-Two Interactive and contains **no original game files, copyrighted game assets, or keys**; users must supply their own legally owned Xbox Series original files (version `1.0.2.1`). This repository is for interoperability research and a homegrown port.



This is the complete open-source repository for `Snap` (a native Windows / D3D12 port of the Xbox Series edition). It contains four parts:

1. **Core Native Runtime Source** ([`runtime/native/`](runtime/native/), [`runtime/platform/`](runtime/platform/), **GNU GPL v3.0**): native D3D12 graphics/memory/sync/DXR backend (`snap_native.dll`) and Windows platform services (`snap_platform.dll`: audio/XMA2/Opus, native Raw Input KBM, DirectStorage, saves, video).
2. **Offline Cooking, Relinking & Audit Toolchain** ([`tools/`](tools/), **GNU GPL v3.0**): build-time PE relinker `pe_relinker`, asset/texture cooker `rpf9_cooker`, D3D12 hardware video cooker `bink_cooker`, offline GFX10.3 → SM 6.6 DXIL shader compiler `shader_compiler` (`gfx10_dxil`), PSO prewarmer `pso_prewarm`, architecture guard `arch_guard/bridge_guard.py`, and GPU healthcheck `gpu_healthcheck`.
3. **Launcher UI Shell** ([`tools/installer/`](tools/installer/), **MIT License**): single-EXE WPF installer/launcher UI, hardware/storage checks, auto-updater, and standalone regression tests.
4. **Native Architecture & Audit Documentation** ([`docs/`](docs/), **GNU GPL v3.0**): `ABI_BOUNDARY.md`, `BRIDGE_INVENTORY.md`, `OPEN_SOURCE_AUDIT.md`, and subsystem design reports.

> **License Boundary**: Core runtime libraries, offline tools, docs, and scripts are licensed under **GNU GPL v3.0** (see [`COPYING`](COPYING) and [`LICENSE`](LICENSE)). The WPF launcher UI shell (`tools/installer/`) remains **MIT-licensed**. Third-party permissive notices and Microsoft redistributables (included only in binary Releases, not committed as binaries in this source repository) are documented in [`THIRD_PARTY_NOTICES.txt`](THIRD_PARTY_NOTICES.txt).
>
> **Asset & Copyright Disclaimer**: Neither this repository nor any GitHub Release package contains **any original game files, copyrighted game assets, cryptographic keys, or pre-translated assets**. Users must supply their own legally obtained Xbox Series original files (version `1.0.2.1`).

---

## Showcase (native PC quality, beyond console presets)

- All in-game captures below are **native PC renders at 2560×1440 on an AMD RX 9070 16 GB**, tuned per item in the native Graphics Settings UI (including PC-exclusive options beyond console presets: Far Heightmap Shadows `0–100`, Anisotropic Filtering `16×`, Ray-Traced Local Shadows, Ray-Traced Sun Shadows `8 RPP`, and AMD FSR 4 upscaling / frame generation); the top bar is the built-in performance OSD.
- The in-game Graphics Settings UI exposes **87 individually tunable settings**; items marked "Requires restart" take effect on the next launch.
- These screenshots are provided solely to demonstrate native PC rendering and settings; this repository still contains **zero original game files, copyrighted assets, or keys**.

### In-Game Captures (2560×1440, 0.0.18)

![In-game capture — Wooden deck & character (2560×1440, OSD 48 fps, GPU 99%)](docs/media/showcase/ingame_1440p_deck.webp)

![In-game capture — Waterfront house & palms (2560×1440, OSD 43 fps)](docs/media/showcase/ingame_1440p_waterfront.webp)

![In-game capture — Gravel road & pickup truck (2560×1440, OSD 58 fps)](docs/media/showcase/ingame_1440p_gravel.webp)

### In-Game Graphics Settings UI (87 Per-Item Controls, 0.0.18)

![Graphics settings — Upscaling (detected AMD FSR 4 4.1.2) / Render Scale / Frame Generation / Anti-Aliasing Quality](docs/media/showcase/settings_upscale_framegen.webp)

![Graphics settings — RT Sun Shadows (High 8 RPP) / RT Local Shadows (High) / RT Geometry Detail](docs/media/showcase/settings_rt_local_shadows.webp)

![Graphics settings — Far Heightmap Shadows 100 / Screen-Space Contact Shadows / Grass Shadows / Alpha Shadows](docs/media/showcase/settings_far_height_shadows.webp)

---

## Release Notes (`0.1.6a`)

### Snap 0.1.6a Hotfix (Opt-in "GPU Crash Diagnostics" Toggle in `SnapLauncher.exe` for `0xDEAD6900` / GPU Hang Forensics; `0.1.6` Skips Steps 1–6 & 8, ~2s Step 7 Only)

- **Added "GPU Crash Diagnostics (Troubleshoot)" Toggle in Config & Hardware** (default OFF, zero steady-state overhead; persisted as `crash_diag_mode=0|1` in `launcher_prefs.txt`, also supports `--crash-diag` CLI flag and live ZH/EN switching):
  - When enabled for gameplay, automatically sets `GTA6_DIAG_HANG=1` (GPU `WriteBufferImmediate` breadcrumbs), `GTA6_DIAG_SYNC_RING=1` (cross-queue fence ring), `GTA6_DRED=1` (DRED auto-breadcrumbs & page fault), and `GTA6_TDR_WAIT_MS=12000` (12s TDR wait), while keeping `GTA6_D3D12_DEBUG=0`;
  - Step 8 `--prewarm-pso` and standalone selfcheck remain strictly isolated (`0`) so PSO prewarm and driver caches are never affected;
  - When reproducing `0xDEAD6900` or GPU hangs, turn this toggle ON, reproduce once, click **Export Logs** to send the full forensic archive, then turn it back OFF.
- **Upgrade Path & GPL-3.0 Source Tag**:
  - `106/112` package entries are byte-identical to `0.1.6` (`rpf9_cooker.exe`, `bink_cooker.exe`, `shader_compiler.exe`, `snap_native.dll`, `shaders_src/*`, `gfx_pso_manifest.tsv.gz` unchanged); `0.1.6` users click **Check Updates** to skip Steps 1–6 & Step 8 and run only ~2s Step 7 relink;
  - Reuses GPL-3.0 shader compiler source tag **[`shader-compiler-e2f2973`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-e2f2973)**.

### Previous Release Summary (`0.1.6`)

### Snap 0.1.6 Major Release (Tri-Vendor Upscaling/FG/Latency + 119 Clean-Room HLSL & Offline Compiler Leap + 5 Major Visual/NoReBAR/Hair Root Fixes; `0.1.1–0.1.5a` Skips ~290 GB Steps 1–5)

- **Tri-Vendor Native Upscaling, Frame Generation & Low Latency (AMD / NVIDIA / Intel)**:
  - Bundles official signed **Intel XeSS 3 SDK v3.0.2** (`libxess.dll`, `libxess_fg.dll`, `libxell.dll`), bringing native XeSS Super Resolution, XeSS Frame Generation, and XeLL Low Latency across AMD, NVIDIA, and Intel GPUs;
  - Upgrades **AMD FidelityFX SDK v2.4.0** (FSR 4.1.2 / FSR 3.1 + FG 4.0.2) and adds **AMD Radeon Anti-Lag 2.0** (on-demand direct query into `amdxc64.dll`, zero extra DLLs), alongside **NVIDIA Streamline v2.14.16** (DLSS / DLSS-G / Reflex, credited to **ENiGMiST4X**);
  - All vendor redistributables are `WinVerifyTrust` Authenticode-verified on load and exposed directly in the native Graphics Settings UI and real-time OSD.
- **Deep GPU & CPU Native Optimization (119 Clean-Room HLSL Shaders + Offline Compiler Upgrades)**:
  - **Native D3D12 CBV Path**: implements `CreateConstantBufferView` + DXIL `cbufferLoadLegacy`;
  - **119 Active Clean-Room HLSL Shaders**: adds 12 `nv_cs` compute shaders (`CS_GenerateMaterialMasks`, `CS_GenerateShadowMasks`, 8 `CS_ShadowRenderTiledCascades`, `CS_IrradianceCache_ShadeCopy`), rewrites low-VGPR sequential foliage/grass/trunk/shadow Mesh Shaders, and optimizes RTGI, TAA2, and volumetric clouds;
  - **Offline GFX10 → DXIL Compiler Upgrades** (new GPL-3.0 tag [`shader-compiler-e2f2973`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-e2f2973)): BoolOp DAG emission (`-1.91M` DXIL instructions), Mesh output hoist & live-range shrink, empty-edge diamond fold, FTZ `-0.0` elimination, `lane_pairs` memory batching, and Wave32 UNORM/SNORM optimizations;
  - **Native CPU Optimizations**: enables `x86-64-v3` codegen, native `WaitOnAddress` `sysDependency` backend, root-state deduplication, Job1 chunked prefetch, audio pool fusion, and Core 0 reclaim on `<=12T` CPUs.
- **5 Major Visual, Hardware & Stability Root-Cause Fixes**:
  - **Fixed AMD Wave64 `y % 8` 4-Frame Stripe Flicker on Blue Tarps / 146 Wave32 PS Shaders**: fixed `gfx10_dxil` clamping standalone console Wave32 `v_mbcnt_lo_u32_b32(-1, b)` to `UMin(lane, 32)` on Wave64 hosts; verified `0` stripes & `0` flicker frame-by-frame on RX 9070 High & Medium;
  - **Fixed Non-ReBAR (`Resizable BAR = OFF`) `0x887A0007` Race & Cross-Queue Deadlock**: restricted `StagedDefault` backward GPU waits strictly to closed `Present` epochs and shader reader queues; verified `ExitCode=0`, `0` D3D12 errors on both WARP Debug+GBV and RX 9070 (`GTA6_TEST_NO_REBAR=1`, `67.62 fps`);
  - **Fixed Male Protagonist `StrandMeshHair` Disappearance / Flip**: resolved both low-FPS (`<28 fps`) single-frame disappearance and high-speed bike Galilean dt flip (3 EXE patches + `k=1` hair step);
  - **KBM, Quality Presets & Native VISE Host**: native hold-`R` vehicle lockpick & key cloner (separated from `F` smash window); aligned 16 Series X quality fallback defaults & fixed Expert SLOD2/3/4 UI clamp; added native VISE core lifecycle host (`vise_core_bootstrap`/`shutdown` with SEH isolation);
  - **Cold PSO Debt Closure & Heavy Open-World Benchmarks**: merged all captured cold PSOs (rainstorm +22, NoReBAR +32, hair +60, `mark_002` +19; `106,739` manifest rows; built-in hot-sets `4,913` / `3,824`) and replaced the legacy wall-facing `city_center` scene with 4 heavy open-world benchmarks.
- **Verification & Real-GPU Benchmarks (1440p 1:1 Native, Series X Highest Quality)**:
  - Unit tests: `pe_relinker 49/49`, `gta6_platform 147/147`, `gta6_native 213/213`, `gfx10_dxil 288/288`, launcher regression `443/443` + hidden-desktop `4/4` PASS; `25,906/25,906` dual-wave DXIL validated (`0` errors); `bridge_guard = 0` bridge markers (`200,197` lines);
  - WARP 75s Debug+GBV (including `GTA6_TEST_NO_REBAR=1`): `0` D3D12 errors/warnings;
  - RX 9070 clean Step 8 (`96,581/96,581 failed=0`, `PASS_FAST 60/60`) -> clean first-run:
    - Heavy rainstorm `downtown_night_rain` (32s steady): **`18.86 ms/f (53.03 fps)`**, `1% low = 23.32 ms (42.89 fps)`, `>33.3 ms = 0`, `cold_compile = 0 / load_miss = 0 / fg_disk_hit = 0`;
    - Heavy avenue `downtown_night_ave` (32s steady): **`19.83 ms/f (50.43 fps)`**, `1% low = 27.86 ms (35.89 fps)`, `>33.3 ms = 0`;
    - `mark_002` High: **`14.84 ms/f (67.37 fps)`** (`NoReBAR=1`: `14.79 ms / 67.62 fps`), `cold_compile = 0 / load_miss = 0 / fg_disk_hit = 0`.
- **Upgrade Path & GPL-3.0 Source Tag**:
  - **`0.1.1–0.1.5a` users**: registered canonical hashes for `0.1.6` `x86-64-v3` `rpf9_cooker.exe`/`bink_cooker.exe` so existing installs **automatically skip ~290 GB Steps 1–5** and only run Steps 6–8; `0.1.5`/`0.1.5a` users can click **Check Updates** in `SnapLauncher.exe` to upgrade in place;
  - Standalone GPL-3.0 `tools/shader_compiler.exe` (`4,691,456 B`, `SHA-256 = C69DF0C380B8529AF6E128549BD2D6C6B9C5A9EAEA9AD5870CD00DA5C9BA519B`) corresponds byte-for-byte to tag **[`shader-compiler-e2f2973`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-e2f2973)**.

### Previous Release Summary (`0.1.5a`)

### Snap 0.1.5a Hotfix (Isolated Save Vault + Seamless `0.1.0–0.1.4c` User Inheritance + Save-Loss Fixes; `0.1.5` Skips Steps 1–8)

- **Isolated Save Vault (`%UserProfile%\Saved Games\Snap\SaveVault\`)**:
  - Stores verified save snapshots completely outside `build\`, `assets\`, and the launcher folder so reinstalls or `build\` rebuilds never wipe player saves;
  - Adds **04 // SAVE VAULT** to the Config right column (`Backup`, `Restore`, `Open Folder`, and default-ON `Auto-backup saves after game exit`):
    - **Manual backups** are kept forever with per-file SHA-256 `manifest.json` verification (automatically ignoring transient `.tmp_*` files);
    - **Post-exit auto-backups** deduplicate by content fingerprint and keep the latest 10 rolling snapshots;
    - **Transactional Restore Modal**: verifies full ZIP SHA-256 & blocks Zip-Slip BEFORE touching live saves → creates mandatory `auto_prerestore_*` safety backup → stages & re-verifies on disk → atomic same-volume swap with automatic rollback and startup crash recovery;
    - Supports importing external backup `.zip` files or legacy folders at any nesting level (`<old_out>`, `build`, `saves`, or `xgamesave`).
- **Fixed 3 Root Causes of Save Loss & Seamless Legacy `0.1.0–0.1.4c` Inheritance**:
  - **Pre-Cleanup Save Protection**: choosing `[Yes]` on the duplicate cooked folder dialog now backs up old `build\saves\` into Save Vault and migrates them into an empty new `build\saves\` BEFORE cleaning the old folder (aborting cleanup if protection fails);
  - **One-Time Silent Read-Only Config Inheritance**: both the launcher (`last_output.txt`, `last_source.txt`, `launcher_prefs.txt`, UI language) and Rust runtime (`settings.json`, `kbm_config.json`, `mods_state.json`) automatically inherit existing `0.1.0–0.1.4c` `%LocalAppData%` configs on first run without modifying legacy files or overwriting existing `Snap` configs;
  - **Stronger Auto-Detection & Home Recovery Hint**: expanded cooked-dir auto-detect to `depth <= 3` / `1200ms` (recognizing legacy binaries) and added a non-intrusive Home-stage 1-click recovery bar whenever `build\saves\` is empty and the Vault has snapshots.
- **Verification & Upgrade Path**:
  - `gta6_native` `193/193`, `gta6_platform` `141/141`, launcher regression `441/441` (`/warnaserror+`, zero leaks), hidden-desktop `4/4` PASS; `bridge_guard = 0` bridge markers;
  - **`0.1.5` users**: click **Check Updates** in `SnapLauncher.exe` for an instant in-place upgrade — **Steps 1–8 are all skipped** and updated runtime DLLs sync automatically on launch;
  - **`0.1.0–0.1.4c` users**: extract `snap-0.1.5a.zip` and launch `SnapLauncher.exe` — your old cooked directory and settings inherit automatically, skipping ~290 GB Steps 1–5;
  - `tools/shader_compiler.exe` (`4,435,968 B`, `SHA-256 = 553E587BE35DFB1474A1AF75137FFE6DD53E81F3298D4D9B6E60F02D3CBE9AB6`) is byte-identical to `0.1.5` and reuses GPL-3.0 tag [`shader-compiler-bb08888`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bb08888).

### Previous Release Summary (`0.1.5`)

### Snap 0.1.5 Major Release (Full Rename to Snap + Unified Gauntlet Launcher with Breathing Glow & Shatter Particle FX + 73 Clean-Room HLSL 0-RED Optimization)

- **Full Project Rebrand to Snap**:
  - Renamed GitHub repository to [`Native-Game-S/Snap`](https://github.com/Native-Game-S/Snap) and GTA HUB mirror to [`Snap`](https://git.gtahub.st/doomsday-native/Snap);
  - Standardized all binaries, runtime libraries, Mod SDK headers, and user data folders to `SnapLauncher.exe`, `snap.exe`, `snap_native.dll`, `snap_platform.dll`, and `mods_sdk/snap_mod_api.h`;
  - **Upgrade Notice for `0.1.1–0.1.4c` Users**: Because all executable and DLL filenames changed to Snap, please download and extract `snap-0.1.5.zip` directly (instead of using the legacy launcher's in-app updater) and select your existing cooked folder — `SnapLauncher.exe` automatically skips ~290 GB Steps 1–5 (RPF9/TTPF/G6RG/video) and only runs Step 6 (shaders), Step 7 (`snap.exe` relink), and Step 8 (incremental PSO refresh).
- **Redesigned Gauntlet Launcher, 5.2s Idle Breathing Glow & 60fps Shatter Particle FX**:
  - Unified static golden gauntlet icon (`snap.ico` / `snap_icon_128.png` / `snap_hand.png`) paired with a dead-center `196×196` circular `SNAP` main button using the exact same hand across an Obsidian × Titanium Gold × Cosmic Violet UI;
  - Added a 5-layer synchronized 5.2s idle breathing glow (outer corona, inner halo, dual ambient glow, concentric medallion pulse, fingertip star-flare) that automatically pauses when inactive or busy for 0% idle CPU;
  - Clicking the center `SNAP` button triggers a hardware-composited 60fps **340-particle shatter & cosmic-dust disintegration effect** (`SnapDisintegrationFx.cs`); verified with `394/394` launcher regression tests and `4/4` hidden-desktop smoke checks.
- **All 73 Clean-Room HLSL Shaders Optimized to 0-RED Ceiling**:
  - Optimized all 14 `rtdirectionalshadows` HLSL shaders to 14/14 RDNA4 max occupancy and fixed temporal denoise radius scaling;
  - Eliminated all `13/146` RGA `gfx1201` RED items across 6 HLSL sources (`0 RED / 0 Scratch / 0 .rodata / 0 Errors`), tagging all 73 active shaders in `shaders_src/manifest.toml` and [`docs/native/HLSL_73_OPTIMIZATION_LEDGER.md`](docs/native/HLSL_73_OPTIMIZATION_LEDGER.md) (`69` `ceiling_sealed`, `4` GI `minor_headroom`);
  - **Verification**: RX 9070 1440p 1:1 `city_center` 30s A/B reduced covered pass GPU time from `3.597 ms/f` to `3.162 ms/f` (**`-0.435 ms/f`, `-12.1%`**); Wave32 WARP 75s Debug+GBV `0` errors; RX 9070 clean Step 8 (`96,507/96,507 failed=0`) + clean first-launch `city_center` 30s `16.29 ms / 61.39 fps` (`1% low 26.05 ms`, `fg_fresh_pso = 0`, `cold_compile = 0`, `fg_disk_hit = 0`, `d3d12_errors = 0`); `bridge_guard` = `189,154` lines, `0` bridge markers.
- **GPL-3.0 Tag Reuse & Attribution**:
  - `tools/shader_compiler.exe` (`4,435,968 B`, `SHA-256 = 553E587BE35DFB1474A1AF75137FFE6DD53E81F3298D4D9B6E60F02D3CBE9AB6`) is byte-identical to `0.1.4b`/`0.1.4c` and reuses GPL-3.0 tag [`shader-compiler-bb08888`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bb08888);
  - Native NVIDIA DLSS / DLAA / DLSS-G / Reflex integration credited to **ENiGMiST4X** (PR `#7`).

### Previous Release Summary (`0.1.4c`)

### Snap 0.1.4c Minor Release (14 Clean-Room HLSL `rtdirectionalshadows` Shaders Fixing Missing Alpha-Cutout Metal Pole/Fence RT Shadows; 73 Active HLSL Shaders, Skips Steps 1–5 & 7)

- **Clean-Room HLSL Rewrite of All 14 Non-Opaque `rtdirectionalshadows` Compute Shaders (Zero Patches, Zero Runtime Bridges)**:
  - Root Cause: All 14 non-opaque original Xbox `rtdirectionalshadows` compute shaders in `shaders.rpf` only evaluated planar tree cards (`w1 & 0x20`) and foliage (`(w0 & 7) == 3`) inside `RayQuery::Proceed()`, silently discarding all `w0 & 0x100` (`cls=0`) meshlet alpha-cutout candidates (3,509 / 3,514 live cutout materials, including perforated U-channel street sign poles, chain-link fences, and railings). Enabling `rt_directional_shadows >= 1` therefore caused sign boards to cast shadows while their metal poles cast zero shadow.
  - Fix: Authored clean-room HLSL sources in `shaders_src/l1_cs/rtdirectionalshadows/{rtdir_common.hlsli, cs_rt_shadow_trace_hq.hlsl, cs_rt_distant_shadow_trace.hlsl}` covering all 14 shaders (10 near/mid `_Tiled` & `_0c84` HQ variants + 4 distant / `LeakPlug` / `TemporalUpsample4X` variants; active source-compiled shaders **`59 -> 73`**), evaluating true per-triangle barycentric UV (`R32G32F`/`SNORM16x2`) + diffuse alpha-cutout via `NonUniformResourceIndex` bindless meshlet buffers. Compiled offline for Wave64 & Wave32 with `0` errors / `0` warnings and full `dxil.dll` + ABI guard validation.
  - Verification: Wave32 WARP 75s Debug+GBV (`rt_dir=1`) `ExitCode = 0`, `D3D12_DEBUG = 0`; RX 9070 1440p `rt_dir=1` & `pc_ultra_rt (rt_dir=3)` visually verified crisp, continuous pole shadows with natural penumbra and zero self-shadowing/foliage/character artifacts (`0.828 ms/f` total RT shadow trace vs `0.746 ms/f` baseline, `+0.082 ms/f`); `city_center` 30s Series X default steady-state `15.44 ms / 64.78 fps`; fixed regression frame visually verified with zero regression.
- **Built-In PSO Hot-Set Compliance (Zero Cold Compiles on Clean First Launch)**:
  - Added all 14 `rtdirectionalshadows` `orig_key_hi64` (`+10 -> 1,829`) and new `comp_prog_hash` (`+14 -> 4,730`) values to `runtime/native/src/pso_heavy_keys.rs`.
  - Clean Step 8 (`--prewarm-pso --fresh`, `96,507/96,507 failed=0`, `hot_cs_dks = 1,752`, `PASS_FAST 60/60`) followed by clean first-launch `rt_dir=1` and `city_center` confirmed `fg_fresh_pso = 0`, `cold_compile = 0`, `fg load_miss = 0`, `fg_disk_hit = 0`, and `0` PSO `>50 ms` stutter frames.
- **Fast Incremental Upgrade & GPL Tag Reuse**:
  - `tools/shader_compiler.exe`, `tools/rpf9_cooker.exe`, `tools/bink_cooker.exe`, and `tools/pe_relinker.exe` are byte-identical to `0.1.4b` (reusing GPL-3.0 tag [`shader-compiler-bb08888`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bb08888)). Existing `0.1.1–0.1.4b` installs automatically skip Steps 1–5 (~290 GB) and Step 7, running only Step 6 (shaders) and Step 8 (incremental recompile of the 14 changed PSOs).

### Previous Release Summary (`0.1.4b`)

### Snap 0.1.4b Hotfix (Offline Fix for NVIDIA RTX 50-Series Blackwell Step 8 `0x8007000E` on `weatherParticle:CS_BeginUpdate`; Skips Steps 1–5 & Recompiles Only 1 PSO in Step 8)

- **Offline Shader-Compiler Fix for RTX 50-Series Blackwell `E_OUTOFMEMORY (0x8007000E)` (GH #6-B, new GPL-3.0 tag [`shader-compiler-bb08888`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bb08888))**:
  - Root Cause: Native Windows NVIDIA Blackwell drivers (`617.42–621.40`, RTX 5070 Desktop & Laptop) deterministically reject LDS (`addrspace(3)`) `atomicrmw sub` and `atomicrmw add` with a runtime negated operand (`0 - x`, `x * -1`, `~x + 1`) with bogus `E_OUTOFMEMORY (0x8007000E)`. Across all 25,906 shaders in the game, only `weatherParticle:CS_BeginUpdate_f7374ac1_Wrapped` (`c0c9e96653b0afb17ad779731d444bf3`) hits this pattern.
  - Fix: Added a generic IR-pattern rewrite in `tools/shader_compiler/gfx10_dxil/src/emit/bitcode/opt.rs` & `shader.rs` (no shader-hash allowlist, no vendor branch) lowering LDS `atomicrmw sub` / negated-operand `atomicrmw add` to a lock-free `cmpxchg` loop (`sub i32 %old, %x`), folding constant `atomicrmw sub k` to `atomicrmw add -k`, and fixing the `pred::IUGE` integer predicate in `lower.rs` (`lds_float_min_max`).
  - Verification: Dual-wave 25,906-shader byte-for-byte diff confirms **only 1 shader changes** (`25,905/25,906` unchanged, `0` `dxil.dll` errors). Verified via 64-thread multi-wave CAS tests on WARP + RX 9070 (`3/3 PASS`), Wave32 WARP 75s Debug+GBV (`D3D12_DEBUG = 0`), and RX 9070 Clean Step 8 (`96,507/96,507 failed=0`) + 1440p 1:1 `city_center` 30s steady-state (`15.01 ms / 66.63 fps`, `fg_fresh_pso = 0`, `d3d12_errors = 0`).
  - **Blackwell Confirmation Needed**: We do not have an RTX 50-series GPU locally — RTX 5070 / 5080 / 5090 players, please confirm Step 8 completes `96,506/96,506` (`failed=0`)!
- **Fast Incremental Upgrade**:
  - Existing `0.1.1–0.1.4a` installs automatically skip Steps 1–5 (~290 GB), run Step 6 (shaders), and incrementally recompile only that 1 changed PSO in Step 8.

### Previous Release Summary (`0.1.4a`)

### Snap 0.1.4a Mandatory Hotfix (Fixes `0.1.4` Launcher Worker-Thread Crash + Full `0.1.4` Native Release)

- **Urgent Mandatory Hotfix (`0.1.4a` supersedes pulled `0.1.4`)**:
  - Fixed a 100% crash in `0.1.4` when clicking **Start Convert / Upgrade**, caused by the background worker thread accessing a WPF textbox directly (`Dispatcher.VerifyAccess` `InvalidOperationException`). Broken `0.1.4` releases have been pulled across all mirrors — anyone who downloaded `0.1.4` must click **Check Updates** in the launcher or re-download `0.1.4a` immediately.

- **Zero Runtime Bridge Milestone (`R2-07` Removed — Bridge Markers `5 -> 0`, R2 Remaining `1 -> 0`)**:
  - Removed the last remaining runtime bridge (`DepthUavBlitter` / `DepthCompanion` / `InternalDsvHeap`), replaced with build-time offline stripping of `T1_DEPTH_UAV` writes + native SM 6.6 `PS_T1MaterialDepth` writing straight to native DSV, with unconditional `assert_no_dsv_uav` enforcement.
- **59 Active Clean-Room HLSL Shaders (Wave64 + Wave32 Enabled)**:
  - Enabled 25 GBuffer material PS (`nv_gbuf_clean25`, RX 9070 `-0.56 ms/f`) and 9 deferred tiled lighting `TL_PS_*` (`nv_lighting`, RX 9070 `-0.33 to -0.34 ms/f`) clean-room HLSL shaders (**59 active total**, zero runtime bridges);
  - Native 2560×1440 1:1 Series X default on RX 9070 (`city_center` 30s steady-state): **`15.16 ms / 65.98 fps`** (median `14.99 ms`, 1% low `24.57 ms`, `>33.3 ms = 0`, `fg_fresh_pso = 0`, `cold_compile = 0`, `d3d12_errors = 0`);
  - Wave32 passed WARP 75s Debug+GBV (`D3D12_DEBUG = 0`, `DESC_UNALIGNED = 0`) and single-shader verification; full-game RTX 4060 Ti A/B is still pending — NVIDIA feedback via F9 is welcome.
- **Player Disk Footprint Reduction & Opt-In NTFS Read-Only Source Reuse (~57.50 GiB Saved on New Installs)**:
  - Added low-peak serialized install mode and zero-write two-option disk space preview;
  - Added opt-in **NTFS Read-Only Source Reuse** (default OFF, new installs only, same & cross-volume NTFS, SSD source recommended): mounts the 14 unmodified original RPF9 archives directly via build-time static Win32 IAT rewiring (22 read-only callsites, 0 runtime hooks), reducing PC output from ~291.19 GiB to ~233.69 GiB while keeping the source permanently read-only and untouched (zero writes, zero hardlinks/symlinks), with one-click revert to an independent copy anytime in Settings.
- **Display, Visual, KBM & First-Launch PSO Fixes**:
  - Fixed non-16:9 (16:10 / 21:9 ultrawide) display mode enumeration and aspect-ratio mismatch;
  - Added deferred screen-space SpecularAA and distant static-line stabilization to reduce specular shimmer on distant geometry and vehicles;
  - Fixed KBM right-click aim mistakenly triggering cover (restored to `Q` with lossless config migration) and kick-door `R` not responding;
  - Added 2 S04 driving cold mesh PSOs to the shipped manifest (`106,698` rows) and expanded built-in hot seeds (RTX 4060 Ti clean first-launch driving `cold_compile = 0`, foreground wait max `44.41 ms -> 8.76 ms`).
- **Incremental Upgrade (Skips ~290 GB Steps 1–5)**:
  - Existing `0.1.1–0.1.3b` installs automatically skip large RPF9s, all 57 `.ttpf` packs, and all 789 movies (Steps 1–5), running only Step 6 (shaders), Step 7 (EXE relink), and Step 8 (PSO prewarm).

### Previous Release Summary (`0.1.3b`)

### Snap 0.1.3b Hotfix (Auto-Update Off, Manual Check & Update Restored + Stale Cleanup & Duplicate ~290 GB Guard, Zero-Recook Upgrade from `0.1.3` / `0.1.3a`)

- **Auto-Update Disabled, Manual Update Restored**:
  - Launcher never checks or downloads updates automatically on startup (hides the auto-update toggle and ignores legacy `auto_update=1` settings);
  - Restored the top-bar **Check Updates** pill and Config-tab **Check Updates** / **Restart to Update** buttons with SHA-256 verification, two-phase atomic replacement, and rollback backup so users can still update the launcher manually whenever they choose.
- **Full `0.1.3a` Stale Cleanup & Duplicate ~290 GB Guard Preserved**:
  - Auto-detects and reuses existing (including partial/interrupted) cooked folders on sibling/local drives; prompts before converting into an empty folder to clean the old install (**strictly preserving `build\saves\` and `build\playtests\`**) or switch to it;
  - Automatically cleans leftover `*.pc_tmp / *.v2_tmp / *.v2_bak / *.copy_tmp / *.tmp`, `build\tools_tmp`, and obsolete caches, and deletes obsolete targets before recooking in Steps 2–8.
- **Zero-Recook Upgrade from `0.1.3` / `0.1.3a`**:
  - Updates only `SnapLauncher.exe`; existing `0.1.3` / `0.1.3a` installs automatically skip all Steps 1–8 and can launch directly.

### Previous Release Summary (`0.1.3a`)

### Snap 0.1.3a Urgent Hotfix (Auto-Update Removed + Old/Temp File Cleanup & Duplicate ~290 GB Guard, Zero-Recook Upgrade from `0.1.3`)

- **Removed Launcher Online Auto-Update**:
  - Disabled startup and interactive update checks, hid the auto-update toggle, top-bar update pill, and check/restart-update buttons, and automatically cleans up leftover `update\` directories on launch; please download future releases manually from Releases.
- **Prevented Duplicate ~290 GB Cooked Installs Filling Disks**:
  - Expanded existing cooked-install detection to recognize both complete and interrupted/partial installs, automatically linking existing sibling/local-drive cooked installs instead of silently creating a 2nd 290 GB copy;
  - If targeting a new empty folder while another cooked install exists on disk, prompts before conversion (prior to the free-space gate) to either **clean the old cooked install and continue** (**strictly preserving `build\saves\` and `build\playtests\`**) or **switch to the existing folder**.
- **Automatic Stale File Cleanup & Delete-Before-Recook**:
  - Automatically cleans leftover `*.pc_tmp / *.v2_tmp / *.v2_bak / *.copy_tmp / *.tmp`, `build\tools_tmp`, obsolete legacy binaries, and outdated/wrong-wave PSO caches on folder selection, before conversion, and on completion/cancel;
  - Deletes obsolete target files before rewriting in Steps 2 / 3 / 4 / 6 / 7 / 8 so re-cooking never needs 2× peak disk space.
- **Zero-Recook Upgrade from `0.1.3`**:
  - Updates only `SnapLauncher.exe`; existing `0.1.3` installs automatically skip all Steps 1–8 and can launch directly.

### Previous Release Summary (`0.1.3`)

### Snap 0.1.3 Update (Native NVIDIA DLSS/DLAA/DLSS-G/Reflex + Distant Tree & VRAM-Pressure Fixes + Car-Paint/`GI=3` Fixes + 24 Clean-Room HLSL Shaders + Streaming I/O)

- **Native NVIDIA DLSS / DLAA / DLSS-G Frame Generation & Reflex (Primary Contributor: [@ENiGMiST4X](https://github.com/ENiGMiST4X), PR [#7](https://github.com/Native-Game-S/Snap/pull/7))**:
  - Special thanks to [@ENiGMiST4X](https://github.com/ENiGMiST4X) for the NVIDIA DLSS / DLAA / DLSS-G / Reflex implementation (`Co-authored-by: ENiGMiST4X <365728740+ENiGMiST4X@users.noreply.github.com>`), which we adapted and integrated into the native Graphics settings UI;
  - Bundles official NVIDIA Streamline v2.14.16 runtime (8 DLLs + 4 upstream license notices, synced automatically to `assets/streamline/`), exposing DLSS/DLAA, DLSS Preset, DLSS Frame Generation (with multiplier), and Reflex directly in the native Graphics Settings tab; fixes live DLSS-off in-flight frame race;
  - Non-NVIDIA GPUs (AMD/Intel) hide NVIDIA-only controls cleanly while keeping native AMD FSR 4 / FSR 3.1 and Frame Generation intact.
- **Root-Cause Fixes for Distant Tree Pop-Out & High-VRAM-Pressure FPS Drops**:
  - Natively synchronizes `tree_quality=2/3` distant 3D tree cull & streaming outer distance (9 build-time EXE patches), eliminating Imposter → 3D handoff disappearances;
  - Decouples VRAM pressure from host-RAM pressure and fixes pagefile classification so `CRITICAL` VRAM pressure no longer wipes host-RAM warm caches or PSO LRU; fixes main-thread preset-switch `RequestDeviceReset` crash and settings rollback.
- **Car-Paint Flicker & `GI=3` Water Fixes (Player Feedback Requested)**:
  - Offline shader compiler fixes DXR & helper-lane car-paint flicker (new GPL-3.0 tag `shader-compiler-249288f`) alongside `GI=3` full-res water reflection & double-free fixes;
  - **`GI=3` Testing Notice**: Ultra Global Illumination (`GI=3`) runs beyond console shipping tiers; some scenes, settings combinations, and hardware setups have not yet been exhaustively tested and may still exhibit issues — please test and report findings (use `F9` to capture diagnostic clips/telemetry).
- **Batches 4–5 Clean-Room HLSL Shaders (24 Active) & Streaming I/O Concurrency**:
  - Added 8 active L1 hotspot clean-room HLSL compute shaders (total **24 / 25,905**) plus Win32 IOCP async prefetch/coalescing in `pc_storage` and concurrent `OVERLAPPED` reads in `dxr_geom_sidecar`; native 2560×1440 1:1 RX 9070 `city_center` 30 s steady-state reaches **`14.11 ms / 70.87 fps`** (`>33.3 ms = 0`, `d3d12_errors=0`, `fg_fresh_pso=0`).
- **Incremental Upgrade from `0.1.1` / `0.1.2`**:
  - Automatically skips ~250 GB bulk assets, all 789 videos, and `.ttpf` textures (Steps 1–5), re-running only Step 6 (shaders), Step 7 (EXE relink), and Step 8 (PSO prewarm).
- **Honest Known Issues**:
  - **`GI=3` coverage**: untested edge-case scenes/settings combinations may still surface issues — community feedback is requested;
  - Native 1440p 1:1 **1% low ratio** on some routes and long-run VRAM heap fragmentation remain under optimization; **8 GB VRAM GPUs** remain below the 12 GB minimum spec.

### Previous Release Summary (`0.1.2`)

### Snap 0.1.2 Update (Full English Launcher UI + Non-SC Windows In-Game Font Hotfix, Zero-Recook Upgrade)

- **Full English Launcher UI & Live Language Switching**:
  - Single-EXE WPF launcher now embeds a complete 534-key bilingual ZH/EN string table and follows Windows UI language automatically (Chinese on Chinese Windows, English on English and all other locales);
  - Added a live top-bar `EN`/`ZH` toggle pill and Config language dropdown (`Follow System` / `简体中文` / `English`) that switches instantaneously without restart and persists to `launcher_prefs.txt` (also supports `--lang` and `GTA6_LAUNCHER_LANG`); hardware probe capability strings are localized in English mode.
- **Fixed Tofu Blocks in In-Game Settings & Keybind HUD on English / Non-SC Windows**:
  - Added a unified language resolver & Scaleform font-library glyph-safety gate (`pc_i18n.rs`): whenever the active `gfxfontlib_*` is not `chinese_simplified` (e.g., `efigs`, Traditional Chinese, Japanese, Korean), all PC-injected in-game Settings tabs (Display / Graphics / Controls / Mods) emit 100% pure ASCII English with zero tofu blocks;
  - Bilingualized the frameless Keybind HUD and shader-compile window title with `Segoe UI` + Win32 `GetGlyphIndicesW` per-glyph verification and automatic English fallback when no CJK font is installed; Simplified Chinese Windows stays 100% unchanged.
- **Zero-Recook Incremental Upgrade**:
  - Existing `0.1.1` installs only update the launcher EXE and two runtime DLLs (`snap_native.dll`, `snap_platform.dll`) and automatically skip all Steps 1–8 (zero 250 GB re-cook, zero `.ttpf` re-cook, zero shader/PSO rebuild).
- **Honest Known Issues**:
  - **Third-Party Chinese Mod Metadata**: Chinese titles/descriptions supplied by third-party Chinese Mod manifests may still display missing glyphs under English (`efigs`) mode because the stock `gfxfontlib_efigs` SWF contains no CJK glyphs (all built-in Settings tabs, Mods UI labels, and Keybind HUD strings are 100% pure ASCII English with zero tofu);
  - Upgraded F9 feedback bundles with save snapshot + 15 s raw input replay remain scheduled for **`0.1.3`**;
  - Native 1440p 1:1 **1% low ratio** on some routes and long-run VRAM heap fragmentation remain under optimization; **8 GB VRAM GPUs** remain below the 12 GB minimum spec; additional NVIDIA SKUs and certain mid-story checkpoints remain tracked in `OPEN_ISSUES.md`.

### Previous Release Summary (`0.1.1`)

### Snap 0.1.1 Update (FG/Upscaling Visual & Crash Fixes + BUG #34 Long-Run VRAM-Pressure Fix + KBM Avatar Highlight + PC Native v2 `.ttpf`)

- **Frame Generation & Upscaling Visual / Crash Fixes**:
  - **Fixed 8×8 dark/grey hair & shadow-edge blocks under FSR3/4 + FG (BUG `#30`)**: offline shader compiler fixes for Mode-B shadowmask folding, `RayQuery` `tmin_spec`, and single-wavegroup LDS barriers, paired with switching EXE RT local shadows to RAGE's native classic per-pixel linear RT shadowmask pipeline (+4 classic RT shadowmask CS hot keys);
  - **Fixed Focus Mode fluorescent green screen & seams under `TAA2 <100%` + FG (BUG `#32②`)**: fixed mismatched `EntityMask` bindings and `CS_TAA2_Upscale` dispatch on scaled Focus Mode;
  - **Eliminated `amd_fidelityfx_framegeneration_dx12.dll+0x2995` null-deref crash (`P0 #33`)**: hardened FG lifecycle, GPU sync, resize keep-alive, and preflight checks — verified zero errors with FG active on both AMD RX 9070 (`FSR4 4.0.2`) and NVIDIA RTX 4060 Ti (`FSR3 3.1.6`).
- **Fixed Long-Run Native 1440p VRAM-Pressure FPS Drops (BUG `#34`)**:
  - Gated `HIGH` pressure entry and hysteresis with conservative absolute VRAM headroom (`<1.5 GiB` / `<1.75 GiB`) and `is_sys_ram_tight()`, preventing 16 GB GPUs with ~2.5 GiB free headroom from falsely tripping `HIGH` evictions and tanking frame rate, while ramping Mip retention gracefully.
- **KBM Partner / Character Wheel Avatar Highlight & Chapter 2 Switch**:
  - Holding Left-`Alt` and moving the mouse now natively highlights the selected character portrait via `UiHudDataProvider._characterSwitchData` (zero custom overlay), and fixes Chapter 2 bidirectional Jason ↔ Lucia switching plus 3D phone-prop false key blocking.
- **PC Native v2 `.ttpf` Packs (`R2-09`) & Incremental Upgrade**:
  - Migrated all 57 `.ttpf` packs offline to pure PC Native v2 and deleted runtime `tex_layout.rs` (`-1,110` lines); native 2560×1440 1:1 hardware verification: RX 9070 downtown **`15.57 ms / 64.22 fps`** (`1% low 24.33 ms`, `>33.3 ms = 0`), `gi=3` **`22.49 ms / 44.46 fps`**; RTX 4060 Ti 16 GB (non-ReBAR) downtown **`37.26 ms / 26.84 fps`**;
  - **Incremental upgrade**: existing `0.1.0` installs automatically skip ~250 GB bulk assets and all 789 movies (Steps 2/4/5), running only Step 3 `.ttpf` v2 upgrade, Step 6 shaders, Step 7 relink, and Step 8 PSO prewarm.
- **Honest Known Issues**:
  - Upgraded F9 feedback bundles with automatic save snapshot + 15 s raw input recording for deterministic repro are scheduled starting in **`0.1.3`** (current F9 already captures 15 s video + PNG + 30 s telemetry);
  - Native 1440p 1:1 **1% low ratio** on some routes and long-run VRAM heap fragmentation (`Placed16M` / `RtasSlab16M`) remain under active optimization;
  - **8 GB VRAM GPUs** remain below the 12 GB minimum spec; additional NVIDIA SKUs, certain mid-story checkpoints, and 1–2 rare non-manifest dynamic graphics PSOs (0.1–2 ms background, zero stutter) remain tracked in `OPEN_ISSUES.md`.

### Previous Release Summary (`0.1.0`)

### Snap 0.1.0 Milestone Release (`gi=3` Full-Res RT + PSO Architecture Refactor + First 16 Clean-Room HLSL Shaders + NVIDIA Perf R1 + KBM Redesign Batch 1)

- **Graphics & PSO Architecture**:
  - **Full-Resolution Ray-Traced Specular Reflections (`gi=3`)**: Added optional Global Illumination "Ultra (Full-Res RT, `gi=3`)" tier fixing the unfinished console `gi=3` path while preserving the Series X default preset (`gi=1`; requires restart after toggling in Graphics Settings);
  - **PSO Create-Time Refactor Step 3**: Enabled eager create-time materialization (`GTA6_PSO_EAGER=1`) by default, deleted `-2,214` lines of legacy hot-prewarm pool code, and added 5 measured cold-compile PSO keys; both AMD RX 9070 and NVIDIA RTX 4060 Ti 16 GB achieve `fg_fresh_pso=0 / load_miss(fg)=0 / fg_disk_hit=0` on clean first runs.
- **First 16 Clean-Room HLSL Source Shaders & NVIDIA Generic Performance R1**:
  - Shipped the first **16 clean-room HLSL source shaders** ([`shaders_src/`](shaders_src/), covering `BilateralGrid`, `FinalGather`, `TAA2_Resolve`, `Disocclusion`, `DepthProcessingHBO`, `CompositeNMB`, etc.) compiled offline via [`tools/shader_src_compiler/`](tools/shader_src_compiler/) + Windows SDK `dxcompiler.dll` with zero runtime bridge;
  - Merged **NVIDIA Generic Performance Round 1** (offline `lane_pairs`/DXIL compiler optimizations + `StagedDefault` VRAM backing on non-ReBAR GPUs);
  - **Native 2560×1440 1:1 Default Max Quality (No Upscaling, FG OFF) Hardware Benchmarks**:
    - **AMD RX 9070 16 GB**: downtown steady **`15.79 ms / 63.31 fps`** (`1% low 25.28 ms`, `>33.3 ms = 0`, `-1.34 ms` faster vs `17.13 ms` baseline); `gi=3` full-res RT **`22.94 ms / 43.60 fps`** (`>50 ms = 0`);
    - **NVIDIA RTX 4060 Ti 16 GB (Win10 22H2, non-ReBAR)**: downtown steady **`37.92 ms / 26.37 fps`** (`1% low 47.62 ms / 21.00 fps [1.256×]`, `-3.30 ms` faster vs `41.22 ms`), active `Q_COPY_0` VRAM DMA, `d3d12_errors=0 / DeviceRemoved=0`.
- **KBM PC Redesign Batch 1 & KBM Bug Fixes** (fully preserving 0.0.19 Big Map mouse & frameless Keybind HUD):
  - **Partner / Character Wheel PC Redesign**: Hold Left-`Alt` + move mouse left/right to select + release to confirm (locks 3D camera while open; Right-`Alt` silent by default); upgraded offline keycaps to 101 v2 icons with independent `LALT`/`RALT` glyphs and automatic `v1 -> v2` config migration;
  - Fixed Vehicle Nitro `E` key/icon mismatch (#29), Key Cloner 2D steering & accidental kick prevention (#23), Scissor Lift `Shift`/`Ctrl` controls (#27), Subway LMB intimidation (#24), and audited `F` vehicle entry/exit (#32F).
- **Audio & VRAM-Pressure Fixes**:
  - **Fixed Phone-Call DSP Buzz (#22)**: Corrected partitioned convolution overlap-add boundaries eliminating the `46.875 Hz` earpiece buzz (`|d2|>0.08` spikes `323 -> 0`);
  - **Fixed Low-Density District / WDDM Budget VRAM-Pressure Stutter (#26)**: Added absolute headroom hysteresis and decoupled F9 capture from heavy CPU profiling.
- **Incremental Upgrade**: Existing `0.0.18`–`0.0.19` installs automatically skip ~250 GB of bulk assets and all 789 movies (Steps 1–5), running only Step 6 (updated shaders + 16 clean-room HLSL overrides), Step 7 (relink + ~1 s in-place `data.rpf` icons v2 upgrade), and Step 8 (fresh PSO prewarm).
- **Honest Known Issues**:
  - 8 GB VRAM GPUs remain below the 12 GB minimum spec (1440p default max quality uses ~7.1–7.7 GiB local VRAM);
  - Other NVIDIA GPU SKUs and some mid-story mission checkpoints remain to be re-tested on hardware;
  - Frame Generation crash fixes remain under development on a separate branch and are NOT in `0.1.0` (default FG OFF is unaffected);
  - 1% low ratio at native 1440p 1:1 continues to be optimized; vanilla `1.0.2.1` butterfly-door supercar teleport-fallback after repair (#33) was audited as unmodified vanilla engine behavior.

### Previous Release Summary (`0.0.19`)

- **PC-Native Settings UI Overhaul, Frameless Keybind HUD, Full Big Map Mouse & Menu Wheel/RMB**: Split out top-level Graphics tab and re-cooked settings RBF0 prefabs (centered `< option >` steppers, no console `1 / 4` counters); left-aligned action names + right-aligned vector PC keycap icons; PUBG-style frameless context Keybind HUD (`F1` toggle); full Big Map mouse cursor, click waypoint, 1:1 drag pan, cursor-anchored wheel zoom, and RMB back; pause/settings mouse wheel scroll and RMB back.

### Previous Release Summary (`0.0.18d`)

### Snap 0.0.18d Runtime FSR / Frame Generation Auto-Detection Update (Based on 0.0.18c, Zero Re-Cook / Zero Prewarm)

- **Replaced hardcoded "AMD FSR 3.1+" / "FSR3" / "FG x2" labels with genuine runtime version detection**:
  - **Context**: The bundled official signed AMD FidelityFX SDK 2.0 DLLs (`upscaler 4.1.2.4555` + `framegeneration 4.0.2.4555`) already select **FSR 4 (`4.1.2`)** and **ML Frame Generation (`4.0.2`)** on RDNA4 GPUs (e.g., RX 9070), but the settings UI, OSD, and logs previously showed hardcoded `AMD FSR 3.1+` / `FSR3` / `FG x2` strings.
  - **Change**: Added official `ffxQuery(FFX_API_QUERY_DESC_TYPE_GETVERSIONS)` probing against the live PC `ID3D12Device*` in `fsr.rs` and `framegen.rs` and extended the cross-DLL status C-ABI (`PC_SETTINGS_CABI_VER=3`) to expose the real active provider version to the Graphics Settings UI, OSD, and logs:
    - **AMD RX 9000 (RDNA4)**: displays **`AMD FSR 4 (4.1.2)`** / **`AMD FSR 4 帧生成 (4.0.2)`** in settings and **`FSR4`** / **`[FG4 x2]`** on the OSD;
    - **AMD RX 6000/7000 & NVIDIA RTX**: honestly displays **`AMD FSR 3.1 (3.1.6)`** / **`AMD FSR 3 帧生成 (3.1.6)`** in settings and **`FSR3`** / **`[FG3 x2]`** on the OSD;
    - Preserves 100% `settings.json` Schema v2 backward compatibility and zero FFX DLL loads on default TAA2 1:1 + FG OFF runs.
- **Zero-Recook Upgrade**: Users already on `0.0.18`–`0.0.18c` automatically skip all Steps 1–8 and launch immediately after updating.

### Previous Release Summary (`0.0.18c`)

- **Fixed P0 GPU hang `0xDEADD312` (`0x887A0006 DXGI_ERROR_DEVICE_HUNG`) when disabling AMD FSR 3 Frame Generation or toggling upscalers live**:
  - **Root cause**: `framegen::set_live_mode(Off)` synchronously called `ffxDestroyContext` on the UI thread while Direct command lists were still executing on the GPU, freeing in-use FFX heaps; `dims_changed`, swapchain resize, and `gta6_native_fsr_destroy` also lacked an explicit Direct queue drain.
  - **Fix**: Deferred FFX FG context teardown to `present_resource` (`frame >= F0 + 2`) with a lock-free `Q_DIRECT_0` fence drain, and drained `Q_DIRECT_0` prior to `dims_changed`, swapchain buffer resize, and `gta6_native_fsr_destroy`.
- **Fixed P0 `0xC0000005` NULL render-target crash (`snap.exe+0x7b5799`, `READ 0x8`) when switching graphics presets or toggling FSR/FG in 3D**:
  - **Root cause**: `pc_settings.rs` called `ApplyPendingSettings (0x022429d0)` directly on the Present thread, racing with render worker threads and bypassing all 48 `ExecuteDeviceReset (0x02473560)` subsystem rebuild callbacks (including `cb#11 0x03292f80 -> 0x00cc38a0` which creates/destroys the CSM alpha/ptfx shadow RT `[0x084dcc18]`); `NeedsReset (0x022448c0)` also omitted fields `0x59c / 0x5a0 / 0x5a9`.
  - **Fix**: Routed live Frame Reset through native `RequestDeviceReset (0x02473670)` so RAGE pauses worker threads at the frame barrier, waits GPU idle, and runs all 48 reset callbacks atomically in order; added explicit detection for the 3 CSM RT fields (verified on RX 9070 across 4 consecutive live 3D cycles with `ExitCode=0`).
- **Improved Controls "Input Device" selector**: Replaced the two separate radio rows with a single mutually-exclusive `<KBM>/<Gamepad>` native stepper.
- **Zero-Recook Upgrade**: Users already on `0.0.18` / `0.0.18a` / `0.0.18b` automatically skip all Steps 1–8 and launch immediately after updating.

### Previous Release Summary (`0.0.18b`)

- **Fixed P0 Display/Graphics Settings subpage & Apply collision (making AMD FSR 3.1+ upscaling & AMD FSR 3 Frame Generation unreachable)**:
  - **Root cause**: Merging the Mod Management UI in `0.0.18` left both `RADIO_GRP_MOD_QUICK/ITEM` (`pc_settings_ui.rs`) and `RADIO_GRP_GFX_SUBPAGE/ACTION` (`pc_gfx_settings_ui.rs`) using IDs `10` and `11`, causing clicks on "Graphics Settings" or "Apply & Save Changes" to be hijacked by Mod quick-refresh / selection handlers.
  - **Fix**: Reassigned `RADIO_GRP_GFX_SUBPAGE/ACTION` to disjoint IDs `20` and `21`, promoted them to explicit top-level `match` arms (compile-time collision check), fixed GFX owned-item teardown ordering when switching to Mods/Controls, tightened KBM's `CText` namespace ceiling to `0x7F09_FFFF`, and added `test_settings_ui_namespaces_and_radio_groups_strictly_disjoint`.
- **Zero-Recook Upgrade**: Users already on `0.0.18` / `0.0.18a` automatically skip all Steps 1–8 and launch immediately after updating.

### Previous Release Summary (`0.0.18a`)

- **Fixed deterministic `0xDEAD0001` startup crash (~5–6 s) on 16 GB RAM PCs (P0)**:
  - **Root cause**: Both `safety.rs` and `pc_platform.rs` tripped `TerminateProcess(0xDEAD0001)` immediately (`streak = 0`) whenever `GlobalMemoryStatusEx().ullAvailPageFile < 2 GiB`, ignoring >5 GiB free physical RAM and killing the game before Windows Memory Manager could auto-expand a system-managed `pagefile.sys`.
  - **Fix**: Replaced the immediate 2 GiB cut with a two-tier sustained commit-exhaustion breaker (`< 512 MiB` sustained for `4.0 s`, or `< 256 MiB` sustained for `1.5 s`, preserving a `+1.5 s` head start for `snap_native.dll` on both commit and physical RAM floors). Added `AvailPageFile` commit-headroom awareness to `mem_pressure.rs` (`< 2.0 / 1.5 / 1.0 GiB` trims idle/warm caches proactively) and `PSO_HOT_PREWARM` (lossless pre-anchor pause while commit is tight, auto-resuming once Windows expands the pagefile).
  - **Actionable Launcher Guidance**: If a host genuinely exhausts RAM or a tiny fixed pagefile (`0xDEAD0001`), the launcher now displays clear guidance to enable Windows automatic paging file management.
- **Zero-Recook Upgrade**: Users already on `0.0.18` automatically skip all Steps 1–8 and can click Play immediately after updating.

### Previous Release Summary (`0.0.18`)

- **In-Game Native Display & Per-Item Graphics Settings UI, AMD FSR 3.1+ Upscaling, and AMD FSR 3 Frame Generation**:
  - Added native Display & per-item Graphics Settings tabs inside Pause → Settings (66 active settings + 14 expert streaming settings, 15 s resolution rollback, live DXGI VRAM bar, and compact/detailed `F10` OSD);
  - Integrated native **AMD FSR 3.1+ Upscaling** (render scale & RCAS sharpening; default remains native TAA2 1:1 with zero quality downgrade) and **AMD FSR 3 Frame Generation** (explicit `NO_SWAPCHAIN_CONTEXT_NOTIFY` dispatch, OFF by default with `0` FG DLL loads, 4K split UI RT, mandatory dual-metric OSD `Nat XX -> Disp ZZ [FG x2]`);
  - Bundled official signed MIT **AMD FidelityFX SDK 2.0** runtime DLLs (`loader` + `upscaler` 55.00 MiB + `framegeneration` 28.30 MiB = 83.34 MiB total, auto-synced by the launcher) and merged 129 `Ultra*` PSOs into the built-in manifest (`106,696` rows, `3,594` seed keys, clean first run `cold_compile=0 / load_miss=0 / fg_fresh_pso=0`).
- **Native Mod Loader & Native Phone Mod Icon**:
  - Added `Mods/<name>/` native loader with in-game `MOD 管理` hot toggle (`ws_start`/`ws_stop`, e.g., `WorldSmith`), native 11th-slot Phone `"Mod"` icon (zero overhead when no mods are installed);
  - Rebuilt PE output into a strict 10-section W^X layout with sorted `.reloc` restoring high-entropy ASLR, and switched keyboard capture to Win32 `WM_KEY*` so `WH_KEYBOARD_LL` overlays cleanly consume keys without game bleed-through.
- **Native KBM Improvements (Xbox Controller 100% Untouched)**:
  - **Driving Free-Look Camera Auto-Center Natively Disabled**: Patched `0x007c5ee1` so KBM driving camera holds its angle (`0.00°` drift) while hot-switching to Gamepad immediately restores native auto-centering;
  - **Car Hotwire Reworked to Hold-`R` (1.80 s)**: Replaced legacy LMB/Space/Enter and synthetic dual-stick emulation with native Hold-`R` + 360° `[R]` ring and adapted help prompt; Gamepad dual-semicircle untouched;
  - **BUG #18 & #19**: Added 250 ms `KbmKeyGestureArbiter` and hash-only `ActionNode` resolution (short-tap `↑` opens Phone, hold `↑` opens AI Peek without misfire); moved weapon-locker equip to `[TAB]`, restored `87` to `RMB`, and added `CoverPromptSuppressor` so `Q` no longer collides.
- **Streaming & Stability Fixes (BUG #20 & #21)**:
  - **BUG #20 (Slow Cutscene-Teleport Interior/Building Streaming)**: Added `OverlappedHandle` async overlapped reads, thread-local reusable `zlib_rs::Inflate`, FIFO fair lane scheduling, and backlog burst hysteresis in `pc_storage.rs`, cutting RX 9070 `mark_005` placement time from `7.99 s` to **`3.78 s` (`-52.7%`)**;
  - **BUG #21 (`0xDEAD6903` Watchdog False-Kill)**: Swallowed standalone `Alt` `SC_KEYMENU`/`SC_MOUSEMENU`, paused the 15 s no-new-present watchdog during modal loops/drag/minimize (strictly keeping 3 s GPU/Present breakers untouched), added `mark_clean_exit()` + 256 KiB `BufWriter` flush on `WM_CLOSE` (`Alt` idle 20+ s unaffected, `Alt+F4` exits cleanly with `ExitCode=0`).
- **Incremental Upgrade**:
  - Users upgrading from `0.0.17` / `0.0.17a` automatically skip Steps 1–6 (~280 GB assets, all 789 movies, and shaders), sync the bundled FFX SDK 2.0 DLLs, and quickly refresh Steps 7–8 (executable relink + updated PSO seed).
- **Known Issues (Honest Status)**:
  - **Default 1440p 1:1 Max Quality (TAA2, FG OFF)**: RX 9070 steady-state measures `city_1209` **`16.26 ms (61.49 fps, 1% low 24.23 ms [1.49×], 1 >33.3 ms)`** and `drive_real` **`17.78 ms (56.23 fps, 1% low 24.50 ms [1.38×], 0 >33.3 ms)`** — `drive_real` average and 1% low ratios at native 1:1 remain above target (users can now tune graphics settings or enable FSR 3.1+ / FG in-game);
  - **Restart-Only Graphics Settings**: `25` settings (including several `Ultra*` items) require restarting the game to take effect;
  - **Untested Environments**: HDR (SDR swapchain read-only), dual physical monitors, physical high-refresh VRR FG pacing feel, 6-core/12-thread physical CPUs, and remote **RTX 4060 Ti** re-test on the final merged `0.0.18` binary (Phase 4 branch verified RTX 4060 Ti 1440p FSR 67% + FG `Nat 30 -> Disp 60`).

### Previous Release Summary (`0.0.17a`)

- **Chapter 1 Finale Rapid-Tap `[LMB]` Struggle QTE Fix (P0, Xbox Controller 100% Untouched)**:
  - **Native `ActionNode::DispatchInputEvent (0x041c6040)` Dispatch**: RAGE's struggle meter state machine (`0x04672fa0 → 0x04673b10`) and melee combo input buffer (`cb3 @ 0x04639240`) consume native action event callbacks (`cb1 @ 0x046558a0`, `cb2 @ 0x046558c0`, `cb3`) rather than polling `GetCurVal()`. Added generic zero-whitelist event dispatch adhering strictly to each `SimpleBinding`'s native trigger mode (`mode == 3` rising-edge-only 1:1 counting; `mode == 6` continuous while-down);
  - **Lossless `DigitalEdgeState` Rapid-Tap Edge Queue**: Prevents 10+ Hz rapid clicks or inter-frame `up+down` cycles from collapsing into a continuous `1.0` without a release tick, while preserving uninterrupted continuous holds (aim/fire/sprint/hold-to-exit);
  - **RX 9070 Chapter 1 Finale Verification**: On the live black-mask behind-grapple `[LMB]` ring (`321 INPUTHC_0xadeaf48c`), 10 Hz / 5 Hz LMB rapid-tapping dispatches 1:1 rising edges (`321:78`), fills the ring to ~75% within +1 s, breaks free, and counters to win (paired continuous-hold control fired `0` repeated `321` edges in segment 1 and left the ring empty at +1.9 s, falling back solely to the engine's slower native hold rate); zero regressions in melee, pause, or free roam.
- **Zero-Recook Incremental Upgrade**:
  - Only `assets/snap_platform.dll` and the launcher/guide changed (`snap_native.dll`, shaders, PSO manifest, and `snap.exe` have zero diff vs `0.0.17`). Users upgrading from `0.0.17` automatically skip **all Steps 1–8** (zero recook, zero PSO re-prewarm) and launch immediately.
- **Known Issues (Honest Status, Unchanged from `0.0.17`)**:
  - At 2560×1440 1:1 max settings, RX 9070 steady-state measurements are `city_1209` **`16.32 ms (61.27 fps, 0 >33.3 ms)`**, `city_2148` **`16.44 ms (60.82 fps, 0 >33.3 ms)`**, and `drive_real` **`17.91 ms (55.84 fps, 2 >33.3 ms)`** — **`drive_real` average and 3-route 1% low ratios (`1.48×–1.63×`) remain above target**;
  - Exact story checkpoints for **BUG #11** and **KBM `#12/#14/#16`** plus **320 Hz + driver overlay** environments await player confirmation; remote **RTX 4060 Ti** was not re-tested for `0.0.17a`;
  - Experimental 3/4-slot in-flight ring toggle remains OFF by default.

### Previous Release Summary (`0.0.17`)

- **Performance Closure: BUG #11 Particle Avalanche Fix, 1% Low Recording Tail Optimization, and PSO Hot-Seed Rounds 4+5 `G6SD0002`**:

- **BUG #11 (P0) Chase-Zone Particle Avalanche Frame-Drop Fix**:
  - **Native `PcProgram +0x27` ABI Layout Fix**: Reordered `PcProgram` so `root_const_words` sits back at native byte `+0x27`, fixing unpatched RAGE particle dispatchers skipping `emitter_slot` root constants and piling all active GPU particle emitters into `slot 0` (ghost-particle avalanche);
  - **RX 9070 1440p 1:1 Verification**: Restored `mark_004` concrete bridge from `19 fps` to **`62.2–66.8 fps`** (`14.98 ms`, `1% low 20.78 ms`, `0` frames `>33.3 ms`) and `mark_003` palm bushes to **`65.1 fps`** (`15.36 ms`, `1% low 19.45 ms`, `0` frames `>33.3 ms`), cutting particle light-atlas compute `P95` by ~`97.5%`.
- **1% Low Command-Recording & Bubble Optimizations (Zero Quality/Resolution/RT Downgrade)**:
  - **Recording & Descriptor Hot-Path Slimming**: Added within-call contiguous/overlapping texture barrier mip/array coalescing (`-129` to `-321` barriers/frame), per-CL `ExecuteIndirect (sig, argbuf)` caching (`96.1%–98.3%` hit rate), and `CopyDescriptors` contiguous source-handle run coalescing (using `CopyDescriptorsSimple` for single-run tables);
  - **Bounded `dxr_geom_sidecar` Predecode LRU Guard**: Diagnosed `drive_real` motel far-LOD cycling exposing `37.5k` redundant sidecar re-decodes and added a bounded `hot_repeat` guard (immediately cleared on `Moderate+` VRAM pressure), plus raised buffer DMA batch cap to `1,024` and normal-pressure spare `DEFAULT` slabs to `2`;
  - **Measured Gains**: Same-session downtown `1% low` improved by **`-2.10 ms`** (`-2.33 ms` on `FRAME_TRACE`), `drive_real` redundant sidecar+zlib CPU cost (`2.003 ms/f`) dropped out of Top-30, and render-worker `>250 µs` sidecar stalls dropped `-67%`.
- **PSO Hot-Seed Rounds 4+5 (`G6SD0002` + Read-Only `shaders.rpf` Stage Borrowing)**:
  - Added recovered dynamic blueprint keys (`bp_id=74204`, etc.) for **`3,251`** built-in seed keys plus a compact zero-DXIL **`G6SD0002`** descriptor pack (`1,600` entries, `110,388 B`) with two-phase gated `DynPreloadRunner` borrowing missing stages on demand from read-only `shaders.rpf` under 5-layer verification (`4` PSOs / `22.3 KiB` / `0.11–0.18 ms`, `fail=0`);
  - **Clean First-Run Results**: **`0/0.0 ms`** `WORLD_ANCHOR fg_disk_hit` and `0` Class-B dynamic Gfx hits across all 12/12 RX 9070 runs (`newgame` `0/0.0 ms` total, `city_1209` clean S1 `gfx=0 / comp=0`), with `cold_compile=0 / load_miss=0 / fg_fresh_pso=0`.
- **Incremental Upgrade**:
  - Users upgrading from `0.0.16` automatically skip Steps 1–7 (~280 GB assets, all 789 movies, shaders, and `snap.exe` relink), sync updated runtime DLLs, and refresh Step 8 once for the updated PSO manifest to generate the 3,251-key seed and `G6SD0002` descriptor pack.
- **Known Issues (Honest Status)**:
  - At 2560×1440 1:1 max settings, RX 9070 3-run steady means are `city_1209` **`16.95 ms (59.01 fps, 0/3r >33.3 ms; r2 16.49 ms)`**, `city_2148` **`16.53 ms (60.51 fps, 2/3r >33.3 ms)`**, and `drive_real` **`17.85 ms (56.01 fps, 3/3r >33.3 ms)`** — **`drive_real` average and 3-route 1% low ratios (`1.48×–1.63×`) remain above target**;
  - Exact story checkpoints for **BUG #11** and **KBM `#12/#14/#16`** plus **320 Hz + driver overlay** environments await player confirmation; remote **RTX 4060 Ti** was not re-tested for `0.0.17`;
  - Experimental 3/4-slot in-flight ring toggle **`GTA6_EXP_INFLIGHT_2` remains OFF by default**.

### Previous Release Summary (`0.0.16`)

- **BUG #13 (P0) High-Speed City-Entry Stutter & Frame-Drop Fixes**:
  - **Adaptive 3D Concurrency & Core Isolation**: Background streaming decompression and memory prezero workers now adapt concurrency during active 3D gameplay and avoid main render cores so streaming spikes no longer starve rendering or audio threads;
  - **128 MiB Async Texture Staging Ring with Wraparound Reclamation**: Replaces blocking fallback uploads during heavy single-frame texture bursts (`fb_tot=0 / pool_miss=0`);
  - **32 GiB RAM Pressure Fix**: Eliminated false `MEM_PRESSURE` triggers on 32 GiB RAM systems when physical memory headroom is ample.
- **PSO Hot-Seed Round 3 (3,224 Built-in Keys, Zero Quality/RT Downgrade)**:
  - Added 10 heavy BUG #13 city-entry PSOs and 24 Nine1Nine club leaked keys into the built-in manifest (`pso_hot_seed_w64_v6.bin`: `3,224` keys);
  - Clean first-run measurements: post-anchor `fg_disk_hit` at Nine1Nine cut from **`28 / 30.1 ms`** to **`4 / 0.8 ms`** (`cold_compile=0 / load_miss=0`); RX 9070 1440p 1:1 max quality steady-state: `city_1209` **`62.8 fps`** (`15.92 ms`), `city_2148` **`61.0 fps`** (`16.41 ms`), `drive_real` **`57.0 fps`** (`17.55 ms`), with **`0`** frames `>33.3 ms` across all three routes.
- **Round 8 Native KBM Fixes (Xbox Controller 100% Untouched)**:
  - **Interactive Cutscene Hold `LMB`/`E` Unresponsive (`#12/#14`)**: `is_pause_menu_open` now queries native HUD pause/settings menu state instead of mistaking screen fades or active scripted scenes for the pause menu, while preserving normal `Esc` pause/resume;
  - **Handheld Photo / Notebook Inspect `X`/`Y` Unresponsive (`#16`)**: Unblocked inspect-mode actions while keeping freeroam `X`/`Y`/`Q`/`E` free of menu bleed.
- **Incremental Upgrade**:
  - Users upgrading from `0.0.15` automatically skip Steps 1–7 (~280 GB assets, all 789 movies, shaders, and `snap.exe` relink) and only sync updated runtime DLLs. Existing users may optionally re-run Step 8 once from the launcher to immediately refresh their `pso_hot_seed` to all 3,224 keys (fresh installs get it automatically).
- **Known Issues (Honest Status)**:
  - At 2560×1440 1:1 max settings, **`drive_real` average (`17.55–17.57 ms`) and the 3-route 1% low ratio (`1.36×–1.48×`; candidate regression `1.405×–1.460×`) remain above target**;
  - Not yet verified on physical **6-core / 12-thread CPUs** or **320 Hz + Adrenalin overlay** displays — awaiting player logs/feedback;
  - Exact story mission checkpoints for **`#12/#14/#16`** await live player confirmation; remote **RTX 4060 Ti** test machine was unavailable during the `0.0.16` release window;
  - Experimental 3/4-slot in-flight ring toggle **`GTA6_EXP_INFLIGHT_2` remains OFF by default**.

### Previous Release Summary (`0.0.15`)

- **Rounds 6 & 7 Native KBM Fixes (Xbox Controller 100% Untouched)**:
  - **Yacht Water-Cannon / Mixed-Aim Camera Rotation (`#4`)**: Fixed blocked background cameras stealing same-frame mouse deltas from active blended aim cameras, synced `ActionNode[6..11]` and stick fallbacks with zero double-rotation;
  - **Chapter 1 Finale Resist QTE & Melee Combat P0**: Bound `308 INPUT_MELEE_ATTACK_RESIST` to `[LMB]` (atomically mirrored with melee attack rebinds), allowed equipped melee weapons (`GROUP_MELEE`), unified melee block/counter (`315/316`) onto `Space` decoupled from `RMB` lock-on (`307`), fixed grapple turn (`325`) to `Ctrl`, and moved shove (`836/299/683`) to `R`;
  - **Stealth Grab (`#9-A`), Chuck's Weapon Shop `Q/E` (`#10`), and Bicycle/Motorcycle Bindings (`#5`)**: Fixed unarmed detection so `[LMB]` melee/stealth grab is no longer blocked while suppressing melee bleed when the phone is open; bound weapon-shop tab actions `453/454` (`Q/E`); decoupled bicycle/motorcycle pitch to `LShift/LCtrl` (`+Numpad8/5`), progressive front brake to `S`, rear brake to `Space`, bell to `E`, and hop to `J` with single-source prompt icons.
- **P0 Audio & Dynamic Glyph Fixes**:
  - **Eliminated Global Audio Silence (`#6/#9-B`)**: Fixed Opus `Reset`/`Close` queue purging and defensive `Open` work-slot reclamation matching the original state machine, eliminating queue-head deadlocks (verified across `12,518–20,824` rapid stream cycles on RX 9070 & RTX 4060 Ti with `err=0`, `orphan_ws=0`, `q_stuck=(0/0)`, `spatial skips=0`);
  - **Eliminated Phone/HUD Missing & Garbled Text (`#7`)**: Gave all writable dynamic mapped textures a persistent `UPLOAD` backing with dirty row-band copies batched at the head of `Q_DIRECT_0` for strict WAR/RAW ordering (phone messaging rows, chat detail pages, home notifications, and HUD glyphs render 100% intact).
- **Frame Pacing, Present Stutter & Clean-First-Run PSO Optimizations (Zero Quality/Resolution/RT Downgrade)**:
  - **Present Periodic-Stutter Mitigation (`#8`) & Fast-Mouse Mip-Thrash Fix**: Released `direct_queue_lock` before `Present`, removed the default `FRAME_LATENCY_WAITABLE_OBJECT` conflict with `ALLOW_TEARING`, suppressed redundant same-size `ResizeBuffers`, batched direct linear texture uploads, and extended out-of-frustum Mip retention under normal VRAM pressure (`-12.5 ms` 1% low and `-95%` `>25 ms` frames under 800°/s camera whips);
  - **PSO Writeback Fix & Built-in Hot-Seed Closure (`#1`)**: Replaced unbounded legacy `pso_hot_keys` with bounded versioned `G6HK0002`, raised hot-prewarm cap to `3,584`, added all 648 missing `CS_RaytracingResolve` shaders plus 503 dual-wave captured keys to the built-in manifest so clean first runs prewarm upfront (RX 9070 clean S1: `0` `WORLD_ANCHOR` foreground PSO hits, `61.1–61.8 fps` downtown / `56.5 fps` driving with `0` frames `>33.3 ms`; RTX 4060 Ti clean S1: foreground PSO load cut `1,838 → 66.9 ms`, `0` `>=20 ms` spikes, `25.8 fps` downtown at 1440p 1:1).
- **Incremental Upgrade**:
  - Users upgrading from `0.0.13` / `0.0.14` skip Steps 1–6 (~280 GB assets, all 789 videos, and shaders) and only re-run Step 7 (`snap.exe` relink, a few seconds). Existing users may optionally run Step 8 once from the launcher to immediately refresh their `pso_hot_seed` with all new built-in hot keys (fresh installs get it automatically).
- **Known Issues (Honest Status)**:
  - At 2560×1440 1:1 max settings, the **1% low frame-time ratio (`1.32×–1.52×` on RX 9070) remains above the `1.25×` target**;
  - Long-session stability on other **NVIDIA / AMD GPUs**, 320 Hz + Adrenalin overlay Present behavior, multi-hour audio endurance, and live yacht/bicycle/armed-melee playtesting await community feedback;
  - The experimental 3/4-slot in-flight ring toggle **`GTA6_EXP_INFLIGHT_2` remains OFF by default** (enabling adds +1 frame input latency and OFF delivers better 1% low);
  - A handful of late dynamically created blueprints (`bp_id >= 74,198`) and rare random traffic variants can still trigger a one-time short load on first encounter, after which bounded local hot-key writeback prewarms them automatically on the next session.

### Previous Release Summary (`0.0.14`)

- **Round 5 Native KBM Fixes**: Fixed non-pause 3D in-game menu gating (safehouse bed Sleep `X`, Phone Reminders `X`, Weapon Wheel `E/Q`, wardrobe/shop with zero Pause/Map regression) and added billiards cue aiming via mouse delta + keyboard (`A/D`, arrows) with zero snap-back.

### Previous Release Summary (`0.0.13`)

- **RDNA2 `32.0.21045.35002` Pixel-Shader Prewarm Crash Fix + Descriptor Tail-Frame Optimization (Zero Quality Downgrade)**: Added `opt.rs::guard_sunk_input_sample_coords()` (IEEE-754 bit-exact `fadd -0.0`) passing full `96,375/96,375` prewarm on RDNA2 `.35002`; landed compact `P380` static pool and in-place L2-hot dynamic slot reuse (`-44%–48%` new descriptors/frame; RX 9070 1440p `60.8–61.4 fps` downtown; RTX 4060 Ti 1440p `24.9 fps` downtown / `20.3 fps` driving).

### Previous Release Summary (`0.0.12`)

- **RX 6000 / RDNA2 PBQP Prewarm Crash Fix + 60 fps Performance Breakthrough + Experience Fixes**: Preserved uniform `getDimensions` handles inside explicit waterfall loops offline + added Step 8 SEH blackbox capture; added `dag_collapse.rs` (`CS_ScreenProbes_ActivateRays -92%`), completed GPU wait elision, and main-thread physical Core 0 isolation (RX 9070 1440p downtown broke `60 fps`); fixed opening Logo 5.75× speedup, 44.1 kHz audio tearing (`0` skips), and cross-zone `MEM_PRESSURE` stutter spikes.

### Previous Release Summary (`0.0.11`)

- **Round 4 Native KBM & Low-Frame Tail-Latency Optimization (Zero Quality Downgrade)**: Fixed phone `Backspace` step-back/exit (`Esc` closes phone without opening Pause); fixed 13 misaligned Xbox fallback prompt icons onto a single source of truth; added async texture streaming, pooled resources/allocators, and background geometry pre-decoding (RX 9070 1440p 1:1 `1% low` `-4.5%–18.9%`, `>25 ms` slow frames `-36%–99%`).

### Previous Release Summary (`0.0.10`)

- **Five Targeted Native KBM Fixes**: Fixed safehouse hold-`Esc` TV quit accidentally triggering Rest (requires key release across prompt transitions while preserving short-tap `Esc` pause); added unified Hold-to-Rise / Release-to-Fall keyboard/mouse control for lockpicking and car hotwire/ignition (leaving Xbox controller sticks untouched); fixed incoming-call banner and focus-change input lockouts; fixed `TAB` weapon wheel exposing the OS cursor (keeps cursor hidden/clipped with zero camera whip on release).

### Previous Release Summary (`0.0.9`)

- **Higher Frame Rates & Smoother Frame Pacing (Zero Quality/Resolution/RT Downgrade)**:
  - Further optimized CPU main-thread multi-core scheduling, render-thread recording hot paths, and offline Wave32 shader lowering (~995K fewer Wave32 DXIL instructions), improving average frame rate and cutting slow frames across city and driving routes;
  - **1:1 Native Max Quality (No Upscaling)**: AMD RX 9070 16 GB (Win11) 1440p downtown roaming ~**`56–57 fps`**, driving ~**`52–53 fps`** (`0` frames `>33.3 ms`) with markedly improved 1% low; NVIDIA RTX 4060 Ti 16 GB (Win10 22H2 + i5-12490F) cuts async compute (`Q_COMPUTE`) time by ~**`24%`** and key batch-cull Compute passes by **`37%–98%`**, bringing 1440p driving to ~`50.8 ms` (~`19.7 fps`, 1080p driving ~`25.3 fps`) and 1440p downtown to ~`23.7–24.1 fps`, while halving minor downtown 6-core audio skips (`<0.4%`, `0` in cutscenes & driving).
- **VRAM Access Optimization for Non-Resizable BAR NVIDIA Systems**:
  - On systems without Resizable BAR enabled, high-frequency compute buffers (such as `CS_InstanceRotationFixup`) now reside directly in native local VRAM with batched synchronization instead of slow PCIe system memory, reducing affected compute passes by up to **`95%`**.
- **Fixed First-Run Crash After Shader Updates on NVIDIA**:
  - Fixed a crash where compiling updated shaders for more than 30 seconds during first load could be erroneously terminated by the legacy console 30-second heartbeat timeout.
- **Incremental Upgrade & Hardware Scope**:
  - Existing `0.0.8` users automatically skip ~280 GB of translated assets, all 789 movies, and executable relinking, updating only shaders and PSO prewarm;
  - Verified hardware remains **AMD RX 9070 16 GB (Win11)** and **NVIDIA RTX 4060 Ti 16 GB (Win10 22H2)**; 12 GB VRAM minimum (RX 6000+ / RTX 20+), 16 GB VRAM recommended; 8 GB VRAM / older-architecture adaptation and graphics quality options remain on the roadmap; other AMD/NVIDIA models are not yet individually verified and Intel GPUs are unsupported.

---

## System Requirements (as of `0.0.18`)

> **Honest Compatibility Notice**: All hardware and platform compatibility statements below reflect actual testing as of the **`0.0.18`** (`v0.0.18`) release, without exaggeration or omitted limitations.

### Overview

| Component | Minimum | Recommended |
|---|---|---|
| **OS** | 64-bit Windows 10 2004 (19041)+<br>(GPU & driver must support D3D12 Enhanced Barriers; **verified on Win10 22H2**) | 64-bit Windows 11 22H2 / 24H2+ |
| **CPU** | AVX2 / FMA / F16C / BMI1 / BMI2 / ADX / LZCNT / AES-NI / PCLMULQDQ / MOVBE / POPCNT / SSE4.2 (Intel 6th Gen+ / AMD Ryzen 1000+) | Modern 6-core / 12-thread CPU or higher<br>(AMD Zen 2+ automatically enables native path) |
| **GPU (Verified)** | **AMD** RX 6000+ / **NVIDIA** RTX 20+ (12 GB VRAM; DXR 1.1 / Mesh Shaders / Enhanced Barriers / SM 6.6) | **AMD** RX 7000/9000 / **NVIDIA** RTX 40+ (16 GB VRAM; **verified on RX 9070 16 GB & RTX 4060 Ti 16 GB**) |
| **VRAM** | **12 GB** (8 GB VRAM is below minimum spec and not yet adapted) | **16 GB or more** |
| **System RAM** | **16 GB** (requires ≥ 16 GB Windows pagefile; close memory-heavy background apps) | **32 GB or more** |
| **Storage** | **≥ 320 GB** free space on target drive (translated output is ~280–290 GB; SSD strongly recommended) | Non-system NVMe SSD with ≥ 320 GB free |
| **Input** | Native keyboard & mouse (no controller required) / Xbox controller (XInput) | Native keyboard & mouse + Xbox controller seamlessly coexisting |

### 1. AMD GPUs (Currently Playable)

- **Verified Hardware**: Complete 3D gameplay testing has been performed on an **AMD Radeon RX 9070 16 GB** at 2560×1440 native maximum quality (1:1 render scale, no upscaling, uncapped framerate): ~60–73 fps in opening/light scenes, **59.0–60.5 fps** downtown open-world roaming (single runs up to `60.7–61.3 fps`, `0/3r` frames `>33.3 ms` on `city_1209`), **56.0 fps** (`17.85 ms/frame`) while driving, and **65.1–66.8 fps** (`0` frames `>33.3 ms`) on `#11` `mark_003`/`mark_004`; full `96,375/96,375` Step 8 PSO prewarm compilation has also been verified on RDNA2 hardware (`0x13C0`, exact `32.0.21045.35002` driver).
- **Architecture & Driver Requirements**: Requires DXR 1.1, Mesh Shaders, D3D12 Enhanced Barriers, Shader Model 6.6, and a 1,000,000-descriptor View Heap (AMD Radeon RX 6000 / RX 7000 / RX 9000 Series; Adrenalin 23.2.1 minimum, latest stable release strongly recommended; `0.0.12–0.0.13` fix both AMD RX 6000 / RDNA2 Step 8 prewarm compiler crashes offline; RX 5000 and older lack DXR 1.1 and Mesh Shaders). **Other discrete AMD GPU models have not yet been individually benchmarked in 3D.**
- **OS & Agility SDK**: Requires 64-bit Windows 10 2004 (19041)+ or Windows 11 (Win11 22H2+ recommended). The release package bundles Microsoft's official redistributable D3D12 Agility SDK (`d3d12/D3D12Core.dll` 1.621.0), loaded automatically whenever the driver supports D3D12 Enhanced Barriers.
- **VRAM & 8 GB GPU Warning**:
  - Measured local VRAM usage in `0.0.3` (zero quality downgrade) on RX 9070 16 GB at 2560×1440 native 1:1 max settings: **~6.7–7.0 GiB** in opening/vegetation scenes and **~7.1–7.7 GiB** during driving/downtown roaming, with genuine post-peak release across zone changes. Therefore **12 GB VRAM is the minimum and 16 GB+ is recommended**.
  - **8 GB VRAM GPUs (e.g., RX 9060 XT 8 GB) remain below the minimum specification**: dense downtown and multi-zone unload scenes at 1440p default max settings still exceed an 8 GB card's usable local budget by **~0.6–1.4 GiB**, which can spill into shared system memory/pagefile and cause stuttering or forced memory-protection termination (`0xDEAD0001`). The game does not automatically downgrade quality; 8 GB VRAM users may try selecting 1080p and sharing `F9` `mem_ledger.txt` snapshots.
- **System RAM**: Measured 3D steady-state working set in `0.0.3` is **~7.8–9.5 GiB** (~10.4 GiB after 10 min multi-zone traversal) with steady virtual commit of **~17.6–20.0 GiB** (10-min peak ~24.7 GiB). **16 GB RAM is the minimum and 32 GB+ is recommended** (16 GB users should keep ≥ 16 GB system pagefile enabled and close heavy background applications).

### 2. NVIDIA GPUs (Verified on RTX 4060 Ti 16 GB through `0.0.15`)

- **Verified Hardware**: End-to-end verified on **NVIDIA GeForce RTX 4060 Ti 16 GB + Intel Core i5-12490F + Windows 10 22H2 (Driver 560.94)**: ped clothing/skin black blotches & face masks are eliminated, clean Step 8 + clean-first-run built-in PSO hot-seed prewarm passes (`PASS_FAST 60/60`, total foreground PSO load `66.9 ms`, zero `>=20 ms` spikes, `cold_compile=0`), cutscenes run at exact `1.00×`, and local VRAM stays at `~6.4–7.9 GiB`.
- **Honest 1:1 Native Max-Quality Performance**: At 1:1 native render scale (no upscaler, full hardware RTGI + RT reflections, Series X max quality), RTX 4060 Ti 16 GB open-world steady-state measures **~28–32 fps (city) / ~25 fps (driving) at 1080p, 25.3–25.8 fps (`38.81–39.52 ms`, city) / ~20.3 fps (driving) at 1440p, and ~12–14 fps at 4K** (1440p max settings remain primarily bound by 128-bit VRAM bandwidth). Mid-range NVIDIA GPUs are recommended to run 1080p for now; graphics quality options and further optimization remain on the roadmap.
- **Other Models**: Other GeForce RTX 20 / 30 / 40 / 50 models (driver ≥ 531.18) have not yet been individually tested. Press `F9` in-game if you encounter issues, click **Export Logs**, and share feedback in [Issues](https://github.com/Native-Game-S/Snap/issues) (review logs for local paths before posting publicly, and **never upload original game files, saves, PSO caches, or translated assets**).

### 3. Intel / Other GPUs

- **Untested and unsupported.**

---

## Download & Usage Guide

1. Go to [**GitHub Releases**](https://github.com/Native-Game-S/Snap/releases) and download the latest official release archive (currently [`v0.0.18`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.18), including `snap-0.0.18.zip` and `.sha256`). Verify the SHA-256 checksum and extract it into a standalone folder (**do not** extract inside your original game directory).
2. Double-click `SnapLauncher.exe` and configure:
   - **Original Game Location**: your legally obtained Xbox Series `1.0.2.1` directory (accessed strictly read-only);
   - **Translated Output Directory**: a standalone, writable SSD folder with **≥ 320 GB** free space (e.g., `E:\Snap`).
3. Click **Start Translation** (`开始转译`). The launcher runs the bundled 8-step local cooking pipeline (invoking the open-source GPL-3.0 `tools/shader_compiler.exe` alongside the closed-source offline tools) and PSO prewarming; once complete, click **Play** (`开始游戏`).
4. Detailed controls (native keyboard/mouse, Xbox controller, `F9` issue marker, `F10` performance OSD) and troubleshooting are provided in the bundled `使用教程.txt` and the launcher's built-in Controls & Requirements dialog.

> **Update Channel**: Launcher builds compiled from this repository check GitHub Releases by default (`https://github.com/Native-Game-S/Snap/releases/latest/download/latest.json`). This can be overridden via `--update-feed <url>` or the `GTA6_UPDATE_FEED` environment variable. Auto-updates replace only the small launcher directory files and never touch the ~290 GB translated game directory or user preferences.

---

## License & Process-Isolation Boundary

See the root [`LICENSE`](LICENSE) and [`THIRD_PARTY_NOTICES.txt`](THIRD_PARTY_NOTICES.txt) for complete licensing terms:

- **Launcher UI Shell (`tools/installer/`) — MIT License**:
  - Covers only the launcher UI shell and test sources under `tools/installer/` (full text in root [`LICENSE`](LICENSE) Section 1).
- **Offline Shader Compiler (`tools/shader_compiler/`) — GNU GPL v3.0**:
  - Scoped strictly to `tools/shader_compiler/`, containing the standalone batch shader compiler `shader_compiler` (`src/main.rs`) and its translator library `gfx10_dxil` (derived from the GPL-3.0 upstream project VIctory / larp `crates/victory-shader`).
  - Full GPL-3.0 text: [`tools/shader_compiler/LICENSE`](tools/shader_compiler/LICENSE); upstream attribution, prominent modifications, and corresponding source notice: [`tools/shader_compiler/NOTICE`](tools/shader_compiler/NOTICE).
  - In binary distributions, `tools/shader_compiler.exe` runs **strictly as an independent external CLI subprocess** and is never statically or dynamically linked into any other binary.
- **Core Native Runtime & Offline Toolchain (`runtime/`, `tools/*`, `docs/`, `scripts/`) — GNU GPL v3.0**:
  - Includes full source for `snap_native.dll`, `snap_platform.dll`, `pe_relinker.exe`, `rpf9_cooker.exe`, `bink_cooker.exe`, `pso_prewarm.exe`, `adapter_probe.exe`, `gpu_healthcheck.exe`, `r209_audit.exe`, `xm_c.dll`, and `arch_guard` under GNU GPL v3.0 (full text in [`COPYING`](COPYING)).
- **Third-Party Permissive & Microsoft Redistributable Components**:
  - All permissive upstream notices (MIT / Apache-2.0 / Unlicense) and Microsoft redistributable notices (`tools/dxil.dll`, `d3d12/D3D12Core.dll` Agility SDK `1.621.0`) are listed in [`THIRD_PARTY_NOTICES.txt`](THIRD_PARTY_NOTICES.txt).

---

## Build from source

### 0. Core Runtime & Full Offline Toolchain (Rust Workspace, GNU GPL v3.0)

**Prerequisites**:
- 64-bit Windows 10 2004+ / Windows 11;
- Rust toolchain (`x86_64-pc-windows-msvc`, supporting `edition = "2024"`, e.g., `rustc 1.85+`) with MSVC Build Tools & Windows 10/11 SDK;
- Python 3.10+ (for running `bridge_guard.py`).

#### Build All Core DLLs & Offline Tools

```powershell
# Build all 11 workspace crates in release mode (add --offline when crates are cached)
cargo build --release --locked --workspace
```

Output artifacts in `target/release/`:
- `snap_native.dll` — native D3D12 graphics/memory/sync/DXR backend
- `snap_platform.dll` — native Windows platform services (Raw Input KBM, audio/XMA2/Opus, DirectStorage, saves, video)
- `pe_relinker.exe` — build-time PE relinker & engine patcher
- `rpf9_cooker.exe`, `bink_cooker.exe`, `xm_c.dll`, `shader_compiler.exe`, `shader_src_compiler.exe`, `shader_verify.exe`, `pso_prewarm.exe`, `adapter_probe.exe`, `gpu_healthcheck.exe`, `r209_audit.exe` — offline cooking, clean-room HLSL compiler & verification tools

> Note: Offline shader signing and clean-room HLSL compilation use `dxil.dll` and `dxcompiler.dll` from the Windows SDK; running on Windows 10 or packaging requires the unmodified Microsoft `Microsoft.Direct3D.D3D12` (Agility SDK `1.621.0`) `D3D12Core.dll` placed under `d3d12/` (none of these Microsoft binaries are committed to this source repo; see [`THIRD_PARTY_NOTICES.txt`](THIRD_PARTY_NOTICES.txt)).

#### Run Core Unit Tests & Architecture Guard

```powershell
# Core unit tests (396 total across runtime + offline tools)
cargo test --release --locked -p gta6_native --lib
cargo test --release --locked -p gta6_platform --lib
cargo test --release --locked -p pe_relinker
cargo test --release --locked -p rpf9_cooker
cargo test --release --locked -p bink_cooker
cargo test --release --locked -p shader_src_compiler
cargo test --release --locked -p shader_verify

# Architecture guard: verify runtime/ line count, bridge markers & 4B/5B inventory (expects EXIT 0)
python tools/arch_guard/bridge_guard.py --report --check-inventory
```

#### Byte-Identical Reproducible Build Verification Against Official Releases

```powershell
$root = (Get-Location).Path
$env:CARGO_PROFILE_RELEASE_DEBUG = '0'
$env:CARGO_PROFILE_RELEASE_STRIP = 'symbols'
$env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$HOME=home$([char]31)--remap-path-prefix=$root=source$([char]31)-C$([char]31)link-arg=/Brepro"
cargo build --release --locked --workspace
```

With the same Rust MSVC toolchain, all 10 built release artifacts (`snap_native.dll`, `snap_platform.dll`, `pe_relinker.exe`, `rpf9_cooker.exe`, `bink_cooker.exe`, `shader_compiler.exe`, `shader_src_compiler.exe`, `pso_prewarm.exe`, `adapter_probe.exe`, `xm_c.dll`) match the shipped `snap-0.1.0.zip` **bit-for-bit by SHA-256** (see [`docs/native/OPEN_SOURCE_AUDIT.md`](docs/native/OPEN_SOURCE_AUDIT.md) §6).

---

### 1. Launcher UI Shell (`tools/installer/`, MIT)

Requirements: 64-bit Windows with built-in `.NET Framework 4.8` (`csc.exe` and WPF assemblies; Visual Studio is not required).

#### Build `SnapLauncher.exe` (GitHub Releases update channel)

```powershell
$csc = Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
$wpf = Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\WPF'
& $csc /nologo /warnaserror+ /define:GITHUB_RELEASE /target:winexe /platform:x64 /optimize+ /debug- /utf8output `
    /win32manifest:tools\installer\app.manifest `
    "/r:$(Join-Path $wpf 'PresentationFramework.dll')" `
    "/r:$(Join-Path $wpf 'PresentationCore.dll')" `
    "/r:$(Join-Path $wpf 'WindowsBase.dll')" `
    /r:System.Xaml.dll `
    /r:System.Windows.Forms.dll /r:System.Drawing.dll `
    /r:System.IO.Compression.dll /r:System.IO.Compression.FileSystem.dll `
    /out:SnapLauncher.exe `
    tools\installer\Program.cs `
    tools\installer\LauncherDirectionH.cs `
    tools\installer\NvProfile.cs
```

#### Run Public Launcher Build & Standalone Regression Tests

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File tools\installer\tests\run_launcher_tests.ps1
```

This script builds the launcher shell with `/warnaserror+ /define:GITHUB_RELEASE` and executes all standalone regression tests in `tools/installer/tests/LauncherRegressionTests.cs` (no closed-source cooking binaries required).

---

### 2. Offline Shader Compiler (`tools/shader_compiler/`, GNU GPL v3.0)

Requirements: Windows x64 + Rust toolchain (`edition = "2024"`, `x86_64-pc-windows-msvc`; supports `--offline --locked` reproducible builds).

#### Build `shader_compiler.exe`

```powershell
cargo build --release --locked -p shader_compiler
```

Output binary: `target/release/shader_compiler.exe`. Offline DXIL validation and signing require Microsoft's redistributable `dxil.dll` (placed alongside the binary or located in the Windows SDK).

#### Run Tests

```powershell
# CLI crate tests
cargo test --release --locked -p shader_compiler

# Targeted tests for ExecuteIndirect, Wave32 equivalence, 16-bit typed-int buffers, rcp precision, and Wave32 uniform folding
cargo test --release --locked -p gfx10_dxil ei_fold
cargo test --release --locked -p gfx10_dxil wave32_equiv
cargo test --release --locked -p gfx10_dxil typed_int
cargo test --release --locked -p gfx10_dxil refine_rcp_nearest
cargo test --release --locked -p gfx10_dxil wave32_uniform_table

# Full translator library test suite (skips tests requiring shaders.rpf by default;
# Note: 26 legacy upstream valu_tests / wave64_tests still expect an older root-input
# layout, while all core IR, optimizer, rayquery, timing, Wave32, and EI pass tests pass)
cargo test --release --locked -p gfx10_dxil
```

To run the offline rayquery shader validation tests against a read-only original `shaders.rpf`:

```powershell
$env:GTA6_SHADERS_RPF = "path\to\shaders.rpf"
cargo test --release --locked -p gfx10_dxil rayquery_gi_tests
```

---

## Binary Releases to Corresponding Source Tag Mapping (GPL-3.0 §6)

Every distributed `tools/shader_compiler.exe` binary maps directly to an exact source tag in this repository:

| Release Package | Bundled `tools/shader_compiler.exe` SHA-256 | Corresponding Source Tag | Notes |
|---|---|---|---|
| `snap-04b9953` (`seq=670`) | `07317BA29577E866B84DAA1F21324B5DD0BF19766D862D0A46E90CBB97DC1BC4` | [`shader-compiler-7ee48bd`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-7ee48bd) | Matches `04b9953` compiler source; `7ee48bd` only removed a local test path in `#[cfg(test)]` with zero release-code changes. |
| `snap-ab6962c` (`seq=676`) | `07317BA29577E866B84DAA1F21324B5DD0BF19766D862D0A46E90CBB97DC1BC4` | [`shader-compiler-7ee48bd`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-7ee48bd) | Byte-identical `tools/shader_compiler.exe`. |
| `snap-fe9a88b` (`seq=680`) | `07317BA29577E866B84DAA1F21324B5DD0BF19766D862D0A46E90CBB97DC1BC4` | [`shader-compiler-7ee48bd`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-7ee48bd) | Added bundled D3D12 Agility SDK 1.621.0; `tools/shader_compiler.exe` unchanged. |
| `snap-fe9eb24` (`seq=685`) | `46607B6FF56F8969FFECB02117633AD4A8AC22AD214A0EFA1B9F75A809802140` | [`shader-compiler-ff93564`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-ff93564) | Added generic Wave32 lane-pair lowering and pre-barrier early-out stripping (`lane_pairs.rs`, `wave32_audit.rs`, `wave32_equiv_tests.rs`). |
| `snap-bf4b935` (`seq=695`) | `8093F9530B85E85533F7F3C5E4F4D1048E6DC5C8B8D842C160FBB2EADC8074BD` | [`shader-compiler-56d553e`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-56d553e) | Added `ei_fold::ProducerMeshTessCalcChunkOffsets` fixing indirect `DispatchMesh` args `(X,0,0) -> (X,1,1)` (black terrain/rock fix). |
| `snap-0.0.1` (`seq=723`, [`v0.0.1`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.1)) | `3F9D44D0E2CA2FBA578504DC78FC750572C679CF4305DFA0CDC12C9499882476` | [`shader-compiler-7fc4f72`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-7fc4f72) | Added 4K `>65535` dispatch folding, 9-bit `tileY` widening, and fixed `lane_pairs.rs` Wave32 `apply_ei_fold` invocation (4K bottom bright-spot & dispatch fixes). |
| `snap-0.0.2` (`seq=730`, [`v0.0.2`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.2)) | `37C6D7B49461434809C5AE935DE70AF9A54905FEC18314C3A2028EFA2AAAA7E1` | [`shader-compiler-bab088f`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bab088f) | Added 16-bit integer typed-buffer lowering (`typed_int.rs`), Wave32 PS `nonUniformIndex` & `LKI-05` gating, Wave32 `v_rcp_f32` IEEE refinement, `ds_swizzle_b32` inactive-lane zeroing, and Wave32 redundant `waveReadLaneFirst` folding. |
| `snap-0.0.3` (`seq=735`, [`v0.0.3`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.3)) | `37C6D7B49461434809C5AE935DE70AF9A54905FEC18314C3A2028EFA2AAAA7E1` | [`shader-compiler-bab088f`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bab088f) | Byte-identical `tools/shader_compiler.exe` to `0.0.2`. |
| `snap-0.0.4` (`seq=740`, [`v0.0.4`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.4)) | `37C6D7B49461434809C5AE935DE70AF9A54905FEC18314C3A2028EFA2AAAA7E1` | [`shader-compiler-bab088f`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bab088f) | Byte-identical `tools/shader_compiler.exe` to `0.0.2`. |
| `snap-0.0.5` (`seq=743`, [`v0.0.5`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.5)) | `37C6D7B49461434809C5AE935DE70AF9A54905FEC18314C3A2028EFA2AAAA7E1` | [`shader-compiler-bab088f`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bab088f) | Byte-identical `tools/shader_compiler.exe` to `0.0.2`. |
| `snap-0.0.6` (`seq=745`, [`v0.0.6`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.6)) | `37C6D7B49461434809C5AE935DE70AF9A54905FEC18314C3A2028EFA2AAAA7E1` | [`shader-compiler-bab088f`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bab088f) | Byte-identical `tools/shader_compiler.exe` to `0.0.2`. |
| `snap-0.0.7` (`seq=750`, [`v0.0.7`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.7)) | `DAD8C1C6EB496B49DDBBB23E2F26ED497D89DD57C9760C4A18E3563A6D6F8C81` | [`shader-compiler-857219e`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-857219e) | Preserved unfused two-rounding `v_mad`/`v_mac` in geometry stages and `!dx.precise` across the `SV_Position` backward slice (eliminates NVIDIA ped Early-Z black blotches). |
| `snap-0.0.8` (`seq=766`, [`v0.0.8`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.8)) | `35701B82BA63589A3B4F295EF7BB2B8DC092A51E16D2A57DD5C32B489181B94D` | [`shader-compiler-c76541a`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c76541a) | Cross-vendor offline passes (OPT2–OPT4): Wave32 static-safe `max_min`/`fract` & signed-zero-insensitive pruning, enhanced `lane_pairs` guard sinking / dead-half skip / uniform single-evaluation, and dynamic `setMeshOutputCounts` with redundant prologue `emitIndices` elimination across all 8,765 Mesh Shaders. |
| `snap-0.0.9` (`seq=780`, [`v0.0.9`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.9)) | `0C599D694DA93F765851AE56D51CCA5C2E8E21780AEA6C65494A443907C97651` | [`shader-compiler-10ab7fe`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-10ab7fe) | General Performance Optimization R2: deep Wave32 `lane_pairs` compiler passes (`mask_bits`/`waveAnyTrue` collapsing, native SM 6.6 `wave_section` lowering, dominator-tree `phi` & partial-use guarded-select sinking `sink_guarded_selects`, `-995,323` Wave32 instructions). |
| `snap-0.0.10` (`seq=783`, [`v0.0.10`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.10)) | `0C599D694DA93F765851AE56D51CCA5C2E8E21780AEA6C65494A443907C97651` | [`shader-compiler-10ab7fe`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-10ab7fe) | Byte-identical `tools/shader_compiler.exe` to `0.0.9`. |
| `snap-0.0.11` (`seq=803`, [`v0.0.11`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.11)) | `0C599D694DA93F765851AE56D51CCA5C2E8E21780AEA6C65494A443907C97651` | [`shader-compiler-10ab7fe`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-10ab7fe) | Byte-identical `tools/shader_compiler.exe` to `0.0.9`. |
| `snap-0.0.12` (`seq=822`, [`v0.0.12`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.12)) | `4F3DD6085ED9F7BF93ABEEE632C7BB5C75339E2136053702AE15B772AD352441` | [`shader-compiler-c0b1781`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c0b1781) | Added generic self-verifying pure-read decision-DAG collapsing pass (`dag_collapse.rs`) and explicit waterfall-loop `getDimensions` uniformity preservation (`opt.rs::localize_heap_handles()`, fixing AMD RX 6000 / RDNA2 driver PBQP prewarm crashes offline). |
| `snap-0.0.13` (`seq=831`, [`v0.0.13`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.13)) | `B99D2D1BAD127F309B0C982699320797306DE50205E9FED0B381D56E6D61E702` | [`shader-compiler-c3f61d5`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c3f61d5) | Added pixel-shader non-entry-only `loadInput.f32` implicit-derivative sample coordinate guard (`opt.rs::guard_sunk_input_sample_coords()`, IEEE-754 bit-exact `fadd -0.0`), fixing AMD RDNA2 driver `32.0.21045.35002` Step 8 prewarm `amdxc64+0xcdef1c` null-dereference crashes offline. |
| `snap-0.0.14` (`seq=836`, [`v0.0.14`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.14)) | `B99D2D1BAD127F309B0C982699320797306DE50205E9FED0B381D56E6D61E702` | [`shader-compiler-c3f61d5`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c3f61d5) | Byte-identical `tools/shader_compiler.exe` to `0.0.13`. |
| `snap-0.0.15` (`seq=868`, [`v0.0.15`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.15)) | `B99D2D1BAD127F309B0C982699320797306DE50205E9FED0B381D56E6D61E702` | [`shader-compiler-c3f61d5`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c3f61d5) | Byte-identical `tools/shader_compiler.exe` to `0.0.13`. |
| `snap-0.0.16` (`seq=881`, [`v0.0.16`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.16)) | `B99D2D1BAD127F309B0C982699320797306DE50205E9FED0B381D56E6D61E702` | [`shader-compiler-c3f61d5`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c3f61d5) | Byte-identical `tools/shader_compiler.exe` to `0.0.13`. |
| `snap-0.0.17` (`seq=904`, [`v0.0.17`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.17)) | `B99D2D1BAD127F309B0C982699320797306DE50205E9FED0B381D56E6D61E702` | [`shader-compiler-c3f61d5`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c3f61d5) | Byte-identical `tools/shader_compiler.exe` to `0.0.13`. |
| `snap-0.0.17a` (`seq=910`, [`v0.0.17a`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.17a)) | `B99D2D1BAD127F309B0C982699320797306DE50205E9FED0B381D56E6D61E702` | [`shader-compiler-c3f61d5`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c3f61d5) | Byte-identical `tools/shader_compiler.exe` to `0.0.13`; full core source now open-source under GPL-3.0. |
| `snap-0.0.18` (`seq=949`, [`v0.0.18`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.18)) | `B99D2D1BAD127F309B0C982699320797306DE50205E9FED0B381D56E6D61E702` | [`shader-compiler-c3f61d5`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c3f61d5) | Byte-identical `tools/shader_compiler.exe` to `0.0.13`; full 0.0.18 core source synced on `main`/`source` & `v0.0.18` (GPL-3.0). |
| `snap-0.0.18a`–`0.0.19` (`seq=953`–`967`) | `B99D2D1BAD127F309B0C982699320797306DE50205E9FED0B381D56E6D61E702` | [`shader-compiler-c3f61d5`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c3f61d5) | Byte-identical `tools/shader_compiler.exe` to `0.0.13`, reusing `shader-compiler-c3f61d5`. |
| **`snap-0.1.0`** (`seq=1055`, [`v0.1.0`](https://github.com/Native-Game-S/Snap/releases/tag/v0.1.0)) | `FB5FEC8BA516A7782FF6021E3F5A1AD321B458C21066439CB1F42522A1012754` | [`shader-compiler-3d13fd6`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-3d13fd6) | Added `sr_fullres.rs` (`gi=3` full-resolution RT specular reflections with deterministic `BTreeSet`), NVIDIA Generic Perf R1 offline `lane_pairs`/DXIL passes, and `split_lds` hardening; full 0.1.0 core source & first 16 clean-room HLSL shaders synced on `main`/`source` & `v0.1.0` (GPL-3.0). |
| `snap-0.1.1`–`0.1.2` (`seq=1083`–`1091`) | `F258E35C53328BD7A116C205C0A7455BF853AE3D9D7BE38E1B16CC18D8D6DF2D` | [`shader-compiler-afe7ad9`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-afe7ad9) | Fixed FSR/FG 8×8 dark blocks & Poisson blotches (BUG #30) and classic RT local shadows offline; byte-identical in `0.1.2`. |
| `snap-0.1.3`–`0.1.3b` (`seq=1122`–`1126`, [`v0.1.3b`](https://github.com/Native-Game-S/Snap/releases/tag/v0.1.3b)) | `6345430FBAFF6FF385D2A94D27281383350400BD9D9E3BF0F1313C7035C65322` | [`shader-compiler-249288f`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-249288f) | Fixed DXR/helper-lane car-paint flicker and `GI=3` water reflections offline; byte-identical in `0.1.3a`/`0.1.3b`. |
| `snap-0.1.4a` (`seq=1201`, [`v0.1.4a`](https://github.com/Native-Game-S/Snap/releases/tag/v0.1.4a)) | `109A04787BC0B4593AF5B56C04112C160D7F10DB62EF1BBA2F5D45D38BC148C9` | [`shader-compiler-7ae1bfb`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-7ae1bfb) | Launcher-only hotfix (broken `0.1.4` pulled); `tools/shader_compiler.exe` and all native Rust binaries are byte-identical to `0.1.4`, including `t1_material_depth.rs` (zero bridge markers) and 59 active clean-room HLSL shaders (GPL-3.0). |
| `snap-0.1.4b` (`seq=1202`, [`v0.1.4b`](https://github.com/Native-Game-S/Snap/releases/tag/v0.1.4b)) | `553E587BE35DFB1474A1AF75137FFE6DD53E81F3298D4D9B6E60F02D3CBE9AB6` | [`shader-compiler-bb08888`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bb08888) | Added generic LDS `atomicrmw sub` / negated-operand `atomicrmw add` -> lock-free `cmpxchg` loop pass (`opt.rs::rewrite_lds_atomic_sub_to_cmpxchg`, fixing NVIDIA Blackwell `0x8007000E`; only `weatherParticle:CS_BeginUpdate_f7374ac1_Wrapped` changes out of 25,906 shaders) and fixed `lower.rs` `pred::IUGE` integer predicate (GPL-3.0). |
| `v0.1.4c` (`seq=1205`, [`v0.1.4c`](https://github.com/Native-Game-S/Snap/releases/tag/v0.1.4c)) | `553E587BE35DFB1474A1AF75137FFE6DD53E81F3298D4D9B6E60F02D3CBE9AB6` | [`shader-compiler-bb08888`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bb08888) | `tools/shader_compiler.exe` and all offline tools are byte-identical to `0.1.4b` (reuses tag `shader-compiler-bb08888`); added 14 Clean-Room HLSL `rtdirectionalshadows` shaders (`59 -> 73` active, fixing missing alpha-cutout metal pole/fence RT shadows) and updated built-in PSO hot-sets (GPL-3.0). |
| `v0.1.5` (`seq=1210`, [`v0.1.5`](https://github.com/Native-Game-S/Snap/releases/tag/v0.1.5)) | `553E587BE35DFB1474A1AF75137FFE6DD53E81F3298D4D9B6E60F02D3CBE9AB6` | [`shader-compiler-bb08888`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bb08888) | `tools/shader_compiler.exe` is byte-identical to `0.1.4b`/`0.1.4c` (reuses tag `shader-compiler-bb08888`); full Snap rebrand, unified gauntlet launcher with 5.2s breathing glow & 60fps shatter FX, and all 73 Clean-Room HLSL shaders optimized to 0-RED ceiling (GPL-3.0). |
| `v0.1.5a` (`seq=1212`, [`v0.1.5a`](https://github.com/Native-Game-S/Snap/releases/tag/v0.1.5a)) | `553E587BE35DFB1474A1AF75137FFE6DD53E81F3298D4D9B6E60F02D3CBE9AB6` | [`shader-compiler-bb08888`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bb08888) | `tools/shader_compiler.exe` and all offline tools are byte-identical to `0.1.5` (reuses tag `shader-compiler-bb08888`); adds isolated Save Vault backup/transactional restore + seamless `0.1.0–0.1.4c` read-only config inheritance and save-loss root fixes (GPL-3.0). |
| **`snap-0.1.6`** (`seq=1283`, [`v0.1.6`](https://github.com/Native-Game-S/Snap/releases/tag/v0.1.6)) | `C69DF0C380B8529AF6E128549BD2D6C6B9C5A9EAEA9AD5870CD00DA5C9BA519B` | [`shader-compiler-e2f2973`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-e2f2973) | Offline compiler adds Wave32 PS `v_mbcnt_lo(-1,b)` full host lane index (fixing 146 PS `y % 8` 4-frame stripe flicker), BoolOp DAG, Mesh output hoist & live-range shrink, empty-edge diamond fold, FTZ `-0.0`, `lane_pairs` batching & Wave32 UNORM/SNORM; runtime adds XeSS 3.0.2 + Anti-Lag 2 + 119 Clean-Room HLSL + non-ReBAR & hair root fixes (GPL-3.0). |

---

## Directory Structure

```text
.
├── Cargo.toml                        # Complete 11-crate Rust workspace (runtime + all offline tools)
├── Cargo.lock                        # Locked Rust dependencies for offline/reproducible builds
├── VERSION                           # Current semantic version (0.1.6)
├── COPYING                           # Full GNU GPL v3.0 license text
├── LICENSE                           # License overview & component boundaries (GPL-3.0 core / MIT launcher)
├── THIRD_PARTY_NOTICES.txt           # Third-party permissive & Microsoft/AMD redistributable notices
├── AGENTS.md                         # Zero-bridge native architecture rules & verification standards
├── README.md / README.en.md          # Bilingual documentation, build instructions & release history
├── mods_sdk/ / examples/             # GNU GPL v3.0: native Mod pure-C ABI header & sample mods
├── shaders_src/                      # GNU GPL v3.0: clean-room HLSL source shaders (59 active + manifest)
├── runtime/                          # GNU GPL v3.0: core native runtime libraries
│   ├── minidump.rs                   # BlackBox crash minidump helper
│   ├── native/                       # snap_native.dll (D3D12 native graphics/memory/sync/DXR/OSD)
│   └── platform/                     # snap_platform.dll (native KBM, audio/XMA2/Opus, storage, saves)
├── tools/                            # Offline cooking, relinking, auditing & launcher toolchain
│   ├── pe_relinker/                  # GNU GPL v3.0: build-time EXE relinker & patch definitions
│   ├── rpf9_cooker/                  # GNU GPL v3.0: offline asset/texture/signature cooker
│   ├── bink_cooker/                  # GNU GPL v3.0: D3D12 hardware offline video encoder
│   ├── shader_compiler/              # GNU GPL v3.0: GFX10.3 → SM 6.6 DXIL offline compiler
│   ├── shader_src_compiler/          # GNU GPL v3.0: clean-room HLSL → G6DX offline compiler (DXC)
│   ├── shader_verify/                # GNU GPL v3.0: offline shader snapshot replay & numerical verifier
│   ├── pso_prewarm/                  # GNU GPL v3.0: PSO manifest & prewarm utility
│   ├── arch_guard/                   # GNU GPL v3.0: zero-bridge architecture guard (bridge_guard.py)
│   ├── gpu_healthcheck/              # GNU GPL v3.0: D3D12 GPU healthcheck utility
│   ├── r209_audit/                   # GNU GPL v3.0: offline texture layout auditor
│   ├── installer/                    # MIT License: single-EXE WPF launcher UI shell & regression tests
│   └── bench/ / creator/ / frame_census/ / routes/ / user_mark/
├── docs/                             # GNU GPL v3.0: ABI boundary, bridge inventory, audit, showcase & design docs
├── scripts/                          # GNU GPL v3.0: playtest, build, packaging & portable scripts
└── config/                           # Default runtime settings template
```
