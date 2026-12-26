# 热点着色器 PC 编译后 ISA 与原版差距分析（12 个热点，静态）

- **指标行：帧耗时本轮未测（静态任务）。** 本文所有 GPU 毫秒数只来自既有 `r27_fc` 冻结城市六趟 `[3C]` 的 pass 权重分配，用于范围选择与排序，不是本轮真卡实测，也不从指令数换算毫秒。
- 工作树：`<repo>-shaderxlat`，分支 `perf/shader-translation`，本轮提交前 HEAD `99a7470`；只新增本文档，不改转换器源码、不编包、不重跑全量审计、不新增审计列、不改主 worktree `<repo>` 的 `master`。
- 输入包：`build/final_nobfrev_w64.pak`（SHA256 `ECD39179CBAEEB3853569118201162CC842785DD01DB78C28ABA4CAF040FB29C`）；原版计数取 `build/xlat_audit_final_w64.tsv`（25,899 数据行）的 `orig_*` 列；PC 计数取本轮对同一最终包这 12 个目标着色器各编译一次的 RGA gfx1201 输出：CS 用 `gfx1201_out_comp.isa/.stats`，PS 用 `gfx1201_out_pixel.isa/.stats`（PS 管线附带的 companion VS 统计全部忽略）。
- RGA 批处理：`build/xlat/rga_inputs_gap/jobs.json`、`batch.log`；12/12 `ok=True`、`rc=0`、`bad=0`、`errors=[]`；日志编译时间合计 **85.89 s**（`cs_521283e5` 单独 66.15 s，其余 1.45–3.00 s）。静态分析；未上真卡、未跑 WARP、未运行游戏。

## 0. 12 个目标清单与合计权重

| # | id | key | name | pass | weight_ms |
|---:|---|---|---|---|---:|
| 1 | cs_521283e5 | `521283e50211e301e7faed9e0299dc22` | `indirect_diffuse_lighting:CS_ScreenProbes_ActivateRays_d60186e6_Wrapped` | CS [indirect_diffuse_lighting]: CS_ScreenProbes_ActivateRays | 0.685000 |
| 2 | cs_ff325958 | `ff325958a4135c8645dedc534e1c2f3c` | `indirect_diffuse_lighting:CS_FinalGather_0_1_1_0_a1d0fa7d_Wrapped` | CS [indirect_diffuse_lighting]: CS_FinalGather_0_1_1_0 | 0.649833 |
| 3 | cs_a2f46f58 | `a2f46f589a59a357c0d61159bbb973e0` | `scattering_transmittance_system:CS_Gather_Classified_3_255b235d_Wrapped` | CS [scattering_transmittance_system]: CS_Gather_Classified_3 | 0.407000 |
| 4 | cs_189706aa | `189706aae8c113b8613c5ee20c427420` | `TAA2:CS_TAA2_Resolve_dcad0c81_Wrapped` | CS [TAA2]: CS_TAA2_Resolve | 0.372333 |
| 5 | cs_e006fc6e | `e006fc6e5e9cd5ed601132d81d76bfc2` | `tiled_lighting:CS_GenerateMaterialMasks_5305082e_Wrapped` | CS [tiled_lighting]: CS_GenerateMaterialMasks | 0.236167 |
| 6 | cs_a3ab37da | `a3ab37da548ffa811c937735c8fe8058` | `indirect_diffuse_lighting:CS_ScreenProbes_TemporalResolve_ReflectiveCaustics_a911b49c_Wrapped` | CS [indirect_diffuse_lighting]: CS_ScreenProbes_TemporalResolve_ReflectiveCaustics | 0.182084 |
| 7 | cs_ba0115a0 | `ba0115a0af29fb53c2b85a7c0492230e` | `indirect_diffuse_lighting:CS_ScreenProbes_TemporalResolve_ReflectiveCaustics_757be8ff_Wrapped` | CS [indirect_diffuse_lighting]: CS_ScreenProbes_TemporalResolve_ReflectiveCaustics | 0.182084 |
| 8 | cs_f75c3d45 | `f75c3d454a44e1f94debb9a70ca62527` | `indirect_diffuse_lighting:CS_FinalGather_1_1_1_0_a1d0fa7d_Wrapped` | CS [indirect_diffuse_lighting]: CS_FinalGather_1_1_1_0 | 0.174667 |
| 9 | ps_348a8c9e | `348a8c9ed159f71e981d918e6549fc6a` | `PS_CompositeNMB_97148495_Wrapped` | PS_CompositeNMB[1RTV] | 0.168667 |
| 10 | ps_4379a229 | `4379a2299b08e3009657a011aa219bd5` | `PS_HairStrandVBuffer_8e7634e5_Wrapped` | PS_HairStrandVBuffer[1RTV+DSV] | 0.040833 |
| 11 | ps_0a9331c2 | `0a9331c25c7655035c6d2c687d304279` | `PS_CopyDithering_7a6caf71_Wrapped` | PS_CopyDithering[1RTV] | 0.035167 |
| 12 | ps_ae97ca4d | `ae97ca4d1aafd19a478a2ac579193506` | `ps_light_proxy_conservative_8501a4a1_Wrapped` | ps_light_proxy_conservative[0RTV] | 0.028000 |

- **合计权重 3.161835 ms**（8 个 CS 2.889168 ms + 4 个 PS 0.272667 ms），占 14.187 ms 的 **22.2868%（约 22.29%）**。范围严格限定为这 12 个，不扩大。
- 权重口径与 `docs/native/SHADER_PERF_CANDIDATES.md` 相同：6 趟 `r27_fc` `[3C]` 均值 17.025 ms/帧、已知权重覆盖 14.187 ms；GFX 按同组热点 PSO 均分 pass，CS 按 `classify_cs_group` 同组均分，GI 按 short key。权重只用于范围和排序，不是静态指令条数换算的耗时。

