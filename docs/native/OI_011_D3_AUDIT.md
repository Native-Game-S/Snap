# OI-011 / R2-04（`run_cs211_guard`）D3 只读消费者与生产者审计报告

> **轮次**：第 35 轮（2026-12-18，基线 `master@d50d6b6`）  
> **性质**：纯只读诊断审计（`GTA6_DIAG_R204_AUDIT=1`，默认关闭，零渲染/行为改动，不动着色器 DXIL / `tools/shader_compiler` / `tools/pe_relinker` / `run_cs211_guard` / `CS_GUARD_EI` / `cl_dispatch` 折叠分支）  
> **设计依据**：`<repo>-static-bridges/docs/native/FROZEN_BRIDGES_PLAN.md` §3（R2-04 / OI-011）、§9.1 D3 & D5-a、§9.2 第 3 行  
> **代码位置**：[diag_r204_audit.rs](runtime/native/src/diag_r204_audit.rs)（接线：[lib.rs](runtime/native/src/lib.rs)、[buffer.rs](runtime/native/src/buffer.rs)、[descriptors.rs](runtime/native/src/descriptors.rs)、[cmdlist.rs](runtime/native/src/cmdlist.rs)、[pipeline.rs](runtime/native/src/pipeline.rs)、[present.rs](runtime/native/src/present.rs)）  
> **开关约定**：`GTA6_DIAG_R204_AUDIT=1` 开启（默认关，热路径仅 1 次已初始化 `bool` 检查，关闭时开销与行为零变化）；审计全全程 `GTA6_DIAG_SAFE_INDIRECT` **未开启**；全部跑测经 [hidden_desktop.ps1](tools/bench/hidden_desktop.ps1) 在隔离桌面 `WinSta0\gta6-bench` 执行。

---

## 1. 三项核心结论

1. **`direct_dispatch_fold_hits = 0`**（同时 `direct_dispatch_fold_any_yz = 0`）：
   - WARP 75s 与 RX 9070 4 条 3D 路线（`coast_walk`、`drive`、`city_walk`、`newgame`，合计 `13,919` 个活跃 3D 世界帧）全部实测为 **`0`**。
   - 特别覆盖水体密集路线 `coast_walk`（`water_shading:CS_Transmission_ce7846c1` 经 `ExecuteIndirect` 执行 `3,207` 次，经直接 `Dispatch` 执行 `0` 次），证实设计 §3.2 唯一动态 pass 点 `0x02916c38 → 0x02916c95` **从不以直接 `Dispatch` 派发 `CS_Transmission_ce7846c1` 或任何其他 `fold_1d_4x` 着色器**。
   - **第 36 轮拆桥结论**：[cmdlist.rs](runtime/native/src/cmdlist.rs) `gta6_native_cl_dispatch` 中的 `fold_1d_4x` 直接派发折叠分支可直接整段删除，**需要 `0` 处直接 `Dispatch` EXE 补丁**。

2. **`unlisted_over65k_cs = 0`**（已知 11 键之外未检出超 65535 故障/报错消费者，附完整 621 键直方图与口径说明）：
   - **WARP 75s Debug Layer + GBV**（[warp_gate/gta6_native.log](build/runs/r35_d3/warp_gate/gta6_native.log)）：`ExitCode = 0`，`d3d12_errors = 0`，`EXECUTEINDIRECT_INVALID_DISPATCH_PARAMETERS = 0`。（诚实口径：75s 软件 WARP 跑至 `Frame #2040 / t_anc=-1.00s`，处于菜单/加载阶段，`3d_frames = 0`、`total_comp_ei = 0`，验证了启动/加载期与 D3 挂钩零 D3D12/GBV 错误，未覆盖 3D 计算 `ExecuteIndirect`。）
   - **RX 9070 4 路线 3D 稳态**：共记录 **`15,530,475`** 次计算 `ExecuteIndirect`（`100%` 落于 `stride=12, max_cnt=1, safe_max_cnt=1, has_cnt=0`，其中 `arg_is_r0=0` 占 `14,261,820` 次 / `91.83%`，`arg_is_r0=1` BIG0 临时环占 `1,268,655` 次 / `8.17%`），去重共 **`632`** 个唯一计算 EI 着色器键 = **`11` 个已知受保护键**（7 个 `fold_1d_4x` + 4 个硬编码 `over_65k_content`，合计 `140,701` 次 `eiguard`）+ **`621` 个已知 11 键以外的 `UNLISTED` 键**（`419` 个材质 `CS_RaytracingResolve` + `202` 个非材质 CS 跨 24 个家族；完整分类见 §4）。全部 `621` 个 `UNLISTED` 键均未经过 `CS_GUARD_EI`，全程 **`0` TDR、`0` `DeviceRemoved`、`0` `d3d12_errors`**，且**没有任何一个 `UNLISTED` CS 与已知 11 键共享同一个受保护槽位**。
   - **口径与第 36 轮防线说明**：本轮严格只读不插 GPU→CPU 回读屏障，因此未在 CPU 端读取 1,553 万次 `DEFAULT` 缓冲内的 `X` 值；第 36 轮拆完 `CS_GUARD_EI` 后若做长时 WARP GBV 或 4K 压力回归，需重点留意 `SR_buf_B_* + 0x40` 的 `sr_tracing`/`sr_denoising:CS_TemporalResolve2_Water` 在 4K（2160p `8×8` 瓦片 `129,600 > 65535`）下是否超限（1440p 下 `320×180 = 57,600 <= 65535` 安全）。

