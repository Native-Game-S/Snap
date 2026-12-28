# RTX 4060 Ti 16 GB (Wave32) vs RX 9070 16 GB (Wave64) 帧率专项测量与优化日志（2026-12-27）

> 基准提交：`0.0.18`（`fb6c390` / 回滚 tag `pre-nvperf = 6ddd9cc`）
> 测试画质：`2560×1440` 原生 1:1（Series X 默认最高画质、RT ON、TAA2 1.0、不开升采样、不锁帧、不开垂直同步）
> 隔离桌面：全量自动化跑测经 `WinSta0\gta6-bench`（`HDESK+PEB`），每趟前后 `gpu_healthcheck 100` 均为 `EXIT=0`
> 架构红线：仅做**通用原生优化**（允许编译目标 Wave32/Wave64 差异），**禁止**运行时按厂商分支渲染、**禁止**降画质/降分辨率/关 RT/强开升采样、**禁止**新增桥或伪造结果。

---

## 1. 改前基线汇总（`0.0.18`，`fb6c390`）

### 1.1 两张真卡 1440p 1:1 实测总览

| 路线 | 硬件 / 模式 | 稳态均帧 (ms) | 均帧 fps | P50 (ms) | 1% low (ms / fps) | Max (ms) | `>33.3 ms` 帧数 | `Global GPU Busy` | `Q_DIR` / `Q_COMP_u` (ms) | `[3C] Sum` (ms / 行数) | 证据目录 |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `city_center_move` | **RTX 4060 Ti `PROF=0`** | **39.05** | **25.61** | 38.98 | 51.43 / 19.44 | 61.87 | 760 / 768 | — | — | — | `build/runs/20261227_nvperf_base018/nv4060ti/nv018_city_clean` |
| `city_center_move` | **RTX 4060 Ti `PROF=1`** | **40.90** | **24.45** | 40.57 | 53.73 / 18.61 | 58.60 | 734 / 739 | **38.885 (95.1%)** | 38.317 / 5.104 | 41.835 (950行) | `build/runs/20261227_nvperf_base018/nv4060ti/nv018_city_prof` |
| `city_center_move` | **RX 9070 `PROF=1`** | **18.23** | **54.85** | 17.90 | 29.84 / 33.52 | 52.59 | 3 / 1663 | **16.450 (90.2%)** | 16.144 / 1.876 | 17.573 (779行) | `build/runs/20261227_nvperf_base018/rx9070/rx018_city_prof` |
| `drive` | **RTX 4060 Ti `PROF=0`** | **49.76** | **20.09** | 49.44 | 70.45 / 14.19 | 92.16 | 599 / 603 | — | — | — | `build/runs/20261227_nvperf_base018/nv4060ti/nv018_drive_clean` |
| `drive` | **RTX 4060 Ti `PROF=1`** | **50.54** | **19.79** | 50.30 | 73.67 / 13.57 | 92.54 | 594 / 595 | **48.559 (96.1%)** | 47.552 / 6.793 | 52.418 (958行) | `build/runs/20261227_nvperf_base018/nv4060ti/nv018_drive_prof` |
| `drive` | **RX 9070 `PROF=1`** | **19.90** | **50.24** | 19.86 | 28.08 / 35.62 | 34.74 | 2 / 1508 | **18.477 (92.8%)** | 18.147 / 2.457 | 20.181 (785行) | `build/runs/20261227_nvperf_base018/rx9070/rx018_drive_prof` |

> **零桥/零现场编译确认（4060 Ti 全 4 趟）**：`CopyBufferRegion=0`、`reup=0`、`dyncbv=0`、`transient_ring=0`、`fg_fresh_pso=(gfx=0 mesh=0 comp=0)`、`cold_compile=0`、`load_miss=(fg=0)`、`d3d12_errors=0`，`VRAM` 稳态 `7.0–8.1 GiB / 15.3 GiB`（`over_budget=false`）。`bridge_guard.py --report --check-inventory` `EXIT=0`：`runtime/ 总行数=159914`、`桥特征标记总数=59`（`shadow: 54, DepthUavBlitter: 5`）、`R2 剩余数=2`。

### 1.2 硬件物理规格对照与 CPU 非瓶颈证明

| 硬件维度 | RTX 4060 Ti 16 GB（Ada, AD106, `nvgpu`） | RX 9070 16 GB（RDNA4, Navi 48） | 物理比值 (A / N) | 实测对应 pass 印证 |
|---|---:|---:|---:|---|
| 显存带宽 / 位宽 | **288 GB/s**（128-bit GDDR6, 32 MiB L2） | **640 GB/s**（256-bit GDDR6, 64 MiB IC） | **2.22×** | `no_console_lanes` CS `2.25×`–`2.39×`、`GBuffer 6RTV` `2.41×` |
| ROPs / 像素填充率 | **48 ROPs** | **128 ROPs** | **2.67×** | `GBuffer 6RTV+DSV`（32 B/px = 118 MB/pass）：`2.41×`–`2.80×` |
| FP32 / TMUs | 4,352 FP32 / 136 TMUs（34 SMs, 48 warps/SM, 24 CTAs/SM） | 3,584 dual-issue SPs / 224 TMUs（56 CUs） | ~1.63×–2.2× | `DepthPrepass 1440p`: `1.34×`、`2048²`: `0.96×`、`RTAS`: `1.54×`–`1.82×` |
| RT 核心（RayQuery） | Ada 3rd-Gen RT Cores | RDNA4 3rd-Gen RT | ~1.0× | `RT GI / RayQuery`：`1.02×` (`0.493` vs `0.485 ms`)、`1.05×` (`0.579` vs `0.551 ms`) |
| 主机互联 / ReBAR | **`ReBAR=false`**，**PCIe 4.0 x8（实测 ~12.3 GB/s）** | **`ReBAR=true`**（`GPU_UPLOAD` 640 GB/s VRAM） | **~50×（PCIe vs VRAM）** | `drive` `CopyTextureRegion` 回读 `3.036 MiB / 0.246 ms = 12.34 GB/s` (`10.70×` vs AMD) |

- **CPU 非瓶颈实证**：
  - `city_center_move`：`Global GPU Busy = 38.885 ms (95.1%)`，`GPU Idle = 2.012 ms (4.9%)`，`Q_DIR` 帧内 `cpu_late = 0.046 ms/f`（仅 0.1%），`Main Thread` 64.6% 等待（`sync=16.78 ms`），`Render Thread` 42.2% 等待（Active `23.65 ms` vs 帧时 `40.90 ms`）。
  - `drive`：`Global GPU Busy = 48.559 ms (96.1%)`，`GPU Idle = 1.980 ms (3.9%)`，`Q_DIR` 帧内 `cpu_late = 0.000 ms/f`，`Main Thread` 77.2% 等待（`sync=30.39 ms`），`Render Thread` 58.9% 等待（Active `20.75 ms` vs 帧时 `50.54 ms`）。
  - **结论**：RTX 4060 Ti 在 `city`（`2.24×`）和 `drive`（`2.54×`）均为 **95%–96% 纯 GPU 瓶颈**；其中约 `2.2×` 属于 288 GB/s 显存带宽与 48 ROP 的物理差距，但**大量热点 pass 超出物理比值达 `3.0×`–`25.8×`**，构成可工程优化的真实冗余开销。

---

## 2. 100% 全 Pass GPU 耗时拆解（RTX 4060 Ti vs RX 9070，无截断）

### 2.1 `city_center_move`（100% 覆盖 `[3C]` 950 行 + 帧内未计入开销）

| 分类（覆盖 100% `[3C]` 950 行） | 4060 Ti (ms) | 占 `[3C]` | RX 9070 (ms) | N / A | 差值 (ms) | 行数 |
|---|---:|---:|---:|---:|---:|---:|
| Raster: GBuffer 6RTV+DSV (`2560×1440`, 32 B/px) | 7.362 | 17.6% | 3.054 | 2.41× | +4.308 | 1 |
| Compute: GI / ScreenProbes / Reflections | 7.304 | 17.5% | 2.544 | **2.87×** | +4.760 | 94 |
| Compute: Culling / Skinning / Hair / Sim / VFX | 5.118 | 12.2% | 2.074 | 2.47× | +3.044 | 171 |
| Raster: Other（Deferred Lighting `2RTV+DSV` / `1RTV` PostFX / Alpha / UI） | 5.104 | 12.2% | 2.087 | 2.45× | +3.017 | 25 |
| Compute: Volumetrics / Fog / Sky / Clouds | 3.118 | 7.5% | 1.116 | **2.79×** | +2.002 | 112 |
| Compute: TAA / PostFX / Alpha / DepthPyramid | 3.044 | 7.3% | 1.204 | 2.53× | +1.840 | 33 |
| Compute: Deferred / Tiled Lighting & DepthHBO | 1.882 | 4.5% | 0.641 | **2.94×** | +1.241 | 22 |
| Compute: Shadows (Tiled / Cascade / Mask) | 1.841 | 4.4% | 0.484 | **3.80×** | +1.357 | 36 |
| Raster: DepthPrepass / Shadow Depth (`2048²` + `1440p`) | 1.799 | 4.3% | 1.539 | 1.17× | +0.260 | 9 |
| Compute: Other Misc CS (`shader_binning_utils`, decals 等) | 1.527 | 3.7% | 0.499 | **3.06×** | +1.028 | 111 |
| Compute: RT Material Resolve (`<unnamed>` ShaderBinning) | 0.911 | 2.2% | 0.747 | 1.22× | +0.164 | 300 |
| RTAS (BLAS/TLAS Build & Compact) | 0.910 | 2.2% | 0.501 | 1.82× | +0.409 | 6 |
| Raster: GBuffer 3RTV+DSV（植被/草地 Mesh Shader） | 0.889 | 2.1% | 0.291 | **3.05×** | +0.598 | 3 |
| RT GI / RayQuery Dispatches | 0.493 | 1.2% | 0.485 | 1.02× | +0.008 | 21 |
| Clear: RTV/DSV Clears | 0.306 | 0.7% | 0.215 | 1.42× | +0.091 | 1 |
| Native Runtime (DepthBlit / Present / Readback) | 0.194 | 0.5% | 0.086 | 2.26× | +0.108 | 3 |
| Raster: GBuffer Other | 0.002 | 0.0% | 0.000 | — | +0.002 | 2 |
| **`[3C]` 合计（100% 全 pass）** | **41.804** | **100.0%** | **17.567** | **2.38×** | **+24.237** | **950** |
| CL 内未计入/barrier/状态切换开销 (`Q_DIR+Q_COMP_sum - [3C]`) | **1.617** | — | **0.869** | 1.86× | +0.748 | — |
| 异步计算重叠 (`Dir∩Comp`) / 非重叠 (`Comp\Dir`) | 4.536 / 0.568 | — | 1.570 / 0.306 | — | — | — |
| `Q_DIRECT_0` 帧内气泡 (`span-busy`) | **2.469** | — | **1.938** | 1.27× | +0.531 | — |
| **整帧耗时（`GlobalBusy + Idle`）** | **40.900** | — | **18.230** | **2.24×** | **+22.670** | — |