## 1. 逐 shader 静态对比：原版 vs PC（只列静态条数）

### 1A 指令计数与 core 比值

| id | total 原版→PC | core 原版→PC | core/原版 | VALU 原版→PC | SALU 原版→PC | f16 原版→PC | RFL 原版→PC |
|---|---:|---:|---:|---:|---:|---:|---:|
| cs_521283e5 | 74,594 → 97,824 | 74,594 → 90,520 | **1.214×** | 9,707 → 45,285 | 39,025 → 24,714 | 2 → 2 | 1,989 → 23,646 |
| cs_ff325958 | 1,901 → 4,228 | 1,901 → 3,156 | **1.660×** | 1,403 → 2,238 | 172 → 529 | 0 → 0 | 3 → 1 |
| cs_a2f46f58 | 3,614 → 5,624 | 3,614 → 4,330 | **1.198×** | 2,313 → 2,448 | 457 → 1,097 | 16 → 16 | 26 → 4 |
| cs_189706aa | 1,252 → 2,063 | 1,252 → 1,527 | **1.220×** | 947 → 1,025 | 96 → 287 | 0 → 0 | 0 → 2 |
| cs_e006fc6e | 3,119 → 5,531 | 3,119 → 4,262 | **1.366×** | 2,284 → 2,897 | 400 → 717 | 0 → 3 | 1 → 2 |
| cs_a3ab37da | 1,416 → 2,489 | 1,416 → 1,839 | **1.299×** | 994 → 1,029 | 150 → 509 | 0 → 0 | 3 → 2 |
| cs_ba0115a0 | 2,003 → 3,462 | 2,003 → 2,585 | **1.291×** | 1,383 → 1,618 | 242 → 562 | 0 → 0 | 6 → 4 |
| cs_f75c3d45 | 2,591 → 5,303 | 2,591 → 4,022 | **1.552×** | 1,823 → 2,697 | 301 → 787 | 0 → 0 | 5 → 1 |
| ps_348a8c9e | 1,038 → 1,852 | 1,038 → 1,394 | **1.343×** | 628 → 777 | 141 → 346 | 0 → 2 | 12 → 0 |
| ps_4379a229 | 71 → 138 | 71 → 109 | **1.535×** | 37 → 54 | 13 → 26 | 0 → 0 | 0 → 0 |
| ps_0a9331c2 | 48 → 85 | 48 → 73 | **1.521×** | 13 → 15 | 12 → 35 | 0 → 2 | 0 → 0 |
| ps_ae97ca4d | 8,808 → 16,173 | 8,808 → 12,004 | **1.363×** | 6,322 → 8,168 | 1,068 → 2,211 | 25 → 67 | 0 → 0 |

### 1B 资源、占用与驱动调度

| id | VGPR 原版→PC | SGPR 原版→PC | LDS(byte) 原版→PC | scratch 原版→PC（指令数） | wave 原版→PC | occupancy% 原版→PC |
|---|---:|---:|---:|---:|---:|---:|
| cs_521283e5 | 49 → 256 | 101 → 98 | 512 → 512 | 0 → 2,416 B（4,357 条） | W32 → W32 | 100.0% → 31.2% |
| cs_ff325958 | 64 → 69 | 84 → 80 | 0 → 0 | 0 → 0 B（0 条） | W32 → W32 | 100.0% → 100.0% |
| cs_a2f46f58 | 144 → 161 | 96 → 103 | 0 → 0 | 0 → 0 B（0 条） | W32 → W32 | 43.8% → 56.2% |
| cs_189706aa | 78 → 89 | 97 → 92 | 3,072 → 3,072 | 0 → 0 B（0 条） | W32 → W32 | 75.0% → 100.0% |
| cs_e006fc6e | 71 → 84 | 86 → 92 | 0 → 0 | 0 → 0 B（0 条） | W64 → W64 | 43.8% → 56.2% |
| cs_a3ab37da | 63 → 72 | 98 → 80 | 0 → 0 | 0 → 0 B（0 条） | W32 → W32 | 100.0% → 100.0% |
| cs_ba0115a0 | 74 → 81 | 98 → 76 | 1,024 → 1,024 | 0 → 0 B（0 条） | W32 → W32 | 75.0% → 100.0% |
| cs_f75c3d45 | 64 → 76 | 101 → 84 | 0 → 0 | 0 → 0 B（0 条） | W32 → W32 | 100.0% → 100.0% |
| ps_348a8c9e | 26 → 41 | 98 → 86 | 0 → N/A | 0 → N/A（0 条） | W64 → W64 | 100.0% → 100.0% |
| ps_4379a229 | 8 → 12 | 18 → 18 | 0 → N/A | 0 → N/A（0 条） | W64 → W64 | 100.0% → 100.0% |
| ps_0a9331c2 | 12 → 8 | 32 → 32 | 0 → N/A | 0 → N/A（0 条） | W64 → W64 | 100.0% → 100.0% |
| ps_ae97ca4d | 99 → 120 | 98 → 102 | 0 → N/A | 0 → N/A（0 条） | W64 → W64 | 25.0% → 37.5% |

**口径与读法（表 1A/1B）：**