3. **`ei_buf_map` 与 `FROZEN_BRIDGES_PLAN.md` §3.2 对照——6 项重大实测发现与纠偏**（详见 §2.3）：
   - **发现 1（全部 11/11 受保护槽位在槽级别均无混合消费者）**：设计 §3.2 曾担心 4 族存在同一 32B 槽被折叠与非折叠消费者混读；实测证实全部 8 份受保护缓冲上的 **11 个受保护槽位全部为 `MODE_B_ALL_FOLDED`（`0` 个非折叠消费者共读受保护槽位本身）**！
   - **发现 2（DXIL 原子追加计数语义要求其中 3 族仍走模式 A `+16` 双槽）**：虽然槽级无非折叠消费者冲突，但只读核查离线 DXIL 证实 `GI_buf_C`（`6086e106`）、`SR_buf_B_*`（`581dab2c`/`0d981141`/`1226dd44`）与 `ProjDecal_buf_A/B`（`d67829d2`）的生产者均将 `off+0` 作为 **瓦片列表追加写指针（`old = AtomicAdd(uav[off+0], wave_cnt)`，且前两者 `wave_cnt` 可 `> 1`）**！若原地覆写 `off+0` 为 `ceil(N/4)` 将破坏瓦片列表索引与尾组早退精确上限 `N`。因此这 3 族（6 份缓冲 / 9 个槽）**应走模式 A（`+0` 原样保留精确原子计数 `N`，`+16` 用 `AtomicMax(uav[off+16], (old + delta + 3) >> 2)` 写折叠组数 `(ceil(N/4), 4, 1)`，消费点 `arg_offset += 16`）**，且无需依赖只适用于 `delta==1` 的 `(old & 3) == 0` 技巧；而 **Shadowmask 的 2 份独占 32B 缓冲**（生产者 `7334bda1` 为非原子 1-thread `RawBufferStore`）可直接走 **纯模式 B 原地改写（`0` EXE 补丁）**！
   - **发现 3（Shadowmask 实为 2 份独立 32B 缓冲且精确生产者/调用点与静态猜测不同）**：静态 §3.2 误将 `fn 0x0327ace0`（实际为 `scattering_transmittance_system:CS_IndirectApplyDiffusionInScattering_HeatHaze` `@0x327b8b0`！）及从未运行的 `225f079e` (`CS_SetRTShadowsIndirectArgs`, 6 槽) 归为 Shadowmask；实测真实生产者为 **`7334bda1` (`shadowmask:CS_SetShadowMaskIndirectArgs_c915f185`) `@0x35d85e7`**，分别写入两份独立 32B 缓冲（`0x232b20000` 与 `0x232b30000`，`uav=[0x0..+32B]`），由 **`6d233646` `@0x142ba62`** 与 **`6497e158` `@0x1429f1e`** 独占消费，全 4 路线无任何其他 `shadowmask:*` 计算 EI 运行。
   - **发现 4（`SR_buf_A` 与 `SR_buf_B` 归属反转，且 `SR_buf_B_*` 与 `SR_buf_C` 共用生产者）**：
     - `2b53ca68` (`CS_TemporalResolve2_Opaque_FrameStatistics`) **不消费 `SR_buf_A`**——它消费 **`SR_buf_B_0 [0x0876e6c0] + 0x00`**（`@0x4d78e5`），而它本身反而是 **`SR_buf_A [0x0876e778]` 的间接生产者**（`SR_buf_A + 0x00` 仅由非折叠 `CS_BilateralBlur` `@0x4d619a` 与 `CS_UpdateHistory` `@0x4d6481` 消费）！
     - 三份 SR 瓦片缓冲（`SR_buf_B_0 [0x0876e6c0]` Opaque、`SR_buf_B_alpha` Alpha、`SR_buf_B_1 [0x0876e6d0]` Water）槽位完全错开：**`+0x00` 独占给 3 个 `FOLD_1D_4X` 消费者**，`+0x40` 与 `+0x60` 独占给非折叠 1D 消费者。
     - **关键坑点**：`108c1287` (`CS_Tiling_Clear`) 与 `581dab2c` (`CS_Tiling_Generate_Opaque`) 在同一派发中同时把 **`SR_buf_C [0x0876e6f8]`** 绑到另一 UAV 句柄并写入 `off=0x00/0x20`（由非折叠 `CS_SpatialFilter_Std` / `CS_SpatialFilter` 消费）。第 36 轮改写 `108c1287` / `581dab2c` 时**必须按独立 UAV 句柄区分，绝不能改动 `SR_buf_C` 对应句柄**！
   - **发现 5（`water_shading pass=1/2/8/11` 100% 锁定，且 `Water_buf_vol` 无需改动）**：
     - `pass=1` (`Water_buf_vol [0x07b99fe0]+0x00`) = `24126c14` (`CS_TransmissionVolumetrics_Tiled`，非折叠)
     - `pass=2` (`Water_buf_vol [0x07b99fe0]+0x20`) = `7099a57f` (`CS_TransmissionVolumetrics_Tiled_LocalLights`，非折叠)
     - `pass=8` (`SR_buf_B_1 [0x0876e6d0]+0x40`) = `3d3cf5bf` (`CS_TransmissionVolumetricsTemporal_Tiled`，非折叠)
     - **`pass=11` (`SR_buf_B_1 [0x0876e6d0]+0x00`) = `1f20c5a4` (`CS_Transmission_ce7846c1`，`FOLD_1D_4X`！)**
     - 因此 `Water_buf_vol [0x07b99fe0]` 及 `54aa526e`/`f5d10cde` **零折叠消费者，第 36 轮完全无需修改**！
   - **发现 6（ProjDecal 与 GI 精确生产者收敛）**：
     - `ProjDecal` 两份 64B 缓冲（Resolve 缓冲 `0x3da7e0000` 与 ReduceClassification 缓冲 `0x3da7f0000`）均**同时**由 `5cc27812` (`CS_ResetIndirectArgs`, `@0x39e5972`) 与 `d67829d2` (`CS_ProjDecalClassify`, `@0x39e5c8c`) 直接写入（`CS_Compact*Classification` `3ac23849`/`a622b89a` 均未运行，也不写 Resolve 参数缓冲）。
     - `GI_buf_C [0x0876a710]` 仅由 `70e2fecb` (`CS_ClearScreenTilesArgs`, `@0x3567a06`) 与 `6086e106` (`tiled_lighting:CS_MaterialTilesInitial`, `@0x35da4e6`) 写入（其余 3 个 `tiled_lighting` 派发不写 `GI_buf_C`），且 4 路线下 14 个其他 `CS_FinalGather_*` 排列均未触发。

4. **附带 D5-a（R2-10 前置采样）结论**：
   - `pso_create_calls_total` 在 RX 9070 4 路线全为 **`84,190 – 84,196`**（`stream = 81,501..81,507`，`compute = 2,689`；WARP 75s 加载态已达 `60,699`）→ 明确落入 **`Tier 3 (> 15,000: bg_prewarm_pool)`**！后续拆 R2-10 可跳过同步 `LoadPipeline` 试验（D5-b），直接规划后台预载线程池预热 `ID3D12PipelineLibrary1` 活跃集。

---

## 2. 受保护缓冲完整映射表（8 份受保护缓冲 / 17 个活跃槽位）

### 2.1 槽级完整映射表（全 4 路线聚合，`coast_walk + drive + city_walk + newgame`）

> 列说明：
> - **槽级消费者判定**：按设计 §3.3 仅看消费该槽的 CS 集合（`MODE_B_ALL_FOLDED` = 全部消费者均在已知 11 键内，无非折叠 1D 消费者共读该槽；`NO_FOLD_1D_ONLY` = 纯非折叠 1D 槽，保持不动）。
> - **第 36 轮建议实施模式**：结合离线 DXIL 生产者写入语义给出最终工程建议——非原子 `RawBufferStore` 走 **模式 B（原地写 `+0`，0 EXE 补丁）**；`AtomicAdd` 返回值兼作瓦片列表写索引的生产者走 **模式 A（`+0` 保留原子计数 `N`，`+16` 经 `AtomicMax` 写 `(ceil(N/4), 4, 1)`，消费点 `arg_offset += 16`）**。

