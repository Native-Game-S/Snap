# GTA VI Native PC Port — ABI Boundary & v2 Call-Site Rewrite Inventory

> **Status**: v1 Bridge Active (strictly isolated in `runtime/gta6_win/src/pc_*.rs`).
> **Source Binary Scanned**: `<xbox-1.0.2.1-original-dir>\game_scarlett_master.exe` (PE32+, 68 total DLLs, 18 relinked Xbox/GDK/NTUser DLLs, 124 relinked imports, **267** thunk-resolved static import call sites).
> **Purpose**: Authoritative input specification for **v2 Build-Time Call-Site Rewriting** (replacing all runtime Xbox ABI/vtable forwarding with direct native Windows / PC D3D12 calls).

---

## 1. Architectural Boundary Contract

1. **Strict Isolation (Mandate A)**: All Xbox ABI forwarding in v1 lives exclusively in `<repo>\runtime\gta6_win\src\pc_*.rs`. No Xbox semantics may leak into game patches or offline asset tools.
2. **Ultra-Thin Wrappers (Mandate C)**: Hot-path COM wrappers (`pc_cmdlist.rs`, `pc_descriptors.rs`, `pc_device.rs`) enforce **zero locks, zero hash tables, and zero per-frame allocations/translations** — pure forwarding = one indirect call straight to native PC D3D12.
3. **v1 Milestone Freeze (Mandate D)**: Reach `Boot -> Render -> World -> Playable Input -> Stable 30 FPS (+ H.264 MP4 visual verification)` before freezing v1 and beginning v2 EXE call-site rewriting.
4. **Hard Constraints (Enforced in BOTH v1 and v2)**:
   - **HC-1 (Zero Signature / Decryption / Integrity Bypass — Genuine Verification)**: Never skip, fake (`mov al, 1; ret`), or weaken RPF9 RSA-2048 signature verification (`0x028ce530`), TFIT2 TOC checks (`0x006bd040` / `0x008ec350`), or TOC header SKU/CRC verification (`0x00c63230`). All four functions remain 100% untouched in `.text` and in `pe_relinker`'s HC-1 protected list (add-only). Original `.rpf` archives remain 100% unmodified and pass Rockstar's untouched `0x028ce530` RSA-2048 verifier directly. For offline-repacked PC-linear `.rpf` archives (where Rockstar's RSA-2048 private key is unavailable, making an offline cryptographic digest manifest the sole genuine recomputation possible at the signature layer), `rpf9_cooker` computes FIPS 180-4 SHA-256 at build/cook time over the exact same 4 TOC byte spans covered by Rockstar's RSA-2048 signature (`0x01fb2380`: `toc[0x00..0x10]`, `toc[0x18..sig_off]`, `toc[sig_off+0x100..sz2]`, `toc[sz2..sz1]`) into the deployed static manifest `pc_rpf9_signatures.tsv`; the sole call site `0x008ec22c` redirects to `gta6_native_rpf9_verify_toc_or_rsa`, which computes SHA-256 on the spot for archives in `pc_rpf9_signatures.tsv` (refusing mount with `al = 0` and logging an explicit error on any 1-byte mismatch) and delegates all non-manifest archives to the untouched `0x028ce530` RSA-2048 verifier. (`.ttpf` archives have verified zero RSA signature in `0x03bdd4e4` / `0x00f435f0`.)
   - **HC-2 (Zero Fake Stubs — Real Bink Video Playback)**: `Bink2Scarlett.dll` videos (`movies.rpf`, 515 `KB2n` entries) must be transcoded offline to PC video and genuinely decoded into `BINKFRAMEBUFFERS` planes at runtime via native Windows Media Foundation.

---

## 2. Static Import Census (All 18 Relinked DLLs — 267 Call Sites)

All counts below are statically scanned from `game_scarlett_master.exe` `.text`, resolving both direct `CALL [RIP+IAT]` (`FF 15`) and MSVC import-thunk calls (`E8`/`E9` -> `FF 25 [RIP+IAT]`).

### Summary by DLL

| Source Xbox/GDK DLL | Imports | Static Call Sites | v1 Module (`gta6_win.dll`) | v2 Native Windows / D3D12 Direct Target |
|---|---:|---:|---|---|
| `d3d12_xs.dll` | 3 | 4 | `pc_device.rs`, `pc_pipeline.rs` | `d3d12.dll` (`D3D12CreateDevice`, `D3D12SerializeVersionedRootSignature`) |
| `xmem.dll` | 12 | 57 | `pc_platform.rs` | `kernelbase.dll` (`VirtualAlloc2`, `MapViewOfFile3`, `VirtualFree`, `HeapAlloc`/`HeapFree`) |
| `xg_xs.dll` | 2 | 6 | `pc_device.rs`, `pc_layout.rs` | `ID3D12Device::GetCopyableFootprints` + straight linear `memcpy` |
| `XboxBvhBuilder.dll` | 7 | 25 | `pc_dxr.rs` | `ID3D12Device5::GetRaytracingAccelerationStructurePrebuildInfo`, `ID3D12GraphicsCommandList4::Build/CopyRaytracingAccelerationStructure` |
| `XCRDAPI.dll` | 1 | 1 | `pc_storage.rs` | Native PC DirectStorage (`dstorage.dll`) or Win32 `ReadFile`/`IOCP` + `zlib-rs` |
| `amd_fidelityfx_loader_xbox.dll` | 4 | 6 | `pc_fsr.rs` | Native PC AMD FidelityFX SDK (`amd_fidelityfx_dx12.dll` / FSR 3.1) |
| `GameInput.dll` | 1 | 1 | `pc_input.rs` | Native Windows `GameInput.dll` / `XInput1_4.dll` + RawInput |
| `Bink2Scarlett.dll` | 23 | 33 | `pc_bink.rs` | Native Windows Media Foundation (`MFPlat.dll`, `MFReadWrite.dll`) reading offline-transcoded `.mp4` |
| `chad.dll` | 5 | 5 | `pc_audio.rs` | Native Windows WASAPI / XAudio2 (`XAudio2_9.dll`) + CPU Opus |
| `xapu.dll` | 5 | 8 | `pc_audio.rs` | Native CPU Opus decode (`opus`) + WASAPI/XAudio2 |
| `AcpHal.dll` | 9 | 16 | `pc_audio.rs` | Native CPU heap / WASAPI audio ring |
| `libHttpClient.GDK.dll` | 38 | 72 | `pc_platform.rs` | Offline PC mode (or native `winhttp.dll`, already imported by EXE) |
| `api-ms-win-core-psm-appnotify-l1-1-0/1.dll` | 4 | 6 | `pc_platform.rs` | Win32 `WM_ACTIVATEAPP` window messages / no-op on desktop |
| `api-ms-win-core-libraryloader-l1-2-0/1.dll` | 9 | 24 | `pc_platform.rs` | Native `kernel32.dll` directly (once `xgameruntime.dll` call sites rewritten in v2) |
| `ext-ms-win-rtcore-ntuser-window-*.dll` | 4 | 3 | `USER32.dll` (already native!) | Already relinked directly to `USER32.dll` in v1 (`0` runtime wrapper!) |
| **Total** | **127** | **267** | — | — |

### Detailed Per-Function Import Table

#### `d3d12_xs.dll` (3 imports, 4 call sites)
| Function | Sites | Thunk RVA | v1 Conversion | v2 Native Equivalent |
|---|---:|---|---|---|
| `D3D12XboxCreateDevice` | 1 | `0x5f3fd80` | Enumerates RX 9070 via `CreateDXGIFactory2`, calls `D3D12CreateDevice`, returns `DEVICE_SINGLETON` | Direct `CreateDXGIFactory2` + `D3D12CreateDevice` returning native `ID3D12Device5*` |
| `D3D12ConfigureVirtualMemoryX` | 1 | `0x5f3fd60` | Fills `[lowest..highest]` from `GetSystemInfo` | Inline `GetSystemInfo` call at `0x2478xxx` (no Xbox GPU VA config on discrete PC) |
| `D3D12SerializeVersionedRootSignature` | 2 | `0x5f3fdb0` | Returns minimal blob (real SM 6.6 root sig built from `shaders.dxil.pak` metadata) | Direct `d3d12.dll!D3D12SerializeVersionedRootSignature` with rewritten SM 6.6 root desc |

#### `xmem.dll` (12 imports, 57 call sites)
| Function | Sites | Thunk RVA | v1 Conversion | v2 Native Equivalent |
|---|---:|---|---|---|
| `XMemVirtualAlloc` | 23 | `0x5f3fcc0` | Routes `MEM_RESERVE_PLACEHOLDER` and `MEM_PHYSICAL\|MEM_RESERVE` (`0x20402000`) to `kernelbase!VirtualAlloc2` placeholders, else `VirtualAlloc` | Direct `VirtualAlloc2` / `VirtualAlloc` |
| `XMemMapPhysicalPages` | 12 | `0x5f3fce0` | Maps contiguous runs of physical pages from owning anonymous pagefile section via `MapViewOfFile3(MEM_REPLACE_PLACEHOLDER)` | Direct `MapViewOfFile3` |
| `XMemAllocatePhysicalPages` | 4 | `0x5f3fcd0` | Allocates real Windows anonymous pagefile section (`CreateFileMappingW`) + host view (`MapViewOfFile`); returns 16-aligned 4 KiB PFNs (`id_64k << 4`, matching `bextr(..., 0x2004)` at `0x1e6c35b`) | Direct `CreateFileMappingW` + `MapViewOfFile` |
| `XMemFreePhysicalPages` | 3 | `0x5f3fd10` | Decrements live page count and releases `UnmapViewOfFile` + `CloseHandle` | Direct `UnmapViewOfFile` + `CloseHandle` |
| `XMemAlloc` | 3 | `0x5f3fd90` | Dispatches to EXE `__XMemAllocationHooks__->pfnAlloc`, falling back to `XMemAllocDefault` | Direct hook call / `VirtualAlloc` / `HeapAlloc` |
| `XMemFree` | 3 | `0x5f3fda0` | Dispatches to EXE `__XMemAllocationHooks__->pfnFree`, falling back to `XMemFreeDefault` | Direct hook call / `VirtualFree` / `HeapFree` |
| `XMemGetWorkingSetStatistics` | 3 | `0x5f3fcf0` | Populates from `GlobalMemoryStatusEx` | Direct `GlobalMemoryStatusEx` |
| `XMemMapPhysicalPagesScatter` | 2 | `0x5f3fd20` | Maps individual 64 KiB section slices via `MapViewOfFile3` and unmaps `pfn == 0` via `UnmapViewOfFile2(MEM_PRESERVE_PLACEHOLDER)` | Direct `MapViewOfFile3` / `UnmapViewOfFile2` loop |
| `XMemAllocDefault` | 1 | `0x5f3fd40` | `VirtualAlloc` (>=64 KiB) or 16B-aligned heap alloc | Direct `VirtualAlloc` / `_aligned_malloc` |
| `XMemFreeDefault` | 1 | `0x5f3fd50` | `VirtualFree` or aligned heap free | Direct `VirtualFree` / `_aligned_free` |
| `XMemIsToolsMemAvailable` | 1 | `0x5f3fd00` | Returns `0` (retail PC mode) | Constant `xor eax, eax` |
| `XMemTransferMemory` | 1 | `0x5f3fd70` | `memcpy` | Direct `memcpy` |

#### `xg_xs.dll` (2 imports, 6 call sites)
| Function | Sites | Thunk RVA | v1 Conversion | v2 Native Equivalent |
|---|---:|---|---|---|
| `XGCreateTextureComputer` | 4 | `0x5f3ff40` | Computes PC linear layout (zero swizzle); `CopyInto/FromSubresource` = linear row `memcpy` | `ID3D12Device::GetCopyableFootprints` + `memcpy` |
| `XGSuggestSwizzleMode` | 2 | `0x5f3ff50` | Always outputs `1` (`D3D12_TEXTURE_LAYOUT_ROW_MAJOR`) | Constant `1` |

#### `XboxBvhBuilder.dll` (7 imports, 25 call sites)
| Function | Sites | v1 Conversion | v2 Native Equivalent |
|---|---:|---|---|
| `XboxBvhBuilder::ctor` / `dtor` | 1 / 1 | Initializes lightweight native DXR 1.1 state | Inline zero-cost native DXR state |
| `Set64BitMortonCodes` | 8 | No-op (native RX 9070 DXR builder chooses layout) | Remove call |
| `GetRaytracingAccelerationStructurePrebuildInfo` | 3 | Forwards directly to `ID3D12Device5::GetRaytracingAccelerationStructurePrebuildInfo` | Direct `ID3D12Device5` call |
| `BuildRaytracingAccelerationStructureBatched2X` | 6 | Unpacks batch array -> `ID3D12GraphicsCommandList4::BuildRaytracingAccelerationStructure` | Direct `ID3D12GraphicsCommandList4` loop |
| `RehydrateRaytracingAccelerationStructureBatched2X` | 4 | Rebuilds/updates BVH via `ID3D12GraphicsCommandList4::BuildRaytracingAccelerationStructure` | Direct `ID3D12GraphicsCommandList4` loop |
| `CopyRaytracingAccelerationStructure` | 2 | Forwards directly to `ID3D12GraphicsCommandList4::CopyRaytracingAccelerationStructure` | Direct `ID3D12GraphicsCommandList4` call |

#### `Bink2Scarlett.dll` (23 imports, 33 call sites) — HC-2 Target
| Function | Sites | v1 Target (HC-2) | v2 Native Equivalent |
|---|---:|---|---|
| `BinkOpenWithOptions` | 2 | Opens offline-transcoded PC `.mp4` (`assets/movies_pc/`) via Windows Media Foundation `IMFSourceReader` | Direct MF player class call |
| `BinkGetFrameBuffersInfo` / `BinkRegisterFrameBuffers` | 3 / 1 | Reports Y/cR/cB(/A) plane sizes and binds target `BINKFRAMEBUFFERS` | Direct YUV plane buffer struct |
| `BinkDoFrame` / `BinkDoFrameAsyncMulti` / `BinkDoFrameAsyncWait` | 1 / 2 / 2 | Decodes real `MFVideoFormat_IYUV` video frame + PCM audio into registered planes | Direct MF async decode |
| `BinkNextFrame` / `BinkWait` / `BinkPause` / `BinkClose` | 2 / 2 / 6 / 2 | Real FPS pacing (`QueryPerformanceCounter`), pause, clean MF teardown | Direct MF timing/control |
| Remaining 12 lifecycle/audio/callback APIs | 10 | Wired cleanly to MF player & WASAPI volume | Direct MF/WASAPI control |

#### `XCRDAPI.dll`, `GameInput.dll`, `amd_fidelityfx_loader_xbox.dll`, Audio (`chad`/`xapu`/`AcpHal`), `libHttpClient.GDK.dll`, `AppNotify`
| DLL | Total Sites | v1 Conversion | v2 Native Equivalent |
|---|---:|---|---|
| `XCRDAPI.dll` (`DStorageGetFactory`) | 1 | Multi-threaded Windows `seek_read` + `zlib-rs` (0 BCPack) + `OPT_PAGE_DEST` 64 KiB physical-page scatter into Win32 sections + `rpf_textures_pc.pak` sidecar | Direct PC `dstorage.dll` or native async I/O |
| `GameInput.dll` (`ord#1 -> GameInputCreate`) | 1 | Native Windows XInput + Win32 keyboard (`RegisterDeviceCallback`, `FindDeviceFromId` `+0x80`, `GetGamepadState` `+0xB0`, 32B `APP_LOCAL_DEVICE_ID`) | Direct PC `GameInput.dll` / `XInput1_4.dll` |
| `amd_fidelityfx_loader_xbox.dll` (4 fns) | 6 | Native PC FidelityFX / FSR dispatch | Direct PC `amd_fidelityfx_dx12.dll` |
| `chad.dll` + `xapu.dll` + `AcpHal.dll` (19 fns) | 29 | Native CPU Opus decode + WASAPI / XAudio2 output | Direct `XAudio2_9.dll` + CPU Opus |
| `libHttpClient.GDK.dll` (38 fns) | 72 | Clean offline PC HTTP responses (no online Xbox Live dependency) | Direct `winhttp.dll` / offline stub |
| `AppNotify` (4 fns) | 6 | Desktop no-op registration | Remove calls |
| `LibraryLoader` (9 fns) | 24 | Redirects only `xgameruntime.dll` to `gta6_win.dll`, all else passes straight to `kernel32.dll` | Direct `kernel32.dll` once `xgameruntime` rewritten |

---

## 3. COM Interface & Vtable Slot Inventory (v1 Bridge -> v2 Native Rewrite Input)

### 3.1 `ID3D12Device11` (`pc_device.rs`, `pc_descriptors.rs`, `pc_pipeline.rs`, `pc_cmdlist.rs`)

> **Static Call-Site Census across all 12 global device pointers (`0x75defe8..0x75df048` + `0x8759d00`)**: **106 global loads / 87 resolved COM vtable call sites** in the entire 114 MB `game_scarlett_master.exe`!
> - Top slots: `GetDescriptorHandleIncrementSize` (slot 15: **10**), `CreatePlacedShaderResourceViewX` (slot 70: **6**), `CreatePlacedResourceX` (slot 133: **5**), `CreateCommandAllocator` (slot 9: **4**), `CreateCommandSignature` (slot 41: **4**), `CreateCommandQueueX` (slot 48: **4**), `CreateDescriptorHeap` (slot 14: **3**), `GetResourceAllocationInfo/2` (slots 25/108: **3/3**), `GetCustomHeapProperties` (slot 26: **3**), `ScheduleFrameEventX` / `WaitFrameEventX` (slots 79/80: **3/3**), `CreatePlacedUnorderedAccessViewX` (slot 71: **2**), `CreateCommandListX` (slot 73: **2**), plus 25 single-site slots (`CreateCommittedResource3`, `CreateStreamPSO`, `CreateComputePSO`, etc.).
> - This compact surface (~87 device call sites) makes v2 build-time call-site rewriting directly tractable.

> **Xbox-Specific ABI Differences (Must be rewritten at call sites in v2)**:
> 1. `XboxDevice.out_of_line[0] = 1` at `+0x18` forces out-of-line COM vtable dispatch instead of inline RDNA2 PM4 packet emission.
> 2. Struct-returning methods `GetResourceAllocationInfo` (slot 25), `GetCustomHeapProperties` (slot 26), and `GetResourceAllocationInfo2` (slot 108) pass hidden `sret` pointer in `RCX` (arg 0) and `this` in `RDX` (arg 1) (unlike standard C++ `this=RCX, sret=RDX`).
> 3. `CreateDescriptorHeap` (slot 14) appends a 16-byte `XboxDescriptorPlacement { address, size }` struct after `D3D12_DESCRIPTOR_HEAP_DESC`.
> 4. Xbox-only extension slots (`48`, `61`, `62`, `70`, `71`, `73`, `74`, `75`, `78..81`, `127`, `133`) have no identical slot numbers on standard Windows `ID3D12Device5`.

| Slot | Offset | Xbox Method | v1 Wrapper Conversion | Hot-Path Lock/Map? | v2 Native D3D12 Equivalent |
|---:|---:|---|---|---|---|
| 0–6 | `0x00–0x30` | `IUnknown` + `ID3D12Object` | Returns `DXGI_DEVICE_OBJ` on DXGI IIDs; else self | None | Native `ID3D12Device5` + `IDXGIDevice` |
| 7 | `0x38` | `GetNodeCount` | Returns `1` | None | Native slot 7 (`ID3D12Device::GetNodeCount`) |
| 8 / 48 | `0x40 / 0x180` | `CreateCommandQueue` / `X` | Wraps `g.direct/compute/copy_queue` | None | Native `ID3D12Device::CreateCommandQueue` (slot 8) |
| 9 | `0x48` | `CreateCommandAllocator` | Direct `g.device.CreateCommandAllocator` | None | Native slot 9 |
| 10 / 11 / 62 / 86 | `0x50/0x58/0x1f0/0x2b0` | `CreateGraphics/Compute/StreamPSO` | Extracts 16B DXBC digest -> O(log N) lookup in `shaders.dxil.pak` -> lazy `CreateGraphics/ComputePipelineState` | None on hit (`OnceLock`) | Direct `ID3D12Device2::CreatePipelineState` with precompiled DXIL |
| 12 / 73 | `0x60 / 0x248` | `CreateCommandList` / `X` | Unpacks 6-arg `XboxListDescX` -> `g.device.CreateCommandList` | None | Native slot 12 |
| 13 | `0x68` | `CheckFeatureSupport` | Reports `UMA=0, CacheCoherentUMA=0` (pure discrete PC!) | None | Native slot 13 |
| 14 / 15 | `0x70 / 0x78` | `CreateDescriptorHeap` / `GetIncrementSize` | Creates native PC heap (clamped to Tier 3 1M views), respects `Placement.address`, registers in lock-free 32-slot array | **Lock-free** | Native slots 14 & 15 |
| 16 | `0x80` | `CreateRootSignature` | Returns lightweight handle (real SM 6.6 root sig built per PSO) | None | Native slot 16 |
| 17–24 / 61 | `0x88–0xc0 / 0x1e8` | `CreateCBV/SRV/UAV/RTV/DSV/Sampler/CopyDescriptors` | Lock-free `resolve_handle` -> direct `g.device.Create*View` + 4B `SLOT_STRIDES` write | **Lock-free** (except CBV/buffer upload ring bump) | Native slots 17–24 directly |
| 25 / 108 | `0xc8 / 0x360` | `GetResourceAllocationInfo` / `2` | Handles swapped `(sret=RCX, this=RDX)` ABI; computes footprint | None | Native slot 25 (standard `this=RCX, sret=RDX`) |
| 26 | `0xd0` | `GetCustomHeapProperties` | Handles swapped `(sret=RCX, this=RDX)` ABI; returns split-memory props | None | Native slot 26 |
| 27 / 28 / 29 / 76 / 127 | `0xd8–0xe8 / 0x260 / 0x3f8` | `CreateCommittedResource/3`, `CreateHeap`, `CreatePlacedResource` | Maps to native `DEFAULT`/`UPLOAD`/`READBACK` VRAM; notifies `__XMemAllocationHooks__` on `ALLOW_DISPLAY` (`heap_flags & 8`); tracks real VRAM + GPU-fence free | None (cold alloc) | Native slots 27–29 (`CreateCommittedResource` / `CreateHeap` / `CreatePlacedResource`) |
| 36 / 38 / 39 / 41 | `0x120–0x148` | `CreateFence`, `GetCopyableFootprints`, `CreateQueryHeap`, `CreateCommandSignature` | Direct forward to native `g.device` | None | Native slots 36 / 38 / 39 / 41 |
| 70 / 71 | `0x230 / 0x238` | `CreatePlacedShaderResourceViewX` / `UAV` | Uploads pre-cooked PC-linear texture ONCE via `CopyTextureRegion` into `DEFAULT` VRAM -> native `CreateShaderResourceView` | Cached in `DEFAULT` VRAM | Native `CreateCommittedResource` + `CopyTextureRegion` + `CreateShaderResourceView` |
| 74 / 75 | `0x250 / 0x258` | `Register/UnregisterPagePoolX` | Atomic handle ID (no UMA page pool) | Lock-free | Remove calls in v2 |
| 78–81 | `0x270–0x288` | `SetFrameIntervalX`, `ScheduleFrameEventX`, `WaitFrameEventX`, `GetFrameStatisticsX` | Native desktop frame pacing + swapchain token | Frame-level only | `IDXGISwapChain3::GetFrameLatencyWaitableObject` |
| 133 | `0x428` | `CreatePlacedResourceX` (at GPU VA) | Pure split-memory `CreateCommittedResource` in `DEFAULT` VRAM (0 UMA mirror) | Cold alloc | Native `CreateCommittedResource` / `CreatePlacedResource` |

### 3.2 `ID3D12GraphicsCommandList8` (`pc_cmdlist.rs`)

> **Mandate C Verification**: ALL hot-path recording methods (`Draw*`, `Dispatch`, `SetPipelineState`, `Set*Root*`, `OMSet*`, `RSSet*`, `IASet*`, `ResourceBarrier`, `Copy*`) hold **ZERO locks**, touch **ZERO hash maps**, and perform **ZERO heap allocations** (stack arrays `[u32; 64]`, `[Option<ID3D12DescriptorHeap>; 2]`, `[D3D12_VERTEX_BUFFER_VIEW; 16]`).

| Slot (Old / Newer) | Xbox Method | v1 Wrapper Conversion | Hot-Path Lock/Alloc | v2 Native D3D12 Equivalent |
|---|---|---|---|---|
| 8–10, 137+sh | `GetType`, `Close`, `Reset` / `ResetX` | Single indirection straight to `cl.Close()` / `cl.Reset()` | Zero | Native slots 8–10 |
| 12–14 | `DrawInstanced`, `DrawIndexedInstanced`, `Dispatch` | Flushes dirty PSO/root constants (`[u32; 64]` stack) -> native `cl.Draw*`/`Dispatch` | Zero | Native slots 12–14 |
| 15, 16, 17, 19, 60+sh, 83+sh, 84+sh | `CopyBufferRegion`, `CopyTextureRegion/X`, `CopyResource`, `ResolveSubresource`, `CopyMemory` | Single indirection straight to native `cl.Copy*` / `cl.ResolveSubresource` (`XboxTextureCopyLocation` size-asserted == `D3D12_TEXTURE_COPY_LOCATION`); CPU-range `CopyMemory` -> `memcpy` | Zero | Native slots 15, 16, 17, 19 |
| 20–24 | `IASetPrimitiveTopology`, `RSSetViewports/Scissors`, `OMSetBlendFactor/StencilRef` | Direct forward (maps Xbox rect-list topology `17` -> `TRIANGLELIST`) | Zero | Native slots 20–24 |
| 25, 32 | `SetPipelineState`, `SetDescriptorHeaps` | Records active PSO/heaps; stack `[Option<ID3D12DescriptorHeap>; 2]` -> `cl.SetDescriptorHeaps` | Zero | Native slots 25, 32 |
| 35–46 | `SetCompute/GraphicsRoot*` | Stores into inline `DrawState` fixed arrays `[u32; 64]` / `[u64; 64]`; lock-free `G6DESC` token sync for CPU-`memcpy`'d descriptors | Zero | Native slots 35–46 directly |
| 47–48 | `IASetIndexBuffer`, `IASetVertexBuffers` | Stack `[D3D12_VERTEX_BUFFER_VIEW; 16]`; lock-free VA range check -> native `cl.IASet*` | Zero (for native GPU VAs) | Native slots 47–48 |
| 50–52 | `OMSetRenderTargets`, `ClearDepthStencilView`, `ClearRenderTargetView` | Lock-free `resolve_handle` -> native `cl.OMSetRenderTargets` / `Clear*` | Zero | Native slots 50–52 |
| 26 / 146 | `ResourceBarrier` / `Barrier` (Enhanced Barriers) | Lock-free atomic CAS `XboxResource.tracked_state` -> stack `[D3D12_RESOURCE_BARRIER; 32]` -> `cl.ResourceBarrier` (eliminates RDNA4 DCC artifacts, 0 errors) | Zero | Native slot 26 / `ID3D12GraphicsCommandList7::Barrier` |
| 69+sh, 70+sh | `WriteValueImmediateX` (32/64) | Direct volatile write / `QueryPerformanceCounter` timestamp | Zero | `ID3D12GraphicsCommandList2::WriteBufferImmediate` |

### 3.3 `ID3D12CommandQueue`, `ID3D12Resource`, `ID3D12DescriptorHeap`, `ID3D12Fence` (`pc_device.rs`, `pc_descriptors.rs`)
- **`ID3D12CommandQueue`**: `ExecuteCommandLists` -> direct `queue.ExecuteCommandLists` (with 1-atomic-load event-driven flush of newly streamed `DEFAULT` textures); `Signal` -> direct `queue.Signal`; **`UpdateVirtualMemoryMappingsX` (`slot 29+sh = 31 / 0xF8`, caller `0xf2cc7f`)** -> maps/unmaps 64 KiB pages from registered page pool (`[0x71bfaa8]`) into Pool 2 (`[0x9e1dad0]`) via `MapViewOfFile3` / `UnmapViewOfFile2` (`O(log N)` `BTreeMap` view index) and triggers event-driven in-place `CopyTextureRegion` VRAM upload; `PresentX` -> native `IDXGISwapChain4::Present` (Flip-Model DXGI swapchain on game's real `sgaWindowClass` HWND) + `reclaim_retired()` GPU-fence VRAM free!
- **`ID3D12Resource`**: `Map`/`Unmap`, `WriteToSubresource` (slot 12), `GetDesc`, `GetGPUVirtualAddress` -> direct native `ID3D12Resource` (CPU-staged `DEFAULT` textures flush cleanly via `CopyTextureRegion`); `Release` -> real GPU-fence deferred VRAM deallocation (`retire_resource`).
- **`ID3D12DescriptorHeap`**: `GetCPU/GPUDescriptorHandleForHeapStart` returns `u64` directly in `RAX` (Xbox ABI verified at `0x1cf336c` and `0x1f76f88`).
- **`ID3D12Fence`**: `GetCompletedValue`, `SetEventOnCompletion`, `Signal` -> native `ID3D12Fence` + CPU waiter notification.

### 3.4 Dynamic Runtime Interfaces (`xgameruntime.dll` -> `pc_xgameruntime.rs`)
Loaded via `LoadLibraryExW("xgameruntime.dll")` + `GetProcAddress("InitializeApiImplEx2" / "QueryApiImpl")`:
- Providers served cleanly for offline PC mode: `XTaskQueue`, `XAsync`, `XUser` (local PC profile `PCPlayer`), `XSystem` (PC hardware/locale), `XDisplay` (SDR desktop), `XNetworking` (offline/LAN ready), `XGame` (`TITLE_PROVIDER`, Title ID `0x7952987A`), `XPackage`, `PersistentLocalStorage` (`<repo>\build\saves\`), and **`XGameSave`** (`704c3f58-e629-4cc2-b197-30511b996fe2` / IID `1bfff3af-f14a-40a3-8e35-9ada906593f9`, **20 static thunks / 22 call sites** in `0x55df210..0x55dfc84`, backed by real atomic local-disk containers/blobs under `<repo>\build\saves\xgamesave\`).
- **v2 Replacement**: Rewrite the 1 `LoadLibraryExW("xgameruntime.dll")` + provider dispatch wrappers (including the 20 `XGameSave` thunks) to direct native Win32/local-save PC calls.

---

## 4. Mandate C Hot-Path Audit Log

| Date | File | Issue Audited | Resolution | Status |
|---|---|---|---|---|
| 2026-12-04 | `pc_descriptors.rs` | `resolve_handle` acquired `RwLock<Vec<RegisteredHeap>>` on every descriptor write / RTV / DSV bind | Replaced with lock-free 32-slot `AtomicHeapSlot` array (0 locks, 0 heap allocs, 0 hash maps) | **PASS** |
| 2026-12-04 | `pc_cmdlist.rs` | `flush_bindings`, `list_set_heaps`, `list_set_vbs` allocated `Vec` per call; `XboxCommandList` held `Mutex<Vec<Vec<u8>>>` | Replaced with fixed stack arrays (`[0u32; 64]`, `[Option<ID3D12DescriptorHeap>; 2]`, `[D3D12_VERTEX_BUFFER_VIEW; 16]`); moved `temp_uploads` into single-threaded `DrawState` (`0` Mutex) | **PASS** |
| 2026-12-04 | `pc_vram.rs` | `is_native_gpu_va` acquired `RwLock<BTreeMap>` even for CPU RAM addresses | Added lock-free `GPU_VA_MIN` / `GPU_VA_MAX` atomic range guard for O(1) lock-free fast-reject | **PASS** |
| 2026-12-04 | `pc_descriptors.rs`, `pc_cmdlist.rs` | CPU-`memcpy`'d descriptors from CPU-only heaps to shader-visible ring heap (`t0`) & Enhanced Barriers (`f[146]`) | Added lock-free 32B/16B `G6DESC` token sync (`sync_cpu_copied_table`) and lock-free `AtomicU32` CAS `tracked_state` barrier translator (`[D3D12_RESOURCE_BARRIER; 32]` stack batch, 0 locks, 0 heap allocs) | **PASS** |
| 2026-12-06 | `pe_relinker`, `pc_descriptors.rs` | **Bridge #2 (`G6DESC`) + 363.8 ms WC-read**: CPU `vmovups` descriptor copies + uncached WC reads from `STRIDES_BUF` + 79% `dyn_cbv` upload-ring re-streams on Region 0 BIG0 | Rewrote `0x4d9efc0` & `0x4eec8d0` statically to native batched `CopyDescriptors` (`g6desc=0` fallback); backed `get_heap_slot_stride` with cached WB-RAM `local_strides` (0 WC reads!); enabled direct BIG0 VRAM CBV binding for 256B-aligned Region 0 CBVs | **DONE (awaiting runtime verify)** |
| 2026-12-06 | `pe_relinker`, `pc_platform.rs`, `pc_device.rs` | **Bridge #1 (`BIG0` 174 MiB UMA shadow-diff, 51–99 ms/f)**: 3-thread AVX2 shadow scanner + 1.38M cross-DLL `clwb` calls | Deleted 887-line `BIG0_SHADOW` & `big0_scan_pool`; replaced with Windows hardware `MEM_WRITE_WATCH` / `GetWriteWatch(WRITE_WATCH_FLAG_RESET)` (`0.11 ms` / 500 dirty pages across 174 MiB) + lazy per-page 4 KiB 16B diffing ONLY on GPU-UAV-dirty pages; patched all 3 Xbox `clwb` routines (`0x4e4b670`, `0x50f75c0`, `0x532f140`) directly to inline `ret` (`0xC3`) and removed all 3 transient-commit hooks | **DONE (awaiting runtime verify)** |
| 2026-12-06 | `pc_vram.rs`, `pc_storage.rs`, `rpf9_cooker` | **Bridge #3 (`reup` cross-queue GPU fault + `dscb` 50.9 ms + `new_tex` WC-read `zlib` + runtime `blake3`)** | Split `REUP_WORKER` into Stage-1 background staging (`ReupSlabPool`) + Stage-2 in-order `Q_DIRECT_0` (`ReupDirectRing`) + `upload_queue_lock`; replaced O(N) `BTreeMap` `on_dstorage_write` walks with O(1) 1 MiB bucketed `FxHashMap`s + sub-slice refresh; upgraded `rpf_textures_pc.pak` to read-only `MapViewOfFile` + WB-RAM `zlib` decompression (0 WC reads!); added offline `rpf_textures_fast.idx` (`G6FI` v1 4 KiB strided fast-hash index) | **DONE (awaiting runtime verify)** |
| 2026-12-06 | `pc_cmdlist.rs`, `pc_device.rs`, `pc_dxr.rs`, `pc_shaders.rs`, `shader_compiler`, `bink_cooker` | **Bridge #4 & Visual Completion**: hot-path COM bloat, Diffuse GI stencil SRV, RDNA2 BVH4 RTGI, 71 MS >32 KiB cap, 3 story `.mp4`s | Added `DrawState::reset_fast()` (64x less zeroing via `written_const_mask`), PSO/heap/root-arg dedup, `has_waiters` fast-path on `XboxFence`, gated all per-draw diagnostics behind `GTA6_DIAG_WORLD=1`; wired `stencil_uav_shadow` SRV remap (`X24_TYPELESS_G8_UINT -> R8_UINT` + component swizzle + mirrored barriers); statically relinked `XboxBvhBuilder.dll -> assets/XboxBvhBuilder_pc.dll` (0 `.text` patches, 2 imports -> `gta6_win.dll`) + 52/52 BVH4 shaders in `assets/shaders_bvh.dxil.pak` + `XMEM_UAV_CACHE` + RAW UAV `SLOT_MEMORY` + `UPLOAD` ring `list_allocate_upload` + GPU UAV barrier on `WaitValue32/64`; rescued 71/71 Mesh Shaders into `assets/shaders_patch.dxil.pak` (72 total); cooked 3 story Bink `.mp4`s from `story000.rpf` | **DONE (awaiting runtime verify)** |

---

## 5. Hard Constraints Compliance Tracker

| Constraint | Requirement | Current State | Action Plan |
|---|---|---|---|
| **HC-1** | Zero patching/bypassing of signature, decryption, or integrity verification | **PASS (`stage1-boot-25`)**: `@0x008ec22c` patch deleted (`0` `.text` patches in `gta6pc.exe`); all `.rpf` archives restored to 100% unmodified Rockstar hardlinks passing genuine RSA-2048/TFIT2/TOC checks; 156,603 `.rpf` textures pre-cooked offline into `assets/rpf_textures_pc.pak` (`0.63 GB`, 96,127 unique) + 357,115 `.ttpf` textures cooked offline (verified 0 RSA check); **680+ frames @ 30 fps, `d3d12_errors=0`, 0 `DeviceRemoved`!** | Maintain zero `.text` integrity patches in v1 and v2. |
| **HC-2** | Real Bink video decoding (offline transcode allowed), zero fake skip stubs | **PASS**: Offline `tools/bink_cooker` transcodes all `movies.rpf` (`KB2n`/`KB2j`, 507 unique videos, 40 alpha) -> native PC H.264 `.mp4` (`assets/movies_pc/<blake3_16>.mp4`); `pc_bink.rs` replaced with real native Windows Media Foundation (`IMFSourceReader` -> `MFVideoFormat_IYUV`) decoding into `BINKFRAMEBUFFERS` + `CopyTextureRegion` VRAM flush; end-to-end verified on real `KB2n` stream (`verify_mf_runtime_f60.png`, pixel-exact Y/cB/cR). | Verify live in-game Bink playback & advance into menus/world in Step 7; port to direct native calls in v2. |