- 原版：`orig_total` 为原版 console ISA 全指令数；这 12 个 `orig_sched` 全为 0，故原版 total=core。PC：`total` 为 RGA ISA 行数（与审计/旧文同口径，含 `s_delay_alu`/`s_wait_alu`）；`core = total − sched`，即去掉这两类驱动调度指令。表中 `core/原版 = PC core / orig_total`。
- **物理 VALU**：RGA 主 op 分类为 `v_*` 的指令数（**含 VOPD 首 op**；不含 `v_pk_*`，本 12 个 pk16 均为 0；`v_nop`/`v_clause` 归 other）。VOPD 第二 op 单独列在 §2.4 驱动观察，不计入 total/core/VALU。`f16` 和 `RFL` 是 VALU 的可识别子集，不能与 VALU 相加。
- **f16 列口径**：PC 按 `parse_rga.py` 与旧文 §4 的统一口径，计名字含 `_f16`/`_bf16` 或 `v_cvt_f16*`/`v_cvt_f32_f16*` 的主 op；**不含**混合精度 `v_fma_mix_f32`/`v_mad_mix_f32`。该列在混合 f16 场景不等价于实际 f16 工作量，详见 §5。
- **RFL 列**：`v_readfirstlane_b32` 计数。PC 侧大量 RFL 是 AMD 后端从 phi/RA 边界复制放大出来的（旧文 §14 对 `cs_521283e5` 的既有分析：82.9% 来自 `v_mov`/`v_cndmask`/`scratch_load`/`v_swap` 等，直接 typed-load 只占 1.9%），不能把 PC RFL 当作翻译器 RFL 语义需求。
- **scratch 列**：原版 `orig_scratch_inst` 这 12 个全为 0；PC 的 `SCRATCH_MEM`（stats，byte）与 `scratch_*` 主 op 条数（ISA）并列。RGA PS stats 的 `SCRATCH_MEM`/`USED_LDS_BYTES` 为 `N/A`，未填 0。`cs_521283e5` 本轮 RGA 实测为 2,416 B / 4,357 条（旧文另一轮为 2,400 B/4,498 条，不混用）。
- **LDS**：`orig_lds`（byte）→ RGA `USED_LDS_BYTES`（CS 有值；PS 为 N/A）。
- **occupancy 公式**（沿用 `build_comparison.py`/旧文 §2.3；RDNA2 原版、RDNA4 PC）：

```text
RDNA2: W32 gran=16, total=1024; W64 gran=8, total=512
  occ_vgpr = min(16, total // align_up(vgpr, gran))
RDNA4: W32 gran=24, total=1536; W64 gran=12, total=768
  occ_vgpr = min(16, total // align_up(vgpr, gran))
CS: 再与 workgroup 约束取 min：LDS 按 128KiB、每组对齐 1KiB；wave/组限制 64/32；
    每组线程数沿用 orig_threads（RGA stats 的 THREADS_PER_WORKGROUP=0，无法从该 stats 读取 PC 线程组）
occupancy% = min(occ_vgpr, occ_wg) / 16 * 100%（PS 取 occ_vgpr/16*100%）
```

- 12 个合计：原版 total 100,455 → PC total 144,772、PC core 125,821（PC sched 18,951）；原版 VALU 27,854 → PC 68,251；原版 SALU 42,077 → PC 31,820；原版 RFL 2,045 → PC 23,662；原版 f16（名字口径）43 → PC 92（不可比，见 §5）。**ΣΔ = 125,821 − 100,455 = 25,366 条 core**，聚合 core/原版 = **1.2525×**。
- 12 个原版/PC wave 全部相同（7 个 CS W32→W32、1 个 CS W64→W64；4 个 PS W64→W64），因此本轮这 12 个没有 `W32→W64` 的宿主强制情况；occupancy 变化均来自 VGPR/LDS 等静态资源，不是 wave 切换。


## 2. Core 膨胀四类拆账（估算，含无法精确归属余额）

记每个 shader 的净 core 膨胀 `Δ_s = PC_core_s − orig_total_s`。下表把 12 个的 ΣΔ=25,366 条拆成四类加余额。**这是静态估算预算，不是逐条指令映射，更不是毫秒收益**；估算口径如下。

### 2.1 估算口径

- 所有 IR 条数来自最终包转换器输出的 DXIL（原版 `orig_*` 已计指令为基线），按 **1 条可删/必需 IR ≈ 1 条 PC core 代理** 计数；不乘平均 `core/dxil_total`，也不按循环展开放大。驱动实际可折叠/复制/展开，故余额保留不可精确归属项。
- **(a) 翻译器多发、严格语义下可删/可收窄的 IR**：本轮只计**严格同块、同 opcode/类型/操作数/flags 的纯指令重复 CSE**：
  - 新发现同块纯标量 LLVM IR 重复（bin/cmp/cast/select）：**1,825 条**（详见 §3 候选补充 N1；现有候选 1–9 只覆盖纯 `dx.op` 调用重复，不覆盖这一类）。
  - 现有候选 #7 的纯 `dx.op` 数学调用同块重复：**163 条**（其中 `FMin/FMax` 重复 145 条；其余 18 条）。
  - `FMin/FMax(x,x)` 58 条需要 x 非 NaN 的证明；本轮没有证明，**不计入 (a)**。`legacy_mul` 守卫、`med3` NaN 守卫、clamp、guard_select、trig、f16 转换在未证明 finite/nonzero/non-NaN/范围前，删掉会改变严格语义，本轮**不计入 (a)**，全部暂归 (b) 或说明原因。
- **(b) 翻译器发出但语义/驱动安全必需**（代理条数）：
  - `legacy_mul` 额外守卫 IR = `2×单侧 + 4×双侧`：**2,870 条**；
  - `med3` NaN 守卫 IR：**1,108 条**；
  - 堆索引安全 clamp IR = `2×dxil_clamp`：**1,094 条**；
  - `dxil_guard_select` 条件写守卫：**432 条**；
  - RFL 净增 IR = `max(0, rfl_calls − orig_readfirstlane)`：**3 条**；
  - f16 转换净增 IR = `max(0, f16_to_f32 + f32_to_f16 − orig_f16)`：**258 条**（f16 混合口径限制见 §5）；
  - `trig_turns` 精确值守卫 IR = `5×trig_sites`：**45 条**。
  - **Handle 本地化**属 (b) 语义/驱动安全必需：12 个共 **1,396 对** `createHandleFromHeap`/`annotate`（同块重复 0），但其在 RGA 中并入描述符加载路径（PC `s_load*` 合计 1,712 条 vs 原版 `orig_sload` 3,607 条；`cs_521283e5` 2,546→517），不存在可靠的 1 IR→1 core 系数，因此**不强行加入 (b) 数值列**，其影响与跨架构抵消留在余额/§2.4 说明。