| # | 缓冲 / 全局变量 / 样本 VA | 槽 `off` | 生产者 CS（键 + 名字 + UAV 范围 + caller RVA） | 受保护消费者（键 + 名字 + 类别 + caller RVA） | 非折叠 1D 消费者（键 + 名字 + caller RVA） | 4 路线总次数（消费 / 生产） | 槽级消费者分类 → 第 36 轮建议模式 |
|---:|---|---|---|---|---|---:|---|
| **1** | **Shadowmask Buf #1 (Denoise)**<br>`<dyn_or_heap>`, `cap=64KiB`<br>样本 `0x232b20000` | `0x00` | `7334bda1` `shadowmask:CS_SetShadowMaskIndirectArgs_c915f185`<br>`uav=[0x0..+32B]` `MAT` `caller=0x35d85e7`<br>*(DXIL: 非原子 1-thread `RawBufferStore` 句柄 `%47`)* | `6d233646` `shadowmask:CS_DenoiseShadowMaskLDSPacked_113e2add`<br>`OVER_65K` `caller=0x142ba62` | **无（0 个）** | 消费 `13,265`<br>生产 `37,352` | `MODE_B_ALL_FOLDED`<br>→ **模式 B 原地折叠**（`+0=(ceil(X/4),4,1)`, `+12=X`, **0 EXE 补丁**；将 `6d233646` 离线折叠 + 尾组早退） |
| **2** | **Shadowmask Buf #2 (Trace)**<br>`<dyn_or_heap>`, `cap=64KiB`<br>样本 `0x232b30000` | `0x00` | `7334bda1` `shadowmask:CS_SetShadowMaskIndirectArgs_c915f185`<br>`uav=[0x0..+32B]` `MAT` `caller=0x35d85e7`<br>*(DXIL: 非原子 1-thread `RawBufferStore` 句柄 `%73`)* | `6497e158` `shadowmask:CS_TraceShadowRays_Checkerboard_c568be8a`<br>`OVER_65K` `caller=0x1429f1e` | **无（0 个）** | 消费 `10,168`<br>生产 `37,352` | `MODE_B_ALL_FOLDED`<br>→ **模式 B 原地折叠**（`+0=(ceil(X/4),4,1)`, `+12=X`, **0 EXE 补丁**；将 `6497e158` 离线折叠 + 尾组早退） |
| **3** | **GI `GI_buf_C`**<br>`ptr@0x0876a710`, `cap=64KiB`<br>样本 `0x236a10000` | `0x00` | ① `70e2fecb` `indirect_diffuse_lighting:CS_ClearScreenTilesArgs_b55b1ccf` (`uav=[0x0..+64B]`, `caller=0x3567a06`)<br>② `6086e106` `tiled_lighting:CS_MaterialTilesInitial_62659891` (`uav=[0x0..+64B]`, `caller=0x35da4e6`; *DXIL: `AtomicAdd(off, wave_cnt)` 兼作瓦片列表索引*) | `ff325958` `indirect_diffuse_lighting:CS_FinalGather_0_1_1_0_a1d0fa7d`<br>`FOLD_1D_4X` `caller=0x356faaf` (`@0x0356faaa`) | **无（0 个）**<br>*(其余 14 个 `CS_FinalGather_*` 排列在 4 路线均未运行，第 36 轮可一并折叠)* | 消费 `13,919`<br>生产 `13,919` | `MODE_B_ALL_FOLDED`<br>→ **模式 A `+16` 双槽**（`+0` 保留原子瓦片计数 `N`，`+16` 经 `AtomicMax` 写 `(ceil(N/4),4,1)`；`0x0356faaa` `off: 0x00→0x10`） |
| | 同上 `GI_buf_C` | `0x20` | 同上 `70e2fecb` + `6086e106` | `f75c3d45` `indirect_diffuse_lighting:CS_FinalGather_1_1_1_0_a1d0fa7d`<br>`FOLD_1D_4X` `caller=0x356fc38` (`@0x0356fc33`) | **无（0 个）** | 消费 `13,919`<br>生产 `13,919` | `MODE_B_ALL_FOLDED`<br>→ **模式 A `+16` 双槽**（`0x0356fc33` `off: 0x20→0x30`） |
| **4** | **SR Opaque `SR_buf_B_0`**<br>`ptr@0x0876e6c0`, `cap=64KiB`<br>样本 `0x237400000` | `0x00` | ① `108c1287` `sr_tracing:CS_Tiling_Clear_0fd13247` (`uav=[0x0..+128B]`, `caller=0x358fba0`; *注意同时清 `SR_buf_C`，须仅改 `SR_buf_B` 句柄 `%68`*)<br>② `581dab2c` `sr_tracing:CS_Tiling_Generate_Opaque_fe0149af` (`uav=[0x0..+128B]`, `caller=0x35903c9`; *DXIL: `AtomicAdd(off=0, wave_cnt)` 兼作瓦片列表索引*) | `2b53ca68` `sr_denoising:CS_TemporalResolve2_Opaque_FrameStatistics_357e0818`<br>`FOLD_1D_4X` `caller=0x4d78e5` (`@0x004d78e0`) | **无（0 个）** | 消费 `13,919`<br>生产 `13,919` | `MODE_B_ALL_FOLDED`<br>→ **模式 A `+16` 双槽**（仅改 `SR_buf_B` UAV 句柄，不动 `SR_buf_C`；`+0` 留 `N`，`+16` 写 `(ceil(N/4),4,1)`；`0x004d78e0` `off: 0x00→0x10`） |
| | 同上 `SR_buf_B_0` | `0x40` | 同上 `108c1287` + `581dab2c` | **无** | `465a9275` (`CS_RayBudgeting_Cull_RayBinning`, `0x3590fbf`)、`959acb58` (`CS_GenerateRayBins`, `0x35934b9`)、`ad9b9601` (`CS_RayPrePass_Opaque_SSR`, `0x3592a2c`) | 各 `13,919` | `NO_FOLD_1D_ONLY`（原样不动） |
| | 同上 `SR_buf_B_0` | `0x60` | 同上 `108c1287` + `581dab2c` | **无** | `b53acd33` (`shader_binning_utils:CS_GenerateShaderBins_Tiled`, `0x326ea7d`) | `13,919` | `NO_FOLD_1D_ONLY`（原样不动） |
| **5** | **SR Alpha `SR_buf_B_alpha`**<br>`<dyn_or_heap>`, `cap=64KiB`<br>样本 `0x237430000` | `0x00` | ① `108c1287` `sr_tracing:CS_Tiling_Clear_0fd13247` (`uav=[0x0..+128B]`, `caller=0x358fb05`)<br>② `0d981141` `sr_tracing:CS_Tiling_Generate_Alpha_fe0149af` (`uav=[0x0..+128B]`, `caller=0x35903c9`; *DXIL: `AtomicAdd(off=0, wave_cnt)`*) | `751492ca` `sr_denoising:CS_TemporalResolve1_Alpha_68979fba`<br>`FOLD_1D_4X` `caller=0x4d78e5` (`@0x004d78e0`，与 Opaque 同调用点！) | **无（0 个）** | 消费 `13,919`<br>生产 `13,919` | `MODE_B_ALL_FOLDED`<br>→ **模式 A `+16` 双槽**（`0x004d78e0` 一处同时覆盖 Opaque 与 Alpha，`off: 0x00→0x10`！） |
| | 同上 `SR_buf_B_alpha` | `0x40` | 同上 `108c1287` + `0d981141` | **无** | `20cbd0db` (`CS_DeferredFallbacksAlpha_SkyProbe`, `0x35945f5`)、`465a9275` (`0x3590fbf`)、`6c8523d5` (`CS_RayBudgeting_Fill`, `0x3591537`)、`959acb58` (`0x35934b9`)、`f859d239` (`CS_RayPrePass_Alpha`, `0x3592a2c`) | 各 `13,919` | `NO_FOLD_1D_ONLY`（原样不动） |
| | 同上 `SR_buf_B_alpha` | `0x60` | 同上 `108c1287` + `0d981141` | **无** | `b53acd33` (`CS_GenerateShaderBins_Tiled`, `0x326ea7d`) | `13,919` | `NO_FOLD_1D_ONLY`（原样不动） |
| **6** | **SR Water `SR_buf_B_1`**<br>`ptr@0x0876e6d0`, `cap=64KiB`<br>样本 `0x237450000` *(3 路线有水：`coast`/`drive`/`city`)* | `0x00` | ① `108c1287` `sr_tracing:CS_Tiling_Clear_0fd13247` (`uav=[0x0..+128B]`, `caller=0x358fb05`)<br>② `1226dd44` `sr_tracing:CS_Tiling_Generate_Water_4daa67a3` (`uav=[0x0..+128B]`, `caller=0x35903c9`; *DXIL: `AtomicAdd(off=0, wave_cnt)`*) | `1f20c5a4` `water_shading:CS_Transmission_ce7846c1`<br>`FOLD_1D_4X` `caller=0x48774a` *(rgComputeContext 虚表 thunk ← `fn 0x02916230 @0x02916f02`, **`pass=11`**)* | **无（0 个）** | 消费 `5,916`<br>生产 `5,916` | `MODE_B_ALL_FOLDED`<br>→ **模式 A `+16` 双槽**（`fn 0x02916230 @0x02916f02` `pass=11` 传参 `off: 0x00→0x10`） |
| | 同上 `SR_buf_B_1` | `0x40` | 同上 `108c1287` + `1226dd44` | **无** | `0588a545` (`CS_RayPrePass_Water_SSR`, `0x3592a2c`)、**`3d3cf5bf` (`water_shading:CS_TransmissionVolumetricsTemporal_Tiled`, `0x48774a` ← `0x02916bdc` `pass=8`)**、`465a9275` (`0x3590fbf`)、**`47601715` (`sr_denoising:CS_TemporalResolve2_Water`, `0x4d7a10`)**、`4a10ffab` (`CS_DeferredFallbacksWater_SkyProbe`, `0x35945f5`)、`6c8523d5` (`0x3591537`)、`959acb58` (`0x35934b9`) | 各 `5,916` | `NO_FOLD_1D_ONLY`（原样不动；注：`pass=8` 与 `CS_TemporalResolve2_Water` 均安全位于 `+0x40`） |
| | 同上 `SR_buf_B_1` | `0x60` | 同上 `108c1287` + `1226dd44` | **无** | `b53acd33` (`CS_GenerateShaderBins_Tiled`, `0x326ea7d`) | `5,916` | `NO_FOLD_1D_ONLY`（原样不动） |
| **7** | **ProjDecal Resolve Buf**<br>`<dyn_or_heap>` (RG 池), `cap=64KiB`<br>样本 `0x3da7e0000` | `0x00` | ① `5cc27812` `vfx_proj_decal_vbuffer:CS_ResetIndirectArgs_ca2e1bb6` (`uav=[0x0..+64B]`, `caller=0x39e5972`)<br>② `d67829d2` `vfx_proj_decal_vbuffer:CS_ProjDecalClassify_29b8afa1` (`uav=[0x0..+64B]`, `caller=0x39e5c8c`; *DXIL: `AtomicAdd(off, 1)` 双句柄同时写 #7 与 #8*) | `489fa603` `vfx_proj_decal_vbuffer:CS_ProjDecalResolve_Scalarized_466256e5`<br>`OVER_65K` `caller=0x151022f` (`@0x0151022a`) | **无（0 个）** | 消费 `13,919`<br>生产 `13,919` | `MODE_B_ALL_FOLDED`<br>→ **模式 A `+16` 双槽**（`+0` 留精确 `N`，`+16` 写 `(ceil(N/4),4,1)`；将 `489fa603` 离线折叠 + 尾组早退，`0x0151022a` `off: 0x00→0x10`） |
| | 同上 ProjDecal Resolve Buf | `0x20` | 同上 `5cc27812` + `d67829d2` | `40b353b4` `vfx_proj_decal_vbuffer:CS_ProjDecalResolve_Vectorized_466256e5`<br>`OVER_65K` `caller=0x1510558` (`@0x01510553`) | **无（0 个）** | 消费 `13,919`<br>生产 `13,919` | `MODE_B_ALL_FOLDED`<br>→ **模式 A `+16` 双槽**（将 `40b353b4` 离线折叠 + 尾组早退，`0x01510553` `off: 0x20→0x30`） |
| **8** | **ProjDecal Reduce Buf**<br>`<dyn_or_heap>` (RG 池), `cap=64KiB`<br>样本 `0x3da7f0000` | `0x00` | 同上 `5cc27812` (`caller=0x39e5972`) + `d67829d2` (`caller=0x39e5c8c`) | `4998aad0` `vfx_proj_decal_vbuffer:CS_ProjDecalReduceClassification_Scalarized_98508564`<br>`FOLD_1D_4X` `caller=0x39e5f98` (`@0x039e5f93`) | **无（0 个）** | 消费 `13,919`<br>生产 `13,919` | `MODE_B_ALL_FOLDED`<br>→ **模式 A `+16` 双槽**（`0x039e5f93` `off: 0x00→0x10`） |
| | 同上 ProjDecal Reduce Buf | `0x20` | 同上 `5cc27812` + `d67829d2` | `4e13aa94` `vfx_proj_decal_vbuffer:CS_ProjDecalReduceClassification_Vectorized_98508564`<br>`FOLD_1D_4X` `caller=0x39e6208` (`@0x039e6203`) | **无（0 个）** | 消费 `13,919`<br>生产 `13,919` | `MODE_B_ALL_FOLDED`<br>→ **模式 A `+16` 双槽**（`0x039e6203` `off: 0x20→0x30`） |

### 2.2 第 36 轮离线改写工作量精简盘点（基于本表锁定）

与设计 §3.2 相比，D3 实测大幅收敛了第 36 轮的改造范围：
- **需离线改写的生产者 CS 仅 `9` 个**（而非覆盖 `Water_buf_vol` 与 `SR_buf_A`）：
  1. `7334bda1` (`CS_SetShadowMaskIndirectArgs`) — 非原子 1-thread 模式 B 原地折叠（2 处 `RawBufferStore` 改写 `(ceil(X/4), 4, 1)` 与 `+12 = X`）
  2. `70e2fecb` (`CS_ClearScreenTilesArgs`) + `6086e106` (`CS_MaterialTilesInitial`) — GI 模式 A `+16`（`AtomicMax`）
  3. `108c1287` (`CS_Tiling_Clear`，仅改 `SR_buf_B` 句柄 `%68`，**绝不改 `SR_buf_C` 句柄 `%82`**) + `581dab2c` (`Generate_Opaque`) + `0d981141` (`Generate_Alpha`) + `1226dd44` (`Generate_Water`) — SR+Water 模式 A `+16`（`AtomicMax`）
  4. `5cc27812` (`CS_ResetIndirectArgs`) + `d67829d2` (`CS_ProjDecalClassify`) — ProjDecal 模式 A `+16`（`AtomicMax`）
- **需离线折叠 + 注入尾组早退（`if (linear_gid >= N) return;`）的消费者 CS 共 `11` 个**（原有 7 个 `fold_1d_4x` 补尾组早退 + 原有 4 个硬编码 `over_65k_content` 新增 2D 折叠与尾组早退；另可将同族未运行的 14 个 `CS_FinalGather_*` 变体一并折叠以防设置切换）。
- **需修改 `arg_offset` 常量的 EXE 调用点仅 `8` 处**（Shadowmask `0` 处；GI `0x0356faaa`/`0x0356fc33` `2` 处；SR Opaque+Alpha `0x004d78e0` 共用 `1` 处；Water `0x02916f02` `1` 处；ProjDecal `0x039e5f93`/`0x039e6203`/`0x0151022a`/`0x01510553` `4` 处；**直接 `Dispatch` 补丁 `0` 处**）。

### 2.3 与 `FROZEN_BRIDGES_PLAN.md` §3.2 逐项差异对照

| 子系统 | `FROZEN_BRIDGES_PLAN.md` §3.2 静态预期 | 本轮 D3 真卡实测 + DXIL 核查结果 | 差异影响 |
|---|---|---|---|
| **Shadowmask** | 单缓冲 `[0x08769d80]`（6×32B 槽），生产者为 `fn 0x0327ace0` `@0x0327b69b`（`225f079e` + `7334bda1` + `35c62536`），2 个受保护消费者与 13 个未折叠消费者混用 6 槽 | **2 份独立 32B 缓冲**（`0x232b20000`、`0x232b30000`），唯一生产者 **`7334bda1` `@0x35d85e7`**；消费者分别为 `6d233646` `@0x142ba62` 与 `6497e158` `@0x1429f1e`；**`225f079e` 与其余 13 个消费者全 4 路线 `0` 次运行**；`0x327b8b0` 实为 `scattering_transmittance_system:CS_IndirectApplyDiffusionInScattering_HeatHaze` | **重大纠偏**：Shadowmask 无需模式 A 与 EXE 补丁，可直接走纯模式 B；避免改错 `0x0327ace0`！ |
| **SR Tracing / Denoising** | 认为 `2b53ca68` 消费 `SR_buf_A [0x0876e778]`（`0x004d6195`/`0x004d647c`），`751492ca` 消费 `SR_buf_B` 且与十余个非折叠 1D 消费者同槽冲突 | `2b53ca68` 实消费 **`SR_buf_B_0 [0x0876e6c0] + 0x00`**（`@0x004d78e0`），它反而是 `SR_buf_A` 的生产者；`751492ca` 消费 **`SR_buf_B_alpha + 0x00`**（同点 `@0x004d78e0`）；非折叠消费者全部在 **`+0x40` / `+0x60`**；`108c1287` 与 `581dab2c` 还共写 `SR_buf_C [0x0876e6f8]` | **重大纠偏**：`SR_buf_A` 零改动；`0x004d78e0` 单点同时覆盖 Opaque/Alpha；必须保护 `SR_buf_C` UAV 句柄不被误改！ |
| **Water Shading** | 已知 4 处 `EI`（`pass=1/2` 读 `Water_buf_vol`，`pass=8/11` 读 `SR_buf_B[1]`），待 D3 确认 `CS_Transmission_ce7846c1` 落于哪一 pass 及动态点 `0x02916c38` 是否走直接派发 | **100% 锁定**：`pass=1`=`24126c14`、`pass=2`=`7099a57f`（均非折叠）；`pass=8`=`3d3cf5bf`（`SR_buf_B_1+0x40`，非折叠）；**`pass=11`=`1f20c5a4` (`CS_Transmission_ce7846c1`，`SR_buf_B_1+0x00`)**；动态点 `direct_dispatch_fold_hits = 0` | **重大化简**：`Water_buf_vol` 与 `54aa526e`/`f5d10cde` 零改动；直接派发 `0` 处补丁！ |
| **Indirect Diffuse GI** | `GI_buf_C [0x0876a710]` 由 `70e2fecb` + 4 处 `tiled_lighting` 派发写入，2 折叠 vs 14 变体混用 | 仅 `70e2fecb` (`@0x3567a06`) 与 **`6086e106` (`CS_MaterialTilesInitial`, `@0x35da4e6`)** 写入 `GI_buf_C`；4 路线仅 `ff325958` (`+0x00`) 与 `f75c3d45` (`+0x20`) 运行；`6086e106` 为波前 `AtomicAdd` 追加索引 | **细节锁定**：仅改 `70e2fecb` + `6086e106`，用 `AtomicMax` 写 `+16`（兼容 `wave_cnt > 1`）。 |
| **ProjDecal VBuffer** | 认为 `ProjDecal_buf_B` 由 `ReduceClassification` / `CS_Compact*Classification` (`3ac23849`/`a622b89a`) 写入，无非折叠冲突可原地改写 | **两份 64B 缓冲均直接由 `5cc27812` (`@0x39e5972`) 与 `d67829d2` (`@0x39e5c8c`) 双句柄同时写入**（`CS_Compact*` 未运行）；因 `d67829d2` 用 `AtomicAdd` 返回值写瓦片列表索引，改用模式 A `+16` 双槽更安全 | **重大纠偏**：不改 `ReduceClassification` 写逻辑，仅改 `5cc27812` + `d67829d2` 并对 4 处消费点 `off += 16`。 |

---

## 3. 全部其余计算 `ExecuteIndirect` 缓冲全量登记（零遗漏）

全 4 路线观察到的计算 `ExecuteIndirect` 缓冲总数分别为：`coast_walk = 49`、`drive = 48`、`city_walk = 48`、`newgame = 41`（全部缓冲 **100% 均有至少 1 个观察到的 UAV 生产者**，`0` 份无生产者缓冲）。除 §2 已详列的 8 份受保护缓冲外，其余全部非受保护计算 EI 缓冲归并如下（均为 `NO_FOLD_1D_ONLY`，无需折叠，**全部保持原样**）：

| 组 # | 所属子系统 / 全局变量 / 样本 VA | 出现路线 | 槽数 / 范围 | 主要 UAV 生产者 CS | 主要消费 CS（均为 `OTHER_1D`，`guard = 0`） | 4 路线总消费次数 |
|---:|---|---|---:|---|---|---:|
| **9** | **BIG0 瞬态环** (`exe_bss@0x075df0e8`, `cap=238.3MiB`, `r0=1`) `0x203690000` | 全 4 路线 | 动态环 `63k–84k` 偏移 | 113–125 个 CS（含 `CS_ComputeImposterTransform`、`GpuParticleUpdate`、`smh_*`、`InstanceCulling`） | `meshlet_culling` 8 个 CS（`CS_BatchCullInitArgs`、`CS_BatchCullMeshlets*`、`CS_BatchCullPreSkinnedMeshlets*`、`CS_BatchCullBatchCSMeshlets`） | `1,346,424` |
| **10** | **DepthOfField + HeatHaze** `0x231ba0000` (`128B`) | 全 4 路线 | `3` 槽 (`0x00/0x40/0x60`) | `33a21b55`、`80497c4d`、`08b22a65` (`DepthOfField`, `0x28e9ae7`) | `+0x00` `CS_MainBlur`、`+0x40` `CS_PrefilterBoundaryColor`、`+0x60` `scattering_transmittance_system:CS_IndirectApplyDiffusionInScattering_HeatHaze` (`0x327b8b0`) | `41,757` |
| **11–15** | **Lens Flares（5 份 32B 链式缓冲）** `0x231c00000..0x231c40000` | 全 4 路线 | 各 `1` 槽 (`0x00`) | `7e6c7c21` (`Reset`) + `d93795d0`/`75409944`/`1e3505a4`/`419462ab`/`3e127c92` | `CS_ScanMip3/2/1/0`、`CS_CellGridBinning` (`0x28f505e`) | `69,595` |
| **16** | **Hair Resolve** `0x231f30000` (`256B`) | 全 4 路线 | `8` 槽 (`0x00..0xe0`) | `b7ada2a1` (`CS_HairTileArgSetup`, `0x14a1753`) | `hair_resolve:CS_ResolveToGBufferTiled_0..7` (`0x14a19b2`) | `92,624` |
| **17–18** | **Subsurface Scatter（2 份 32B 缓冲）** `0x232d00000` / `0x232d10000` | 全 4 路线 | 各 `1` 槽 (`0x00`) | `54827084` (`CS_SetMaterialTileIndirectArgs`, `0x25ec237`/`0x25eccc3`) | `CS_SSSPrefilterHalf_MaterialTiles` (`0x25ec869`)、`CS_SSSDilateHalf_MipMaps` (`0x25ed0e2`) | `27,852` |
| **19–20** | **Indirect Light Probes（2 份缓冲）** `0x236760000` (`768B`) / `0x236770000` (`192B`) | 全 4 路线 | `22` 槽 + `6` 槽 | `indirect_light_probes:CS_*Generate*Args` 等 `10 + 6` 个 CS | `indirect_light_probes` 29 个 CS（`SpatialFilter`、`Shade`、`ShadowTrace`、`IntegrateIrradianceSH`、`Schedule` 等） | `528,962` |
| **21** | **GI `GI_buf_A`** (`ptr@0x0876a660`) `0x236a20000` (`32B`) | 全 4 路线 | `1` 槽 (`0x00`) | `e54fe68e` (`CS_ClearRayBins`) + `1f8aa4fa` (`CS_GenerateRayBinOffsets`) | `cedd4718` (`CS_ScreenProbes_TraceRays_RayBinning_BVH_Mixed_ShaderBinning_WithFar`, `0x356bc6d`) | `13,919` |
| **22** | **GI `GI_buf_B`** (`ptr@0x0876a6d0`) `0x236a90000` (`11,584B`) | 全 4 路线 | `105–138` 槽 (`0x20..0x2d20`) | `576d10e9` (`CS_ClearShaderBins`) + `919fa8da` (`CS_GenerateShaderBinOffsets`) | `100+` 个材质 `CS_RaytracingResolve` (`0x356c5d8`) + `de07b70d` (`CS_DummyResolve`) + `+0x2d20` `e82c01af` (`CS_ScreenProbe_RayMiss`, `0x356c74d`) | ~`1.8M` |
| **23** | **ILP / SR Shader-Bin Resolve 池（5 份 11.5KiB 缓冲）** `0x23664/6a/70/bb/ff0000` | 全 4 路线 | 各 `64–139` 槽 | `576d10e9` + `919fa8da` (`shader_binning_utils`) | `419` 个材质 `CS_RaytracingResolve` + `CS_DummyResolve` (`0x3576137`/`0x357c10b`/`0x3582f55`/`0x35950f6`) + `e0780d94` (`CS_ResolveScreenSpace`) + `d923ed25` (`CS_RayMiss`) | ~`8.0M` |
| **24** | **SR Raytrace VBuffer / Shadows** `0x236b00000` (`32B`) | 全 4 路线 | `1` 槽 (`0x00`) | `5578d342` (`CS_ClearRayBins`) + `4e1ca445` (`CS_GenerateRayBinOffsets`) + `751492ca` + `47601715` | `c9ba3fca` (`CS_RaytraceVBuffer_*`, `0x3593f51`)、`87151e32` (`CS_RaytraceShadows_Mixed`, `0x35994db`) | `53,834` |
| **25** | **SR `SR_buf_C`** (`ptr@0x0876e6f8`) `0x237410000` (`128B`) | 全 4 路线 | `2` 槽 (`0x00/0x20`) | **`108c1287` (`CS_Tiling_Clear`) + `581dab2c` (`CS_Tiling_Generate_Opaque`)** *(与 `SR_buf_B_0` 共用生产者，须按独立 UAV 句柄隔离)* | `+0x00` `b5b78caf` (`CS_SpatialFilter_Std`, `0x3597c22`)、`+0x20` `c2e2f346` (`CS_SpatialFilter`, `0x3597c22`) | `27,838` |
| **26** | **SR `SR_buf_A`** (`ptr@0x0876e778`) `0x237470000` (`32B`) | 全 4 路线 | `1` 槽 (`0x00`) | `4802b393` (`CS_BilateralBlurTilingClear`, `0x4d67f5`) + **`2b53ca68` (`CS_TemporalResolve2_Opaque_FrameStatistics`, `ind=13,919`)** | `79c4fc6d` (`CS_BilateralBlur`, `0x4d619a`)、`cf641f46` (`CS_UpdateHistory`, `0x4d6481`) | `27,838` |
| **27** | **Cascade Shadows + RT Distant Shadows** `0x237640000` | 全 4 路线 | `22` 槽 (`0x00..0x2a0`) | `280c82ef` (`CS_MinMaxDilate1x1`) 等 35 个 CS | `cascadeshadows_rendering` 18 个 CS (`0x1116e8d`) + `rtdirectionalshadows` 4 个 CS (`0x15cd453`) | `220,924` |
| **28** | **Water `Water_buf_vol`** (`ptr@0x07b99fe0`) `0x3d8a40000` (`64B`) | `coast`/`drive`/`city` | `2` 槽 (`0x00/0x20`) | `54aa526e` (`CS_TransmissionVolumetrics_ClearTiles`) + `f5d10cde` (`GenerateTiles`) | `+0x00` `24126c14` (`pass=1`, `Tiled`)、`+0x20` `7099a57f` (`pass=2`, `Tiled_LocalLights`) | `11,832` |
| **29** | **Water Underwater Mask `Water_uw_mask_A`** (`ptr@0x076b4840`) `0x3d8bd0000` (`192B`) | `coast`/`drive`/`city` | `6` 槽 (`0x00..0xa0`) | `90b28087` (`ResetClassification`) + `05a07f25` (`ClassifyTilesOptimised_v2`) | `water_underwater_mask` 6 个 CS (`0x291d287`) | `35,496` |
| **30** | **ShallowWaterSim（2 份 32B）** `0x3d89d0000`/`0x3d8a00000` | `coast`/`drive`/`city` | 各 `1` 槽 (`0x00`) | `c49788cc` + `99798a66` (`ShallowWaterSim`) | `111f207c` (`CS_Sweep`) + `7fcde183` (`CS_ComputeTimestep`) | `40,334` |
| **31** | **Water Micro Geom（2 份）** `0x3d8a90000`/`0x3d8aa0000` | `coast`/`drive`/`city` | 各 `1` 槽 | `c26bd1da` + `b19b0c1c` (+ `df7e0b51`) | `df7e0b51` (`CullWaterPatches`)、`4cd07e43` (`ExecuteWaterPatchWritingJobs`) | `11,627` |
| **32** | **TrailMap Compute** `0x237610000` (`64B`) | `coast_walk` | `2` 槽 (`0x00/0x20`) | `ec176a2a` + `85864cc3` + `275ba1b7` | `80367fe7`、`8212c18d`、`3da37065` | `7,479` |
| **33** | **GPU Particles（3 份 16KiB）** `0x3d9fb/fc/fd0000` | 全 4 路线 | `35–97` 槽 | `2431bbe7`、`e220f118`、`36690055` | `GpuParticleUpdate` (2)、`GpuParticleEmit` (5)、`GpuParticleCollision` (2) | `897,415` |
| **34** | **PTX PreRender（3 份）** `0x3da07/08/090000` | 全 4 路线 | `1` + `43–97` + `180` 槽 | `279b577b`、`62a94d36` | `ptx_prerender` 8 个 CS | `941,561` |
| **35** | **Ambient Map** `0x3da260000` (`64B`) | 全 4 路线 | `2` 槽 (`0x00/0x20`) | `6b0729fb` + `f528a111` | `1adb3354` (`Classified32`)、`d1dcf91b` (`Classified16`) | `27,838` |
| **36** | **Scattering / Transmittance（3 份）** `0x3da2d/30/310000` | 全 4 路线 | `2 + 32 + 32` 槽 | `8bbe6eba` + `82211dca` + `89b325ec` + `fdb7312e` | `CS_ReconstructRaymarchClassified*` (2)、`CS_Gather_Classified_0..31` (32)、`CS_GatherRaymarchedLocalLightsClassified0..31` (32) | `918,654` |
| **37** | **VFX TriangleClip** `0x3dad40000` (`32B`) | 全 4 路线 | `1` 槽 (`0x00`) | `50cf2832` (`CS_DefragHeap_ComputeRelocations`, `0x2495f7d`) | `39451eff` (`CS_RelocateVfxStartIndexLocation`, `0x2496802`) | `13,919` |

---

## 4. `KNOWN_11` 现有 `eiguard` 每键触发频次与 `UNLISTED` 621 键全量分类

### 4.1 已知 11 键逐路线触发明细

> **分母说明**：`diag_r204_audit` 的 `3d_frames` 从首次出现计算 EI 起计数（读档路线含约 2,000 帧加载/淡入过渡）；下表同时给出**活跃 3D 世界帧**分母（`coast=3,207`、`drive=3,331`、`city=3,502`、`newgame=3,879`，合计 `13,919` 帧）与原始日志 `avg_guard/f`（除以全部 EI 帧）。可见在 3D 世界稳态下，总 `eiguard` 为 **`10.00 – 10.21 次/帧`**（`max = 11`；`newgame` 无水面为 `10.00/f`），与 R23 历史口径 `10.00/f`（城）/ `9.82/f`（车）一致。

| 键（前 8 hex） | 类别 | 着色器名 | 对应 `(缓冲, 槽 off)` | `coast_walk` (`3,207f`) | `drive` (`3,331f`) | `city_walk` (`3,502f`) | `newgame` (`3,879f`) | 4 路线合计 |
|---|---|---|---|---:|---:|---:|---:|---:|
| `ff325958` | `FOLD_1D_4X` | `indirect_diffuse_lighting:CS_FinalGather_0_1_1_0_a1d0fa7d` | `GI_buf_C + 0x00` | 3,207 (`1.00/f`) | 3,331 (`1.00/f`) | 3,502 (`1.00/f`) | 3,879 (`1.00/f`) | **13,919** |
| `f75c3d45` | `FOLD_1D_4X` | `indirect_diffuse_lighting:CS_FinalGather_1_1_1_0_a1d0fa7d` | `GI_buf_C + 0x20` | 3,207 (`1.00/f`) | 3,331 (`1.00/f`) | 3,502 (`1.00/f`) | 3,879 (`1.00/f`) | **13,919** |
| `2b53ca68` | `FOLD_1D_4X` | `sr_denoising:CS_TemporalResolve2_Opaque_FrameStatistics_357e0818` | `SR_buf_B_0 + 0x00` | 3,207 (`1.00/f`) | 3,331 (`1.00/f`) | 3,502 (`1.00/f`) | 3,879 (`1.00/f`) | **13,919** |
| `751492ca` | `FOLD_1D_4X` | `sr_denoising:CS_TemporalResolve1_Alpha_68979fba` | `SR_buf_B_alpha + 0x00` | 3,207 (`1.00/f`) | 3,331 (`1.00/f`) | 3,502 (`1.00/f`) | 3,879 (`1.00/f`) | **13,919** |
| `4998aad0` | `FOLD_1D_4X` | `vfx_proj_decal_vbuffer:CS_ProjDecalReduceClassification_Scalarized_98508564` | `ProjDecal_Reduce + 0x00` | 3,207 (`1.00/f`) | 3,331 (`1.00/f`) | 3,502 (`1.00/f`) | 3,879 (`1.00/f`) | **13,919** |
| `4e13aa94` | `FOLD_1D_4X` | `vfx_proj_decal_vbuffer:CS_ProjDecalReduceClassification_Vectorized_98508564` | `ProjDecal_Reduce + 0x20` | 3,207 (`1.00/f`) | 3,331 (`1.00/f`) | 3,502 (`1.00/f`) | 3,879 (`1.00/f`) | **13,919** |
| `1f20c5a4` | `FOLD_1D_4X` | `water_shading:CS_Transmission_ce7846c1` | `SR_buf_B_1 + 0x00` | 3,207 (`1.00/f`) | 2,010 (`0.60/f`) | 699 (`0.20/f`) | 0 (`0.00/f`) | **5,916** |
| `489fa603` | `OVER_65K` | `vfx_proj_decal_vbuffer:CS_ProjDecalResolve_Scalarized_466256e5` | `ProjDecal_Resolve + 0x00` | 3,207 (`1.00/f`) | 3,331 (`1.00/f`) | 3,502 (`1.00/f`) | 3,879 (`1.00/f`) | **13,919** |
| `40b353b4` | `OVER_65K` | `vfx_proj_decal_vbuffer:CS_ProjDecalResolve_Vectorized_466256e5` | `ProjDecal_Resolve + 0x20` | 3,207 (`1.00/f`) | 3,331 (`1.00/f`) | 3,502 (`1.00/f`) | 3,879 (`1.00/f`) | **13,919** |
| `6d233646` | `OVER_65K` | `shadowmask:CS_DenoiseShadowMaskLDSPacked_113e2add` | `Shadowmask_Denoise + 0x00` | 3,207 (`1.00/f`) | 2,677 (`0.80/f`) | 3,502 (`1.00/f`) | 3,879 (`1.00/f`) | **13,265** |
| `6497e158` | `OVER_65K` | `shadowmask:CS_TraceShadowRays_Checkerboard_c568be8a` | `Shadowmask_Trace + 0x00` | 671 (`0.21/f`) | 2,677 (`0.80/f`) | 2,941 (`0.84/f`) | 3,879 (`1.00/f`) | **10,168** |
| **合计** | **11 键** | — | 8 缓冲 / 11 槽 | **32,741** (`10.21/f`, 原始 `5.64/f`, max `11`) | **34,012** (`10.21/f`, 原始 `6.45/f`, max `11`) | **35,158** (`10.04/f`, 原始 `6.51/f`, max `11`) | **38,790** (`10.00/f`, 原始 `10.00/f`, max `10`) | **140,701** |

### 4.2 `UNLISTED` 621 个计算 EI 键全量家族直方图

全部 4 路线逐键原始 `CS_HIST UNLISTED` 行均完整留档于各路线 `build/runs/r35_d3/<route>/gta6_native.log`；去重汇总如下：

- **材质 `CS_RaytracingResolve` 家族**：`154` 个材质着色器族、**`419`** 个唯一 CS 键、合计 **`9,640,923`** 次调用（读取 GI/ILP/SR 的 Shader-Binning 间接参数槽，单材质 bin 组数远低于 65,535）。
- **非材质计算家族（`24` 个家族、合计 `202` 个唯一 CS 键、`5,748,851` 次调用）**：
  - `meshlet_culling` (`8` CS, `1,346,424`)、`ptx_prerender` (`8` CS, `941,561`)、`scattering_transmittance_system` (`67` CS, `932,573`)、`GpuParticleUpdate` (`2` CS, `730,714`)、`indirect_light_probes` (`29` CS, `528,962`)、`sr_tracing` (`12` CS, `262,274`)、`cascadeshadows_rendering` (`18` CS, `180,756`)、`shader_binning_utils` (`4` CS, `156,938`)、`GpuParticleCollision` (`2` CS, `119,622`)、`hair_resolve` (`8` CS, `92,624`)、`lens_flares` (`5` CS, `69,595`)、`sr_denoising` (`5` CS, `61,592`)、`GpuParticleEmit` (`5` CS, `47,079`)、`ShallowWaterSim` (`2` CS, `40,334`)、`rtdirectionalshadows` (`4` CS, `40,168`)、`water_underwater_mask` (`6` CS, `35,496`)、`subsurfacescatter` (`2` CS, `27,852`)、`ambient_map` (`2` CS, `27,838`)、`DepthOfField` (`2` CS, `27,838`)、`indirect_diffuse_lighting` (`2` CS, `27,838`)、`water_shading` (`3` CS, `17,748`)、`vfx_triangleClip` (`1` CS, `13,919`)、`water_micro_geom_renderer` (`2` CS, `11,627`)、`trailmapCompute` (`3` CS, `7,479`)。
  - **校验**：`140,701 (KNOWN_11) + 9,640,923 (RT Resolve) + 5,748,851 (24 非材质族) = 15,530,475`（与 4 路线 `total_comp_ei` 之和 `15,530,475` 严丝合缝！）。

---

## 5. 各趟运行日志路径、`[D3_R204_AUDIT]` 汇总与 D5-a 档位判定

| 跑测（目录） | 隐藏桌面 & 体检（PRE / POST） | 日志路径 | `total_comp_ei` (`r0=0` / `r0=1`) | `total_eiguard` (`max/f`) | `unique_ei_bufs` / `cs` (`known`/`unlisted`) | `direct_fold` | **D5-a `pso_create_calls_total`**（`stream` / `compute` → 档位） |
|---|---|---|---|---:|---:|---:|---|
| **WARP 75s Debug+GBV** (`warp_gate`) | `WinSta0\gta6-bench` (`pid=28804`)；`ExitCode=0`, `d3d12_errors=0`, `EI_INVALID=0` | [gta6_native.log](build/runs/r35_d3/warp_gate/gta6_native.log) | `0` (`0` / `0`, 加载态 `Frame #2040`) | `0` (`0`) | `0` / `0` (`0`/`0`) | `0` (`any_yz=0`) | `60,699` (`58,010` / `2,689`) → **Tier 3** |
| **RX 9070 `coast_walk`** | `WinSta0\gta6-bench` (`pid=5908`)；PRE/POST `0.01 / 0.01 ms PASS`；`d3d12_errors=0` | [gta6_native.log](build/runs/r35_d3/coast_walk/gta6_native.log) | `3,392,984` (`3,075,689` / `317,295`) | `32,741` (`11`) | `49` / `532` (`11`/`521`) | `0` (`any_yz=0`) | **`84,190`** (`81,501` / `2,689`) → **Tier 3 (`>15,000: bg_prewarm_pool`)** |
| **RX 9070 `drive`** | `WinSta0\gta6-bench` (`pid=25652`)；PRE/POST `0.01 / 0.01 ms PASS`；`d3d12_errors=0` | [gta6_native.log](build/runs/r35_d3/drive/gta6_native.log) | `4,305,294` (`3,979,008` / `326,286`) | `34,012` (`11`) | `48` / `542` (`11`/`531`) | `0` (`any_yz=0`) | **`84,193`** (`81,504` / `2,689`) → **Tier 3 (`>15,000: bg_prewarm_pool`)** |
| **RX 9070 `city_walk`** | `WinSta0\gta6-bench` (`pid=8156`)；PRE/POST `0.01 / 0.01 ms PASS`；`d3d12_errors=0` | [gta6_native.log](build/runs/r35_d3/city_walk/gta6_native.log) | `3,732,020` (`3,362,831` / `369,189`) | `35,158` (`11`) | `48` / `565` (`11`/`554`) | `0` (`any_yz=0`) | **`84,190`** (`81,501` / `2,689`) → **Tier 3 (`>15,000: bg_prewarm_pool`)** |
| **RX 9070 `newgame`** | `WinSta0\gta6-bench` (`pid=13880`)；PRE/POST `0.01 / 0.01 ms PASS`；`d3d12_errors=0` | [gta6_native.log](build/runs/r35_d3/newgame/gta6_native.log) | `4,100,177` (`3,844,292` / `255,885`) | `38,790` (`10`) | `41` / `447` (`10`/`437`) | `0` (`any_yz=0`) | **`84,196`** (`81,507` / `2,689`) → **Tier 3 (`>15,000: bg_prewarm_pool`)** |

- **运行时搬运指标（全部 4 条 RX 9070 路线稳态一致）**：`upring = 0.0M (w=0/wt=0)`、`big0_cp = (0.00M/f, 0fl)`、`reup = (0/0.0ms)`、`dc = (0/0.0ms)`、`nat_desc = (0,0,unres=0)`、`fb = 0`、`spare_fail = 0/0/0`、`img_gpd_skip = 0`、`fg_fresh_pso = (0/0/0)`。
- **审计开启态（`GTA6_DIAG_R204_AUDIT=1`）4 路线稳态帧耗时（仅供记录，非默认关闭态性能基线）**：
  - `coast_walk`（`t_settle=2..32s`, `1,903f`）：均值 `15.76 ms (63.44 fps)`，1% low `20.24 ms (49.40 fps)`，`>33.3 ms = 0`（max `24.68 ms`）
  - `drive`（`t_settle=15..45s`, `1,385f`）：均值 `21.66 ms (46.17 fps)`，1% low `29.34 ms (34.09 fps)`，`>33.3 ms = 4`（max `36.53 ms`）
  - `city_walk`（`t_settle=2..32s`, `1,645f`）：均值 `18.23 ms (54.85 fps)`，1% low `26.91 ms (37.17 fps)`，`>33.3 ms = 0`（max `29.43 ms`）
  - `newgame`（`t_anc=15..50s`, `2,469f`）：均值 `14.18 ms (70.54 fps)`，1% low `25.65 ms (38.98 fps)`，`>33.3 ms = 0`（max `31.53 ms`）
- **固定回归帧 `t51.0s`（"是为了我妈才偷的"）核验**（[out_f14415_t51.0s.png](build/runs/r35_d3/newgame/captures/out_f14415_t51.0s.png)，`2560×1440`）：人工目检清晰无异常、`magenta = 0`，vs R34（`out_f14848_t51.0s.png`）`MAE = 2.76 / med = 1.00 / p99 = 19.00 / PSNR = 33.82 dB`，vs Xbox 实机 `MAE = 4.67 / med = 2.00 / p99 = 60.00 / PSNR = 25.32 dB`（零画面回归）。