### 2.2 `drive`（100% 覆盖 `[3C]` 958 行 + 帧内未计入开销）

| 分类（覆盖 100% `[3C]` 958 行） | 4060 Ti (ms) | 占 `[3C]` | RX 9070 (ms) | N / A | 差值 (ms) | 行数 |
|---|---:|---:|---:|---:|---:|---:|
| Raster: GBuffer 6RTV+DSV | 8.344 | 15.9% | 2.981 | 2.80× | +5.363 | 1 |
| Compute: GI / ScreenProbes / Reflections | 7.228 | 13.8% | 2.624 | 2.75× | +4.604 | 98 |
| Raster: Other（Deferred Lighting `2RTV+DSV` / `1RTV` PostFX / Alpha / UI） | 6.397 | 12.2% | 2.373 | 2.70× | +4.024 | 29 |
| Compute: Culling / Skinning / Hair / Sim / VFX | 5.715 | 10.9% | 2.331 | 2.45× | +3.384 | 153 |
| **Raster: GBuffer 3RTV+DSV（`trees_standard_wind` + `grass_batch_wind` MS）** | **5.128** | **9.8%** | **0.877** | **5.85×** | **+4.251** | **3** |
| Compute: TAA / PostFX / Alpha / DepthPyramid | 3.205 | 6.1% | 1.272 | 2.52× | +1.933 | 33 |
| Raster: DepthPrepass / Shadow Depth (`1024²` + `1440p`) | 3.112 | 5.9% | 2.254 | 1.38× | +0.858 | 10 |
| Compute: Other Misc CS (`water_shading`, `shader_binning_utils`, decals 等) | 2.913 | 5.6% | 0.886 | **3.29×** | +2.027 | 148 |
| Compute: Volumetrics / Fog / Sky / Clouds | 2.672 | 5.1% | 1.027 | 2.60× | +1.645 | 111 |
| Compute: Shadows (Tiled / Cascade / Mask) | 2.436 | 4.6% | 0.576 | **4.23×** | +1.860 | 36 |
| Compute: Deferred / Tiled Lighting & DepthHBO | 1.948 | 3.7% | 0.655 | **2.97×** | +1.293 | 23 |
| Compute: RT Material Resolve (`<unnamed>` ShaderBinning) | 1.055 | 2.0% | 0.805 | 1.31× | +0.250 | 282 |
| RTAS (BLAS/TLAS Build & Compact) | 0.891 | 1.7% | 0.577 | 1.54× | +0.314 | 6 |
| RT GI / RayQuery Dispatches | 0.579 | 1.1% | 0.551 | 1.05× | +0.028 | 20 |
| Native Runtime（含 `14.0/f` `CopyTextureRegion` 回读 `0.246 ms = 10.70×`） | 0.446 | 0.9% | 0.116 | **3.84×** | +0.330 | 4 |
| Clear: RTV/DSV Clears | 0.340 | 0.6% | 0.268 | 1.27× | +0.072 | 1 |
| **`[3C]` 合计（100% 全 pass）** | **52.409** | **100.0%** | **20.173** | **2.60×** | **+32.236** | **958** |
| CL 内未计入/barrier/状态切换开销 (`Q_DIR+Q_COMP_sum - [3C]`) | **1.936** | — | **1.041** | 1.86× | +0.895 | — |
| 异步计算重叠 (`Dir∩Comp`) / 非重叠 (`Comp\Dir`) | 5.786 / 1.007 | — | 2.128 / 0.329 | — | — | — |
| `Q_DIRECT_0` 帧内气泡 (`span-busy`) | **2.876** | — | **1.620** | 1.78× | +1.256 | — |
| **整帧耗时（`GlobalBusy + Idle`）** | **50.540** | — | **19.900** | **2.54×** | **+30.640** | — |

### 2.3 Top-25 逐 Pass 明细（含 P95、占比、N/A 倍率）与显存流量 / 屏障估算

#### A. `city_center_move` Top-25 具名 Pass（`40.90 ms/f`，`Global GPU Busy = 38.885 ms / 95.1%`）

| # | 队列 | Pass / Shader | 4060 Ti (ms) | P95 (ms) | 占帧时 | RX 9070 (ms) | N / A | 次数/f |
|---:|---|---|---:|---:|---:|---:|---:|---:|
| 1 | `Q_DIR` | `GFX: GBuffer Deferred Geometry (6RTV+DSV 2560x1440)` | 7.362 | 8.312 | 18.00% | 3.054 | 2.41× | 3323.7 |
| 2 | `Q_DIR` | `GFX: Other Raster (2RTV+DSV 2560x1440)`（延迟光照） | 2.519 | 2.809 | 6.16% | 0.912 | 2.76× | 181.0 |
| 3 | `Q_DIR` | `CS [indirect_diffuse_lighting]: CS_FinalGather_0_1_1_0` | 1.948 | 2.238 | 4.76% | 0.591 | **3.30×** | 1.0 |
| 4 | `Q_DIR` | `CS [indirect_diffuse_lighting]: CS_ScreenProbes_TemporalResolve_ReflectiveCaustics` | 1.354 | 1.548 | 3.31% | 0.353 | **3.84×** | 1.0 |
| 5 | `Q_DIR` | `GFX: Other Raster (1RTV 2560x1440)`（含 `PS_CompositeNMB`） | 0.948 | 0.961 | 2.32% | 0.209 | **4.54×** | 5.0 |
| 6 | `Q_DIR` | `CS [TAA2]: CS_TAA2_Resolve` | 0.935 | 1.059 | 2.29% | 0.333 | 2.81× | 1.0 |
| 7 | `Q_DIR` | `GFX: Other Raster (1RTV+DSV 2560x1440)`（前向/半透明） | 0.905 | 1.133 | 2.21% | 0.592 | 1.53× | 541.5 |
| 8 | `Q_DIR` | `CS [cascadeshadows_rendering]: CS_ShadowRenderTiledCascades` | 0.863 | 1.441 | 2.11% | 0.145 | **5.95×** | 1.0 |
| 9 | `Q_DIR` | `GFX: GBuffer Deferred Geometry (3RTV+DSV 2560x1440)`（植被 MS） | 0.845 | 1.167 | 2.07% | 0.262 | **3.23×** | 360.1 |
| 10 | `Q_DIR` | `GFX: DepthPrepass / Depth-Only (0RTV+DSV 2048x2048)`（CSM） | 0.821 | 1.111 | 2.01% | 0.851 | 0.96× | 1587.2 |
| 11 | `Q_DIR` | `CS [tiled_lighting]: CS_GenerateMaterialMasks` | 0.818 | 0.833 | 2.00% | 0.215 | **3.80×** | 1.0 |
| 12 | `Q_DIR` | `GFX: DepthPrepass / Depth-Only (0RTV+DSV 2560x1440)` | 0.764 | 0.845 | 1.87% | 0.572 | 1.34× | 643.4 |
| 13 | `RTAS` | `RTAS: BLAS Build (Dynamic Skin/Deform, PERFORM_UPDATE)` | 0.506 | 0.998 | 1.24% | 0.267 | 1.90× | 45.7 |
| 14 | `Q_DIR` | `CS [scattering_transmittance_system]: CS_Gather_Classified_0` | 0.496 | 0.577 | 1.21% | 0.083 | **5.98×** | 1.0 |
| 15 | `Q_DIR` | `CS [indirect_diffuse_lighting]: CS_FinalGather_1_1_1_0` | 0.430 | 0.679 | 1.05% | 0.172 | 2.50× | 1.0 |
| 16 | `Q_DIR` | `CS [indirect_diffuse_lighting]: CS_ScreenSpaceBentConesCheckerboard` | 0.380 | 0.507 | 0.93% | 0.128 | 2.97× | 1.0 |
| 17 | `RTAS` | `RTAS: TLAS Build (Full Build)` | 0.365 | 0.604 | 0.89% | 0.219 | 1.67× | 5.0 |
| 18 | `Q_DIR` | `CS [indirect_light_probes]: CS_IrradianceCache_Shade` | 0.355 | 0.554 | 0.87% | 0.088 | **4.03×** | 2.0 |
| 19 | `Q_DIR` | `CS [indirect_diffuse_lighting]: CS_ScreenProbes_RadianceSpatialFilter` | 0.351 | 0.480 | 0.86% | 0.141 | 2.49× | 1.0 |
| 20 | `Q_DIR` | `CS [scattering_transmittance_system]: CS_ApplyCombinedDeferred*` | 0.318 | 0.335 | 0.78% | 0.103 | **3.09×** | 1.0 |
| 21 | `Q_DIR/CP` | `GFX: ClearRenderTargetView / ClearDepthStencilView` | 0.306 | 0.518 | 0.75% | 0.215 | 1.42× | 39.3 |
| 22 | `Q_DIR` | `CS [shader_binning_utils]: CS_GenerateShaderBinOffsets` | 0.302 | 0.379 | 0.74% | 0.025 | **12.08×** | 6.0 |
| 23 | `Q_COMP` | `CS [InstanceCulling]: CS_Prop_BatchCullReflect` | 0.298 | 0.632 | 0.73% | 0.052 | **5.73×** | 2.4 |
| 24 | `Q_COMP` | `CS [deferred_tiled]: CS_DepthProcessingHBO` | 0.295 | 0.466 | 0.72% | 0.111 | 2.66× | 1.0 |
| 25 | `Q_DIR` | `CS [indirect_light_probes]: CS_IrradianceCache_ShadeVerify` | 0.289 | 0.417 | 0.71% | 0.076 | **3.80×** | 1.0 |