- **(c) AMD 驱动后端自己做的（循环展开、RA、调度、wave 选择、后端掩码/融合）**：只把可直接对上、且受净额上限约束的驱动指纹计入数值列：
  - `RFL_driver = max(0, PC_RFL − max(orig_RFL, DXIL_rfl_calls))`；
  - `scratch_inst = PC scratch 指令数`（原版 0）；
  - `unique_b64 = RGA s_and_b64 + s_or_b64 + s_and_not1_b64`，**仅当该 shader 最终 DXIL 的 `.ll` 中没有任何 `i64` 引用时**才计入，并再被正 SALU 净增 `max(0, PC_SALU−orig_SALU)` 截断（证明这些 64-bit SALU 是后端把 32-bit 谓词/掩码合成出来的，不是源码 i64）；
  - `C_obs = RFL_driver + scratch_inst + unique_b64`；`c_s = min(max(0, Δ_s−a_s−b_s−d_s), C_obs_s)`。**未直接量化的驱动循环展开/RA/调度/跨架构抵消全部留在余额**，不冒充为 c。
- **(d) 主机 ABI**：这 12 个 **0 条**。原版/PC wave 全部相同（见表 1B），4 个 PS 原版也是 W64，不含 MS companion，也没有 mesh 输出 LDS；主机强制 W64 的 6 个 PS 不在这 12 个 top4 中，本轮不扩大。
- **余额 = Δ_s − a_s − b_s − c_s − d_s**，可为正也可为负：正余额 = 未单列的驱动 RA/展开/调度或跨架构替换；负余额 = 翻译器额外 IR 毛额超过了净 Δ（原版指令在 PC 被替换/消除，或驱动折叠了部分 IR）。

### 2.2 四类拆账结果（条数；% 为占 12 个 ΣΔ=25,366）

| id | Δ | (a) 可删/收窄 IR 代理 | (b) 语义/安全必需 IR 代理 | (c) 可量化驱动净计入 | (d) 主机 ABI | 余额 |
|---|---:|---:|---:|---:|---:|---:|
| cs_521283e5 | 15,926 | 986 | 451 | 14,489 | 0 | 0 |
| cs_ff325958 | 1,255 | 34 | 554 | 0 | 0 | 667 |
| cs_a2f46f58 | 716 | 65 | 445 | 0 | 0 | 206 |
| cs_189706aa | 275 | 27 | 311 | 0 | 0 | -63 |
| cs_e006fc6e | 1,143 | 157 | 644 | 230 | 0 | 112 |
| cs_a3ab37da | 423 | 44 | 310 | 0 | 0 | 69 |
| cs_ba0115a0 | 582 | 73 | 464 | 0 | 0 | 45 |
| cs_f75c3d45 | 1,431 | 41 | 648 | 0 | 0 | 742 |
| ps_348a8c9e | 356 | 22 | 229 | 36 | 0 | 69 |
| ps_4379a229 | 38 | 0 | 4 | 0 | 0 | 34 |
| ps_0a9331c2 | 25 | 0 | 8 | 1 | 0 | 16 |
| ps_ae97ca4d | 3,196 | 539 | 1,742 | 915 | 0 | 0 |
| **合计** | **25,366** | **1,988** | **5,810** | **15,671** | **0** | **1,897** |
| **占 ΣΔ** | 100.00% | **7.84%** | **22.90%** | **61.78%** | **0.00%** | **7.48%** |

### 2.3 拆账输入明细（a/b 的每项代理条数）

| id | 新同块标量重复 | 旧 dx.op 重复 | legacy 额外 IR | med3 守卫 IR | clamp IR | guard_select | RFL 净 IR | f16 净 IR | trig 额外 IR | (b) 小计 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| cs_521283e5 | 975 | 11 | 130 | 10 | 246 | 23 | 0 | 2 | 40 | 451 |
| cs_ff325958 | 19 | 15 | 306 | 75 | 68 | 24 | 0 | 81 | 0 | 554 |
| cs_a2f46f58 | 59 | 6 | 200 | 48 | 136 | 60 | 1 | 0 | 0 | 445 |
| cs_189706aa | 7 | 20 | 108 | 140 | 52 | 5 | 1 | 0 | 5 | 311 |
| cs_e006fc6e | 156 | 1 | 428 | 5 | 80 | 127 | 1 | 3 | 0 | 644 |
| cs_a3ab37da | 34 | 10 | 132 | 45 | 96 | 37 | 0 | 0 | 0 | 310 |
| cs_ba0115a0 | 51 | 22 | 190 | 130 | 98 | 46 | 0 | 0 | 0 | 464 |
| cs_f75c3d45 | 26 | 15 | 346 | 75 | 82 | 64 | 0 | 81 | 0 | 648 |
| ps_348a8c9e | 10 | 12 | 48 | 107 | 56 | 18 | 0 | 0 | 0 | 229 |
| ps_4379a229 | 0 | 0 | 0 | 0 | 4 | 0 | 0 | 0 | 0 | 4 |
| ps_0a9331c2 | 0 | 0 | 0 | 0 | 8 | 0 | 0 | 0 | 0 | 8 |
| ps_ae97ca4d | 488 | 51 | 982 | 473 | 168 | 28 | 0 | 91 | 0 | 1,742 |
| **合计** | **1,825** | **163** | **2,870** | **1,108** | **1,094** | **432** | **3** | **258** | **45** | **5,810** |

**预算结果与余额说明：**

