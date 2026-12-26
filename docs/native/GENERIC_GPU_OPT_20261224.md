# 通用 GPU 性能优化：全 Pass 时间拆解、RX 9070 19 ms 平台根因与 OPT1–OPT4 双卡实测报告

> **日期**：2026-12-24  
> **基线标签**：`pre-generic-gpu-opt`（`f16fcde`，基于 `doomsday 0.0.7`）  
> **硬红线**：纯 Windows / D3D12 原生架构（0 运行时 Xbox 桥、0 运行时厂商渲染分支、0 画质/分辨率/RT/XSS 降级、0 强制升采样、0 跳过特效/PSO）；全部本地跑测经 `<gpu-queue>/queue.ps1` + 隐藏隔离桌面 `WinSta0\gta6-bench` + 前后 `gpu_healthcheck 100`。  
> **证据目录**：
> - 基线拆解：`build/runs/20261224_generic_opt_base/{rx9070,nv4060ti}/`、`<local-workspace>/证据_租机4060ti_20261224\`
> - OPT1 中间对照：`build/runs/20261224_opt1_bardedup/{rx9070,nv4060ti}/`
> - OPT1–OPT4 终态验收：`build/runs/20261224_opt4_all/{rx9070,nv4060ti,nv4060ti_warm}/`

---

## 1. 优化前完整 GPU 时间拆解、热点排序与 RX 9070 ~19 ms 平台根因

### 1.1 RX 9070（16 GB, Wave64）分辨率缩放曲线与 ~19 ms 不随分辨率下降根因

在 `city_center_move`（360p / 720p / 1080p / 1440p）与 `drive`（1440p）以原生 1:1 最高画质运行 `GTA6_PROFILE=1`（30 s 稳态 `t_settle=2..32s`），实测曲线如下：

| 场景 | 分辨率 | Profile 墙钟均耗时 | 1% low | Global GPU Busy | GPU 占比 | GPU Idle | `Q_DIRECT_0` | `Q_COMPUTE` | `[3C]` Pass 合计 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `city_center_move` | 640×360 | 22.93 ms (43.60 fps) | 37.11 ms | 11.220 ms | 48.9% | 11.714 ms | 9.873 ms | 3.030 ms | 12.624 ms |
| `city_center_move` | 1280×720 | 24.54 ms (40.75 fps) | 40.19 ms | 13.096 ms | 53.4% | 11.445 ms | 11.714 ms | 3.261 ms | 14.667 ms |
| `city_center_move` | 1920×1080 | 21.86 ms (45.75 fps) | 37.68 ms | 14.843 ms | 67.9% | 7.015 ms | 13.729 ms | 3.250 ms | 16.698 ms |
| `city_center_move` | 2560×1440 | 23.99 ms (41.68 fps) | 40.91 ms | 18.754 ms | 78.2% | 5.240 ms | 17.685 ms | 3.671 ms | 21.018 ms |
| `drive` | 2560×1440 | 22.61 ms (44.23 fps) | 42.50 ms | 19.818 ms | 87.7% | 2.792 ms | 18.911 ms | 4.228 ms | 22.959 ms |

**根因确证（非 GPU 频率锁死、非搬运瓶颈）**：
1. **GPU 工作量严格随分辨率线性下降**：`1440p 18.754 ms → 1080p 14.843 ms → 720p 13.096 ms → 360p 11.220 ms`（360p 时 GPU 仅忙 48.9%、空等 11.71 ms；GPU 频率锁定 3,006–3,073 MHz）。
2. **`[5C]` 主线程/渲染线程实测锁定 CPU 平台**：启用 `gta6_native_diag_main_sync`/`rt_exec`（`8c947ed`）实测 `city_center_move` 稳态下：
   - **RAGE CPU Main Thread Update (`upd`) = `17.27–18.18 ms/f`**（p95 `20.14 ms`，其中 89.4% 活跃 CPU 采样位于 `doomsday.exe` 游戏逻辑/AI/交通/流送，运行时拷贝/翻译仅 **`0.1%`**、原生 D3D12 录制 `10.5%`）；
   - **`Render Thread Record (rec)` = `17.34–19.03 ms/f`**；
   - 因此在 `0.0.7` 纯净测帧中，RX 9070 `1080p city`（`20.11 ms`）甚至慢于 `1440p city`（`19.46 ms`）——**`city_center_move` 存在由 RAGE 主线程更新构成的 ~17.3–19.5 ms CPU 地板**，与分辨率无关。
   - 反之，`1440p drive` 的 `Main Thread Update` 仅 **`12.72 ms/f`**，GPU 占比达 `87.7%–92.3%`，属 **纯 GPU 受限场景**。

### 1.2 双卡优化前大类拆解（ms/f，100% `[3C]` 无截断）

| Pass 大类 | RX 9070 720p city | RX 9070 1080p city | RX 9070 1440p city | RX 9070 1440p drive | 4060 Ti 1080p city | 4060 Ti 1440p city | 4060 Ti 1440p drive |
|---|---:|---:|---:|---:|---:|---:|---:|
| Compute (`Q_DIR` Direct) | 5.097 | 6.610 | 8.888 | 8.881 | 15.819 | 22.291 | 23.501 |
| GFX: GBuffer 6RTV+DSV | 2.765 | 2.932 | 3.457 | 2.993 | 6.936 | 7.182 | 8.915 |
| Compute (`Q_COMP` Async) | 1.283 | 1.279 | 1.421 | 2.131 | 4.710 | 5.319 | 6.544 |
| GFX: Deferred Lighting (2RTV+DSV) | 0.444 | 0.564 | 0.918 | 0.985 | 1.533 | 2.575 | 3.132 |
| RTAS Build/Update/Compact | 2.084 | 2.120 | 2.439 | 2.523 | 0.821 | 1.026 | 0.986 |
| GFX: DepthPrepass (Main/Other) | 0.438 | 0.475 | 0.655 | 2.167 | 0.736 | 0.985 | 3.219 |
| GFX: Post/Composite (1RTV) | 0.226 | 0.293 | 0.430 | 0.702 | 0.886 | 1.477 | 2.547 |
| GFX: Forward/Alpha/Trans (1RTV+DSV) | 0.495 | 0.484 | 0.641 | 0.509 | 0.941 | 0.948 | 1.014 |
| GFX: GBuffer 3RTV+DSV | 0.279 | 0.278 | 0.320 | 0.936 | 0.896 | 0.867 | 5.478 |
| GFX: CascadeShadows (0RTV 2048) | 0.833 | 0.857 | 0.872 | 0.039 | 0.799 | 0.825 | 0.055 |
| RT GI RayQuery | 0.427 | 0.444 | 0.540 | 0.569 | 0.389 | 0.456 | 0.545 |
| Clear / Misc / Present | 0.299 | 0.365 | 0.431 | 0.526 | 0.505 | 0.659 | 1.006 |
| **`[3C]` 合计 (ms/f)** | **14.667** | **16.698** | **21.018** | **22.959** | **34.989** | **44.624** | **56.958** |
| **Global GPU Busy Union** | **13.096** | **14.843** | **18.754** | **19.818** | **31.384** | **40.264** | **52.361** |

### 1.3 优化前 Top-20 具名热点排序（`1440p city_center_move`）

| # | Queue | Pass / Dispatch 名称 | RX 9070 (ms / P95) | 4060 Ti (ms / P95) | NV/RX 倍率 |
|---:|---|---|---:|---:|---:|
| 1 | `Q_DIR` | `GFX: GBuffer Deferred Geometry (6RTV+DSV)` | 3.457 / 3.936 | 7.182 / 9.072 | 2.08× |
| 2 | `Q_DIR` | `GFX: Other Raster (2RTV+DSV)`（延迟光照） | 0.890 / 1.097 | 2.531 / 2.964 | 2.84× |
| 3 | `Q_DIR` | `CS [indirect_diffuse_lighting]: CS_FinalGather_0_1_1_0` | 0.632 / 0.707 | 1.914 / 2.222 | 3.03× |
| 4 | `Q_DIR` | `GFX: Other Raster (1RTV)`（后处理/合成） | 0.388 / 0.235 | 1.429 / 1.036 | 3.68× |
| 5 | `RTAS` | `RTAS: BLAS Build (Dynamic Skin/Deform, PERFORM_UPDATE)` | 1.569 / 1.985 | 0.168 / 0.456 | 0.11× |
| 6 | `Q_DIR` | `CS [indirect_diffuse_lighting]: CS_ScreenProbes_TemporalResolve` | 0.352 / 0.369 | 1.338 / 1.477 | 3.80× |
| 7 | `Q_DIR` | `CS [cascadeshadows_rendering]: CS_ShadowRenderTiledCascades` | 0.162 / 0.248 | 1.130 / 1.877 | **6.98×** |
| 8 | `Q_DIR` | `GFX: DepthPrepass (0RTV+DSV 2048x2048)`（CSM 阴影） | 0.872 / 1.046 | 0.825 / 1.202 | 0.95× |
| 9 | `Q_DIR` | `GFX: Other Raster (1RTV+DSV)`（半透明/前向） | 0.641 / 0.819 | 0.948 / 1.436 | 1.48× |
| 10 | `Q_DIR` | `CS [tiled_lighting]: CS_GenerateMaterialMasks` | 0.223 / 0.259 | 0.940 / 1.113 | **4.22×** |
| 11 | `Q_DIR` | `CS [TAA2]: CS_TAA2_Resolve` | 0.333 / 0.344 | 0.933 / 1.053 | 2.80× |
| 12 | `Q_DIR` | `GFX: DepthPrepass (0RTV+DSV RES)`（主深度预通） | 0.620 / 0.652 | 0.909 / 0.984 | 1.47× |
| 13 | `Q_DIR` | `GFX: GBuffer Deferred Geometry (3RTV+DSV)` | 0.290 / 0.398 | 0.822 / 1.133 | 2.83× |
| 14 | `Q_DIR` | `CS [indirect_diffuse_lighting]: CS_ScreenProbes_ActivateRays` | 0.664 / 0.766 | 0.116 / 0.121 | 0.17× |
| 15 | `Q_COMP` | `CS [InstanceCulling]: CS_Prop_BatchCull` | 0.107 / 0.151 | 0.557 / 0.682 | **5.21×** |
| 16 | `Q_DIR` | `CS [scattering_transmittance_system]: CS_Gather_Classified_0` | 0.100 / 0.191 | 0.517 / 0.609 | **5.17×** |
| 17 | `Q_COMP` | `CS [deferred_tiled]: CS_DepthProcessingHBO` | 0.132 / 0.170 | 0.451 / 0.696 | 3.42× |
| 18 | `Q_COMP` | `CS [InstanceCulling]: CS_Prop_BatchCullReflect` | 0.048 / 0.099 | 0.448 / 0.717 | **9.33×** |
| 19 | `RTAS` | `RTAS: BLAS Build (Dynamic Skin/Deform, Full Build)` | 0.436 / 1.109 | 0.431 / 0.948 | 0.99× |
| 20 | `Q_DIR` | `CS [indirect_light_probes]: CS_IrradianceCache_Shade` | 0.090 / 0.103 | 0.419 / 0.597 | **4.66×** |

> 另确认 `CS_InstanceRotationFixup`（#33）在租机 4060 Ti 上达 `0.359 ms` vs RX 9070 `0.002 ms`（`180×`），日志实证租机 BIOS 关闭了 Resizable BAR（`GPUUploadHeap(ReBAR)=false`），致使 `is_uav && cpu_access==1` 缓冲在 `buffer.rs:2564` 回退至 PCIe 系统内存 `UPLOAD` 堆。

---

## 2. 本轮逐项改动、提交号、类别与实测验证

| 项 | 提交号 | 类别 | 核心内容 | 关键实测效果 |
|---|---|---|---|---|
| 诊断-1 | `9fee3a8` | 诊断 | 补齐逐 Pass 精确 P95、全量 `[3C]` 无 `<0.015 ms` 截断、构建期 `shaders.comp_names.w{32,64}.tsv` 具名解析与 `[5C]` 线程耗时打印 | 100% Pass 可观测，为后续排序与定位提供完整依据 |
| 诊断-2 | `8c947ed` | 诊断 | 在 `GTA6_PROFILE=1` 下自动启用 `main_sync`/`rt_exec` 计时（默认关零开销） | 实锤 RX 9070 `city` 主线程 17.3–18.2 ms CPU 地板与 `drive` 12.7 ms 纯 GPU 受限 |
| **OPT1** | `e71c2c4` | 原生后端 | `cmdlist.rs` 单次 `cl7.Barrier()` 调用内零分配去重与兼容 Buffer Barrier 合并（严格保留跨调用 RenderGraph 别名序与读写隔离，不混入 `NO_ACCESS/COMMON/SYNC_NONE`） | 双卡 Enhanced Barrier 总数降 **`-50.4% ~ -50.8%`**（`6,325 → 3,139/f`，`COMP BUF -91.8%`，`COMP#00 2,215 → 24`）；RX 9070 `city_prof` 墙钟 `23.99 → 21.65 ms (-2.34 ms)`、GPU Busy `18.754 → 17.782 ms (-0.972 ms)`；WARP Debug+GBV `total=0` |
| **OPT2** | `4451e7b` | 离线着色器 | `lower.rs` + `bitcode/opt.rs`：Wave32 `max_min` 非零/非 `-0.0` 静态安全省略（省 7 条指令）、`fract` 非负静态省 `<1.0` 夹紧、`trim_max_min_signed_zero_guard` 传播裁剪（严格保留 `Bitcast/Div/Rcp/Rsqrt/Frc/F16/Store/Sample`） | `25,905/25,905` `dxil.dll` 校验 `0` 错；Wave32 CS+PS 净减 **`-1,660,170` 条 DXIL 指令**（`bitcast -493,895`、`select -334,001`）；`opt::tests` + `wave32_equiv_tests 5/5` 全过 |
| **OPT3** | `f4da3b4` | 离线着色器 | `bitcode/opt.rs` + `lane_pairs.rs`：`u32_bits_subset` 嵌套 EXEC 守卫蕴含、`waveActiveBallot & exec` 掩码吸收、只读硬件越界保护纹理坐标/LOD 守卫下沉（绝不碰句柄/根缓冲）、静态死半跳过（`HalfGuard::Dead`）、全活区间批处理与波内统一值单次求值 | 对比 OPT2：**`7,323` 支着色器缩减、`0` 支回归**，净减 `-317,659` 指令（`guard_select -13.8%`、`bitcast -185,978`、`phi -15,015`）；`CS_ShadowRenderTiledCascadesAlphaCBPPPC -14,964`、`CS_ShadowRenderTiledCascadesPPPC -6,107`、`CS_IrradianceCache_ShadeSecondary -2,910` |
| **OPT4** | `c76541a` | 离线着色器 | `lower.rs` 全量 8,765/8,765（100%）Mesh Shader 动态 `setMeshOutputCounts(v_dyn, p_dyn)`：在 `idom[GS_ALLOC_REQ]` 发射动态计数、空/被剔除 meshlet 精确输出 `(0, 0)`、消除全部 8,765 处入口 prologue `emitIndices(flat,0,0,0)` 与 1,389 处 RDNA2 NGG 哑元导出块 | 双波 `25,905/25,905` `dxil.dll` 校验 `0` 错、`--audit-wave32 total_risky_shaders=0`；`io_other -10,154`、`blocks +0`、DXIL `-618 KB`；RX 9070 几何 Pass `GBuffer 6RTV -3.8%`、`GBuffer 3RTV -7.3% ~ -10.7%`、`DepthPrepass 2048 -4.1%`、`Other Raster 1RTV+DSV -12.6%` |
| 离线资产 | 同步提交 | 离线转换 | 双波 `shaders.rpf`（W64）与 `shaders.w32.rpf`（W32，`--emb-dxil-pak shaders.w64.dxil.pak` 对齐 EXE 内嵌着色器）重建 + `verify-shaders`（`0 PRIV / 0 碰撞`）+ `pc_rpf9_signatures.tsv` 更新 | RX 9070 全量 `96,375` PSO 预热通过；Wave32 WARP 75s Debug+GBV `ExitCode=0, total=0` |