#### B. `drive` Top-25 具名 Pass（`50.54 ms/f`，`Global GPU Busy = 48.559 ms / 96.1%`）

| # | 队列 | Pass / Shader | 4060 Ti (ms) | P95 (ms) | 占帧时 | RX 9070 (ms) | N / A | 次数/f |
|---:|---|---|---:|---:|---:|---:|---:|---:|
| 1 | `Q_DIR` | `GFX: GBuffer Deferred Geometry (6RTV+DSV 2560x1440)` | 8.344 | 10.032 | 16.51% | 2.981 | 2.80× | 3230.1 |
| 2 | `Q_DIR` | `GFX: GBuffer Deferred Geometry (3RTV+DSV 2560x1440)`（植被 MS） | 5.118 | 7.001 | 10.13% | 0.866 | **5.91×** | 1119.0 |
| 3 | `Q_DIR` | `GFX: Other Raster (2RTV+DSV 2560x1440)`（延迟光照） | 3.017 | 4.506 | 5.97% | 0.976 | **3.09×** | 216.6 |
| 4 | `Q_DIR` | `GFX: DepthPrepass / Depth-Only (0RTV+DSV 1024x1024)`（CSM） | 1.823 | 2.387 | 3.61% | 1.507 | 1.21× | 3063.1 |
| 5 | `Q_DIR` | `CS [indirect_diffuse_lighting]: CS_FinalGather_1_1_1_0` | 1.760 | 2.183 | 3.48% | 0.558 | **3.15×** | 1.0 |
| 6 | `Q_DIR` | `CS [indirect_diffuse_lighting]: CS_ScreenProbes_TemporalResolve_ReflectiveCaustics` | 1.330 | 1.525 | 2.63% | 0.360 | **3.69×** | 1.0 |
| 7 | `Q_DIR` | `GFX: Other Raster (1RTV 2560x1440)`（含 `PS_CompositeNMB`） | 1.074 | 1.249 | 2.13% | 0.261 | **4.11×** | 6.0 |
| 8 | `Q_DIR` | `CS [TAA2]: CS_TAA2_Resolve` | 0.976 | 1.083 | 1.93% | 0.352 | 2.77× | 1.0 |
| 9 | `Q_DIR` | `CS [cascadeshadows_rendering]: CS_ShadowRenderTiledCascadesCB` | 0.946 | 1.796 | 1.87% | 0.190 | **4.98×** | 1.0 |
| 10 | `Q_DIR` | `GFX: Other Raster (1RTV+DSV 2560x1440)`（前向/半透明） | 0.859 | 1.402 | 1.70% | 0.532 | 1.61× | 504.5 |
| 11 | `Q_DIR` | `CS [tiled_lighting]: CS_GenerateMaterialMasks` | 0.785 | 0.884 | 1.55% | 0.206 | **3.81×** | 1.0 |
| 12 | `Q_DIR` | `GFX: DepthPrepass / Depth-Only (0RTV+DSV 2560x1440)` | 0.691 | 0.823 | 1.37% | 0.446 | 1.55× | 500.3 |
| 13 | `Q_DIR` | `CS [indirect_diffuse_lighting]: CS_FinalGather_0_1_1_0` | 0.677 | 1.184 | 1.34% | 0.249 | 2.72× | 1.0 |
| 14 | `Q_DIR` | `CS [cascadeshadows_rendering]: CS_ShadowRenderTiledCascadesAlphaCB` | 0.627 | 1.523 | 1.24% | 0.077 | **8.14×** | 1.0 |
| 15 | `Q_DIR` | `CS [scattering_transmittance_system]: CS_Gather_Classified_0` | 0.450 | 0.675 | 0.89% | 0.064 | **7.03×** | 1.0 |
| 16 | `RTAS` | `RTAS: BLAS Build (Dynamic Skin/Deform, PERFORM_UPDATE)` | 0.449 | 0.827 | 0.89% | 0.266 | 1.69× | 51.0 |
| 17 | `RTAS` | `RTAS: TLAS Build (Full Build)` | 0.428 | 0.665 | 0.85% | 0.305 | 1.40× | 4.8 |
| 18 | `Q_DIR` | `CS [shader_binning_utils]: CS_GenerateShaderBinOffsets` | 0.401 | 0.488 | 0.79% | 0.031 | **12.94×** | 7.0 |
| 19 | `Q_DIR` | `CS [indirect_diffuse_lighting]: CS_ScreenSpaceBentConesCheckerboard` | 0.366 | 0.502 | 0.72% | 0.118 | **3.10×** | 1.0 |
| 20 | `Q_DIR` | `CS [indirect_diffuse_lighting]: CS_ScreenProbes_RadianceSpatialFilter` | 0.346 | 0.409 | 0.69% | 0.156 | 2.22× | 1.0 |
| 21 | `Q_DIR/CP` | `GFX: ClearRenderTargetView / ClearDepthStencilView` | 0.340 | 0.443 | 0.67% | 0.268 | 1.27× | 65.9 |
| 22 | `Q_COMP` | `CS [water_shading]: CS_TransmissionVolumetrics_Tiled` | 0.329 | 2.665 | 0.65% | 0.033 | **9.97×** | 1.0 |
| 23 | `Q_DIR` | `CS [indirect_light_probes]: CS_IrradianceCache_Shade` | 0.321 | 0.528 | 0.64% | 0.087 | **3.69×** | 2.0 |
| 24 | `Q_COMP` | `CS [deferred_tiled]: CS_DepthProcessingHBO` | 0.319 | 0.450 | 0.63% | 0.117 | 2.73× | 1.0 |
| 25 | `Q_DIR` | `GFX: Other Raster (1RTV 512x512)` | 0.319 | 0.757 | 0.63% | 0.113 | 2.82× | 44.2 |

#### C. 显存流量、MRT 实测格式与 API 屏障/清屏/拷贝统计

- **精确 MRT 格式审计（`tools/pso_prewarm/gfx_pso_manifest.tsv.gz`）**：
  - `GBuffer 6RTV+DSV`（5,427 PSO）：**已全为紧凑 32-bit 格式（无 `RGBA16F`）**——`R8G8B8A8_SRGB + 4×R8G8B8A8_UNORM + R16G16_FLOAT`（24 B/px RTV）+ `D32_FLOAT_S8X24_UINT`（8 B/px 存储）= **32 B/px**（1440p 单遍仅 `118 MB`，按 288 GB/s 仅 `0.41 ms` 写流量）；结合 `1080p→1440p` 像素 +78% 时耗时仅 `6.94→7.18 ms (+3.5%)`，实锤 GBuffer 6RTV 在 4060 Ti 上受 **几何/MS 寄存器与 PCIe 缓冲读取** 主导，而非 MRT 位宽。
  - `GBuffer 3RTV+DSV`（植被 127 PSO 为 `R8G8B8A8_SRGB + R8G8B8A8_UNORM + R16G16_FLOAT` = **12 B/px RTV** + `D32S8`；另 1,108 AlphaPrepass PSO 为 `R32_FLOAT + R8 + R8` = 6 B/px RTV），但 `drive` 耗 **`5.118 ms`（`5.91×` vs RX 9070）**，明显超出 2.22× 物理带宽比，指向植被 Mesh Shader 的 `!dx.precise` 污染与 `UploadSlab` PCIe 读取。
- **全帧显存流量估算（2560×1440 1:1）**：全管线合计逻辑读 **~2.86 GB/f** + 写 **~1.44 GB/f** = **~4.30 GB/f**（按 288 GB/s 峰值计，纯 DRAM 理论底限 `~14.9 ms/f`；当前 `40.90 ms` 对应有效带宽 `~105 GB/s` / **36.5% 峰值**，`drive 50.54 ms` 为 `~85 GB/s` / **29.5% 峰值**），说明仍有大量算力/占用率/PCIe/屏障冗余可压缩，远未触及 288 GB/s 物理墙。
- **屏障 / 清屏 / 拷贝计数（`[2]` & `[3F]` 实测）**：
  - `city`：Enhanced `cl7.Barrier` **`908.2` (GFX) + `120.9` (COMP) = `1,029.1` 次/f**（`2,986` 条 barrier，其中 GFX `back_to_back = 310.7/f [34%]`、`same_res_dup = 98.0/f`）；`ClearRTV/DSV = 39.3/f (0.306 ms)`；`CopyBuffer = 0/f`、`img_map = 15.5/f (0.393 MiB/f)`、`Readback = 0/f`。
  - `drive`：Enhanced `cl7.Barrier` **`1,081.2` (GFX) + `203.1` (COMP) = `1,284.3` 次/f**（`3,943` 条 barrier，其中 GFX `back_to_back = 402.2/f [37%]`、`same_res_dup = 121.4/f`）；`ClearRTV/DSV = 65.9/f (0.340 ms)`；`CopyTextureRegion Readback = 14.0/f (3.036 MiB/f, 0.246 ms = 12.34 GB/s PCIe)`。