- `(a)` 合计 **1,988（7.84%）** = 新同块标量重复 1,825 + 旧 `dx.op` 重复 163。它是**静态 IR 可删上界**：AMD 后端/DXC 可能已经做同块 GVN/CSE；若已折叠，这部分的 RGA 后真实 core 贡献会趋近 0，不能直接宣称收益。
- `(b)` 合计 **5,810（22.90%）** 为必需翻译 IR 代理；其中 legacy 2,870、med3 1,108、clamp 1,094、guard_select 432、RFL 净 3、f16 净 258、trig 45。该列表未含 Handle 1,396 对（原因见 2.1）。
- `(c)` 可量化净计入 **15,671（61.78%）**。驱动指纹毛额其实更大：RFL 超额 21,658 + scratch 4,357 指令 + b64 经 SALU 截断后驱动项 1,410，合计 **27,425 > ΣΔ 25,366**，已被各 shader 的剩余净额截断；差额来自原版 SALU/VMEM/branch 在 PC 被替换/减少（如 `cs_521283e5` 的 SALU 原版 39,025→PC 24,714、原版 total 74,594 中大量 SALU/VMEM 被 VALU 与驱动代码取代），所以**不能把毛额直接相加解释净膨胀**。`c_s` 只保留可对上指纹的净部分。
- **余额合计 1,897（7.48%）**，其中正余额 1,960、负余额 -63；逐 shader 余额最大的是 `cs_f75c3d45` 742、`cs_ff325958` 667、`cs_a2f46f58` 206，负余额仅 `cs_189706aa` -63（其 a+b=338 > Δ275，说明原始/驱动折叠与跨架构抵消使净膨胀小于 IR 毛额）。**余额不是"非驱动"**；它包含未单列的驱动循环展开/RA/调度/跨架构替换，以及 1 IR≈1 core 的误差。
- `(d)` 为 0（0.00%）是范围事实：12 个 wave 都未变、PS 全 W64、无 MS；不能外推到有 W32→W64 PS 或 MS companion 的其他 shader。
- 12 个合计：**ΣΔ=25,366 → (a) 1,988（7.84%）、(b) 5,810（22.90%）、(c) 15,671（61.78%）、(d) 0（0.00%）、余额 1,897（7.48%）**；五项相加 100.00%。

### 2.4 驱动/后端观察（不计入 core 的项也一并列出）

| id | PC sched（s_delay+s_wait） | VOPD 第二 op | PC RFL（原版→PC） | RFL 驱动超额 | scratch | 唯一 b64（仅无 i64 源） | v_fma_mix_f32 |
|---|---:|---:|---:|---:|---:|---:|---:|
| cs_521283e5 | 7,304 | 2,534 | 1,989 → 23,646 | 21,657 | 2,416B/4,357条 | —（i64源 26 次） | 6 |
| cs_ff325958 | 1,072 | 381 | 3 → 1 | 0 | 0 | 0 | 135 |
| cs_a2f46f58 | 1,294 | 345 | 26 → 4 | 0 | 0 | —（i64源 50 次） | 0 |
| cs_189706aa | 536 | 144 | 0 → 2 | 1 | 0 | —（i64源 4 次） | 0 |
| cs_e006fc6e | 1,269 | 0 | 1 → 2 | 0 | 0 | 230 | 0 |
| cs_a3ab37da | 650 | 139 | 3 → 2 | 0 | 0 | 0 | 0 |
| cs_ba0115a0 | 877 | 231 | 6 → 4 | 0 | 0 | —（i64源 34 次） | 0 |
| cs_f75c3d45 | 1,281 | 410 | 5 → 1 | 0 | 0 | 0 | 135 |
| ps_348a8c9e | 458 | 0 | 12 → 0 | 0 | 0 | 36 | 0 |
| ps_4379a229 | 29 | 0 | 0 → 0 | 0 | 0 | —（i64源 24 次） | 0 |
| ps_0a9331c2 | 12 | 0 | 0 → 0 | 0 | 0 | 1 | 0 |
| ps_ae97ca4d | 4,169 | 0 | 0 → 0 | 0 | 0 | 1,408 | 228 |

- 12 个合计：PC sched **18,951**、VOPD 第二 op **4,184**、PC RFL 23,662（原版 2,045）、RFL 驱动超额 **21,658**、scratch 4,357 条/2,416 B、无 i64 源 shader 的唯一 b64 掩码 **1,675** 条、`v_fma_mix_f32` **504** 条。
- `s_delay_alu`/`s_wait_alu` 按定义不计入 core；VOPD 第二 op 也不计入 core/物理 VALU（仅作驱动双发观察）。两者都是 AMD 后端调度/打包产物，不属于翻译器 IR 膨胀，不能算进 (a)/(b)。
- `cs_521283e5` 是最大异常点：PC RFL 23,646（原版 1,989）、scratch 2,416 B/4,357 条、VGPR 49→256、occupancy 100%→31.2%，同时原版 SALU 39,025→PC 24,714。旧文 §14 的既有数据流/DAG 分析表明 RFL 的 82.9% 来自 phi/RA 边界复制，直接 typed-load 只占 1.9%；因此将它的主体归入驱动 RA/展开与跨架构变化，而不是翻译器多发 uniform 值。
- `v_fma_mix_f32` 504 条集中在 `cs_ff325958` 135、`cs_f75c3d45` 135、`ps_ae97ca4d` 228、`cs_521283e5` 6。它说明 AMD 后端能把部分 f16 展宽/混合运算重新融合回 RDNA4 混合精度 op；`f16` 名字口径未统计该 op（§5），不能把 `f16` 列 0 误读成没有 f16 工作。
- `unique_b64` 集中在 `cs_e006fc6e` 230、`ps_348a8c9e` 36、`ps_0a9331c2` 1、`ps_ae97ca4d` 1,408（这 4 个最终 DXIL 的 `.ll` 均无 i64 引用）；`ps_ae97ca4d` 同时有 SALU 净增 1,143，说明 64-bit SALU 掩码主要由驱动合成。`ps_4379a229` 的 3 条 b64 有 i64 源（24 次 i64 引用），不计入驱动合成指纹。

