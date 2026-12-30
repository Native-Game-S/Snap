# 73 支已合入源码 HLSL 优化封板台账（2026-12-30）

基线提交：`master@16e7f7c`（标签 `hlsl-73-0red-sealed`），对应 `shaders_src/manifest.toml` 中全部 73 支启用着色器（36 CS + 37 PS，W64/W32 共 146 个 kernel）。

## 1. 总览指标
- **AMD RGA 2.15（`gfx1201`）全量 146/146 静态硬件审计（相对 Xbox 翻译 DXIL Oracle）**：
  - `RED`（任一硬件指标劣于翻译）：**`0 / 146`**（`108 GREEN`，`38 YELLOW`，`0 Errors`）
  - Scratch 溢出：**`0 / 146`**；`.rodata` 溢出：**`0 / 146`**
  - 占有率倒退（`thr/CU < Oracle`）：**`0 / 146`**；Core ISA 倒退（`Core > Oracle`）：**`0 / 146`**
  - 汇总指令数：Core ISA `995,143 -> 407,437`（**`-59.1%`**）；VMEM `18,345 -> 6,274`（**`-65.8%`**）
- **RX 9070 真卡 A/B 实测（2560×1440 原生 1:1，`city_center`，`gi=2, reflection_quality=3, rt_directional_shadows=1`，30s 稳态）**：
  - 固定次数源码 Pass 小计（21 支固定 CS + 12 支光照/后处理 PS）：`3.597 -> 3.162 ms/f`（**`-0.435 ms/f`，`-12.1%`**）
  - `rtdirectionalshadows`（`sign_pole`）：Trace `0.800 -> 0.579 ms/f`（`-27.6%`），Trace+Denoise `1.015 -> 0.824 ms/f`（`-18.8%`）

## 2. 封板分类（已同步写入 `shaders_src/manifest.toml` 的 `opt_status`）

### A. `opt_status = "ceiling_sealed"`（69 / 73 支 — 已逼近硬件天花板，封板不返工）
| Family | Stage | 数量 | 实测 / RGA 代表状态 | 封板结论 |
|---|---|---:|---|---|
| `nv_gbuf_clean25` | PS | 25 | Core `-26%~-50%`、VMEM `-53%~-56%`、`2lyr_pxm*` VGPR `72`（1280 thr/CU） | 已达占有率与指令下界，受光栅化/纹理带宽主导 |
| `rtdirectionalshadows` | CS | 14 | 14/14 满 RDNA4 占有率（`16 W/SIMD`, `Scr=0`, `LDS=2048 B`），实测 `-18%~-28%` | 等价算法下已达硬件上限 |
| `nv_lighting` | PS | 9 | `city_center` 实测 `-0.087 ms/f`（`-10.8%`） | 已封板 |
| `taa_disocclusion` | CS | 4 | `TAA2_Resolve` `-24.9%`、`Disocclusion` `-21.4%`、`DOFAware` `-5.7%` | 已封板 |
| `postfx_composite` | PS | 3 | `city_center` 实测 `-0.012 ms/f`（`-5.7%`） | 带宽受限，已封板 |
| `scattering_deferred` | CS | 3 | `SkyRadianceCache` `-15.3%` | 已封板 |
| `postfx_bilateral_grid` | CS | 1 | `LDS=8192 B`（8 TG/CU），Core `-90.0%`，实测 `-32.6%`（`0.089 ms`） | 已封板 |
| `alpha_resolve` | CS | 1 | W32 `LDS=320 B`（占有率 3.2×），实测 `0.037 ms` | 已封板 |
| `deferred_tiled` | CS | 1 | `DepthProcessingHBO` `-13.2%`（`0.118 ms`） | 已封板 |
| `sr_denoising` | CS | 1 | W64 `VGPR=46`（1792 thr/CU）、VMEM `26 < 27`，实测 `0.036 ms` | 已封板 |
| `rtgi_screen_probes`（BentCones） | CS | 1 | `ScreenSpaceBentConesCheckerboard` 实测 `-41.9%`（`0.075 ms`） | 已封板 |
| `wind_sim` / `compute_graph` / `water_volumetrics` / `shader_binning` / `gbuffer_fixup` / `dof` | CS | 6 | 全部 `0 RED`，`MatMulAligned` 单次 `-39.3%`，其余单支 `< 0.09 ms` | 已封板 |

### B. `opt_status = "minor_headroom"`（4 / 73 支 — `0 RED`，仅剩少量 GI 采样局部性余量）
| 着色器 | `city_center` 实测（0-HLSL → 73-HLSL） | 剩余余量说明 |
|---|---|---|
| `indirect_diffuse_lighting:CS_FinalGather_0_1_1_0` | `0.569 -> 0.536 ms` (`-5.8%`) | 受 ScreenProbes 随机纹理读取带宽限制 |
| `indirect_diffuse_lighting:CS_FinalGather_1_1_1_0` | `0.190 -> 0.192 ms` (`+1.1%`) | 同上，仅少量局部性微调空间 |
| `indirect_diffuse_lighting:CS_ScreenProbes_RadianceSpatialFilter` | `0.136 -> 0.145 ms` (`+6.6%`) | 静态 VMEM `42 -> 46`（`+9.5%`），可择机合并采样分支 |
| `indirect_diffuse_lighting:CS_ScreenProbes_Inject` | `0.074 -> 0.074 ms` (`0.0%`) | 静态 VMEM `46 -> 50`（`+8.7%`），极小收益 |

> 4 支合计再优化的理论极限收益约 `0.05 ~ 0.10 ms/f`，优先级低于尚未源码化的 GPU 大头。