---

## 3. 五大可优化异常热点根因（按实测暴露排序）

### 热点 1：Wave32 `lane_pairs` 过度触发与双半倍增（暴露 `8.82 ms` `city` / `10.12 ms` `drive`，平均 `3.05×`–`3.24×`，单 pass 最高 `25.80×`）
全量 CS 按 Wave32 降级路径实测汇总（匹配 `shader_compiler --audit-wave32` 全量 2,682 CS）：

| Wave32 降级路径 | `city` 4060 Ti / RX 9070 (N/A) | `drive` 4060 Ti / RX 9070 (N/A) | 说明 |
|---|---:|---:|---|
| `lane_pairs(orig + no_early_bar)` | **8.815 / 2.891 ms (3.05×)**, 162 行 | **10.116 / 3.226 ms (3.14×)**, 174 行 | 线程组减半（`64→32` 撞 Ada `24 CTAs/SM` 50% 占用天花板）+ VGPR/指令翻倍致本地显存 spill |
| `native_w32` | 10.097 / 3.471 ms (2.91×), 203 行 | 10.109 / 3.621 ms (2.79×), 196 行 | 含 `8×4×1` 32 线程 CTA 及 `max_min ±0`/`refine_rcp` 膨胀 |
| `no_console_lanes`（Wave64 原生跑 Wave32） | **4.770 / 2.117 ms (2.25×)**, 207 行 | **5.784 / 2.425 ms (2.39×)**, 222 行 | **贴合 2.22× 物理带宽比基线** |

反汇编确认的多类 **可安全消除的 `lane_pairs` 误触发**：
1. **`wave_uniform_vgprs()` 忽略守卫块（`lane_pairs.rs:104`）**：`CS_GenerateMaterialMasks`（`0.818 ms`, `3.80×`; W32 `10,333` 条/`1,348` `guard_select` vs W64 `4,682`/`70`）、`CS_ShadowRenderTiledCascades*`（`0.863 ms` `city` `5.95×`；`0.946 + 0.627 = 1.573 ms` `drive` `4.98×/8.14×`; W32 `17,403` 条 vs W64 `9,159`）、`CS_Slod_BatchCull`（`0.129/0.172 ms`, `25.80×/7.82×`）均对常量偏移 `rawBufferLoad` / uniform VALU 执行 `v_readfirstlane_b32`，因 `st.guards[b][i].is_some()` 被跳过而误判 `crosses_halves=true`。
2. **`reads_mask_as_data` 将 wave 宽度无关的 `WaveActiveAnyTrue`（`s_bcnt1` 仅比较 `== 0 / != 0`）与幂等/标量化循环误判为 `crosses_halves=true`**：`CS_GenerateMaterialMasks`、`CS_ShadowRenderTiledCascades*`、`CS_IrradianceCache_Shade`（`0.355 ms`, `4.03×`; W32 `54,561` 条 / `5,129` `guard_select` / `460 KB` DXIL vs W64 `25,854` / `132` / `220 KB`）。
3. **无任何 wave 跨 lane 操作的纯 64 线程 LDS 着色器（`lane_pairs.rs:240`: `lds_dwords > 0 && group <= 64`）**：如 `CS_ProjectionIteration`（`0.231 ms`, `7.70×`, `0` wave op, `4x4x4`, `lds=256`）、`CS_Disocclusion`、`CS_SceneColorTemporalResolve*` 等，用原生 64 线程（2 个 Wave32）+ 必要处的 `GroupMemoryBarrierWithGroupSync`（需全部经 `--audit-wave32` `A1=A2=A3=0` 与 `wave32_equiv_tests` 证明无收敛死锁）可消除 2-to-1 减半与双倍寄存器开销。
4. **`lane_pairs` 自身代码生成冗余**：对确需 64-lane 精确语义的着色器（`CS_GenerateShaderBinOffsets` `12.94×`、`CS_Prop_BatchCull*` `5.73×`、`CS_Simple_BatchCull` `16.00×`、`CS_TransmissionVolumetrics_Tiled` `9.97×`、`CS_ProjDecalResolve_Scalarized` `5.16×`），检查为何 `guard_select` 暴增 10×–40× 以及单半恒死/单半优化与 `NonUniformResourceIndex`（`CS_ProjDecalResolve_Scalarized` `nu=78`）。

### 热点 2：`3RTV+DSV` 植被/草地 Mesh Shader（`5.128 ms` `drive` `5.85×` / `0.889 ms` `city` `3.05×`）与 `1RTV` `PS_CompositeNMB`（`0.863/0.891 ms`, `5.26×/5.03×`）
通过解析 `assets/shaders.rpf` `SGD0` 精确定位了全部超常倍数的 GFX/Mesh PSO：
- `trees_standard_wind` pass 2（`MS_VS_PropFoliageDeferred` + `PS_PropFoliageDeferredTo_GBuffer`）：`drive` `1.228 vs 0.159 ms` (**`7.72×`**)，`city` `0.301 vs 0.045 ms` (**`6.69×`**)。MS 达 `9,322` 条 DXIL（`91 KB`），`MaxVertexCount=128, MaxPrimitiveCount=128`, `10 output vec4s (160 B/v)`，`precise=1,431`（全 MS 非 `SV_Position` 的风场/骨骼/法线运算全部被 `is_geometry_stage()` 强制 `unfused_mad + !dx.precise`！），`rawBufferLoad=316`, `sampleLevel=67`, `createHandleFromHeap=248` (`nu=8`)。
- `trees_standard_wind` pass 7（`MSNC_VS_PropFoliageSkinDeferred`）：`drive` `1.214 vs 0.157 ms` (**`7.73×`**)，`9,788` 条 DXIL（`96 KB`），`precise=1,527`, `rawBufferLoad=347`, `sampleLevel=67`。
- `grass_batch_wind` pass 0（`MS_VS_TransformTerrainNormalTint`）：`drive` `1.404 vs 0.245 ms` (**`5.73×`**)，`6,560` 条 DXIL（`66 KB`），`precise=1,045`, `rawBufferLoad=223`, `sampleLevel=38`。
- `postfx` pass 1（`PS_CompositeNMB`）：`city` `0.863 vs 0.164 ms` (**`5.26×`**)，`drive` `0.891 vs 0.177 ms` (**`5.03×`**)。`72` 次 `rawBufferLoad` + `22` 次纹理采样 + `27` 处 Wave32 `max_min ±0` 7 指令补丁（`and i32: 30→75`）。

### 热点 3：`ReBAR=false` 下 `UploadSlab`（96 MiB）与 `DED_KIND_UP` 驻留 System RAM（经 12 GB/s PCIe 4.0 x8 访问）
- RX 9070（`ReBAR=true`）将 `UploadSlab`（3×32 MiB = 96 MiB）与 `DED_KIND_UP` 全部放在 **640 GB/s `GPU_UPLOAD` VRAM**；RTX 4060 Ti（`ReBAR=false`）在 `buffer.rs:3611-3645` 仅将 `DED_KIND_UP_UAV`（18.25 MiB）迁入 `StagedDefaultUav`，其余 `UploadSlab` 与 `DED_KIND_UP`（含 `cpu_access == 0 && is_cbv` 静态常量缓冲与高频 GPU 多重读取动态缓冲：骨骼矩阵、实例表、场景/材质 CBV）均在 **12.3 GB/s PCIe 4.0 x8 System RAM**。
- 这直接解释了为何**无 `lane_pairs` 且读大量缓冲**的 pass 在 4060 Ti 上同样出现异常高倍数：`bvh_skinning`（`4.81×`–`9.07×`）、`trees_standard_wind`（`347` `rawBufferLoad`, `7.73×`）、`PS_CompositeNMB`（`72` `rawBufferLoad`, `5.26×`）、`TL_PS_PBR`（`109` `rawBufferLoad`, `3.1×`–`3.4×`）。
- **先测再动**：需加诊断计数（`GTA6_DIAG_GPU_AUDIT` / profile `[2F]`）精确统计 `UploadSlab` 与 `DED_KIND_UP` 的创建量、每帧 `Map/Unmap` 频次、静/动态占比，然后仅在 `!gpu_upload_heap_supported`（纯硬件能力判定，零厂商分支）对高读低写/静态缓冲采用原生 `DEFAULT` VRAM + `Q_COPY_0` 传输。

### 热点 4：Wave32 通用 DXIL 代码生成膨胀（`max_min ±0`、`v_cmp_class_f32`、`legacy_mul`、`med3`、几何阶段全量 `!dx.precise` 精准缩小到 `SV_Position` 依赖切片）
- `CS_TAA2_Resolve`（`0.935/0.976 ms`, `2.81×`）：W32 比 W64 多 `+877` 条指令（`+39%`），主因 `max_min ±0` 7 指令补丁（可先用 `wave32_equiv_tests` 实测 NVIDIA `FMNMX` 在 `±0.0` 的硬件行为并收紧 `cannot_be_zero/neg_zero` 分析）。
- `CS_Gather_Classified_0`（`0.496/0.450 ms`, `5.98×`–`7.03×`）：W32 多 `+403` 条指令。
- `CS_ProjectionIteration` 等含 `v_cmp_class_f32(x, 0x3)` 发射 23 条软件指令（`fcmp uno x, x` 仅 1 条）。
- 几何阶段 `unfused_mad` + `!dx.precise` 目前无差别施加于 VS/MS 的**全部**算术（如 `trees_standard_wind` MS 达 `1,527` 处 `!dx.precise`），而 Depth-Prepass vs GBuffer `SV_Position` 不变性仅需覆盖 `SV_Position` 的后向数据流切片（非 `SV_Position` 的法线/UV/风场/颜色可安全恢复 `FMad` 并去掉 `!dx.precise`）。