## 3. 跨 shader 模式汇总与候选映射

| 模式 | 12 个内暴露（shader 数/处数或 IR 条数） | 归类 | 是否已在 `SHADER_PERF_CANDIDATES.md` 第1–9项 | 结论 |
|---|---|---|---|---|
| `legacy_mul` 0×Inf/NaN 守卫 | 10 / 1,175 处（单侧 915 + 双侧 260），2,870 条额外 IR | (b) 当前必需；仅在有限/非零证明后可收窄为 (a) | **已覆盖：第1项** | 本轮未做额外范围/有限性证明；全部暂按 (b)，不塞入 (a)。 |
| 堆索引安全 clamp | 12 / 547 处，1,094 条 IR | (b) 安全必需；范围证明后可省部分 | **已覆盖：第2项** | 安全 clamp 不能盲删（空堆 Handle/amdxc64 约束）；本轮未做范围证明。 |
| `med3` NaN 守卫 | 10 / 128 处，1,108 条 IR | (b) NaN 语义必需；全输入非 NaN 才可收窄 | **已覆盖：第3项** | Host FMin/FMax 与 `v_med3` 的 NaN 行为不同；无有限性证明。 |
| `dxil_guard_select` 条件写 | 10 / 432 条 | (b) 条件写语义必需；all-lane 合并需证明 | **已覆盖：第4项** | 本轮未做 all-lane/支配证明，不删。 |
| f16 展宽 `legacyF16ToF32` | 6 / 301 次（净 258 条，已减原版 f16） | (b) 严格 f16 模拟必需 | **已覆盖：第5项** | native half 原型已证伪回退；不重开。PC `f16` 名字口径另有驱动产物，非转换器 f16 展宽。 |
| f16 打包 `legacyF32ToF16` | 0 / 0 次 DXIL（#9 未暴露） | — | **已覆盖：第9项** | 本 12 个 DXIL 无 `legacyF32ToF16` 调用；PS 的 `v_cvt_pk_rtz_f16_f32` 是后端产物，不是 IR 打包候选。 |
| `waveReadLaneFirst` RFL | 9 / 521 次 DXIL RFL；PC RFL 23,662 vs 原版 2,045 | (b) 少量净 RFL 必需；(c) 驱动放大 | **已覆盖：第6项** | 无同块/常量重复（净仅 3 条）；PC 侧 21,658 条超额主要是驱动 RA/phi 复制，不能按 #6 直接删。 |
| 同块重复纯 `dx.op` 调用 + `FMin/FMax(x,x)` | 10 / 163 条重复调用（其中 145 条 FMinMax）；`FMinMax(x,x)` 58 条 | (a) 重复调用；self 需非 NaN 证明 | **已覆盖：第7项** | 163 条重复调用已计入 (a)；58 条 self 未入 (a)（无 NaN 证明）。 |
| `trig_turns` 精确零/半转守卫 | 2 / 9 处，45 条 IR | (b) 精确 trig 语义必需；范围证明后可省部分 | **已覆盖：第8项** | 本轮未证明非零/非半转；不删。 |
| Handle 本地化（Heap 索引） | 12 / 1,396 对 create+annotate；同块重复 0 | (b) 驱动 ABI/安全必需 | 不在 1–9 可删清单（非可删类） | 驱动折叠进 s_load 路径，不能按 1 IR=1 core 计；PC `s_load*` 1,712 vs 原版 3,607。 |
| **候选补充 N1：同块纯标量 LLVM IR 重复 CSE** | **10 / 1,825 条**（见下） | **(a) 严格语义可删（IR 级）** | **不在 1–9（新）** | **未实现、未验证；AMD 后端可能已 CSE，RGA 后收益未知。** |
| 驱动合成 64-bit SALU 掩码（无 i64 源） | 4 / 1,675 条（e006 230、ps348 36、ps0a 1、psae 1,408） | (c) AMD 后端 | 不属于翻译器候选 | 后端把 32-bit 谓词/掩码合成 b64；不是可删翻译器 IR。 |

### 候选补充 N1（未实现、未验证）：同基本块纯标量 LLVM IR 指令重复 CSE

- **涉及 shader 与处数**（最终 DXIL `.ll` 扫描，按同函数同 basic block 内完全相同的 opcode/类型/操作数/flags）：`cs_521283e5` 975、`cs_e006fc6e` 156、`ps_ae97ca4d` 488、`cs_a2f46f58` 59、`cs_ba0115a0` 51、`cs_a3ab37da` 34、`cs_f75c3d45` 26、`cs_ff325958` 19、`ps_348a8c9e` 10、`cs_189706aa` 7；其余 `ps_4379a229`、`ps_0a9331c2` 为 0。**合计 1,825 条**（每条是第二次及以后出现的完全相同纯指令）。
- **opcode 分布（合计 1,825）**：`add` 436、`mul` 389、`or` 300、`bitcast` 167、`fsub` 128、`fcmp` 92、`fmul` 75、`icmp` 64、`lshr` 59、`and` 49、`fadd` 29、`shl` 16、`uitofp` 10、`fdiv` 8、`xor` 2、`select` 1。现有 #7 只覆盖同块重复纯 `dx.op` 调用（本 12 个另有 163 条）和 `FMin/FMax(x,x)`（58 条），不覆盖这些普通标量 LLVM IR 指令。
- **通用修法落点**：`tools/shader_compiler/gfx10_dxil/src/opt.rs` 增加/扩展同基本块纯指令 CSE（按 opcode、结果类型、精确操作数、标志位建 key；同一 basic block 内先定义支配后使用；不跨 barrier/控制流；与已有纯 `dx.op` CSE 共用块内表）。不改 lower.rs 的语义守卫，不动 `fold_empty_edges` 相关逻辑。
- **严格语义证明思路**：同基本块、无侧效应的纯确定性 LLVM IR 指令，若 opcode/类型/flags/操作数逐位相同，重复求值结果必然逐位相同（IEEE 操作、整数、位运算、精确 cast/bitcast/select 均不改写 NaN/舍入模式）；把后出现者的 SSA 使用替换为首次结果即可保持严格语义。不引入 fast-math、不重结合浮点、不跨块、不删除副作用调用/内存写。
- **状态**：**候选补充，未实现、未编包、未做 RGA A/B**。AMD 后端可能已做同等同块 CSE，若已折叠则 RGA 后真实节省趋近 0；因此 (a) 列只是 IR 可删上界，不是已验证收益。
- **结论**：除 N1 外，本轮在这 12 个里没有发现不属于第 1–9 项、且严格语义下可证可删的**新翻译器 IR 类别**；其余大项均为 (b) 语义/安全必需，或 (c) 驱动后端/ABI 绑定。


