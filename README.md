# Snap

**Native Windows D3D12 Port — Zero Runtime Bridge, Zero Emulation**

[GitHub Releases](https://github.com/Native-Game-S/Snap/releases) · [GTA HUB Mirror](https://git.gtahub.st/doomsday-native/Snap) · [License (GPL-3.0 / MIT)](LICENSE) · [Third-Party Notices](THIRD_PARTY_NOTICES.txt)

Snap is an in-progress **native Windows D3D12 port** of the Xbox Series edition (`1.0.2.1`). Rather than using a runtime compatibility layer, translator, or engine hooks, Snap relinks the executable into a native Windows binary at build time, replaces the console graphics and platform layers wholesale with native D3D12 / Win32 implementations, and compiles all console GFX10.3 shaders offline into SM 6.6 DXIL (Wave64 & Wave32) alongside clean-room HLSL source shaders. Nothing is forwarded, translated, or emulated at runtime.

> [!IMPORTANT]
> **Disclaimer & Asset Boundary**: This project is not affiliated with Rockstar Games or Take-Two Interactive. Neither this repository nor any release archive contains original game files, copyrighted assets, cryptographic keys, or cooked game data. Users must supply their own legally owned Xbox Series (`1.0.2.1`) files.

---

## Latest Release — [`v0.1.8`](https://github.com/Native-Game-S/Snap/releases/tag/v0.1.8)

Full release notes and older changelogs are published on the [Releases page](https://github.com/Native-Game-S/Snap/releases).

- **P0 Indoor GPU TDR Fix & Compile-Time CFG Gate**: Fixed DXC miscompiling `CS_ShadowRenderTiledCascadesCBPPPC` (all 4 Wave64 & Wave32 variants) into an unconditional 2-block infinite loop on indoor door/window portals (`0x887A0006`); added `verify_no_dxc_phi_trap_loops` compile-time CFG guard in `shader_src_compiler` (`0/336` loops).
- **Pixel Shader WQM Demote-to-Helper Fix**: Fixed `gfx10_dxil` lowering WQM `demote-to-helper` as early-return across 4,863 pixel shaders (9,102 sites), emitting native SM 6.6 `dx.op.discard` to preserve 2×2 quad helper lanes for derivatives and eliminating floating 1px green canopy border artifacts (`25,906/25,906` dual-wave DXIL validated, `0` errors).
- **336 Clean-Room SM 6.6 HLSL Shaders** (`126 → 336`): Added Mesh Shaders Batch 1 (14 hot GBuffer + CSM clusters, 183 keys) and Priority 1A 27 hot foliage, terrain, and structure LOD PS/CS.
- **Sparse Terrain & Pure-Native Movie Audio**: Fixed 284 non-packed-tail sparse terrain textures failing to promote mip 0/1 after R6 offset-0 decommit (eliminating black distant slopes while preserving `229.6 MiB` R6 savings); added offline Media Foundation AAC-LC extraction feeding RAGE's native `audRingBuffer` (`0` `BINKSND` emulation, safe incremental upgrade for existing users).
- **Third-Party Proxy DLL Guard & GPU Forensics**: Isolated `winmm.dll` / `version.dll` loading to `System32` (`LOAD_LIBRARY_SEARCH_SYSTEM32`), added zero-hook read-only GPU spoof / proxy DLL detection and launcher pre-launch scanning, plus 65,536-slot lazy-allocated GPU hang forensics (`GTA6_DIAG_HANG=0` default OFF, zero steady-state overhead).
- **Tri-Vendor Upscaling, Frame Generation & Low Latency**: Native AMD FidelityFX SDK v2.4.0 (FSR 4.1.2 / FSR 3.1 / FG 4.0.2) + Anti-Lag 2.0, NVIDIA Streamline v2.14.16 (DLSS / DLAA / DLSS-G / Reflex, credited to [@ENiGMiST4X](https://github.com/ENiGMiST4X)), and Intel XeSS 3 SDK v3.0.2 (XeSS / XeSS-FG / XeLL).
- **Verification**: `bridge_guard.py` = `0` bridge markers (`0` R2 remaining); Wave32 WARP 75s Debug+GBV `0` errors; RX 9070 1440p 1:1 Series X native (`newgame` `66.13 fps`, `apt201_r2` interior `65.12 fps`, `peacock_day` `54.45 fps`, `fg_fresh_pso=0`, `d3d12_errors=0`).

---

## Architecture

| Component | Path | License | Role |
|---|---|---|---|
| **Native Runtime** | [`runtime/native/`](runtime/native/), [`runtime/platform/`](runtime/platform/) | GNU GPL v3.0 | Native D3D12 graphics/memory/sync/DXR backend (`snap_native.dll`) and Windows platform services (`snap_platform.dll`: Raw Input KBM, audio/XMA2/Opus/AAC, DirectStorage, saves, video) |
| **Offline Toolchain** | [`tools/`](tools/) | GNU GPL v3.0 | Build-time PE relinker (`pe_relinker`), asset/texture/signature cooker (`rpf9_cooker`), D3D12 hardware video + AAC cooker (`bink_cooker`), GFX10.3 → SM 6.6 DXIL compiler (`shader_compiler`), clean-room HLSL compiler (`shader_src_compiler`), PSO prewarmer (`pso_prewarm`), architecture guard (`arch_guard`) |
| **Clean-Room HLSL** | [`shaders_src/`](shaders_src/) | GNU GPL v3.0 | 336 active clean-room SM 6.6 HLSL source shaders compiled offline via DXC for Wave64 & Wave32 |
| **Launcher UI Shell** | [`tools/installer/`](tools/installer/) | MIT | Single-EXE .NET 4.8 WPF installer & launcher (`SnapLauncher.exe`), hardware checks, Save Vault, updater, and regression tests |

---

## System Requirements

| Component | Minimum | Recommended |
|---|---|---|
| **OS** | 64-bit Windows 10 2004 (19041)+ with D3D12 Enhanced Barriers driver support | 64-bit Windows 11 22H2 / 24H2+ |
| **CPU** | x86-64 with AVX2, FMA, F16C, BMI1/2, ADX, LZCNT, AES-NI, PCLMULQDQ, MOVBE, POPCNT, SSE4.2 (Intel 6th Gen+ / AMD Ryzen 1000+) | Modern 6-core / 12-thread CPU or higher (AMD Zen 2+ enables native path) |
| **GPU** | AMD RX 6000+ / NVIDIA RTX 20+ with DXR 1.1, Mesh Shaders, Enhanced Barriers, SM 6.6, 1M View Heap | AMD RX 7000/9000 / NVIDIA RTX 40+ (end-to-end verified on RX 9070 16 GB & RTX 4060 Ti 16 GB) |
| **VRAM** | **12 GB** | **16 GB+** |
| **System RAM** | **16 GB** (requires ≥ 16 GB system-managed Windows pagefile) | **32 GB+** |
| **Storage** | ≥ 320 GB free on SSD (~290 GB independent output, or ~234 GB with opt-in NTFS RO Source Reuse) | Non-system NVMe SSD with ≥ 320 GB free |
| **Input** | Native keyboard & mouse (no controller required) or XInput controller | Native KBM + Xbox controller seamlessly coexisting |

- **8 GB VRAM GPUs** are below the minimum specification: 1440p default max quality uses ~7.1–8.7 GiB local VRAM and may spill or trigger memory-protection exit (`0xDEAD0001`). Lowering resolution to 1080p or adjusting graphics settings is recommended on 8 GB cards.
- **Native 4K Default**: First launch defaults to Series X native 4K (`3840×2160` at 100% scale, no hidden scaling). Check the resolution picker in `SnapLauncher.exe` before launching on mid-range hardware.
- **Intel GPUs**: Currently untested and unsupported.

---

## Quick Start

1. Download the latest archive (`snap-0.1.8.zip` + `.sha256`) from [GitHub Releases](https://github.com/Native-Game-S/Snap/releases) (or split parts from [GTA HUB](https://git.gtahub.st/doomsday-native/Snap/releases)), verify the SHA-256 checksum, and extract into a standalone folder (**never** inside your original game directory).
2. Run `SnapLauncher.exe` and select:
   - **Original Game Location**: your legally owned Xbox Series `1.0.2.1` folder (strictly read-only).
   - **Output Directory**: a writable SSD directory with ≥ 320 GB free (e.g., `E:\Snap`).
3. Click the center **SNAP** button to run the 8-step local cooking pipeline and PSO prewarm. Existing `0.1.1+` installs automatically skip ~280 GB Steps 1–4 and all 789 video re-encodes when upgrading.
4. Choose your display resolution and click **Play**. Press `F1` to toggle the keybind HUD, `F10` for the performance OSD, and `F9` to capture diagnostic clips/telemetry.

> **Update Channel**: Public builds check `https://github.com/Native-Game-S/Snap/releases/latest/download/latest.json` manually via **Check Updates** (overridable via `--update-feed <url>` or `GTA6_UPDATE_FEED`). Updates never modify your cooked assets or `SaveVault`.

---

## Build from Source

### Prerequisites

- 64-bit Windows 10 2004+ / Windows 11
- Rust (`x86_64-pc-windows-msvc`, `rustc 1.85+` / Rust 2024 edition), MSVC Build Tools, and Windows 10/11 SDK (`dxil.dll`, `dxcompiler.dll`)
- `.NET Framework 4.8` (built into Windows; Visual Studio is not required for `SnapLauncher.exe`)
- Python 3.10+ (for `bridge_guard.py`)
- Microsoft D3D12 Agility SDK `1.621.0` (`D3D12Core.dll`, placed under `d3d12/` when running on Win10 or packaging; see [`THIRD_PARTY_NOTICES.txt`](THIRD_PARTY_NOTICES.txt))

### 1. Core Runtime & Offline Toolchain (Rust Workspace)

```powershell
# Build all workspace crates
cargo build --release --locked --workspace
```

**Reproducible release build** (matches shipped release binaries byte-for-byte with the same MSVC toolchain):

```powershell
$root = (Get-Location).Path
$env:CARGO_PROFILE_RELEASE_DEBUG = '0'
$env:CARGO_PROFILE_RELEASE_STRIP = 'symbols'
$env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$HOME=home$([char]31)--remap-path-prefix=$root=source$([char]31)-C$([char]31)target-cpu=x86-64-v3$([char]31)-C$([char]31)link-arg=/Brepro"
cargo build --release --locked --workspace
```

### 2. Unit Tests & Zero-Bridge Architecture Guard

```powershell
cargo test --release --locked -p gta6_native --lib
cargo test --release --locked -p gta6_platform --lib
cargo test --release --locked -p pe_relinker
cargo test --release --locked -p rpf9_cooker
cargo test --release --locked -p bink_cooker
cargo test --release --locked -p shader_src_compiler
cargo test --release --locked -p gfx10_dxil -- --test-threads=1

# Verify runtime line counts, zero bridge markers, and 4B/5B inventory parity (expects exit 0)
python tools/arch_guard/bridge_guard.py --report --check-inventory
```

### 3. Launcher UI Shell (`tools/installer/`, MIT)

```powershell
$csc = Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
$wpf = Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\WPF'
& $csc /nologo /warnaserror+ /define:GITHUB_RELEASE /target:winexe /platform:x64 /optimize+ /debug- /utf8output `
    /win32manifest:tools\installer\app.manifest `
    /win32icon:tools\installer\snap.ico `
    /resource:tools\installer\snap_hand.png,snap_hand.png `
    /resource:tools\installer\snap_icon_128.png,snap_icon_128.png `
    "/r:$(Join-Path $wpf 'PresentationFramework.dll')" `
    "/r:$(Join-Path $wpf 'PresentationCore.dll')" `
    "/r:$(Join-Path $wpf 'WindowsBase.dll')" `
    /r:System.Xaml.dll /r:System.Windows.Forms.dll /r:System.Drawing.dll `
    /r:System.IO.Compression.dll /r:System.IO.Compression.FileSystem.dll `
    /out:SnapLauncher.exe `
    tools\installer\Program.cs `
    tools\installer\LauncherDirectionH.cs `
    tools\installer\SnapDisintegrationFx.cs `
    tools\installer\SaveVault.cs `
    tools\installer\LauncherStrings.cs `
    scripts\portable\NvProfile.cs

# Run standalone launcher regression suite (524 tests)
powershell -NoProfile -ExecutionPolicy Bypass -File tools\installer\tests\run_launcher_tests.ps1
```

---

## Directory Structure

```text
.
├── Cargo.toml / Cargo.lock      # Rust workspace & locked dependencies
├── VERSION                      # Current semantic version (0.1.8)
├── COPYING / LICENSE            # GNU GPL v3.0 full text & component license boundaries
├── THIRD_PARTY_NOTICES.txt      # Third-party permissive & vendor redistributable notices
├── AGENTS.md                    # Zero-bridge architecture rules & acceptance gates
├── README.md                    # Project overview, requirements & build guide
├── runtime/                     # GNU GPL v3.0 — native runtime libraries
│   ├── minidump.rs              # BlackBox crash minidump helper
│   ├── native/                  # snap_native.dll (D3D12 graphics/memory/sync/DXR/OSD)
│   └── platform/                # snap_platform.dll (KBM, audio/XMA2/Opus/AAC, storage, saves, video)
├── shaders_src/                 # GNU GPL v3.0 — 336 active clean-room SM 6.6 HLSL shaders + manifest
├── tools/                       # Offline toolchain & launcher
│   ├── pe_relinker/             # GNU GPL v3.0 — build-time PE relinker & patch definitions
│   ├── rpf9_cooker/             # GNU GPL v3.0 — offline RPF9/TTPF/G6RG/signature cooker
│   ├── bink_cooker/             # GNU GPL v3.0 — D3D12 hardware video + MF AAC audio cooker
│   ├── shader_compiler/         # GNU GPL v3.0 — GFX10.3 → SM 6.6 DXIL offline compiler (gfx10_dxil)
│   ├── shader_src_compiler/     # GNU GPL v3.0 — clean-room HLSL → G6DX compiler & CFG guard
│   ├── shader_verify/           # GNU GPL v3.0 — offline shader snapshot replay verifier
│   ├── pso_prewarm/             # GNU GPL v3.0 — PSO manifest & prewarm utility
│   ├── arch_guard/              # GNU GPL v3.0 — zero-bridge architecture guard (bridge_guard.py)
│   ├── gpu_healthcheck/         # GNU GPL v3.0 — D3D12 GPU healthcheck utility
│   ├── r209_audit/              # GNU GPL v3.0 — offline texture layout auditor
│   ├── installer/               # MIT License  — SnapLauncher.exe WPF shell & regression suite
│   └── bench/ / creator/ / frame_census/ / routes/ / user_mark/
├── mods_sdk/ / examples/        # GNU GPL v3.0 — native pure-C Mod ABI header & samples
├── docs/                        # GNU GPL v3.0 — ABI boundary, bridge inventory & design reports
├── scripts/                     # GNU GPL v3.0 — build, packaging & portable helper scripts
└── config/                      # Default runtime settings template
```

---

## License & GPL-3.0 Source Tag Mapping

- **Core Native Runtime, Offline Toolchain, Shaders & Docs** (`runtime/`, `tools/*`, `shaders_src/`, `mods_sdk/`, `docs/`, `scripts/`): **GNU GPL v3.0** ([`COPYING`](COPYING), [`LICENSE`](LICENSE)).
- **Offline Shader Compiler** (`tools/shader_compiler/`): **GNU GPL v3.0** ([`tools/shader_compiler/LICENSE`](tools/shader_compiler/LICENSE), [`tools/shader_compiler/NOTICE`](tools/shader_compiler/NOTICE)), derived from upstream VIctory / larp `crates/victory-shader`. In binary distributions, `tools/shader_compiler.exe` runs strictly as an independent CLI subprocess.
- **Launcher UI Shell** (`tools/installer/`): **MIT License** ([`LICENSE`](LICENSE) §1).
- **Third-Party Redistributables**: Official signed Microsoft D3D12 Agility SDK `1.621.0`, Windows SDK `dxil.dll`/`dxcompiler.dll`, AMD FidelityFX SDK v2.4.0, NVIDIA Streamline v2.14.16, and Intel XeSS 3 SDK v3.0.2 are shipped in binary releases only (never committed to this source repository); see [`THIRD_PARTY_NOTICES.txt`](THIRD_PARTY_NOTICES.txt).

### Corresponding Source Tag Mapping (`tools/shader_compiler.exe`, GPL-3.0 §6)

| Release | `tools/shader_compiler.exe` SHA-256 | Source Tag | Summary |
|---|---|---|---|
| **`v0.1.8`** (`seq=1325`) | `3A6BAF017130D529E28B917F6294F4268C1690EB81A026B788FC8D1FA5767C42` | [`shader-compiler-dadfd32`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-dadfd32) | PS WQM `demote-to-helper` native `dx.op.discard` lowering across 4,863 pixel shaders (eliminates tree canopy green border artifacts) |
| `v0.1.7`–`v0.1.7a-rc1` (`seq=1303–1311`) | `1C1C4AFF8AFC9615C428A3986C0D78A3F016D3F726FE5BBE4377E36BA3F556BB` | [`shader-compiler-b6cd6df`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-b6cd6df) | Eliminated all 4,646 residual `WaveReadLaneFirst` waterfall loops across 25,906 shaders (Blackwell Wave32 hang fix) |
| `v0.1.6`–`v0.1.6a` (`seq=1283–1285`) | `C69DF0C380B8529AF6E128549BD2D6C6B9C5A9EAEA9AD5870CD00DA5C9BA519B` | [`shader-compiler-e2f2973`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-e2f2973) | Wave32 PS `v_mbcnt_lo(-1,b)` full host lane index (146-shader stripe flicker fix), BoolOp DAG, Mesh output hoist, diamond fold, FTZ `-0.0`, `lane_pairs` batching |

<details>
<summary>Historical GPL-3.0 tag mapping (<code>04b9953</code> – <code>v0.1.5a</code>)</summary>

| Release | `tools/shader_compiler.exe` SHA-256 | Source Tag |
|---|---|---|
| `v0.1.4b`–`v0.1.5a` (`seq=1202–1212`) | `553E587BE35DFB1474A1AF75137FFE6DD53E81F3298D4D9B6E60F02D3CBE9AB6` | [`shader-compiler-bb08888`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bb08888) |
| `v0.1.4a` (`seq=1201`) | `109A04787BC0B4593AF5B56C04112C160D7F10DB62EF1BBA2F5D45D38BC148C9` | [`shader-compiler-7ae1bfb`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-7ae1bfb) |
| `v0.1.3`–`v0.1.3b` (`seq=1122–1126`) | `6345430FBAFF6FF385D2A94D27281383350400BD9D9E3BF0F1313C7035C65322` | [`shader-compiler-249288f`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-249288f) |
| `v0.1.1`–`v0.1.2` (`seq=1083–1091`) | `F258E35C53328BD7A116C205C0A7455BF853AE3D9D7BE38E1B16CC18D8D6DF2D` | [`shader-compiler-afe7ad9`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-afe7ad9) |
| `v0.1.0` (`seq=1055`) | `FB5FEC8BA516A7782FF6021E3F5A1AD321B458C21066439CB1F42522A1012754` | [`shader-compiler-3d13fd6`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-3d13fd6) |
| `v0.0.13`–`v0.0.19` (`seq=831–967`) | `B99D2D1BAD127F309B0C982699320797306DE50205E9FED0B381D56E6D61E702` | [`shader-compiler-c3f61d5`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c3f61d5) |
| `v0.0.12` (`seq=822`) | `4F3DD6085ED9F7BF93ABEEE632C7BB5C75339E2136053702AE15B772AD352441` | [`shader-compiler-c0b1781`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c0b1781) |
| `v0.0.9`–`v0.0.11` (`seq=780–803`) | `0C599D694DA93F765851AE56D51CCA5C2E8E21780AEA6C65494A443907C97651` | [`shader-compiler-10ab7fe`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-10ab7fe) |
| `v0.0.8` (`seq=766`) | `35701B82BA63589A3B4F295EF7BB2B8DC092A51E16D2A57DD5C32B489181B94D` | [`shader-compiler-c76541a`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c76541a) |
| `v0.0.7` (`seq=750`) | `DAD8C1C6EB496B49DDBBB23E2F26ED497D89DD57C9760C4A18E3563A6D6F8C81` | [`shader-compiler-857219e`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-857219e) |
| `v0.0.2`–`v0.0.6` (`seq=730–745`) | `37C6D7B49461434809C5AE935DE70AF9A54905FEC18314C3A2028EFA2AAAA7E1` | [`shader-compiler-bab088f`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bab088f) |
| `v0.0.1` (`seq=723`) | `3F9D44D0E2CA2FBA578504DC78FC750572C679CF4305DFA0CDC12C9499882476` | [`shader-compiler-7fc4f72`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-7fc4f72) |
| `bf4b935` (`seq=695`) | `8093F9530B85E85533F7F3C5E4F4D1048E6DC5C8B8D842C160FBB2EADC8074BD` | [`shader-compiler-56d553e`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-56d553e) |
| `fe9eb24` (`seq=685`) | `46607B6FF56F8969FFECB02117633AD4A8AC22AD214A0EFA1B9F75A809802140` | [`shader-compiler-ff93564`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-ff93564) |
| `04b9953`–`fe9a88b` (`seq=670–680`) | `07317BA29577E866B84DAA1F21324B5DD0BF19766D862D0A46E90CBB97DC1BC4` | [`shader-compiler-7ee48bd`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-7ee48bd) |

</details>