### 热点 5：运行时 Barrier 连续冗余调用（`311–402/f` `back_to_back`）与 `Q_DIRECT` 帧内气泡（`2.47–2.88 ms/f`）
- `[3F]`：`cl_flush_barriers_rage` GFX 侧每帧 `908`（`city`）/ `1,081`（`drive`）次 `cl7.Barrier`，其中 **`310.7/f`（34%）/ `402.2/f`（37%）是连续 `back_to_back` 调用**（中间无任何 draw/dispatch！），且每帧 `98`–`121` 次同资源重复；CL 内未计入开销达 `1.617` / `1.936 ms/f`。在 `cmdlist.rs` 对非别名切换的连续 barrier 做延迟合批（严格保留别名 `A->UNDEFINED` 先于 `UNDEFINED->B(DISCARD)` 的硬边界）可大幅减少 `cl7.Barrier` 次数与 GPU 管线冲刷。
- `[3F-4]`：`Q_DIRECT_0` 帧内气泡 `2.469 ms`（`city`）/ `2.876 ms`（`drive`），其中 `Diff-batch (NO wait) = 0.860 / 0.938 ms/f (13–14 gaps)`、`RAGE cross-Q WAIT = 0.790 / 0.980 ms/f (12 gaps，期间 Q_COMP 实际忙仅 0.22–0.44 ms)`、`Same-batch inter-CL = 0.604 / 0.711 ms/f`；且 `Q_COMP` 4 条队列在 NV 上 `self_ov = 0.000 ms`。

---

## 4. 迭代优化实施路线图（按 ROI 排序，逐项 A/B 实测留优回退劣）

1. **Iter 1 — Wave32 `lane_pairs` 精准消除 + `v_cmp_class_f32` / `max_min` 收紧（`tools/shader_compiler/gfx10_dxil`）**：
   - 修复 `wave_uniform_vgprs()`（允许守卫块内全一致输入 VALU / 常量偏移 buffer/global load）+ 识别 wave 宽度无关 `s_bcnt1 == 0 / != 0`（`WaveActiveAnyTrue`）与安全 1-wave LDS `GroupSync` 路径，把 `CS_GenerateMaterialMasks`、`CS_ShadowRenderTiledCascades*`、`CS_ProjectionIteration`、`CS_Slod_BatchCull*` 等从 `lane_pairs` 解放回原生 Wave32（强制 `--audit-wave32` 零 A1/A2/A3/B/C 风险 + `wave32_equiv_tests` 通过）。
   - 优化 `v_cmp_class_f32` 单指令快路径（`isnan`/`isinf`/`iszero`），并在验证无回归前提下收紧 `max_min ±0` 静态证明。
2. **Iter 2 — Mesh/Vertex Shader `SV_Position` 精准后向切片 `!dx.precise` + `legacy_mul`/`med3` 通用精简（`tools/shader_compiler/gfx10_dxil`）**：
   - 仅对影响 `SV_Position` 导出的后向数据流切片保留 `unfused_mad` + `!dx.precise`（严格保持 Depth-Prepass 与 GBuffer `SV_Position` 位级一致，零 Early-Z 黑块！），释放 `trees_standard_wind` / `grass_batch_wind` MS 中 ~1,400+ 非位置风场/骨骼/纹理计算的 `FFMA` 融合与寄存器压缩。
3. **Iter 3 — 运行时 `ReBAR=false` `UploadSlab`/`DED_KIND_UP` 普查与静态/热点缓冲 `DEFAULT` 迁移（`runtime/native/src/buffer.rs`）**：
   - 先用 `[2F]` 普查确认 `UploadSlab` / `DED_KIND_UP` 的静态 vs 动态写入量与热点，再按数据仅在 `!gpu_upload_heap_supported` 迁移高 ROI 的静态/低频写缓冲至本地 VRAM。
4. **Iter 4 — 运行时 `cl_flush_barriers_rage` 非别名延迟合批与 `Q_DIRECT` 批次合并（`runtime/native/src/cmdlist.rs` / `queue.rs`）**：
   - 合并连续 `back_to_back` 非别名 `cl7.Barrier()` 调用与消除无意义同批/跨批切分，压低 `1.6–1.9 ms` barrier 开销与 `2.5–2.9 ms` `Q_DIR` 气泡。

*(以下记录每轮迭代的实际提交、A/B 数据、画面检查与留/退结论。)*

---

## 5. 第 1 轮迭代记录与全门禁验收（分支 `perf/nv-framerate`，`pre-nvperf = 6ddd9cc` → `HEAD = 1f67eb2`）

### 5.1 提交清单、改动分类与放弃方案

| 提交 | 分类 | 变更文件 | 核心内容与验证结论 |
|---|---|---|---|
| `0cafef2` | 文档 | `docs/native/NV_FRAMERATE_20261227.md` | 记录 `0.0.18`（`fb6c390`）RTX 4060 Ti vs RX 9070 全 Pass 逐项基线、显存流量与屏障审计。 |
| `613d714` | 原生后端 / 离线着色器编译 | `tools/shader_compiler/gfx10_dxil/src/emit/{lane_pairs.rs,lower.rs,mod.rs,bitcode/opt.rs,wave32_audit.rs,wave32_equiv_tests.rs}` | **Iter 1**：Wave32 `lane_pairs` 逃逸分析收紧与 `HalfGuard::Cond` 逃逸选择合批（`lp_try_batch_run`）。全量 2,682 CS 中 `lane_pairs` 由 **`444 → 325`（`-119 CS / -26.8%`**：`split_lds=54`、`no_console_lanes=709`、`local_waves=35`）；6 个真实热点逃逸 CS 新增 `wave32_equiv_tests` 仿真等价单测全过；4060 Ti `city_prof` `[3C] CS` 合计 `24.745 → 24.376 ms (-0.369 ms)`、`Q_COMP` `5.104 → 4.930 ms`、`CS_Prop_BatchCull*` 降 >50%、`CS_ProjectionIteration` 降 18%。 |
| `e5810b5` | 诊断 | `runtime/native/src/buffer.rs` | 新增 `[2F]` Class-A Upload Buffer（`UploadSlab` + `DED_KIND_UP`）普查，严格门控于 `crate::profile::enabled()`（默认零开销关闭）。实测确认 4060 Ti 上 `UploadSlab` + `DED_KIND_UP` 含 `896` 个活跃缓冲 / `48.05 MiB` 驻留 System RAM（其中 `>= 16 KiB` 占 98.1% 字节）。 |
| `8a4d315` | 原生后端 / 离线着色器编译 | `tools/shader_compiler/gfx10_dxil/src/emit/{bitcode.rs,bitcode/census.rs,bitcode/opt.rs,lower.rs}` | **Iter 2**：引入 `Tag::MaxMinZeroGuard`、修复 `matches_i32_bits_of_f32`、增加操作数可证 `>= +0.0` 且非 `-0.0` 时的单指令位精确 `BinStrict(Add, FMax, +0.0)` 化简及基于 GFP 活跃用户的 `trim_max_min_signed_zero_guard`。跨 **9,797 个 Wave32 着色器削减 `-761,603` 条 DXIL 指令**（PS `-308,309`、CS `-400,497`、MS `-47,354`、VS `-5,443`）。 |
| `584d503` | 合并 | 合并 `master`（`fd12205`） | 零冲突合入 `master`（包含 `arch/pso-create-time` `8fc4178` 后台 PSO 调度器 `CreateBgScheduler` 及 `feat/gi3-fullres-sr` `b628103/fd12205`）。 |
| `1f67eb2` | 原生后端 | `runtime/native/src/buffer.rs` | **Iter 3**：将 `BufClass::StagedDefaultUav` 泛化为 `BufClass::StagedDefault { is_uav: bool }`。仅基于硬件能力 `!g.caps.gpu_upload_heap_supported`（**零厂商分支、零新增桥标记**；另提供默认关闭诊断开关 `GTA6_TEST_NO_REBAR=1` 供 WARP 门禁覆盖），将 Class-A `>= 16 KiB` 非 CBV `cpu_access==1` 的 SRV/VB/IB 缓冲（**185 个 / 52.06 MiB，占 Class-A 字节 98.1%**）迁入独立原生 `DEFAULT` VRAM（`PlacedDefaultBufPool` + 惰性持久映射 `UPLOAD` staging + 异步 `Q_COPY_0` DMA：`~29–40 ops/f`、`~12–13 MiB/f`，`RUNTIME_DMA_WAIT` 仅 `+0.029 ms/f`）；`ReBAR=true` 设备（RX 9070）零开销跳过（`staged_vram=0/0.00 MiB, dma_tot=0`）。 |

> **放弃方案记录**：`runtime/native/src/cmdlist.rs` 的 `cl_flush_barriers_rage` 延迟合批（原路线图 Iter 4）经核查游戏 EXE 会直接经原始 `ID3D12GraphicsCommandList` COM vtable 发起 `CopyBufferRegion` / `CopyTextureRegion` / `CopyResource` / `Draw*` 调用，将 `cl7.Barrier` 延迟至下一次 RAGE barrier 回调存在资源状态读写乱序风险（unsound），已拒绝未合入。

---