### 已按实测回撤的负收益实验（如实记录）
- **`lane_pairs.rs` `Cond` 半波条件分支拆块（`CondBr` split）**：曾尝试将 `HalfGuard::Cond` 连续区间拆成 `if (g_lo)` / `if (g_hi)` 分支块以跳过不活跃半波；全量编译实测导致 `blocks +87k`、`phi +291k`、`bitcast +66k`，380 支 CS 反而膨胀（`CS_ShadowRenderTiledCascadesPPPC +4,765` 指令），**已立即回撤**，最终 `f4da3b4` 仅保留 `0` 回归项。

---

## 3. 双卡最终实测汇总与画面等价检查

### 3.1 AMD RX 9070 16 GB（2560×1440 最高画质 1:1，Wave64，`cold_compile=0`，搬运全 0）

| 场景 | 基线（0.0.7 / pre-opt） | OPT1–OPT4 终态 | 变化 | AGENTS §4 三线对照（≤16.67 ms / 1% low ≤1.25× / >33.3=0） |
|---|---:|---:|---:|---|
| **`1440p drive`（纯净 `PROF=0`）** | 20.71 ms (48.29 fps) / 1% low 28.77 ms / >33.3=1 | **19.62 ms (50.97 fps)** / 1% low 28.87 ms (1.47×) / >33.3=3 | **-1.09 ms (-5.3%, +5.55% fps)** | 未达标（距 16.67 ms 差 2.95 ms） |
| **`1440p drive`（`PROF=1`）** | 22.61 ms (44.23 fps) / GPU 19.818 ms | **21.14 ms (47.30 fps)** / GPU **19.520 ms** | **-1.47 ms (-6.5%)** / GPU -0.298 ms | — |
| **`1440p city_center_move`（`PROF=1`）** | 23.99 ms (41.68 fps) / 1% low 40.91 ms / GPU 18.754 ms | **20.09 ms (49.79 fps)** / 1% low **33.26 ms** / GPU **17.857 ms** | **-3.90 ms (-16.3%, +19.4% fps)** / GPU **-0.897 ms** | — |
| **`1440p city_center_move`（纯净 `PROF=0`）** | 19.46 ms (51.38 fps) / p50 19.31 / 1% low 30.94 / >33.3=1 | 19.57 ms (51.10 fps, p50 18.90, 含截图) / 20.58 ms (p50 20.04, 无截图) | 受 RAGE CPU Main Update 17.3–18.2 ms 地板与市中心随机流量波动支配（同 0.0.7 `1080p city 20.11 ms`） | 未达标（CPU 地板主导） |
| **`1440p newgame_ref`（"是为了我妈才偷的"）** | 15.6 ms 档 | **15.49 ms (64.58 fps)** / >33.3=0 | 稳定 ≥60 fps | 该过场达标（开放世界未达标） |