## 4. 死代码扫描（原版有而 PC 不需要的路径/写回/输出）

对 12 个最终 DXIL `.ll`（DXC `-dumpbin` 反汇编）与 RGA ISA 做了被动静态扫描，结论是：**静态可证死代码 0 处；未发现可删的从不被读的纯指令、常量分支、不可达块、未绑定输出通道或 `discard false`**。依赖运行时数据的分支/外部写按题意记为**静态不可判**。

### 4.1 PS 输出与写回（RTV 格式/通道对照）

| 着色器 | DXIL 输出签名 | 绑定 RTV 格式（通道数） | storeOutput 点数 | discard | 不用输出通道 |
|---|---|---|---:|---|---:|
| `ps_348a8c9e` | SV_Target `xyzw` float | `DXGI_FORMAT_R10G10B10A2_UNORM`（4） | 4 | 0 | 0 |
| `ps_4379a229` | SV_Target `xy` uint | `DXGI_FORMAT_R32G32_UINT`（2） | 2 | 1（`i1 true`，alpha 语义） | 0 |
| `ps_0a9331c2` | SV_Target `xyzw` float | `DXGI_FORMAT_R8G8B8A8_UNORM`（4） | 4 | 0 | 0 |
| `ps_ae97ca4d` | 无输出参数 | 0 RTV | 0 | 0 | 0（另有 10 buffer store/70 atomic 副作用） |

- 四个 PS 的 `DepthOutput=0`，无 SV_Depth/SV_Stencil 写入；输出组件数与绑定 RTV 格式组件数匹配，未发现按当前 PSO 被完全屏蔽的输出通道。`ps_4379a229` 的 `discard i1 true` 位于运行时条件分支的块内，是 alpha cutout 的语义汇合，不是死路径。
- 8 个 CS 共 108 条 `dxil_buffer_store`、3 条 `dxil_atomic`（均在 `cs_521283e5`）、21 条 `dxil_lds_store`（`cs_521283e5` 6、`cs_189706aa` 7、`cs_ba0115a0` 8）及 112 条 `dxil_lds_load`；`ps_ae97ca4d` 有 10 buffer store、70 atomic。这些是外部 UAV/LDS/原子副作用，是否被读到依赖运行时索引、屏障和下游 dispatch/PSO 状态，**静态不可判**，本轮不删、不计死代码。
- 原版只拿 `orig_*` 分类计数，没有原版 CFG/输出路由对照表；不能凭 `orig_total` 或某类差值推断原版有而 PC 不需要的路径。凡依赖运行时数据/线程 ID/load 的分支均按题意标为**静态不可判**。

### 4.2 最终 DXIL 控制流/纯值扫描汇总

| 项目 | 12 个合计 | 处理 |
|---|---:|---|
| 条件分支 `br i1` | 2,141 | 0 个常量条件；0 个不可达基本块；条件均依赖运行时值（load/线程/组/函数输入/wave 等），**静态不可判** |
| 常量 `select i1 true/false` | 0 | 无 |
| `dx.op.discard(i1 false)` | 0 | 无 |
| `dx.op.discard(i1 true)` | 1（`ps_4379a229`） | 运行时分支内 alpha 语义，不可删 |
| 未被使用的纯非 call SSA 定义 | 0 | 无 |
| 返回未使用且无副作用的纯 `dx.op` 调用结果 | 0 | 无 |
| 未绑定/被屏蔽的 PS 输出通道 | 0 | 见 4.1 |
| 编译期参数已消去的路径 | `dxil_loop_counter=0`（12/12）；wave 全同；无 loop-limit/wavesize 分支 | 不在最终 DXIL 出现，不重复计死代码 |

**死代码结论**：可静态证明可删 **0 处**；2,141 个运行时条件分支和外部写回为静态不可判；没有任何 PS 输出通道因当前绑定而浪费；`ps_ae97ca4d` 不是空着色器（虽 0 RTV/无输出，但有 UAV 原子/写）。


## 5. 限制与边界