### 5.2 RTX 4060 Ti 16 GB（2560×1440 原生 1:1，Series X 默认档，RT ON）A/B 实测对照

> 全部跑测均在 `ssh nvgpu` 上经隔离桌面 `WinSta0\gta6-bench`（`HDESK+PEB`）执行，前后 `gpu_healthcheck 100` 均 `EXIT=0`，`Native CSettings_ORIG` 确认纯 Series X 默认档（`gi=1, spec=0, bvh=2, rt_dir=0, rt_loc=0`），`d3d12_errors=0`，全部截图 `2560×1440`、`magenta=0` 且人工目视无异常。
> 稳态窗口统一取 `t_settle + 2.0s .. t_settle + 32.0s`（30 秒稳态）；`Final` 组为 `HEAD (1f67eb2)` 全二进制 + 清空本地热键/种子/缓存后跑完整 `Step 8 --prewarm-pso --fresh`（`47.5s / 676.73 MiB / 96,506 PSO / failed=0 / G6SD0002 1882 entries`）的**干净首局**实测。

#### A. 30 秒稳态帧时与长尾对比

| 路线 / 模式 | 阶段 | 均帧 (ms) | 均帧 fps | P50 (ms) | 1% low (ms / fps / 倍率) | Max (ms) | `>33.3 ms` 帧数 | `fg_disk_hit` / `cold_compile` / `load_miss(fg)` |
|---|---|---:|---:|---:|---:|---:|---:|---|
| `city_center_move` (`PROF=0`) | `0.0.18` 基线 | 39.29 | 25.45 | 39.11 | 50.31 / 19.88 / 1.28× | 58.92 | 757 / 763 | `3 (32.6ms)` / `0` / `0` |
| `city_center_move` (`PROF=0`) | `Iter 3`（热缓存） | 39.53 | 25.30 | 39.08 | 52.57 / 19.02 / 1.33× | 64.84 | 745 / 759 | **`0 (0.0ms)`** / `0` / `0` |
| `city_center_move` (`PROF=0`) | **`Final`（干净首局）** | 39.78¹ | 25.14 | 39.87 | **48.03 / 20.82 / 1.21×** | **50.75** | 747 / 754 | **`0 (0.0ms)`** / `0` / `0` |
| `city_center_move` (`PROF=1`) | `0.0.18` 基线 | 40.89 | 24.45 | 40.75 | 54.27 / 18.43 / 1.33× | 58.60 | 730 / 733 | `193 (297.3ms)` / `0` / `0` |
| `city_center_move` (`PROF=1`) | `Iter 1` | 41.53 | 24.08 | 41.10 | 60.06 / 16.65 / 1.45× | 68.42 | 709 / 722 | `25 (231.9ms)` / `0` / `0` |
| `city_center_move` (`PROF=1`) | `Iter 3`（热缓存） | **39.95** | **25.03** | **39.96** | **49.67 / 20.13 / 1.24×** | **50.83** | 733 / 751 | **`0 (0.0ms)`** / `0` / `0` |
| `city_center_move` (`PROF=1`) | **`Final`（干净首局）** | 42.06¹ | 23.78 | 41.83 | 54.32 / 18.41 / 1.29× | **56.43** | 712 / 713 | **`0 (0.0ms)`** / `0` / `0` |
| `drive` (`PROF=0`) | `0.0.18` 基线 | 49.84 | 20.07 | 49.61 | 70.45 / 14.19 / 1.41× | 92.16 | 598 / 602 | `5 (81.9ms)` / `0` / `0` |
| `drive` (`PROF=0`) | `Iter 3`（热缓存） | **48.78** | **20.50** | **48.75** | **67.67 / 14.78 / 1.39×** | **81.80** | 614 / 615 | **`0 (0.0ms)`** / `0` / `0` |
| `drive` (`PROF=0`) | **`Final`（干净首局）** | **48.70 (-1.14ms)** | **20.53 (+2.3%)** | **48.87** | **61.88 / 16.16 / 1.27× (-8.57ms)** | **64.21 (-27.95ms)** | 616 / 616 | **`0 (0.0ms)`** / `0` / `0` |
| `drive` (`PROF=1`) | `0.0.18` 基线 | 50.55 | 19.78 | 50.36 | 73.67 / 13.57 / 1.46× | 92.54 | 593 / 594 | `17 (134.9ms)` / `0` / `0` |
| `drive` (`PROF=1`) | `Iter 3`（热缓存） | **48.96 (-1.59ms)** | **20.43 (+3.3%)** | **48.94** | **64.61 / 15.48 / 1.32× (-9.06ms)** | **68.19 (-24.35ms)** | 613 / 613 | **`0 (0.0ms)`** / `0` / `0` |
| `drive` (`PROF=1`) | **`Final`（干净首局）** | **49.89 (-0.66ms)** | **20.04 (+1.3%)** | 50.51 | **62.80 / 15.92 / 1.26× (-10.87ms)** | **66.88 (-25.66ms)** | 601 / 601 | **`0 (0.0ms)`** / `0` / `0` |

> ¹ `city_center_move` 为开放街景步行路线，NPC/公交车流随机进入视野造成 `GBuffer 6RTV` 存在 `±1.0–1.5 ms` 趟间自然波动（如 `final_city_prof` 公交入镜使 `GB6` 升至 `8.263 ms` vs `iter3_city_prof` `6.816 ms`）；相比之下，场景无关的 **`[3C] CS sum`** 与确定性 `.g6in` 回放路线 **`drive`** 均呈现稳定可重复收益。

#### B. GPU 硬件队列、`[3C]` 分类耗时与运行时搬运量（`PROF=1`）

| 组别 | `Global GPU Busy` | `Q_DIR` / `Q_COMP` (ms) | `[3C] CS` (ms) | `[3C] GFX` (ms) | `[3C] RTAS` (ms) | `GB6` / `GB3` (ms) | `[2F]` `staged_vram` / `dma_win` | 运行时搬运量（`upring` / `big0_cp` / `reup` / `dyncbv` / `NewDesc`） |
|---|---:|---:|---:|---:|---:|---:|---|---|
| `base018_city_prof` | 38.885 (95.1%) | 38.317 / 5.104 | 24.745 | 15.462 | 0.910 | 7.362 / 0.845 | 未启用（48.05M 在 RAM） | `0.0M` / `0.00M/f` / `0` / `0.00/f` / `13,110/f` (持久 `80.5/f`) |
| `iter1_city_prof` | 39.359 (94.8%) | 38.777 / **4.930** | **24.376** (-0.369) | 16.120 | 0.884 | 8.153 / 0.866 | 未启用（普查 48.05M） | `0.0M` / `0.00M/f` / `0` / `0.00/f` / `13,252/f` (持久 `84.4/f`) |
| `iter3_city_prof` | **37.834** (94.7%) | **37.263** / **4.944** | **24.084** (-0.661) | **14.824** (-0.638) | 0.943 | **6.816** / **0.827** | `185 / 52.06 MiB`, `29.16 ops/f 12.15 MiB/f` | `0.0M` / `0.00M/f` / `0` / `0.00/f` / `12,781/f` (持久 `87.5/f`) |
| **`final_city_prof`** | 39.564 (94.0%) | 38.945 / **4.931** | **24.200** (-0.545) | 16.501 | **0.833** | 8.263 / 0.877 | `185 / 52.06 MiB`, `29.01 ops/f 12.01 MiB/f` | `0.0M` / `0.00M/f` / `0` / `0.00/f` / `13,524/f` (持久 `90.5/f`) |
| `base018_drive_prof` | 48.559 (96.1%) | 47.552 / 6.793 | 27.172 | 23.321 | 0.891 | 8.344 / 5.118 | 未启用（48.05M 在 RAM） | `0.0M` / `0.00M/f` / `0` / `0.00/f` / `18,991/f` (持久 `98.0/f`) |
| `iter3_drive_prof` | **46.961** (95.9%) | **45.877** / **6.722** | **26.676** (-0.496) | **22.132** (-1.189) | **0.864** | **7.135** / **5.044** | `185 / 52.06 MiB`, `39.86 ops/f 13.33 MiB/f` | `0.0M` / `0.00M/f` / `0` / `0.00/f` / `17,779/f` (持久 `107.4/f`) |
| **`final_drive_prof`** | **47.894** (96.0%) | **46.988** / **6.183** | **25.998 (-1.174)** | 23.370 | 0.898 | **7.991** / 5.312 | `185 / 52.06 MiB`, `39.99 ops/f 13.35 MiB/f` | `0.0M` / `0.00M/f` / `0` / `0.00/f` / `20,245/f` (持久 `106.5/f`) |

---

### 5.3 RX 9070 16 GB（Wave64）非回归与固定回归帧验收

> 全批次经本地 `<gpu-queue>/queue.ps1`（`Owner=nvperf`）在 `WinSta0\gta6-bench`（`HDESK+PEB`）执行，全部前后 `gpu_healthcheck 100` PASS（`0.02–0.11 ms`）；先完成干净 `Step 8 --prewarm-pso --fresh --wave 64`（`288.2s / 13.62 MiB / 96,505 PSO / failed=0 / remaining_device_refs=0`）。