- **运行时搬运量（稳态）**：`upring=0.0M(w=0/wt=0)`、`big0_cp=(0.00M/f,0fl)`、`reup=(0/0.0ms)`、`desc=0.0ms(dc=0/0.0ms)`、`nat_desc=(0,0,unres=0)`、`d3d12_errors=0`。

### 3.2 租机 NVIDIA RTX 4060 Ti 16 GB（Wave32，1:1 原生，无升采样）

#### A. 单 Pass 实测收益（`PROF=1`，OPT1–OPT4 vs 0.0.7 基线）

| 场景 | Global GPU Busy | `Q_DIRECT_0` | `[3C]` 合计 | 核心单 Pass 实测降幅 |
|---|---:|---:|---:|---|
| **`1080p city_prof`** | 31.384 → **30.238 ms (-1.146 ms)** | 30.313 → **29.214 ms (-1.099 ms)** | 34.971 → **33.832 ms (-1.139 ms)** | `GBuffer 6RTV -11.2% (-0.778 ms)`、`CS_Prop_BatchCull -56.8%`、`CS_ShadowRenderTiledCascades -29.6%`、`Other Raster 1RTV+DSV -10.1%`、`DepthPrepass 2048 -7.8%` |
| **`1440p city_prof`（暖缓存）** | 40.264 → **39.771 ms (-0.493 ms)** | 39.183 → **38.223 ms (-0.960 ms)** | 44.610 → **43.779 ms (-0.831 ms)** | `CS_ShadowRenderTiledCascades -41.9% (-0.473 ms)`、`CS_Prop_BatchCull -36.1%`、`CSComputeSkinningDefaultVelocity -78.5%`、`CS_ProjDecalResolve_Scalarized -37.1%`、`DepthPrepass 2048 -9.9%`、`GBuffer 6RTV -2.4%`、`Other Raster 2RTV -4.0%` |
| **`1440p drive_prof`（暖缓存）** | 52.361 → 52.869 ms (+0.508 ms) | 50.398 → **50.185 ms (-0.213 ms)** | 56.942 → 57.184 ms (+0.242 ms) | `CS_ShadowRenderTiledCascadesCB -28.2% (-0.479 ms)`、`CS_Simple_BatchCull -84.4%`、`CS_TransmissionVolumetrics_Tiled -55.8%`、`CS_Prop_BatchCull -49.9%`、`CS_TemporalResolve2_Water -60.5%`、`CS_IrradianceCache_ShadeVerify -34.2%`、`Other Raster 2RTV -4.6%`；但 `GBuffer 6RTV +0.357 ms (+4.0%)` 与 `Q_COMP` 异步抢占（`+0.631 ms`）抵消了净总时长 |