- **只到静态编译层**：所有数字来自最终包 DXIL + RGA gfx1201 静态输出；没有真卡、WARP、像素对照、PSO 缓存或帧耗时。**不能把 RGA 的 core/occupancy 变化外推为 RDNA4 实际耗时方向或幅度。** 既有教训：`WaveSize(32)` 修复（旧 #1，已撤回）在离线 RGA 看似降 core/升 occupancy，但主窗口真卡 A/B 4 个 CS 合计 city +0.229 ms、drive +0.231 ms；修复 #2 静态 7 个 PS core -1,496，但真卡 GBuffer 只有 -0.050 ms（静态外推幅度远大于真卡）。因此本轮不实现、不验证收益，也不建议据静态表直接下真卡结论。
- **拆账不是逐指令映射**：`1 IR ≈ 1 core` 是代理；驱动会做 GVN/CSE、RA、循环展开、调度、双发、f16 融合与描述符合并。`(a)` 是 IR 可删上界（后端可能已 CSE）；`(b)` 是必需 IR 毛额（可能被驱动折叠或与旧指令抵消）；`(c)` 只含可对上驱动指纹并被净额截断的部分，未量化项在余额；`(d)=0` 仅因这 12 个无 wave/ABI 强制变化。余额可正可负，不能读成"无驱动影响"。
- **`orig_f16` 与 PC `f16` 列不可直接比较**：两边都只按名字/特定 `v_cvt` 计数，混合精度 `v_fma_mix_f32`/`v_mad_mix_f32` 不在其中。例子：`cs_ff325958`、`cs_f75c3d45` 的 `orig_f16=0`，但最终 DXIL 各有 81 次 `legacyF16ToF32`，RGA 各有 135 条 `v_fma_mix_f32`，`pc_f16=0`；`ps_ae97ca4d` 有 `orig_f16=25`、DXIL 116 次展宽，RGA `f16` 名字口径 67（`v_cvt_f32_f16` 65 + `v_dot2_f32_f16` 2）另有 228 条 `v_fma_mix_f32`。`ps_0a9331c2`/`ps_348a8c9e` 的 `pc_f16=2` 来自无 DXIL f16 转换的驱动 `v_cvt_pk_rtz_f16_f32` 产物。不得据该列断言 f16 开销消失或爆炸。
- **RFL/scratch/驱动项不是翻译器独占**：`cs_521283e5` 的 23,646 RFL 中主体来自驱动 phi/RA/loop 边界复制（旧文 §14：82.9%），scratch 2,416 B/4,357 条与 VGPR 49→256 是 RDNA4 后端 RA/展开结果；本轮未做寄存器压力专题深挖。scratch 字节与旧文 2,400 B/4,498 条为不同轮次产物，统一以本轮 RGA 输出为准。
- **占用率公式限制**：CS 的 workgroup 限制使用 `orig_threads`（RGA stats `THREADS_PER_WORKGROUP=0`），若 PC PSO 的线程组尺寸与原版不同，该部分 occupancy 会偏；PS 的 LDS/scratch stats 为 `N/A`，不补造 0；`occupancy%` 仍是 RGA 静态驻留估算，不是实测吞吐。
- **范围限制**：仅这 12 个唯一 key（top 8 CS + top 4 PS，按权重排序），未扩到 companion VS、MS、其他 GFX/CS、RTAS/Clear；未跑全量审计、未新增审计列、未改转换器/包、未跑全量 RGA；不涉及 `fold_empty_edges` 回归原因、VODKA 优化遍调查、`cs_521283e5` 寄存器压力专题、FAST_FP 语义判断或真卡/PSO/像素对比。
- **原版信息限制**：原版只有 `orig_*` 分类计数，没有原版 CFG/输出通道/运行时参数路径；因此不能把原版指令差更细地归因为某个原始分支或写回，原版-only 死路径无法从本轮数据静态判定。

## 6. 数据与复现路径

- 原版/PC 对应与权重：`build/xlat/rga_inputs_gap/jobs.json`、`build/xlat/rga_inputs_gap/batch.log`、`build/xlat_weighted_final_w64.tsv`、`build/xlat_audit_final_w64.tsv`、`build/xlat_audit_final_w64_detail.tsv`、`build/weighted_guard_exact.tsv`、`build/xlat_candidate_patterns.tsv`。
- 本轮 RGA 输出：`build/xlat/rga_inputs_gap/<id>/gfx1201_out_comp.{isa,stats}`（CS）或 `gfx1201_out_pixel.{isa,stats}`（PS）；PS companion `gfx1201_out_vert.*` 不参与统计。
- 本轮分析脚本（均 ignored，不提交）：`build/gap_rga_parse.py`（解析 RGA + occupancy）、`build/gap_dump_ll.py`（DXC `-dumpbin`）、`build/gap_budget_final.py`（四类拆账）、`build/gap_deadcode2.py`（控制流/死代码）、`build/gap_ll_more.py`（同块重复 IR）以及 `build/xlat/gap_budget.json`、`gap_rga_metrics.json`、`gap_tables.json`。
- 主 worktree 只读运行 `bridge_guard.py --report`（命令：`cd <repo> && python tools/arch_guard/bridge_guard.py --report`）输出：

```text
runtime/ 总行数: 72679（按 crate: minidump.rs=183, native=64037, platform=8459）
桥特征标记总数: 9
  run_cs211_guard: 4
  DepthUavBlitter: 5
虚拟盘符桥（scripts/tools 中 subst G:/T:）: 0（文件数=0）
Xbox 风格导出项（.def 中含 Xbox/X/_x 后缀 API）: 0
EXE 补丁（main.rs=861, r2_08_patches.rs=332, 合计=1193）: 改调导出数=438, 返回常量数=159, RawBytes/EmitStub=596
离线禁用（计入返回常量，不计原生）: 40（hc_*=38, xgr_net_p_*=2）（0x800704CF=37, NULL=1, InlineRet=2）
R2 剩余数（BRIDGE_INVENTORY.md §1 R2-01..R2-11 非原生项）: 5 -> R2-03(桥), R2-04(桥), R2-07(桥), R2-09(桥), R2-10(桥)
```

- **指标行：帧耗时本轮未测（静态任务）。** 本轮只提交这份静态分析文档，不实现、不验证收益。

---

**后续复核更正（2026-12-17，见 `SHADER_XLAT_STATIC_TESTS.md`）**：N1 的 1,825 条同块重复与候选 #7 的 163 条同块 dx.op 重复，均来自旧脚本漏认 DXC -dumpbin 的 ; <label>:N 基本块标签、把整个函数当成一个块；按正确基本块重解析后，这 12 个热点的同块纯标量重复与同块 dx.op 重复均为 0。现有 opt.rs 的 REUSE 已在支配树内做纯指令 CSE，因此 N1 不实现。真正的静态收益来自后续新候选 E3（浮点穿过 phi/select 去掉成对 bitcast），见 SHADER_XLAT_STATIC_TESTS.md。