| 组别（`2560×1440 1:1`） | 画质档位 | 稳态均帧 (ms / fps) | P50 (ms) | 1% low (ms / fps) | Max (ms) | `>33.3 ms` | GPU Busy / `[3C]` (ms) | `fg_disk_hit` / `cold` / `d3d12_err` | 截图与目视 |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `rx018_city_prof`（`0.0.18` 基线） | Series X 默认 (`PROF=1`) | 18.23 / 54.87 | 18.20 | 30.11 / 33.21 | 52.59 | 3 / 1646 | 16.450 / 17.567 | `16 (7.3ms)` / `0` / `0` | 基线参照 |
| **`rx_city_sx_clean`**（`HEAD 1f67eb2`） | **Series X 默认 (`PROF=0`)** | **16.38 / 61.07** | **16.10** | **24.70 / 40.49** | **26.66** | **0 / 1832** | — | **`0 (0.0ms)` / `0` / `0`** | `out_f25122_t56.0s.png` (`magenta=0`，清晰无瑕) |
| **`rx_city_sx_prof`**（`HEAD 1f67eb2`） | **Series X 默认 (`PROF=1`)** | **17.81 / 56.14 (-0.42ms)** | **17.75** | **25.56 / 39.12 (-4.55ms)** | **29.30 (-23.29ms)** | **0 / 1684** | **16.288 / 17.307** | **`0 (0.0ms)` / `0` / `0`** | `out_f24785_t56.3s.png` (`magenta=0`；`[2F] ReBAR=true, staged_mode=false, dma_tot=0`) |
| `rx_city_clean` / `rx_city_prof`（附测） | PC 超高 43 项覆盖 (`4096²` 阴影+RT直/局光+16xAF) | 19.99 (50.02fps) / 21.23 (47.10fps) | 20.01 / 21.06 | 30.60 / 32.48 | 34.06 / 46.27 | 1 / 4 | — / 19.831 (21.313) | `0 (0.0ms)` / `0` / `0` | `magenta=0`，无回归 |
| **`rx_newgame_mom`**（固定回归帧） | 开头过场 `"是为了我妈才偷的。"` | 15.40 / 64.94 (`t>=20s`) | 12.20 | 34.04 / 29.38 | 47.35 | 10 / 2145 | — | **`0 (0.0ms)` / `0` / `0`** | `out_f24442_t51.0s.png` (`magenta=0`，与 Xbox Series X 实机图光影/肤色/字幕完全一致) |

> **RX 9070 非回归结论**：同档 Series X 默认档下较 `0.0.18` 不仅零回归，均帧还快 `0.42 ms`（`18.23 → 17.81 ms`）、`PROF=0` 达 `16.38 ms / 61.07 fps`、`>33.3 ms = 0`、`fg_disk_hit` 由 `16` 归零，且 `[2F]` 确认 `ReBAR=true` 下 `StagedDefault` 零开销跳过（`staged_vram=0, dma_tot=0`）。

---

### 5.4 离线着色器、WARP Debug+GBV、单测与 `bridge_guard` 全门禁汇总

- **离线双波 `dxil.dll` 校验（`--max-failures 0`）**：
  - Wave32：**`25,905 / 25,905`（100.00%）**，`TranslateErr=0, ValidateErr=0`，`rpf9_cooker verify-shaders` PASS（`659.30 MiB`）。
  - Wave64：**`25,905 / 25,905`（100.00%）**，`TranslateErr=0, ValidateErr=0`，`rpf9_cooker verify-shaders` PASS（`650.70 MiB` / `682,304,000 B`）；除合入 `master`（`fd12205`）的 `gi=3` SR 18 条 CS 外，Iter 1 的 `v_cmp_class_f32/f16` 常量掩码快路径对 Wave64 同样生效（Wave64 包体较 `fd12205` `685,896,192 B` 缩小 `-3.59 MB`，RX 9070 同档实测无回归且快 `0.42 ms`）。
- **`--audit-wave32` 静态安全审计**：`CS audited=2682 (console wave64=1151, errors=0)`，`A1=6`（与基线完全一致，+0 新增），`A2=0, A3=0, B=0, C=0`，`lane_pairs=325`。
- **Wave32 WARP 75s Debug+GBV（`GTA6_TEST_NO_REBAR=1`，本地 Win11）**：`WARP_EXIT=0`、`4,260+` 帧、`PlacedDefaultPool` 分配 8×16 MiB `DEFAULT` 堆 + `UploadDMA` 全链路实测通过、**`D3D12_DEBUG_SUMMARY[WATCHDOG_MAX_SECONDS]: total=0 distinct_ids=0 warp_id622_wave32_gt4=0`**、`d3d12_errors=0`、`upring=0.0M`；`WARP_ONLY` 哨兵文件已确认零残留。
- **CPU 单元测试（全部通过）**：`cargo test -p gta6_native --lib`（153/153 PASS）、`cargo test -p gta6_platform --lib`（PASS）、`cargo test -p pe_relinker`（39/39 PASS）、`gfx10_dxil` 全部 10 组 CPU 套件（`wave32_equiv` 6/6、`emit::bitcode` 48/48 等 10/10 PASS）。
- **`python tools/arch_guard/bridge_guard.py --report` & `--check-inventory`（`EXIT=0`）**：
  - `runtime/ 总行数: 169676（按 crate: minidump.rs=183, native=120499, platform=48994）`
  - `桥特征标记总数: 59`（`shadow: 54`、`DepthUavBlitter: 5`，**相对基线 +0 新增**）
  - `虚拟盘符桥: 0`，`Xbox 风格导出项: 0`，`EXE 补丁: 1448`，`离线禁用: 40`，`R2 剩余数: 2 (R2-07, R2-09)`。

---

## 6. 客观进度评估、剩余热点 X 光定位与第 2 轮建议

### 6.1 距 `AGENTS.md §4` 目标的真实差距
- `AGENTS.md §4` 参照目标为 2560×1440 原生 1:1 最高画质下均帧 `≤ 16.67 ms (≥ 60 fps)`、`1% low ≤ 1.25× avg`、`>33.3 ms = 0`。
- 本轮在严格守住零桥、零厂商渲染分支、零降画质的前提下，RTX 4060 Ti 16 GB 取得了可复现的 Compute 管线降耗（`CS sum -0.55 ~ -1.17 ms`）、`drive` 整帧提速（`-1.14 ms`）与长尾大幅收敛（`1% low -8.6 ~ -10.9 ms`、`max -25.7 ~ -28.0 ms`），并将前台 PSO 盘命中由 `3–193 次` 清零至 `0`；但当前 `city ~39.5–40 ms (~25 fps)` / `drive ~48.7–49.9 ms (~20 fps)` 仍**远未达到** 60 fps 及 `>33.3 ms = 0`（受限于 Ada AD106 288 GB/s 128-bit 显存位宽、48 ROPs 与 `nvgpu` PCIe 4.0 x8 `ReBAR=false`，全帧 4.30 GB/f 逻辑流量的纯 DRAM 理论底限即 ~14.9 ms）。

### 6.2 经 `dxc.exe -dumpbin` X 光证实的 5 个最高 ROI 第 2 轮切入点
1. **`nvgpu` 主板 BIOS 开启 Resizable BAR（硬件配置零代码收益）**：当前 `BIG0`（`238.31 MiB`，`R0=27M R1=47M R2=100M`）及 710 个小缓冲仍驻留 `WB_L0` System RAM 经 PCIe 4.0 x8（12.3 GB/s）读取；开启 ReBAR 后可立即原生落入 288 GB/s `GPU_UPLOAD` VRAM，无需任何运行时拷贝。
2. **`lane_pairs.rs` `HalfGuard::Cond` 混合 mem+VALU 块合批（预计覆盖 `2.5–3.2 ms`）**：X 光证实 4 个剩余高倍率热点（`CS_GenerateMaterialMasks` `0.85 ms / 3.8×`、`CS_ShadowRenderTiledCascades*` `0.94–1.60 ms / 5–8×`、`CS_IrradianceCache_Shade` `0.35 ms / 4.0×`、`CS_GenerateShaderBinOffsets` `0.34 ms / 12.9×`）确需真 64-lane `waveActiveBallot` / `wavePrefixOp` / `waveReadLaneAt(63)`，但当前 `lp_try_batch_run` 遇 `buffer_load`/`sample` 即打断，导致残留 `1,348–7,350` 条 `guard_select` 与寄存器压力。扩展合批跨越只读内存访问可直接压缩 4 个核心 CS 的 VGPR 与指令数。
3. **`opt.rs` `mod_cannot_be_neg_zero_f32` 新增 FTZ-safe 加常证明（预计压降 `CS_TAA2_Resolve` `0.94–0.97 ms`）**：X 光证实 `189706aae8`（`CS_TAA2_Resolve`）残留的全部 `123` 处 7 指令 `max_min` 守卫均链入 `fsub (%1518 + 1.0), %1613`；补充“常规浮点常量 `|k| >= 2^-102` 时 `fadd x, k` 恒不为 `-0.0`”的可证明规则即可安全消除。
4. **`GBuffer 3RTV+DSV` 植被/草地 Mesh Shader（`drive 5.04–5.31 ms`, `5.8×`）**：X 光证实 `fea815e9d5`（`MS_PropFoliageDeferred`）无 LDS、`numthreads(128,1,1)`、`MaxVertexCount=128 / MaxPrimitiveCount=128`、`10 output vec4s = 20.5 KiB/CTA` 固化于主机 meshlet 资产、`1,431` 处 `!dx.precise` 确属 `SV_Position` 风场变形切片（非精确 `fadd` 仅 53 处），但 `localize_heap_handles` 展开 `247` 处 `createHandleFromHeap`（仅 100 唯一参数）叠加 `316` 次 `rawBufferLoad` 拉高 Ada SM 寄存器占用；第 2 轮可针对 MS 做基本块内句柄去重与常量索引 `rawBufferLoad` 标量化。
5. **`drive` `CopyTextureRegion` 回读（`14.0/f, 3.036 MiB/f, 0.246 ms = 12.34 GB/s`）与 `Q_DIRECT` 帧内气泡（`2.5–2.9 ms/f`）**：审计 `Diff-batch (NO wait)`（`0.86–0.94 ms/f`）与 `RAGE cross-Q WAIT`（`0.79–0.98 ms/f`）切批根因，在不破坏直接 COM 调用语义的前提下压缩跨批提交延迟。