#### B. 稳态帧时间对比（如实披露冷编影响）

| 场景 | 基线 0.0.7（全量 96,376 PSO，`cold_compile=0`） | 本轮 OPT1–OPT4（暖缓存 `--hot-only` 增量，204.8 MiB） | 备注 |
|---|---:|---:|---|
| `1080p city_clean` | 31.30 ms (31.95 fps) / p50 30.88 | 33.56 ms (p50 32.63；去 3 帧 >80 ms 冷编均 **32.81 ms**) | 含 `cold_compile=7 (3,778 ms)` |
| `1440p city_prof` | 43.43 ms (23.03 fps) / p50 43.08 | 43.97 ms (**p50 42.60 ms**；去 5 帧冷编均 **42.71 ms**) | 含 `mesh=13 (2,451 ms)` 冷编；GPU Busy `-0.493 ms` |
| `1440p city_clean` | 43.46 ms (23.01 fps) / p50 43.09 | 48.56 ms (p50 44.46；去 3 帧冷编均 44.81 ms) | 含 `cold_compile=11 (4,396 ms)` |
| `1080p drive_clean` | 40.72 ms (24.56 fps) / p50 40.55 | 43.34 ms (p50 41.08) | 含 `cold_compile=18 (2,780 ms)` |
| **`1440p drive_clean`** | **52.09 ms (19.20 fps) / p50 52.16** | **52.28 ms (19.13 fps) / p50 52.26** | `cold_compile=2 (7.2 ms)` 近零冷编，整体持平（+0.19 ms，受 128-bit 288 GB/s 显存带宽主导） |

### 3.3 画面等价与安全门禁
- **固定回归帧（"是为了我妈才偷的"）**：RX 9070 5/5 PNG `magenta=0`，逐像素对比基线 `out_f16994_t51.0s.png` 目检等价（零几何缺失/光照色偏/人物黑块）。
- **开放世界双卡目检**：RX 9070 `city_clean`、`drive_clean` 与 RTX 4060 Ti `1440p city_prof`、`1440p drive_prof` 全部 PNG `magenta=0`，人物服装/皮肤/植被/水面反射/远景大桥均无黑块、无缺失 meshlet。
- **单测与门禁**：`gta6_native 84/84`、`gta6_platform 31/31`、`pe_relinker 33/33`、`gfx10_dxil::opt::tests 35/35`、`wave32_equiv_tests 5/5` 全过；Wave32 WARP 75s Debug+GBV `ExitCode=0 / D3D12_DEBUG_SUMMARY total=0 / DESC_UNALIGNED srv=0 uav=0`；`bridge_guard.py --report --check-inventory exit 0`（`runtime/ 111,900` 行，桥特征标记维持 **`5`** [`DepthUavBlitter: 5`]）。