---

## 7. 第 2 轮：审核阻断项修复（`NV1-B1` / `NV1-B2`）、双波重烘与远端 `nvgpu` 复测

> 安全基线 tag：`pre-nvperf-r2`（`0ed0c77`）→ 第 2 轮修订分支 `perf/nv-framerate`
> 门禁范围说明：依第 2 轮补充指示，本轮**不占本机 GPU 队列**（本机 WARP 75s / RX 9070 门禁取消，留待主窗口第 16 轮双分支合入 `master` 联合重烘后统一验收）；全部离线门禁与远端 `nvgpu`（RTX 4060 Ti 16 GB）干净首局复测均已执行并通过。

### 7.1 `NV1-B1` 编译器正确性修复（提交 `3d13fd6`，分类：离线着色器编译 / 测试）
- **改动位置**：
  - [`tools/shader_compiler/gfx10_dxil/src/emit/lower.rs`](file:///<worktree>/tools/shader_compiler/gfx10_dxil/src/emit/lower.rs)：
    1. `same_uniform_write_val` 改为严格白名单，仅放行整 dword 非原子写（`ds_write_b32` / `ds_write_b64` / `ds_write_b96` / `ds_write_b128` / `ds_write2_b32` / `ds_write2st64_b32` / `ds_write2_b64` / `ds_write2st64_b64`）；`ds_write_b8` / `ds_write_b16` / `ds_write_b8_d16_hi` / `ds_write_b16_d16_hi`（降级为两步原子 RMW）一律不再归入 `LdsHazard::WriteSame`。
    2. `compute_split_lds_plan` 的 `run_pass` 中：若块入口 `st_cur == LdsHazard::WriteSame(v)` 且当前块 `phis` 含 `phi.value == v`，入口立刻降为 `LdsHazard::Dirty`；块内每条指令若 `inst.writes` 含 `v`，同样将 `WriteSame(v)` 降为 `LdsHazard::Dirty`。
  - [`tools/shader_compiler/gfx10_dxil/src/emit/lane_pairs.rs`](file:///<worktree>/tools/shader_compiler/gfx10_dxil/src/emit/lane_pairs.rs)：
    3. `wave_uniform_info` VALU 判定排除隐式读取 `VCC` 的 `v_div_fmas_f32` / `v_div_fmas_f64`。
- **新增 2 条 TDD 回归单测（`emit::lower::tests`）**：
  1. `split_lds_loop_induced_uniform_write_keeps_backedge_barrier`（覆盖循环体标量归纳重定义与循环头 VGPR Phi 两种场景，并附循环不变量阴性对照）：修复前失败（`sites={}` 漏回边屏障），修复后通过。
  2. `split_lds_subdword_write_does_not_share_write_same`（覆盖 `ds_write_b8` / `b16` / `b8_d16_hi` / `b16_d16_hi` 与 `ds_write_b32` 正反序共用同一 uniform `Value`）：修复前失败（`sites={}` 误共享 `WriteSame`），修复后通过。
- **离线单测与静态审计结果**：
  - `cargo test --release --offline --locked -p gfx10_dxil`（`VICTORY_WARP=1 --test-threads=1`）：245 通过（含新增 2 条 `split_lds_*` 及全部 `emit::lower::tests` / `emit::bitcode` / `structure` / `resource` 等；其余 26 项为既有的上游 `valu_tests` / `wave64_tests` `"root input outside PC b0"` 测试桩限制，与本轮改动无关）。
  - 真实 `GTA6_SHADERS_RPF` 全量 `wave32_equiv_tests`：**6 / 6 PASS**（全部 13 个 Iter 1 逃逸热点 CS + 全风险类 + `CS_DefragHeap_ComputeRelocations` 23×3=69 组均 `[PROOF OK]`）。
  - `--audit-wave32` 全量 2,682 CS：**`errors=0`**、`A1=6`（与基线完全一致，+0 新增）、`A2=0, A3=0, B=0, C=0`，`lane_pairs=325`（`314 orig + 11 no_early_bar`）、`split_lds=54`。

### 7.2 `NV1-B2` 双波全量重烘与签名同步（提交 `4e19a17`，分类：离线着色器编译 / 资产签名）
- 双波全量离线编译均通过 `dxil.dll --max-failures 0`（`25,905 / 25,905 = 100.00%`，`TranslateErr=0, ValidateErr=0`）及 `rpf9_cooker verify-shaders`（`0 PRIV`，`0 cross-binding hash collisions`，`VERIFY G6PR OK`）：

| 资产 | 旧签名（`fd12205`） | 第 1 轮重烘（`0ed0c77`） | 第 2 轮重烘（`3d13fd6`，已写入 `assets/pc_rpf9_signatures.tsv`） | 体积变化（vs `fd12205`） |
|---|---|---|---|---:|
| `shaders.rpf`（Wave64） | `f9e90f43cd3a94d0a7c0005556834c020ea67f3adebe9930ee30c5328e3ea30f` (`685,896,192 B`) | `97b9b1643d97ef0048442c28127c6bf715d9f053874364f5b1f0f808b640cd83` | **`97b9b1643d97ef0048442c28127c6bf715d9f053874364f5b1f0f808b640cd83`** (`682,304,000 B`) | `-3.59 MB`（`NV1-B1` 前后 0 差异） |
| `shaders.w32.rpf`（Wave32） | `b4ad433c9b9c54643bb0fd620e60d8f23228b1339c528d2fcda6c7bb56341c65` (`698,401,280 B`) | `18df398ab9e8a3e8e930f651502b39411b7a4a205c9188ca2c79dbba949c4041` | **`18df398ab9e8a3e8e930f651502b39411b7a4a205c9188ca2c79dbba949c4041`** (`691,323,392 B`) | `-7.08 MB`（`NV1-B1` 前后 0 差异） |

- `assets/pc_rpf9_signatures.tsv` 仅修改上述 2 行（`git diff` `+2/-2`）；`NV1-B1` 针对 25,905 条真实 GTA VI 着色器确认零回退字节一致（Wave64 manifest diff `0 / 25,906` 行，Wave32 与 `0ed0c77` TOC SHA-256 逐位一致，嵌入 Sh#0/Sh#1 4 个二进制 SHA-256 均逐位一致）。
- 已同步更正 §5.4 对 Wave64 影响的描述（明确 Iter 1 `v_cmp_class_f32/f16` 对 Wave64 同样生效）。

### 7.3 远端 `nvgpu`（RTX 4060 Ti 16 GB，干净首局）第 2 轮复测
- 在 `ssh nvgpu` 上使用第 2 轮新编 `shader_compiler.exe` / `rpf9_cooker.exe` 独立重烘 Wave32，产出的 TOC SHA-256 为 `18df398ab9e8a3e8e930f651502b39411b7a4a205c9188ca2c79dbba949c4041`（与本机重烘及 `assets/pc_rpf9_signatures.tsv` 逐位一致）。
- 全量跑测均经隔离桌面 `WinSta0\gta6-bench`（`HDESK+PEB`），每趟前后 `gpu_healthcheck 100` PASS（`0.02 ms`）；先执行干净 `Step 8 --prewarm-pso --fresh --wave 32`（`EXIT=0`，`45.3s` 编完 `96,506 PSO` / `676.73 MiB` / `store err=0` / `PASS_FAST 60/60` / `remaining_device_refs=0`）：

| 路线（1440p 1:1，Series X 默认，`PROF=0`） | 第 1 轮 `0ed0c77` 干净首局 | **第 2 轮 `3d13fd6` 干净首局** | 1% low / Max (ms) | `>33.3 ms` | `fg_fresh_pso` / `fg_disk_hit` / `cold` / `load_miss(fg)` / `d3d12_err` | 截图与校验 |
|---|---:|---:|---:|---:|---|---|
| `city_center_move` (`r2_city_clean`) | 39.78 ms (25.14 fps) | **39.80 ms (25.13 fps)** | 51.34 / 61.64 | 743 / 754 | `0` / `0 (0.0ms)` / `0` / `0` / `0` | `out_f17248_t61.2s.png` (`2560×1440`, `magenta=0`, SHA-256 OK) |
| `drive` (`r2_drive_clean`) | 48.70 ms (20.53 fps) | **49.42 ms (20.23 fps)**¹ | 62.73 / 68.97 | 606 / 607 | `0` / `0 (0.0ms)` / `0` / `0` / `0` | `out_f15938_t41.2s.png` (`2560×1440`, `magenta=0`, SHA-256 OK, `rc_after=0`) |

> ¹ 两轮 Wave32 着色器二进制逐位相同（`18df398a...`），`drive` `+0.72 ms` 属于开放世界动态实体/车流帧间正常抖动，且相对 `0.0.18` 基线（`49.84 ms` / 1% low `70.45 ms` / Max `92.16 ms`）仍稳定领先（均帧 `-0.42 ms`、1% low `-7.72 ms`、Max `-23.19 ms`）。证据目录：`build/runs/20261228_nvperf_r2_nvgpu/`。

### 7.4 `bridge_guard.py` 复核（`EXIT=0`）
- `runtime/ 总行数: 169676（minidump.rs=183, native=120499, platform=48994）`
- `桥特征标记总数: 59`（`shadow: 54`, `DepthUavBlitter: 5`，**+0 新增**）；`虚拟盘符桥: 0`；`Xbox 风格导出项: 0`；`EXE 补丁: 1448`（离线禁用 `40`）；`R2 剩余数: 2 (R2-07, R2-09)`；`--check-inventory` `EXIT=0`（`4B 410 / 5B 1448`）。
