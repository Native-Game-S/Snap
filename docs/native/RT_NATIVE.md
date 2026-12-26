# 原生光追路线与 GI 架构设计（`RT_NATIVE.md`）

> **当前状态**：**已完成 Series X 配置（GI 中档 + 光追阴影关）完整架构设计与反汇编取证（`tag: pre-native-rt-gi`）**；在静态/动态网格几何输入处定位到 Xbox 专有格式边界（`IndexFormat = 53` meshlet 压缩索引、`VertexFormat = 16` `-32B` 头量化顶点与 `core_bvh4.rpf` 流送 `Rehydrate`），已按规则记入 [OPEN_ISSUES.md](docs/native/OPEN_ISSUES.md) **`OI-016`** 待定夺离线转换方案后实施。当前运行态仍保持 `raytracing = off`（`NATIVE_RT_IMPLEMENTED = false`）。
>
> **目标配置（对齐 Xbox Series X）**：**光追全局光照（GI）中档，光追阴影关闭，镜面反射保持 SSR**。只实现 GI 所需部分；**0 运行时 Xbox BVH 格式翻译、0 `resolve_gpu_va` / `MAP` 地址映射表、0 运行时 hook、0 环境光/曝光/常量造假调亮**。

---

## 一、历史基线与保留/删除边界

- **历史快照标签**：
  - `pre-rt-off`（`9febbc3`）：删除 `SLOT_MEMORY (t254)` / `SLOT_FAULTS (u253)` 页表桥前的历史快照；
  - `pre-native-rt-gi`（`11ecd1a`）：本轮原生光追 GI 设计与实施前基线标签。
- **已永久删除且不再恢复的运行时翻译桥**：
  1. [mem_support.rs](runtime/native/src/mem_support.rs) 中的 `SLOT_MEMORY (t254)` 64 KiB 页目录、`SLOT_FAULTS (u253)` GPU 缺页回读与 `ImmediateDma` 补页映射器；
  2. [descriptors.rs](runtime/native/src/descriptors.rs) 中的 `MEMORY_COPY_SLOTS = 4,096` 描述符槽位；
  3. [gfx10_dxil/src/emit/intersect.rs](tools/shader_compiler/gfx10_dxil/src/emit/intersect.rs) 中的着色器软件模拟 Xbox RDNA2 Box4/Tri4 节点求交（终态严禁使用，由离线提升为原生 SM 6.5+ DXIL `RayQuery` 取代）。
- **已就位的原生光追骨架**：
  1. [dxr.rs](runtime/native/src/dxr.rs)：原生 `ID3D12Device5::GetRaytracingAccelerationStructurePrebuildInfo`（WARP 与 RX 9070 均实测支持 DXR Tier 1.1）与 7 个 `gta6_native_rtas_*` 接口；
  2. [tools/pe_relinker/src/main.rs](tools/pe_relinker/src/main.rs#L3730-L4105)：`XboxBvhBuilder.dll` 全部 7 个 IAT 槽（`0x06793f78..0x06793fa8`，共 27 处调用/加载位点）及 4 个 BVH/TLAS 根门控的构建期静态链接；
  3. `assets/shaders.dxil.pak` 中的全部 **59 个**光追计算着色器（其中 GI 仅使用 **21 个**）。

---

## 二、原生光追 GI 核心架构设计（回答四项核心设计问题）

### 2.1 `indirect_diffuse_lighting` 的 5 个 Pass 分支（6 处 `call 0x04fd8550` `HasValidTLAS`）完整反汇编结论

> 取自 `de91fb20` 会话 `scratch/disasm_gi_tlas.py` 反汇编结论并补齐各 Pass 内完整 technique 选择与 SRV 绑定链（基于只读原盘 `game_scarlett_master.exe.bak`）。

首先，当 `HasValidTLAS(0) != 0` 时，各光追 GI Pass 统一调用 **`0x05154190`（`CTlasManager::BindTlasSrvs`）** 并在 Pass 末尾调用 **`0x04fd8c50`** 清理绑定。`0x05154190` 向当前计算上下文绑定的 **6 个核心光追 SRV 全局槽** 为：
- **级联 TLAS 加速结构 SRV（3 个）**：
  - `[0x084063b8]`：主/近景 TLAS（`Near / Mixed`，槽 `0`）；
  - `[0x084063ba]`：远景级联 TLAS（`Far`，槽 `1`，供 `*_WithFar` 变体串联查询）；
  - `[0x084063bc]`：体积/室内外门户级联 TLAS（`Mid / Volume`，槽 `2`）。
- **RAGE 原生 RT 材质与几何属性侧车 SRV（3 个）**：
  - `[0x090b96cc]`：RT 材质分箱/着色参数缓冲 SRV；
  - `[0x08f02dac]`、`[0x08f02dae]`：RT Drawable 几何/顶点属性描述符表（`T4 + 0x260` 侧车索引表，由 `InstanceContributionToHitGroupIndex + GeometryIndex` 寻址）。

`indirect_diffuse_lighting` 模块（`0x03567d20..0x0356fc80`）内全部 **5 个 Pass 函数（共 6 处 `call 0x04fd8550`）** 的精确地址、technique 选择与 SRV 绑定对照如下：

| # | Pass 函数范围 | `HasValidTLAS` 调用 RVA | `HasValidTLAS(0) == 1`（且 `[0x0876a109] == 0`）走的光追 Technique | `HasValidTLAS(0) == 0` 走的非光追回退 Technique | 绑定的 SRV 与派发差异 |
|---:|---|---|---|---|---|
| **1** | **`0x03567d20..0x03568224`**<br>（`ScreenProbes_TraceRays`） | **`0x03567dd6`**<br>（`ebx = eax`） | 在 `0x03568049..0x03568089` 选择基础索引 `+0x3b` 及其 RayBinning / Mixed / Shared / WithFar 组合，对应 8 个 BVH 着色器：<br>`CS_ScreenProbes_TraceRays_{RayBinning_,}BVH_{Mixed,Shared}_ShaderBinning{_WithFar}` | `0x03568049` 选 `+0x3c` `CS_ScreenProbes_TraceRays_Fallback`（若 `[0x0876a109] != 0` 则选 `_Voxels`） | `ebx == 1` 时在 **`0x03567df5`** 调 `0x05154190` 绑定 `[0x084063b8/ba/bc]` 3 个 TLAS SRV + `[0x090b96cc]`/`[0x08f02dac/ae]`，末尾 **`0x035681e6`** 调 `0x04fd8c50` 解绑；`ebx == 0` 时完全跳过 `0x05154190`。 |
| **2** | **`0x03568230..0x0356a920`**<br>（`DeferredGather` / `DeferredFallback`） | **`0x03568393`**<br>（存 `[rsp+0x53]`，`0x035690b9` 与 `[0x0876a109]==0` 相与后在 `0x03569106` / `0x0356a1c0` / `0x0356a717` 分支） | 选 `ebx = 0x1e` 家族，派发 4 个 BVH 采集着色器：<br>`CS_DeferredGather_{Mixed,Shared}{,_Wave32}`（及 `CS_DeferredFallback_BVH`） | 选 `ebx = 0x1d`：<br>`CS_DeferredFallback_Voxels` | 真分支额外绑定延迟采集 VBuffer / 探针历史 SRV **`[0x0876a7ae]`、`[0x0876a754]`、`[0x0876a7d9]`** 并调 **`0x05154190`** 绑定 TLAS + RT 材质几何 SRV；假分支不绑 TLAS SRV。 |
| **3** | **`0x0356b740..0x0356c080`**<br>（`ScreenProbes_ResolveRays` / `ResolveVBuffer`） | **`0x0356b770`**（算 `bpl = (al ^ 1) \| [0x0876a109]`）与 **`0x0356b8d3`**（二次确认绑定 TLAS） | `bpl == 0`（`0x0356ba53..0x0356bc68`）选 technique `r15d = 0x25..0x28`：<br>**`CS_ResolveVBuffer`**（非 BVH 遍历着色器，解析 Pass 1 写出的命中 VBuffer） | `bpl == 1` 选 technique `r15d = 0x2a`：<br>**`CS_ScreenProbes_ResolveRays_Voxels`** | `bpl == 0` 时在 **`0x0356b827`** 绑定 Pass 1 产出的 VBuffer 命中缓冲 SRV **`[0x0876a7dc]`、`[0x0876a7df]`**，在 **`0x0356b8fc`** 调 `0x05154190` 绑 RT 几何/材质表，并经 **`0x0248ca90`（`ExecuteIndirect`）** 按命中数间接派发；`bpl == 1` 时经 `0x00056a20` 直接 `Dispatch`。 |
| **4** | **`0x0356c090..0x0356c610`**<br>（`ScreenProbes_ShadeShaderBins`） | **`0x0356c0c4`**<br>（`r14d = eax`） | 按材质分箱表 `[0x08420a58]`（`0x0356c42f..0x0356c5d3` 循环）逐材质 bin 派发分箱表面着色器（自身不遍历 BVH） | 同一材质分箱循环（`HasValidTLAS == 0` 时因 Pass 1 未产出 BVH 命中 bin，间接参数计数为 0） | `r14d != 0` 时在 **`0x0356c0ed`** 调 `0x05154190` 绑定 `[0x090b96cc]` / `[0x08f02dac/ae]` 等 RT 材质几何 SRV 供各材质分箱求值着色器读取，末尾 **`0x0356c2af`** 调 `0x04fd8c50` 解绑。 |
| **5** | **`0x0356f350..0x0356fc80`**<br>（`PPR_Raytrace`） | **`0x0356f381`**<br>（`ebx = eax`） | 选 BVH 平面反射/近场补光追踪着色器：<br>**`CS_PPR_Raytrace_20903719_Wrapped`**（digest `60bb362732bbff593c31453b25396a3c`） | 选屏幕空间回退着色器：<br>**`CS_PPR_RaytraceFallback`** | `ebx != 0` 时在 **`0x0356f3a9`** 调 `0x05154190` 绑定 Near+Far 2 个 TLAS SRV 及材质侧车 SRV，末尾 **`0x0356fc53`** 调 `0x04fd8c50` 解绑。 |

---

### 2.2 GI 实际要跑的 BVH Pass 清单与 Series X 画质边界

#### 1. 结论：GI 共需开启并离线翻译 **21 个** BVH 着色器（`indirect_diffuse_lighting` **13 个** + `indirect_light_probes` **8 个**），`sr_tracing` 的 **8 个不要**

1. **`indirect_diffuse_lighting`（13 个 BVH 着色器，表 §5 `#4..#16`）—— 必须跑**：
   - 包含 `8` 个 `CS_ScreenProbes_TraceRays_*_BVH_*`（屏幕空间探针主光线追踪，产出命中三角形 VBuffer 与材质分箱）、`4` 个 `CS_DeferredGather_*`（延迟漫反射最终聚集）与 `1` 个 `CS_PPR_Raytrace`；
   - 直接决定屏幕内可见表面与近处遮挡物之间的一次漫反射光线求交。
2. **`indirect_light_probes` 跳过的 8 个 BVH 着色器（表 §5 `#17..#24`，位于 `0x035744e0..0x0357ba20` 及 Alpha Froxel GI 通道 `0x03580e20..0x03583ee0`，调用 `HasValidTLAS` 位点 `0x03574686`、`0x0357995d`、`0x03580e33`、`0x0358192e`、`0x035820e7`、`0x03582bd0`、`0x0358320f` 等）—— 必须跑**：
   - 包含：
     - `CS_IrradianceCache_GatherVBuffer{_WithFar}`（2 个，`#19..#20`）
     - `CS_IrradianceCache_ShadowTrace{_WithFar}`（2 个，`#21..#22`）
     - `CS_Primary_GatherVBuffer{_WithFar}`（2 个，`#23..#24`）
     - `CS_GatherAlphaVBuffer{_WithFar}`（2 个，`#17..#18`，由 `0x03580e20..0x03583ee0` 的 `pass=66..75` 驱动，产出透明材质/粒子 `lightAtlas` 近场采样的 `32x16x64` `Froxel_SH` 球谐体积；若 `0x03580e33..0x0358320f` 被误置为 `0`，在 Series X `[0x0876aa10] == 0` 配置下会跌落至无几何遮挡的 `pass=73 CS_GatherAndShadeAlpha_Fallback`，将室外天空辐照度直接灌入室内 `Froxel_SH`）
   - **为什么白天室内照明必须跑这 8 个 Pass**：`ScreenProbes` 只从当前相机像素发出第一跳光线；当玩家身处白天室内时，室内墙壁/天花板的第一跳光线击中的往往还是室内的其他墙面或地板。**真正把窗外直射阳光经地板/窗台二次、三次漫反射传进室内深处的能量源，正是 `indirect_light_probes` 维护的世界空间多弹射辐照度缓存（`IrradianceCache`）、主体积探针（`Primary`）与透明体积（`Alpha` / `Froxel_SH`）**——当 `ScreenProbes` 第一跳命中室内墙面后，分箱着色器会向 `IrradianceCache` 查询该世界位置的间接照度，而室内浮尘等空间粒子直接从 `Froxel_SH` 读取漫反射环境光。若跳过这 8 个 BVH 探针更新 Pass，世界辐照度缓存无法对室内几何追踪阳光弹射与遮挡，`Froxel_SH` 也会失去屋顶/墙体遮挡。
3. **`sr_tracing` 的 8 个 BVH 着色器（表 §5 `#52..#59`：`6` 个 `CS_RaytraceVBuffer_*` + `2` 个 `CS_RaytraceShadows_*`）—— 不要跑**：
   - `sr_tracing`（`.data` 句柄 `[0x0876e10c]`，代码段自 `0x0358ef4f` 起）是**镜面高光反射（RT Specular Reflections）**通道，不参与漫反射 GI 与室内环境亮度；
   - 反汇编确认：`0x03580e20..0x03583ee0` 仍使用 `indirect_light_probes` 句柄 `[0x0876c688]`（Alpha Froxel GI），真正的 `sr_tracing`（`[0x0876e10c]`）始于 `0x0358ef4f`（`0x0358ef4f`、`0x03593cb6`、`0x03593d9a`、`0x03598ff0`、`0x0359a329`、`0x0359a3a8` 等）；且 `0x02243602 -> 0x0599c810 -> 0x01c9bea0` 在 `CSettings.reflection_quality (+0x4c4) == 0` 时置 `[0x08551640] = 0`，自动关闭光追镜面反射并完整保留 `sr_tracing` 模块内原有的 **31 个屏幕空间光线步进（SSR）着色器**。

#### 2. Series X（GI 中档 + 光追阴影关）精确 `CSettings` 配置与非 GI 通道隔离

在 [queue.rs](runtime/native/src/queue.rs) `apply_settings_rage`（包装 `0x01d70c40`）中，当 `dxr::is_rt_active() == true` 时按 Series X 目标配置写入：

| `CSettings` 偏移 | 字段名 | Series X GI-Only 取值 | 引擎内部效果与反汇编依据 |
|---:|---|---:|---|
| `+0x4a8`（`i32`） | `global_illumination_quality` | **`1`（Medium）** | 启用中档屏幕空间探针密度与世界辐照度缓存更新（`[0x0876a109] = 0`，不退回 Voxels）。 |
| `+0x4f8`（`i32`） | `bvh_quality` | **`1`（Medium）** | `0x02243751 -> 0x05ed8050` 设置 BVH 级联距离与实例剔除阈值为主机中档。 |
| `+0x4c4`（`i32`） | `reflection_quality` | **`0`（Low / SSR）** | `0x02243602 -> 0x01c9bea0` 置 `[0x08551640] = 0`，镜面反射走 SSR，不跑 `sr_tracing` 8 个 BVH 着色器。 |
| `+0x588`（`i32`） | `rt_directional_shadows` | **`0`（Off）** | `0x05d42ad0` 不创建方向光阴影 TLAS `[0x084d5f40]`，停用全部 25 个 `rtdirectionalshadows` 着色器，太阳阴影走 `0x0326db40` CSM。 |
| `+0x58c`（`i32`） | `rt_local_shadows` | **`0`（Off）** | `0x05b28110` 清零 `[0x08d59c28/29]` 并使 `0x01edc9b6` 不分配 `[0x08d59be0]`，停用 2 个 `shadowmask` 与 `CS_ComputeClosestDepth`。 |
| `+0x590`（`u8`） | `rt_lod_light_shadows` | **`0`（Off）** | 关闭远距离灯光光追阴影。 |
| `+0x591`（`u8`） | `rt_dynamic_shadows` | **`0`（Off）** | 关闭动态物体光追阴影。 |
| `+0x5f8`（`u8`） | `water_reflection_ssr` | **`1`（On）** | 水面反射走 SSR。 |

- **非 GI 零星 `HasValidTLAS(0)` 调用点的构建期静态隔离**：
  - 全引擎 `call 0x04fd8550` 中，除 `indirect_diffuse_lighting` 与 `indirect_light_probes`（含 `0x03580e33..0x0358320f` 的 5 处 Alpha Froxel GI 位点；注：`0x03584193` `CS_LightMixer_SampleIrradianceCache` 暂保持静态 `0`）外，还有 `sr_tracing` / `sr_denoising`（`0x0358ef4f`、`0x03593cb6`、`0x03593d9a`、`0x03598ff0`、`0x0359a329`、`0x0359a3a8`、`0x00a52d98`、`0x055798eb`）、`CRTDirectionalShadows`（`0x006b6cf8..0x0537500f` 共 8 处）、`deferred_tiled:CS_LaserLightShadowRaytracing`（`0x016c9518`）与 `GpuParticleCollision:CS_CollisionRaytraced`（`0x04fd82ca`）。
  - 在只做 GI 阶段，由 `pe_relinker` 在构建期将这些非 GI 的 `call 0x04fd8550` 指向固定返回 `0` 的静态桩（使方向光阴影走 CSM、激光阴影走 `0x016c95c3` 非光追 technique、粒子碰撞走深度/高度图碰撞、`sr_tracing` 恒走 SSR），从二进制层面保证：**当主场景 `HasValidTLAS(0) == 1` 时，全引擎只有已翻译为 `RayQuery` 的 21 个 GI 着色器可能被派发，其余 38 个非 GI 光追着色器派发次数严格为 `0`**。

---

### 2.3 加速结构原生构建架构（4 个门控放开、原生 GPU VA 直存、D3D12 实例直写、`R-03` 防护与 `OI-016` 边界）

#### 1. 放开 4 个构建期根门控并在调用点直调原生 `BuildRaytracingAccelerationStructure`

- 当 `dxr::is_rt_active() == true` 时，`pe_relinker` 接入的 4 个根入口直接执行原引擎初始化与每帧更新：
  1. `0x00cc572c -> 0x05c0c2b0`（`CBvhProceduralMeshTemplate` A 初始化）；
  2. `0x00cc576f -> 0x0325d620`（`CBvhProceduralMeshTemplate` B 初始化）；
  3. `0x0093cd9c -> 0x016ef290`（`CRenderPhaseBuildRaytracing::Execute` 每帧 BLAS/TLAS 构建与更新）；
  4. `0x0022c941 -> 0x0022c990`（`CTlasManager::EnsureAllocated` 分配主场景级联 TLAS 槽位 `[0x08527dc8]`）。
- 在 `XboxBvhBuilder` 的 7 个构建期重定向入口（表 §3）中：
  - `gta6_native_rtas_get_prebuild_info`（`0x000754db`、`0x04ee2b1f`、`0x056ac14e`、`0x056ac1c2`）：直接调用 `ID3D12Device5::GetRaytracingAccelerationStructurePrebuildInfo`（注意 `0x04ee2a00` 传入的紧凑几何描述符在进入 `0x04ee2b1f` 前按 `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS` 读取，返回真实 PC 驱动要求的 `ResultDataMaxSizeInBytes` 与 `ScratchDataSizeInBytes`，并按 `256B` `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BYTE_ALIGNMENT` 向上对齐）；
  - `gta6_native_rtas_build_batched2x`（`0x00fe4e50` 与 `0x02490110` 内的 7 处调用点）：遍历引擎提交的 `0x50` 字节 `RageBatchedRtasDesc2` 数组，在当前原生 `ID3D12GraphicsCommandList4` 上直接调用 **`BuildRaytracingAccelerationStructure`**，每批构建后插入单个合并 `D3D12_RESOURCE_BARRIER_TYPE_UAV` 屏障（若有 `PostbuildInfo` 请求则一并提交 `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE_DESC`）；
  - `gta6_native_rtas_copy`（`0x00bd989b`、`0x00ea6ce6`、`0x024909ef`）：直接调用 `ID3D12GraphicsCommandList4::CopyRaytracingAccelerationStructure`（`COMPACT` / `CLONE`）。

#### 2. 引擎对象直存真实 PC GPU 虚拟地址（0 `resolve_gpu_va` / 0 `MAP` 地址映射表）

- **动态 BLAS / TLAS / Scratch 专用分配器构建期替换（`0x056abf90` 与 `0x00bfafb0`）**：
  - 反汇编确认，RAGE 所有动态 BLAS、全部级联 TLAS 结果缓冲以及构建 Scratch 缓冲统一由 **`0x056abf90`（`xmem_alloc_wc_256_or_break`）** 分配、由 **`0x00bfafb0`（`xmem_free_bvh`）** 释放，CPU 从不读写该内存内容，仅将其返回值作为 64 位地址存入 `bvh_rec` / `CTlasManager` 并传给 `BuildBatched2X` 与 TLAS 实例的 `+0x38` `AccelerationStructure` 字段。
  - 通过 `pe_relinker` 在构建期将 `0x056abf90` 与 `0x00bfafb0` 重定向到 `dxr.rs` 的原生 `DEFAULT` 堆加速结构池（`D3D12_HEAP_TYPE_DEFAULT`，初始状态 `D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE`，256 字节对齐子分配器），**直接把 `ID3D12Resource::GetGPUVirtualAddress() + offset` 返回给引擎对象保存**！
  - TLAS 的 SRV 描述符在 `CTlasManager` 创建视图时直接以 `D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE`（`Location = native_tlas_gpu_va`，`pResource = NULL`）写入 `ResourceDescriptorHeap`。
- **静态 Drawable BLAS 地址存储（`[drawable_bvh + 0x20]`）**：
  - 静态世界与室内几何在流送加载初始化 `[drawable_bvh + 0x20]`（`0x00293560` / `0x00acfb70`）时，同样直接从原生 `DEFAULT` 加速结构池分配槽位并将**真实 PC GPU VA** 存入 `[drawable_bvh + 0x20]`（在 Drawable BVH 析构/流送卸载时归还槽位），使后续 `0x00075480` 收集可见实例时直接读到真实 PC GPU VA，**全程不需要任何 `xbox_va -> pc_gpu_va` 映射表或运行时二分查找改写**。

#### 3. TLAS 实例数据在引擎写入处直接写成标准 PC `D3D12_RAYTRACING_INSTANCE_DESC`

- 反汇编 **`0x00075480`（`rt_MakeBvhRecord` 的 TLAS 实例写入分支 `0x00075809..0x000758ad`）** 证实：
  - RAGE 分配的 TLAS 实例缓冲本身就是 CPU 写入的动态上传缓冲（在原生后端中已位于 `GPU_UPLOAD` / `UPLOAD` 堆，拥有真实 PC GPU VA）；
  - `0x00075809..0x000758ad` 写入每个 64 字节实例槽位的内存布局为：
    - `+0x00..+0x2F`（48B）：3×4 行主序 `float` 对象→世界仿射变换矩阵；
    - `+0x30..+0x33`（4B）：低 24 位 `InstanceID` | 高 8 位 `InstanceMask`；
    - `+0x34..+0x37`（4B）：低 24 位 `InstanceContributionToHitGroupIndex` | 高 8 位 `Flags`（由 `0x055aceb0` `rt_instance_flags_to_d3d12` 计算）；
    - `+0x38..+0x3F`（8B）：64 位 `AccelerationStructure` 地址（直接取自 `[bvh_rec + 0x00]` / `[drawable_bvh + 0x20]`）。
  - 该 64B 结构与 Windows D3D12 标准 `D3D12_RAYTRACING_INSTANCE_DESC` **逐字段 100% 重合**！
  - **唯一 Xbox 专有标志位**：`0x055aceb0`（`rt_instance_flags_to_d3d12`）在 **`0x055aceff`** 写入了 Xbox RDNA2 专有的 `0xC0`（`Box32` FP32 节点提示位），而 PC D3D12 `D3D12_RAYTRACING_INSTANCE_FLAGS` 仅定义低 4 位（`0x1` `TRIANGLE_CULL_DISABLE`、`0x2` `FRONT_COUNTERCLOCKWISE`、`0x4` `FORCE_OPAQUE`、`0x8` `FORCE_NON_OPAQUE`）。
  - **构建期改写**：由 `pe_relinker` 在 `0x055aceff` 静态屏蔽高 4 位（`and eax, 0x0f`），即可让引擎在写入 TLAS 实例缓冲的源头 **100% 直出合法 PC D3D12 实例数据**，0 运行时实例扫描与转换。

#### 4. `R-03` 描述符安全约束（防止 TLAS 建好前 AMD RDNA 4 页错误 / `0x887A0006`）

- 依据 [LARP_126_NOTES.md](docs/native/LARP_126_NOTES.md) **`R-03`**：在离线将 GI 着色器翻译为 `RayQuery` 后，着色器从 `ResourceDescriptorHeap` 读取的 TLAS 槽类型从 `RAW` 缓冲变为硬件加速结构描述符（`D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE`）。在 AMD RDNA 4（RX 9070）上，一旦绑定该类型槽位执行 `TraceRayInline`，若槽位仍是空缓冲、指向非加速结构资源或指向尚未完成构建的内存，硬件立即触发 GPU 页错误或 `0x887A0006` 挂死。
- **原生防护设计**：
  1. 在 `dxr::init` 设备启动阶段，用 `InstanceCount = 0` 在 GPU 上同步构建一个永久驻留的 **`EMPTY_NATIVE_TLAS`**（真实完成 `BuildRaytracingAccelerationStructure` 的空 TLAS）；
  2. `CTlasManager`（`[0x084063b8]`、`[0x084063ba]`、`[0x084063bc]`）在真实场景 TLAS 完成首帧构建前，或某个级联槽位（如室内无 Far TLAS 时）为空时，描述符槽统一写成指向 `EMPTY_NATIVE_TLAS.GetGPUVirtualAddress()` 的合法 `RAYTRACING_ACCELERATION_STRUCTURE` SRV，`TraceRayInline` 硬件遍历 0 实例立即安全返回无命中。

#### 5. 静态世界/室内 `Rehydrate` 与 Xbox 专有几何格式阻塞边界（详见 `OPEN_ISSUES.md` `OI-016`）

在反汇编核查 RAGE 的全部 BLAS 几何输入路径（`0x04ee0430` `xmem_bvh_title_geometry_from_drawable_q` 的全部 10 个调用点、`0x0029206b..0x00293700`、`0x00acfb70` `rt_make_blob_bvh_record`、`0x00ea6c60` / `0x02490a20` `RehydrateBatched2X`）并对只读原盘 `.rpf` 做 TOC 审计后，确认存在以下**必须先定夺离线 vs 运行时方案的 Xbox 专有资产格式边界（`OI-016`）**：

1. **静态世界与室内 BLAS 不走实时 `Build`，而是从 `core_bvh4.rpf` 流送预烘烤 Xbox RDNA2 BVH4 调 `RehydrateBatched2X`**：
   - 原盘 `pack/core_bvh4/core_bvh4.rpf`（磁盘压缩 `7.91 GB`，含 `293,938` 个 `Ver 15/16/17` RSC 资源，解压后 Graphics 段达 **`129.87 GB`**）存放预烘烤的 Xbox RDNA2 BVH4 树；流送进 `vmem` 后引擎调 `RehydrateBatched2X`（`0x00fe5573`、`0x02490bce`、`0x02490d81`）做页内指针重定位。
   - PC D3D12 加速结构为显卡驱动私有不透明格式，既无 `Rehydrate` API，也不存在跨驱动通用的离线预编译 PC BLAS 文件格式；PC 端必须从 Drawable 原始几何（`[blob_rec + 0x28]`）调用原生 `BuildRaytracingAccelerationStructure` 构建到 `DEFAULT` 加速结构池。
2. **Drawable 几何描述符（`0x04ee0430`）使用了两种 PC D3D12 不支持的 Xbox 专有压缩格式 + 步长符号位**：
   - **Xbox `IndexFormat = 53`（`0x35`，Meshlet 压缩连接流，`0x04ee04fc`）+ `StrideInBytes | 0x8000` 双面绕序翻转位（`0x00acfcf9..0x00acfd9f`）**：同时被**全部静态 `Rehydrate` 网格（`0x00292ed9`/`0x00292f06`，`own_format = 1`）**和**全部 8 处每帧动态蒙皮/变形 `Build` 网格（`0x006aaf43`、`0x032679a2`、`0x03269215`、`0x0326a4cd`、`0x04edfd52`、`0x0515fe8f`、`0x0536e233`、`0x05575eee`，`own_format = 0`）**共同使用！PC D3D12 仅接受 `IndexFormat ∈ {0, 57(R16_UINT), 42(R32_UINT)}`。
   - **Xbox `VertexFormat = 16`（`0x10`，`24+24+16` 位 8 字节量化坐标 + `vb_ptr - 32` 负偏移 32B 缩放平移头，`0x04ee0515`）**：被全部静态 RSC8 网格（`own_format = 1`）使用；PC D3D12 将 `DXGI_FORMAT(16)` 定义为二维 `R32G32_FLOAT`（`Z = 0` 且无 `-32B` 头），且 `sga::Buffer::Init` 仅上传 `[vb_ptr .. vb_ptr + size)`。
   - **不可原地覆盖约束**：光栅化 `MS_*`/`VS_*` 着色器与 GI 命中材质求值着色器（`T4 + 0x260`）均直接读取原 RSC8 中的 8B 量化 `vb` 与 meshlet `packed` 缓冲，且 BLAS 内每个 `GeometryIndex`、`PrimitiveIndex` 及三角形 `(c0, c1, c2)` 顶点顺序必须与 `T4 + 0x260` 严格 1:1 对齐。
- 上述证据与纯离线侧车转换方案已完整记入 [OPEN_ISSUES.md](docs/native/OPEN_ISSUES.md) **`OI-016`**。

---

### 2.4 GI 光追着色器离线翻译为 DXIL `RayQuery` 设计（`gfx10_dxil`）

#### 1. 彻底弃用 `intersect.rs` 软件模拟，离线将 RDNA2 遍历循环整块提升为 DXIL `RayQuery`

- **范围**：表 §5 中的 **21 个 GI 计算着色器**（`#4..#24`：`indirect_diffuse_lighting` 13 个 + `indirect_light_probes` 8 个）。其中 9 个为 `image_bvh_intersect_ray`（`0xe6`）、12 个为 `image_bvh64_intersect_ray`（`0xe7`）。
- **为什么必须整块替换 CFG 区域而非单指令替换（解决 `OI-001`）**：
  - 如 §4.2 所示，原 RDNA2 着色器在 `image_bvh*_intersect_ray` 之外，用数十至数百条 `global_load_*` 直接读取 RDNA2 TLAS/BLAS 头部、64B/128B 内部盒节点（`kind 4/5`）、128B 实例节点（`kind 6`：世界↔对象 3×4 矩阵、`InstanceID`、`Mask`、`Flags`）以及 64B 叶节点未用顶点槽里的 `PrimitiveIndex` / `GeometryIndex`。在原生 DXR 下，TLAS/BLAS 是硬件私有不透明结构，任何残留的节点 `global_load_*` 都会读出乱码或触发页错误。
- **离线编译器 `gfx10_dxil` CFG 提升算法（零手写着色器替换，纯自动化 IR 变换）**：
  1. **定位每个 TLAS 遍历区域 `(Entry E, Exit X)`**：
     - 以着色器内的 `image_bvh*_intersect_ray` 基本块为核心，向支配树上游回溯至 `USER_VIEW_ADDRESS`（`0x101`/`0x102`）取得对应级联 TLAS 槽位并初始化软件栈与光线参数 `(origin, t_min, direction, t_max, instance_mask, ray_flags)` 的入口块 `E`，向下游后支配树追踪至软件栈弹空退出的汇聚块 `X`（对 `_WithFar` 等串联查询 2~3 个级联 TLAS 的着色器，每个级联循环各自独立识别为一个 `(E_k, X_k)` 区域，天然保留引擎“近景未命中再查远景 TLAS”的级联语义）。
  2. **提取非不透明（Alpha Cutout）候选测试子图 `(Candidate C, Join J)`**：
     - 对含半透明叶片/铁丝网 Alpha 测试的着色器（如 `CS_GatherAlphaVBuffer*`、`CS_IrradianceCache_ShadowTrace*` 等），原循环在叶节点相交命中且实例/几何带有非不透明标志时，会跳入一段采样材质 Alpha 贴图判断是否丢弃该命中的子图 `(C, J)`，而该子图读取的是引擎正常的材质纹理与 `T4 + 0x260` 属性缓冲（**不读 BVH 节点**）。
  3. **生成标准 SM 6.5+ DXIL `RayQuery` 指令流**：
     - 在函数入口发射 `rq = dx.op.allocateRayQuery(178, 0)`；
     - 在区域入口 `E`，由原 `USER_VIEW_ADDRESS` 对应的描述符槽索引直接发射 `tlas_h = dx.op.createHandleFromHeap(slot, /*sampler=*/false, /*nonUniform=*/false)` + `dx.op.annotateHandle`（资源类型 `RaytracingAccelerationStructure = 16`），不再读取任何 64 位裸内存指针；
     - 发射 `dx.op.rayQuery_TraceRayInline(179, rq, tlas_h, ray_flags, instance_mask, origin.x, origin.y, origin.z, t_min, dir.x, dir.y, dir.z, t_max)`：
       - `ray_flags` 映射原着色器动态剔除/不透明位（背面/正面剔除、`FORCE_OPAQUE`；对于 `CS_IrradianceCache_ShadowTrace{_WithFar}` 遮挡查询附加 `RAY_FLAG_ACCEPT_FIRST_HIT_AND_END_SEARCH = 0x4`）；
     - 构造 `Proceed` 循环块：调用 `more = dx.op.rayQuery_Proceed.i1(180, rq)`：
       - 若原循环带有防死循环迭代上限计数器，保留计数器递增并在达到阈值时调用 `dx.op.rayQuery_Abort(181, rq)` 跳出；
       - 若存在非不透明候选子图 `(C, J)`：当 `dx.op.rayQuery_CandidateType(185, rq) == 0`（`CANDIDATE_NON_OPAQUE_TRIANGLE`）时进入原 `(C, J)` 子图（其内使用的临时命中 `t`、重心坐标、`InstanceID`、`Contribution`、`GeometryIndex`、`PrimitiveIndex`、`FrontFace` 全部重绑到 `dx.op.rayQuery_Candidate*` 系列内建函数），测试通过分支发射 `dx.op.rayQuery_CommitNonOpaqueTriangleHit(182, rq)` 后回到 `Proceed`；
     - 在汇聚出口 `X`，检查 `dx.op.rayQuery_CommittedStatus(184, rq) == 1`（`COMMITTED_TRIANGLE_HIT`），将下游消费的全部命中 SSA 值一对一替换为原生 `Committed*` getter：

| 原 RDNA2 软件遍历产出的 SSA 值（含 `OI-001` `global_load_*` 来源） | 替换后的原生 DXIL `RayQuery` 内建调用 |
|---|---|
| 命中标志 `hit_found` | `dx.op.rayQuery_CommittedStatus(184, rq) == 1` |
| 命中距离 `t_num / t_den` | `dx.op.rayQuery_CommittedRayT(193, rq)` |
| 重心坐标 `(bary_i, bary_j)` | `dx.op.rayQuery_CommittedTriangleBarycentrics(213, rq)`（提取 `.x`, `.y`） |
| 正背面标志 `front_face` | `dx.op.rayQuery_CommittedTriangleFrontFace(214, rq)` |
| 实例节点 `+64..+108` 的 `InstanceID`（24 位） | `dx.op.rayQuery_CommittedInstanceID(196, rq)` |
| 实例序号 `InstanceIndex` | `dx.op.rayQuery_CommittedInstanceIndex(197, rq)` |
| 实例节点材质/几何基址偏移 `InstanceContribution` | `dx.op.rayQuery_CommittedInstanceContributionToHitGroupIndex(198, rq)` |
| 叶节点旁路槽 `GeometryIndex` | `dx.op.rayQuery_CommittedGeometryIndex(200, rq)` |
| 叶节点旁路槽 `PrimitiveIndex` | `dx.op.rayQuery_CommittedPrimitiveIndex(199, rq)` |
| 实例节点 3×4 `ObjectToWorld` / `WorldToObject` 矩阵元素 | `dx.op.rayQuery_CommittedObjectToWorld3x4(203, rq)` / `CommittedWorldToObject3x4(204, rq)` |

  4. **死代码消除与零残留校验**：重绑出口 SSA 值并移除旧遍历块后，`opt.rs::drop_dead` 自动清除全部死掉的软件栈操作、`image_bvh*_intersect_ray` 及所有读取 BVH 头部/内部节点/实例节点/叶节点的 `global_load_*` 指令；编译期断言翻译后的 21 个 GI DXIL 模块包含 `dx.op.rayQuery_TraceRayInline`、不含任何 `t254`/`u253` 也不含任何指向加速结构基址的 `rawBufferLoad`，并通过 Windows SDK `dxil.dll` 官方验证器签名。

#### 2. 命中三角形顶点坐标与 `LARP_126_NOTES` `R-04` 的精确核查结论

- **全量 ISA 静态核查结果**：对全部 59 个光追计算着色器逐一扫描其对 64B 三角形叶节点顶点坐标区（`triangle +0..+36` `v0/v1/v2` `float3`）的 `global_load_*` 读取：
  - **GI 所需的全部 21 个着色器（`indirect_diffuse_lighting` 13 个 + `indirect_light_probes` 8 个）读取叶节点三角形顶点坐标的数量为 `0 / 21`！**
  - 原因：RAGE 的 GI 管线采用 **VBuffer 延迟材质解算架构**——追踪阶段（`CS_ScreenProbes_TraceRays_*_BVH_*`、`CS_IrradianceCache_GatherVBuffer*`、`CS_Primary_GatherVBuffer*`、`CS_GatherAlphaVBuffer*`、`CS_DeferredGather_*`、`CS_PPR_Raytrace`）只记录或使用 `(InstanceIndex, InstanceContribution + GeometryIndex, PrimitiveIndex, Barycentrics, FrontFace, RayT)`（以及光线起点 + `direction * RayT` 算出的世界命中点 `P = O + D * t`），随后由引擎自己的 `[0x08f02dac]`/`[0x08f02dae]`（`T4 + 0x260`）原生几何/材质属性表去取法线、UV 和反照率！
  - 全包 59 个 RT 着色器中，真正从 BVH 叶节点读三角形三顶点坐标的**仅有 7 个非 GI 着色器**：`sr_tracing` 的 6 个 `CS_RaytraceVBuffer_*`（表 §5 `#54..#59`）与 `GpuParticleCollision:CS_CollisionRaytraced`（`#1`）。
- **工程设计结论**：
  - 在本任务（**只做 GI**）中，**21 个 GI 着色器 100% 由标准 DXR 1.1 `RayQuery` 内建 getter 完备满足，无需创建或维护任何 `R-04` 顶点坐标元数据缓冲（0 额外显存、0 额外元数据维护开销）**！
  - 若未来单独开启光追镜面反射（`sr_tracing`）或光追粒子碰撞，届时按 `LARP_126_NOTES` `R-04` 思路在分配/构建 BLAS 时附带一张只读原生 `DEFAULT` 顶点位置索引表（由 `InstanceContributionToHitGroupIndex + GeometryIndex` 与 `PrimitiveIndex` 直接读取 `(v0, v1, v2)`）即可。

#### 3. 离线验证与分步上真卡验收流程（待 `OI-016` 方案敲定后执行）

1. **离线合成场景 WARP 验证（不启动游戏）**：
   - 在 `gfx10_dxil` 新增 `rayquery_gi_tests`：在 WARP `ID3D12Device5` 上用合成室内盒子 + 窗户阳光开口几何构建真实原生 D3D12 BLAS 与多实例级联 TLAS（以及 `R-03` 空 TLAS），直接加载并派发离线翻译后的 GI `RayQuery` 着色器，逐像素校验命中 `PrimitiveIndex`、`InstanceContribution + GeometryIndex`、`Barycentrics`、`FrontFace`、`RayT` 及空 TLAS 安全返回与预期精确一致；
   - 运行 `pso_prewarm` 预热更新后的 21 个 GI 计算 PSO，确认 `amdxc64.dll` 100% 编译通过（0 崩溃）。
2. **WARP 75 秒菜单门禁**：确认 `Debug Layer` `d3d12_errors = 0`。
3. **真卡两步渐进验证（经 `<gpu-queue>/queue.ps1` 排队，每次前后均跑 `gpu_healthcheck`）**：
   - **Step A（只建原生 BLAS/TLAS + 绑 `R-03` 有效空/实 TLAS，暂不切 GI 着色器）**：进 3D 验证加速结构构建与流送生命周期 fence 正常推进，`0` 次 `DeviceRemoved`；
   - **Step B（打开 21 个 GI `RayQuery` 着色器，GI 中档 + 光追阴影关）**：
     - 对比固定回归帧（`#23` 开光追女主脸部均值 `26.9` / 近黑像素 `21%` vs `#38` 关光追均值 `14.9` / 近黑像素 `49%`）；
     - 同一安全屋白天室内位置拍摄开 GI 前后对比拼图（`build/report_<日期时间>/`）；
     - 同一位置测量 `2560x1440` `1:1` 渲染下开 GI 前后的稳态帧耗时（ms/帧与 fps）。

---

## 三、加速结构构建调用点全量清单（`XboxBvhBuilder` 7 个 IAT 槽 / 27 处 EXE 位点）

原 EXE 通过 `XboxBvhBuilder.dll` 的 7 个 IAT 槽（`0x06793f78..0x06793fa8`）执行全部 BLAS/TLAS 尺寸查询、Morton 码配置、批量构建、拷贝与反序列化（Rehydrate）：

| 导出函数（`dxr.rs`） | 原 `XboxBvhBuilder` 语义 | EXE 调用位点（共 27 处） | 所在引擎函数与职责 |
|---|---|---|---|
| `gta6_native_rtas_ctor` | `XboxBvhBuilder::XboxBvhBuilder(dev, useCompute)` | `0x0247944f`（1 处） | `0x02478500` `sga::Device::Init` 初始化 24B 构建器句柄 |
| `gta6_native_rtas_dtor` | `XboxBvhBuilder::~XboxBvhBuilder()` | `0x0248b591`（1 处） | `0x0248b540` 设备销毁清理 |
| `gta6_native_rtas_get_prebuild_info` | `GetRaytracingAccelerationStructurePrebuildInfo` | `0x000754db`、`0x04ee2b1f`、`0x056ac14e`、`0x056ac1c2`（4 处） | `0x00075480`（几何 BLAS 预计算）、`0x04ee2a00`（动态网格 BLAS 预计算）、`0x056ac100`（`CTlasManager` 双模式 TLAS 预计算） |
| `gta6_native_rtas_set_64bit_morton` | `Set64BitMortonCodes(bool)` | `0x00fe4ff9`、`0x00fe52aa`、`0x00fe5365`、`0x00fe53d0`、`0x0249049b`、`0x02490836`、`0x056ac119`、`0x056ac18d`（8 处） | 在 TLAS 与大世界跨度 BLAS 构建前后切换 64 位/32 位 Morton 码（PC DXR 驱动内部自动管理，原生空操作） |
| `gta6_native_rtas_build_batched2x` | `BuildRaytracingAccelerationStructureBatched2X` | 直接 `call`：`0x00fe4fec`、`0x00fe5352`、`0x00fe53c3`、`0x02490784`、`0x02490829`；函数指针 `lea rsi`：`0x00fe51e9`、`0x024904a9`（7 处） | `0x00fe4e50` 与 `0x02490110`：接收 `0x50` 字节 `RageBatchedRtasDesc2` 数组批量录制 BLAS/TLAS 构建与 PostbuildInfo |
| `gta6_native_rtas_copy` | `CopyRaytracingAccelerationStructure` | `0x00bd989b`、`0x00ea6ce6`、`0x024909ef`（3 处） | `0x00bd96a0`、`0x00ea6c60`、`0x024908f0`：BLAS 压缩/紧凑拷贝 |
| `gta6_native_rtas_rehydrate_batched2x` | `RehydrateRaytracingAccelerationStructureBatched2X` | `0x00fe5573`、`0x02490bce`、`0x02490d81`（3 处） | `0x00fe4e50`、`0x02490a20`：静态世界/室内流送 `core_bvh4.rpf` 预烘烤 BLAS 块重定位（PC 原生需从几何调 `BuildRaytracingAccelerationStructure`，受 `OI-016` 约束） |

---

## 四、59 个光追计算着色器的遍历模式与 BVH 字段读取分析

`assets/shaders.dxil.pak` 中 `uses_memory_rt == true`（`e.flags & 0x02`）的着色器共 **59 个**（全部为 Compute Shader；其中 36 个使用 32 位偏移 `image_bvh_intersect_ray` `0xe6`，23 个使用 64 位地址 `image_bvh64_intersect_ray` `0xe7`），每个着色器同时包含 `6 ~ 460` 条 `global_load_*` 指令，并通过 `USER_VIEW_ADDRESS`（`0x101`/`0x102`，共 `108~109` 对）获取 `1 ~ 3` 个级联 TLAS 的 64 位基址。

### 4.1 三种光线遍历模式（按功能与命中后载荷划分）

| 遍历模式 | 数量 | 涉及着色器家族与代表入口 | 遍历行为与 `RayQuery` 对应目标 |
|---|---:|---|---|
| **模式 A：AnyHit 遮挡/可见性阴影查询（含半透明 Alpha Mask 测试）** | **30** | `rtdirectionalshadows`（25 个）、`shadowmask`（2 个）、`sr_tracing:CS_RaytraceShadows_{Mixed,Shared}`（2 个）、`deferred_tiled:CS_LaserLightShadowRaytracing`（1 个） | 仅判定 `[t_min, t_max]` 内是否存在遮挡（GI-only 阶段均关闭不运行）。 |
| **模式 B：ClosestHit VBuffer / 材质载荷采集（GI 探针、漫反射与镜面反射）** | **27** | **GI 必跑 21 个**：`indirect_diffuse_lighting`（13 个：`CS_ScreenProbes_TraceRays_*_BVH_*` 8、`CS_DeferredGather_*` 4、`CS_PPR_Raytrace` 1）+ `indirect_light_probes`（8 个：`CS_IrradianceCache_{ShadowTrace,GatherVBuffer}*` 4、`CS_Primary_GatherVBuffer*` 2、`CS_GatherAlphaVBuffer*` 2）；<br>非 GI 镜面反射 6 个：`sr_tracing:CS_RaytraceVBuffer_*`（6 个，GI-only 关闭） | 求最近命中三角形（或 `IrradianceCache_ShadowTrace` 的可见性遮挡），输出/消费 `(InstanceID, InstanceContribution + GeometryIndex, PrimitiveIndex, Barycentrics, FrontFace, RayT)`；**21 个 GI 着色器 0 次读取 BVH 叶节点顶点坐标**，仅 6 个 `sr_tracing:CS_RaytraceVBuffer_*` 读取叶节点三顶点坐标。 |
| **模式 C：ClosestHit 纯几何距离 / 物理碰撞法线查询** | **2** | `deferred_tiled:CS_ComputeClosestDepth_b7f77d55_Wrapped`（1 个）、`GpuParticleCollision:CS_CollisionRaytraced_2776e795_Wrapped`（1 个） | 遍历 **1 个 TLAS** 求最近几何命中距离 `t`（GI-only 阶段关闭不运行）。 |

### 4.2 着色器直接读取的 RDNA2 BVH4 内存字段（参见 `gfx10_dxil/src/bvh.rs` 与 ISA 取证）

在原 Xbox RDNA2 指令流中，`image_bvh*_intersect_ray` 只负责单节点（1 个 Box4 或 1 个含至多 4 三角形的叶节点）相交算术，**遍历栈、实例矩阵变换与命中后图元载荷全部由着色器自己的 `global_load_*` 指令直接读内存完成**：

1. **节点指针低 3 位类型编码（`kind = node_ptr & 7`，节点字节偏移 `((node_ptr >> 3) << 6)`）**：
   - `kind 0..3`：64 字节三角形叶节点内的第 `0..3` 个三角形；
   - `kind 4`：64 字节 FP16 AABB 四叉内部节点（`+0..15` 为 4 个 `u32` 子节点指针，`0xFFFFFFFF` 表示空；`+16..63` 为 4 组 `min/max` `f16x6` 包围盒）；
   - `kind 5`：128 字节 FP32 AABB 四叉内部节点（`+0..15` 为 4 个 `u32` 子节点指针；`+16..111` 为 4 组 `min/max` `f32x6` 包围盒）；
   - `kind 6`：**128 字节 RDNA2 Instance 节点**（硬件 `image_bvh*` 指令不读它，**100% 由着色器 `global_load_*` 解析**）：
     - `+0..15`（`dwordx4`）：实例关联的 BLAS 基址/根节点编码、Instance Mask（8 位可见性掩码）、节点 Flags（含双面/剔除翻转与不透明标记）；
     - `+16..63`：世界→对象空间（World-to-Object）3×4 仿射逆变换矩阵；
     - `+64..111`：对象→世界空间（Object-to-World）3×4 变换矩阵、`InstanceID` / `InstanceContribution` 与自定义几何载荷偏移；
   - `kind 7`：自定义过程图元（当前 59 个着色器未命中此分支）。
2. **加速结构头部与叶节点内嵌载荷**：
   - TLAS / BLAS 头部：着色器从 `USER_VIEW_ADDRESS`（`0x101`/`0x102`）拼出 64 位加速结构起始地址后，先用 `global_load_*` 读取头部根节点偏移/包围盒与实例计数（空 TLAS 直接跳过遍历）；
   - 64 字节三角形叶节点（`kind 0..3`）：`+0..59` 存放最多 5 个共享顶点的 `f32x3` 坐标，`+60..63` 存放 4 个三角形各自的顶点重排索引字节，旁路槽存放 `PrimitiveIndex` 与 `GeometryIndex`。

---

## 五、59 个光追计算着色器完整索引表（`assets/shaders.dxil.pak`，标注 21 个 GI 目标）

| # | 家族 | 着色器名 | 16B DXBC Digest | 模式 | TLAS 数 | GI 中档必跑 |
|---:|---|---|---|---:|---:|:---:|
| 1 | `GpuParticleCollision` | `CS_CollisionRaytraced_2776e795_Wrapped` | `d32cbcbfff6a0c0480b506d8f7d658f9` | C | 1 | 否 |
| 2 | `deferred_tiled` | `CS_ComputeClosestDepth_b7f77d55_Wrapped` | `1da09d67b46735c955788fc247acf9fc` | C | 1 | 否 |
| 3 | `deferred_tiled` | `CS_LaserLightShadowRaytracing_c3ab3042_Wrapped` | `e4b6b9450912698eeae62c393c63d8c7` | A | 1 | 否 |
| 4 | `indirect_diffuse_lighting` | `CS_DeferredGather_Mixed_21653e30_Wrapped` | `b3b8ff8d355285ee91d895e7af660f59` | B | 1 | **是（GI）** |
| 5 | `indirect_diffuse_lighting` | `CS_DeferredGather_Mixed_Wave32_668928d8_Wrapped` | `1dbb152ba86a3f78202086ea16eead2a` | B | 1 | **是（GI）** |
| 6 | `indirect_diffuse_lighting` | `CS_DeferredGather_Shared_21653e30_Wrapped` | `e02eae8ec1dacc87164411c80857f8d8` | B | 1 | **是（GI）** |
| 7 | `indirect_diffuse_lighting` | `CS_DeferredGather_Shared_Wave32_93b27ba0_Wrapped` | `b4e5cd9e7821f8df006ad59288a3f3e8` | B | 1 | **是（GI）** |
| 8 | `indirect_diffuse_lighting` | `CS_PPR_Raytrace_20903719_Wrapped` | `60bb362732bbff593c31453b25396a3c` | B | 2 | **是（GI）** |
| 9 | `indirect_diffuse_lighting` | `CS_ScreenProbes_TraceRays_BVH_Mixed_ShaderBinning_1b4df702_Wrapped` | `f26d9e88200b6acf606b041f7438e076` | B | 2 | **是（GI）** |
| 10 | `indirect_diffuse_lighting` | `CS_ScreenProbes_TraceRays_BVH_Mixed_ShaderBinning_WithFar_1b4df702_Wrapped` | `932bce408feed6b93bd0eee5b51ab19f` | B | 3 | **是（GI）** |
| 11 | `indirect_diffuse_lighting` | `CS_ScreenProbes_TraceRays_BVH_Shared_ShaderBinning_1b4df702_Wrapped` | `8fa0bcb64efb82f1cce475868770749c` | B | 2 | **是（GI）** |
| 12 | `indirect_diffuse_lighting` | `CS_ScreenProbes_TraceRays_BVH_Shared_ShaderBinning_WithFar_1b4df702_Wrapped` | `253337388fcda0d976d4bcb56d59a0af` | B | 3 | **是（GI）** |
| 13 | `indirect_diffuse_lighting` | `CS_ScreenProbes_TraceRays_RayBinning_BVH_Mixed_ShaderBinning_43a82a92_Wrapped` | `58b5b109afd3952c09e22150f4f8328d` | B | 2 | **是（GI）** |
| 14 | `indirect_diffuse_lighting` | `CS_ScreenProbes_TraceRays_RayBinning_BVH_Mixed_ShaderBinning_WithFar_43a82a92_Wrapped` | `cedd4718c72e757ef9c18237d4fc6dad` | B | 3 | **是（GI）** |
| 15 | `indirect_diffuse_lighting` | `CS_ScreenProbes_TraceRays_RayBinning_BVH_Shared_ShaderBinning_WithFar_ff46f98f_Wrapped` | `3dcbb353b81ebddaa8dfadfe69642b7a` | B | 3 | **是（GI）** |
| 16 | `indirect_diffuse_lighting` | `CS_ScreenProbes_TraceRays_RayBinning_BVH_Shared_ShaderBinning_ff46f98f_Wrapped` | `1dfa276634207ac4ece44b6e75e6fa59` | B | 2 | **是（GI）** |
| 17 | `indirect_light_probes` | `CS_GatherAlphaVBuffer_WithFar_e491b82f_Wrapped` | `aa46d0c16cb0027560f6bef0648d958c` | B | 2 | **是（GI）** |
| 18 | `indirect_light_probes` | `CS_GatherAlphaVBuffer_e491b82f_Wrapped` | `5c60c1ebc3f4131b17af8733caffaf70` | B | 1 | **是（GI）** |
| 19 | `indirect_light_probes` | `CS_IrradianceCache_GatherVBuffer_WithFar_cc76bb5a_Wrapped` | `d80407519228b4a688852a8717682564` | B | 3 | **是（GI）** |
| 20 | `indirect_light_probes` | `CS_IrradianceCache_GatherVBuffer_cc76bb5a_Wrapped` | `dc44fc05e6bb57b514798b605bfe90e8` | B | 2 | **是（GI）** |
| 21 | `indirect_light_probes` | `CS_IrradianceCache_ShadowTrace_WithFar_ad5ad774_Wrapped` | `b2839b857e4608f62561de412b766752` | B | 2 | **是（GI）** |
| 22 | `indirect_light_probes` | `CS_IrradianceCache_ShadowTrace_ad5ad774_Wrapped` | `0b0483830caef15c65a27d2d424143db` | B | 1 | **是（GI）** |
| 23 | `indirect_light_probes` | `CS_Primary_GatherVBuffer_WithFar_cc76bb5a_Wrapped` | `28830a0114adcf5aeaf0133efc45bd9f` | B | 3 | **是（GI）** |
| 24 | `indirect_light_probes` | `CS_Primary_GatherVBuffer_cc76bb5a_Wrapped` | `d4780c65d668b091ac21d24dcf979e25` | B | 2 | **是（GI）** |
| 25 | `rtdirectionalshadows` | `CS_RTDistantLODLightShadow_1f264f64_Wrapped` | `71830da680a83bd92506bea03c1e7ad8` | A | 2 | 否 |
| 26 | `rtdirectionalshadows` | `CS_RTDistantShadowTrace32_Tiled_d6296256_Wrapped` | `7b523821b80616110b9c4fb87f30359e` | A | 2 | 否 |
| 27 | `rtdirectionalshadows` | `CS_RTDistantShadowTraceLeakPlug32_Tiled_d6296256_Wrapped` | `0bd2422c36a7f49aeb5431e75809be59` | A | 3 | 否 |
| 28 | `rtdirectionalshadows` | `CS_RTDistantShadowTraceLeakPlugTemporalUpsample4X32_Tiled_d6296256_Wrapped` | `61817dce4fa7f8fa8e1633c4f3b605c` | A | 3 | 否 |
| 29 | `rtdirectionalshadows` | `CS_RTDistantShadowTraceTemporalUpsample4X32_Tiled_d6296256_Wrapped` | `b869670766fae914b3f6dc75388a9da9` | A | 2 | 否 |
| 30 | `rtdirectionalshadows` | `CS_RTShadowTrace32HQFarOnly_e7bb4f6b_Wrapped` | `11bc9eb74dd9e72cba91a4701fd2de91` | A | 1 | 否 |
| 31 | `rtdirectionalshadows` | `CS_RTShadowTrace32HQ_0c84ea88_Wrapped` | `0ec392cd8a83f758a25a3c1470b14506` | A | 2 | 否 |
| 32 | `rtdirectionalshadows` | `CS_RTShadowTrace32HQ_TiledFarOnly_878e50eb_Wrapped` | `307c85a98da880f25de6f5210506df05` | A | 1 | 否 |
| 33 | `rtdirectionalshadows` | `CS_RTShadowTrace32HQ_Tiled_bfd3b062_Wrapped` | `7e9f4d75149c5673624656daa620e24b` | A | 2 | 否 |
| 34 | `rtdirectionalshadows` | `CS_RTShadowTrace32TemporalHQFarOnly_e7bb4f6b_Wrapped` | `7ccbdae06eb26d2d9c8e6f64318dcde0` | A | 1 | 否 |
| 35 | `rtdirectionalshadows` | `CS_RTShadowTrace32TemporalHQ_0c84ea88_Wrapped` | `2ad7470b13cdd9d426de18e44f44b268` | A | 2 | 否 |
| 36 | `rtdirectionalshadows` | `CS_RTShadowTrace32TemporalHQ_OneOver2RPPFarOnly_e7bb4f6b_Wrapped` | `77214f3b48003ff71cd87e1db9834e97` | A | 1 | 否 |
| 37 | `rtdirectionalshadows` | `CS_RTShadowTrace32TemporalHQ_OneOver2RPP_0c84ea88_Wrapped` | `778382c7ea6d0871435ffae588954d71` | A | 2 | 否 |
| 38 | `rtdirectionalshadows` | `CS_RTShadowTrace32TemporalHQ_OneOver2RPP_TiledFarOnly_878e50eb_Wrapped` | `9ee0d6f8fd87f7de5b7823ff4eac8989` | A | 1 | 否 |
| 39 | `rtdirectionalshadows` | `CS_RTShadowTrace32TemporalHQ_OneOver2RPP_Tiled_bfd3b062_Wrapped` | `a62d11a6bef57571a1ab8e73e10c470b` | A | 2 | 否 |
| 40 | `rtdirectionalshadows` | `CS_RTShadowTrace32TemporalHQ_OneOver4RPPFarOnly_e7bb4f6b_Wrapped` | `60f65a0739c06c35e7c51c8855d32c22` | A | 1 | 否 |
| 41 | `rtdirectionalshadows` | `CS_RTShadowTrace32TemporalHQ_OneOver4RPP_0c84ea88_Wrapped` | `7fbe6e1dfe06a3a5f555fe8fc09ac543` | A | 2 | 否 |
| 42 | `rtdirectionalshadows` | `CS_RTShadowTrace32TemporalHQ_OneOver4RPP_TiledFarOnly_878e50eb_Wrapped` | `bb600289cbf42b0a5e98cd9cbeb14044` | A | 1 | 否 |
| 43 | `rtdirectionalshadows` | `CS_RTShadowTrace32TemporalHQ_OneOver4RPP_Tiled_bfd3b062_Wrapped` | `2b0e7e48c95b73f6783a261cb172ba92` | A | 2 | 否 |
| 44 | `rtdirectionalshadows` | `CS_RTShadowTrace32TemporalHQ_OneOver8RPPFarOnly_e7bb4f6b_Wrapped` | `6d393f01c84304589f80d9016b0818a1` | A | 1 | 否 |
| 45 | `rtdirectionalshadows` | `CS_RTShadowTrace32TemporalHQ_OneOver8RPP_0c84ea88_Wrapped` | `e62c742141f08a759eb5602bca558f9c` | A | 2 | 否 |
| 46 | `rtdirectionalshadows` | `CS_RTShadowTrace32TemporalHQ_OneOver8RPP_TiledFarOnly_878e50eb_Wrapped` | `e31db7cdb04110ddc674fd0ced8e18ae` | A | 1 | 否 |
| 47 | `rtdirectionalshadows` | `CS_RTShadowTrace32TemporalHQ_OneOver8RPP_Tiled_bfd3b062_Wrapped` | `9dd5b69273710bd8f0f65c96d3b9e886` | A | 2 | 否 |
| 48 | `rtdirectionalshadows` | `CS_RTShadowTrace32TemporalHQ_TiledFarOnly_878e50eb_Wrapped` | `89db99696fc99a870da2b1c2491463d5` | A | 1 | 否 |
| 49 | `rtdirectionalshadows` | `CS_RTShadowTrace32TemporalHQ_Tiled_bfd3b062_Wrapped` | `b0e8dc468c126be7fb590f9351e1eeea` | A | 2 | 否 |
| 50 | `shadowmask` | `CS_TraceShadowRays_Checkerboard_c568be8a_Wrapped` | `6497e1581ce50123b860aae7c8ba3afd` | A | 1 | 否 |
| 51 | `shadowmask` | `CS_TraceShadowRays_Fullres_f554d195_Wrapped` | `ff9aae55aa673097eb8c23a0dc145fe8` | A | 1 | 否 |
| 52 | `sr_tracing` | `CS_RaytraceShadows_Mixed_22f3acbc_Wrapped` | `87151e32d61955e424e15495ecaef153` | A | 2 | 否 |
| 53 | `sr_tracing` | `CS_RaytraceShadows_Shared_9fc54f22_Wrapped` | `02e8f793d1d56422f3d834e9f5b2f5aa` | A | 2 | 否 |
| 54 | `sr_tracing` | `CS_RaytraceVBuffer_RayBinning_ShaderBinning_Mixed_WithFar_ca043b62_Wrapped` | `c9ba3fca4be44945f4e11152311c0059` | B | 3 | 否 |
| 55 | `sr_tracing` | `CS_RaytraceVBuffer_RayBinning_ShaderBinning_Mixed_ca043b62_Wrapped` | `4c8e6b60bd8af9efed3a63f27855cfc4` | B | 2 | 否 |
| 56 | `sr_tracing` | `CS_RaytraceVBuffer_RayBinning_ShaderBinning_Shared_507353b4_Wrapped` | `2adc72bc50cdfc044ce7da4b0cf22c30` | B | 2 | 否 |
| 57 | `sr_tracing` | `CS_RaytraceVBuffer_RayBinning_ShaderBinning_Shared_WithFar_507353b4_Wrapped` | `4ea38322328b3470cb43fe6ee4adb9df` | B | 3 | 否 |
| 58 | `sr_tracing` | `CS_RaytraceVBuffer_ShaderBinning_WithFar_cc9d9f89_Wrapped` | `8f62b5d5ce6bdc23820c428396d2fd61` | B | 3 | 否 |
| 59 | `sr_tracing` | `CS_RaytraceVBuffer_ShaderBinning_cc9d9f89_Wrapped` | `a3d7a44a0e12b4cbeeb416038dd88011` | B | 2 | 否 |

---

## 六、光追关闭（`raytracing = off`）时 4 个 BVH/TLAS 根门控产物的全二进制读取方交叉引用证明

为确保光追关闭（`raytracing = off`）时，引擎没有任何非光追路径把跳过构建的缓冲误当作有效加速结构使用，已对 `game_scarlett_master.exe` 全 `.text` 节做穷举 RIP 相对寻址与 `.pdata` 调用链反汇编核验：

### 6.1 `gta6_native_bvh_init_template_a`（`0x00cc572c -> 0x05c0c2b0`）与 `gta6_native_bvh_init_template_b`（`0x00cc576f -> 0x0325d620`）

- **目标全局对象**：`0x00cc574c..0x00cc5764` 将 `Template_A`（`0x80` B）拷入 `0x0840db40..0x0840dbc0`；`0x00cc5787..0x00cc579f` 将 `Template_B`（`0x80` B）拷入 `0x0840dbc0..0x0840dc40`。
- **非光追期望初始值（不能统一填 0）**：
  - RAGE 自身的 CRT 静态默认构造函数 `0x05ed74d0..0x05ed756e` 将未构建的 `CBvhProceduralMeshTemplate` 初始化为 `+0x00 = 0xFFFF_0000`、`+0x38 = 0xFFFF_0000_0000_0000`、其余字节 `0`；[dxr.rs](runtime/native/src/dxr.rs) 中的 `init_empty_bvh_template_default_ctor` 严格按该构造函数初始化。
- **`[0x0840db40, 0x0840dc40)` 全 EXE 全部 51 条 RIP 相对指令（共归属 8 个函数）清单**：

| # | 函数范围（`.pdata`） | 访问指令 RVA | 访问字段 | 调用链与光追关闭时行为 |
|---|---|---|---|---|
| 1 | `0x05ed74e7..0x05ed7567` | `0x05ed74e7..0x05ed7565`（16 条） | `A/B` 全结构 | CRT 静态默认构造（写 `+0x00=0xFFFF0000`、`+0x38=0xFFFF000000000000`、其余 `0`） |
| 2 | `0x00cc5160..0x00cc57d1` | `0x00cc574c..0x00cc57a3`（8 条） | `A/B` 全结构 | 启动期写入点（将 `0x00cc572c` / `0x00cc576f` 的 `sret` 写入全局缓冲） |
| 3 | `0x0325e830..0x0325eb54` | `0x0325e9d9..0x0325eafe`（15 条） | `A/B +0x18/+0x28/+0x70/+0x78` | **非光追退出/重置也会执行**（由 `0x02605a24` 调用）：每处均先 `test rcx, rcx; je` 判空，`+0x18/+0x70/+0x78 == 0` 时安全跳过释放 |
| 4 | `0x03260d50..0x03260da9` | `0x03260d5f..0x03260d8e`（4 条） | `A/B +0x18/+0x28` | **纯光追路径**：全 EXE 唯一调用者为 `0x016ef290` 内的 `0x016f20da` 与 `0x016f221b`，光追关闭时不执行 |
| 5 | `0x03261fd0..0x0326605b` | `0x03264e84..0x03265fb1`（5 条） | `A+0x00/+0x18`, `B+0x00` | **纯光追路径**：全 EXE 唯一调用者为 `0x016ef290` 内的 `0x016efab7`，光追关闭时不执行 |
| 6 | `0x055751e0..0x05575530` | `0x055752ce`（1 条） | `&Template_A -> r8`（传给 `0x04e93bd0`） | 唯一调用者 `0x0325f64f`：前置 `0x0325f63b: call 0x04fd8590` 在 TLAS 未分配时返回 `0` 跳过；且 `0x04e93bd0` 入口检查 `([r8+0x20] \| [r8+0x18]) == 0` 立即返回 `0xFFFFFFFF` |
| 7 | `0x0325fce0..0x0326000f` | `0x0325fda1`（1 条） | `&Template_A -> r8`（传给 `0x04e93bd0`） | 唯一调用者 `0x0325f677`：同 #6 双重门控跳过 |
| 8 | `0x04e93230..0x04e93a0b` | `0x04e934ee`（1 条） | `&Template_A -> r8`（`0x04e935e2` 调 `0x04e93bd0`） | 唯一调用者 `0x0325f687`：同 #6 双重门控跳过 |

### 6.2 `gta6_native_bvh_frame_update`（`0x0093cd9c -> 0x016ef290`）与 `gta6_native_tlas_ensure_allocated`（`0x0022c941 -> 0x0022c990`）

1. **`bvh_frame_update`（`0x016ef290`）**：唯一调用点 `0x0093cd9c`（`CRenderPhaseBuildRaytracing::Execute`），保留外层 `0x05003ee0` / `0x05004160` 线程同步；开启光追时直通执行每帧动态 BLAS/TLAS 构建。
2. **`tlas_ensure_allocated`（`0x0022c920 -> 0x0022c941: jmp 0x0022c990`）**：关闭光追时将 `[tlas_mgr + 0x104/0x108/0xee/0x10c]` 置 `0` 走引擎自带 `+0x10c == 0` 返回分支；开启光追时直通 `0x0022c990` 分配主场景级联 TLAS 槽位。

### 6.3 BLAS `Transform3x4` 原生 `GPU_UPLOAD`/`UPLOAD` 放置与空 BLAS 实例保护（`#62`）

1. **构建期消除 `Triangles.Transform3x4` CPU 指针**：
   - 全 `.text` 仅 `0x00075683`（`rt_MakeBvhRecord_Prebuild`）、`0x00acfcbb`（`rt_make_blob_bvh_record`）与 `0x04ee1870`（`rt_bvh_record_copy`）三处填写 `geom_desc.Triangles.Transform3x4`（`+0x08`），原版直接写入 `bvh_record` 尾部的 CPU 地址；
   - `pe_relinker` 在上述三处及堆 `bvh_record` 唯一释放点 `0x00bfaf8a`（`call 0x02489340`）静态重链接至 `gta6_native_bvh_write_transform3x4` / `gta6_native_bvh_record_copy` / `gta6_native_bvh_record_free`，按 `bvh_record` 所属三类内存池（帧环 `0x075a4800[0..1]`、双缓冲整理池 `0x0840a4a0[0..1]`、堆 `0x04d9c140`）直接在持久映射 `GPU_UPLOAD`/`UPLOAD` 缓冲中写入 48B 矩阵并向 `geom_desc.Triangles.Transform3x4` 存入真实 16B 对齐 PC GPU VA（零运行时地址表转换）。
2. **预烘焙 BVH4 容器置空与写入点 `0x0007586d` 非活跃 TLAS 实例 `empty_blas_va()` 构建期重定向**：
   - `0x032631b2`（`mov rax, [r15 + 0x110]`）构建期改写为 `xor eax, eax; nop5`，与 `0x00291a97` 一致全程走无预烘焙 Xbox BVH4 路径；
   - 全 `.text` 唯一 TLAS `D3D12_RAYTRACING_INSTANCE_DESC` 写入循环为 `0x00075809..0x000758ad`：标志位由唯一调用点 `0x0007585c -> 0x055aceb0` 在 `0x055aceff` 构建期直接屏蔽 `0xC0` 输出纯 PC DXR `0x0..0xF`；BLAS 地址写入点 `0x0007586d..0x00075898` 通过 `pe_relinker` 构建期重链接至 `gta6_native_tlas_write_instance_desc`——当 drawable 无侧车或 `get_prebuild_info == 0`（`blas_va == 0`）时，直接在写入点写入启动期构建的 0 图元原生 `BOTTOM_LEVEL` 空加速结构 `empty_blas_va()` 与 `InstanceMask = 0`，否则直接写入真实 PC `blas_va`（零运行时 `InstanceDescs` 扫描、零 GPU→CPU 反向地址查表，且严格保持后续实例的 `SV_InstanceIndex` 不变）。

---

## 七、历史关光追对比基线与原生 RayQuery GI 实测验收记录

- **离线全量 `.g6rg` 几何侧车转换（阶段 5b，`0757c84`）**：
  - 样本外推估算：`21.1 ~ 24.0 GB`、耗时 `4.5 ~ 6.0 min`；
  - 全量实测结果：7 个 `.g6rg` 侧车文件（覆盖 `1,440` 个归档、**`4,336,695` 个几何体**）总计 **`44.95 GiB`（`48.27 GB`）**，全量转换耗时 **`296.4s`（`4.94 min`）**，由 `assets/pc_rt_geom_signatures.tsv` SHA-256 清单校验（篡改 1B 反例拒绝加载），真卡 3D 全程 `rt_geom miss = 0`。
- **序章固定回归帧（“是为了我妈才偷的。”，女主角脸部 ROI `[x=800..1000, y=370..650]`，`Rec.709`，接近全黑 `L < 10`）**：
  - 关光追基线（`#38`）：平均亮度 **`14.9`**（`14.84`），接近全黑像素占比 **`49.1%`**；
  - 开光追历史记录（`#23`，旧采样器）：平均亮度 **`26.9`**（`26.89`），接近全黑像素占比 **`21.0%`**；
  - 当前 `2560x1440` `1:1` 关 GI（`#68`）：平均亮度 **`54.2`**（`54.23`），接近全黑像素占比 **`4.1%`**；
  - **当前 `2560x1440` `1:1` 开启原生 RayQuery GI（`#79` / `#75`，提交 `ffddc81`）**：警灯红光亮相位（`#79` `t_anc=51.02s`，与 `#23` 同相位）平均亮度 **`81.8`**（`81.84`）、接近全黑占比 **`1.6%`**；警灯暗相位（`#75` `t_anc=51.03s`，与 `#68` 同相位）平均亮度 **`56.4`**（`56.39`）、接近全黑占比 **`2.5%`**。
- **安全屋白天一楼客厅同一房间开 GI 前后对比与稳态帧耗时（RX 9070，`2560x1440` `1:1`，锚点后 `30..60s`）**：
  - **关 GI（`#78`）**：室内天花板木梁、墙壁与餐桌区域几乎全黑（全画面均值 `45.1`、顶梁 ROI 均值 `24.9`），`30..60s` 稳态 **`29.82 ms/帧`（`33.53 fps`）**（同存档 `#65` 为 `29.42 ms/帧 = 33.99 fps`）；
  - **开启原生 RayQuery GI（`#77`，`GI=中档`、`光追阴影=关`）**：窗外阳光经多次间接弹射自然照亮木地板、墙面、斜顶木梁、中柱与玻璃生态缸（全画面均值 `80.5`、顶梁 ROI 均值 `58.8`、近场球黑斑与反射条纹全部消除），`30..60s` 稳态 **`77.88 ms/帧`（`12.84 fps`）**（每帧 `5` 次 GI `RayQuery` 计算派发，`3d_rt_dispatches=3,795`、`3d_rtas_builds=44,531`、`rt_geom=(56310/0/27266)`、`precompiled DXIL missing = 0`、`d3d12_errors = 0`）。对比图归档于 `build/report_20261210_rt_gi/`。

---

## 八、游戏光追池（`g_mem_bvh_arena`）在 PC 上不建

**这一节只记录调查结论，没有改任何代码。** 起因是 `docs/native/RTAS_LEDGER.md`（提交 `57d7207`）测出：游戏启动时按
`[0x084207E0] = 500 MiB` 建了一块自己的光追结构池（对象指针在 `0x08420808`），而 13.3 万次构建里目标地址落在池里的
是 **0 次**。于是先查清楚这块池到底有没有被游戏自己的代码用着，再决定要不要在构建期去掉它。

### 8.1 结论（先说结果）

**不建这块池这件事，现在做不了，要先查另一个问题**：`0x0840DB20` 那张表是游戏自己的"光追池分配失败"计数，
它在真卡上**今天就是非零的**（`rl_city_3` 载入瞬间峰值 67/28、稳定段每次采样 0~8），说明游戏现在就已经有
BVH 记录拿不到池内存。把池去掉会让这些失败变成"全部失败"，光追物体很可能消失。

同时，池对象指针一为空，`.text` 里有 **4 处会在 PC 上执行、且没有判空** 就直接解引用 `[0x08420808]` 的代码
（见 8.4）。综合两条，`DSH-5` 的第一段决定是"停"，没有进入改 EXE 的阶段。

### 8.2 失败计数（`0x0840DB20` / `0x0840DB28`）是什么

- 它是一张 **按槽位索引的 qword 数组**，索引来自 `[0x0840D8A8]`。10 个写入点都是同一个形状：
  `lea rcx, [0x0840DB20]; inc qword ptr [rcx + rax*8]`。
  地址：`0x000753DB`、`0x00292054`、`0x002923B8`、`0x0029360A`、`0x00293A9C`、`0x016EF65D`、`0x04EE1620`、`0x04EE294C`、`0x0503CA87`
  （`0x016EF65D` 是 `mov [r9+rax*8], rcx`，`0x0325EDAE/0x0325EDB2` 是下面说的翻转）。
- 每个写入点都在 **分配失败分支** 上，典型形态是
  `0x00292036 call [rax+0x80]`（向池对象查可用字节）→ `0x00292042 cmp rax, rsi`（对比需求）→ `0x00292045 jae` 成功 →
  失败才 `0x00292054 inc`。所以它是**池分配失败次数**，不是字节数。
- **为什么会变小**：`0x0325ED20` 每次运行都会把另一个槽抄到当前槽再翻转索引
  （`0x0325EDAE mov rcx,[rcx+rdx]`、`0x0325EDB2 mov [rdx+rax*8],rcx`、`0x0325EDBB mov [0x0840D8A4],eax`），
  它不是"每帧清零"，而是**双缓冲轮转**，读到的值是"这一段区间内的失败次数"。真卡数据也吻合：载入瞬间冲到 26~48，
  之后每次采样回落到 0~8。
- **涨了是不是有物体拿不到内存**：是。失败分支直接放弃这次分配（跳 `0x29312B` / 返回 0），调用方拿不到 BVH 记录。

### 8.3 建池链

| 地址 | 作用 | 证据 |
|---|---|---|
| `0x00BFB0B0` | 建/重建池（比较尺寸，变了才重建） | `0x00BFB0CC mov rax,[0x084207F0]` 存旧值到 `[rsp+0x50]`；`0x00BFB46B mov rsi,[0x084207E0]`；`0x00BFB472 cmp rsi,[rsp+0x50]`；`0x00BFB477 je` 跳过 |
| `0x0325E740` | 决定尺寸（250/500/700 MiB） | `0x0325E7DA call 0x75140`；`0x0325E7E6 mov ecx,0x1f400000`；`0x0325E7FF cmovne rcx,rax`；`0x0325E808 mov [0x084207E0],rcx` |
| `0x05B1A6E0` | 建池对象；**唯一一次** `xmem_alloc_wc_256_or_break` | `0x05B1A71A call 0x56ABF90`，`rcx` 就是传进来的尺寸（500 MiB）；返回的 VA 写进 `[0x075A47E8]`，随后 `0x05B1A75A call 0x4d9c160` 申请 0xA0 字节建对象 |
| `0x056ABF90` | `xmem_alloc_wc_256_or_break` | 全 `.text` 只有 `0x0022CB16`、`0x05B1A71A` 两处调用，前者走的是 `0x56ABF80`/`0x56ABF90` 的正常路径 |

- **调用时机**：图形设备初始化阶段，一次性建好（`DSH-4` 实测 500 MB 资源约在启动 4.3 s 建立，早于 3D 锚点）；
  之后每次进 `0x00BFB0B0` 都因为尺寸没变而跳过重建。
- **0x00BFB0B0 的上层调用点**：`.text` 里既没有 `call 0xbfb0b0`，`.rdata`/`.data` 里也没有指向它的函数指针，
  是从运行时填充的表里间接调用进来的；本次没有继续追到那层表。

### 8.4 `0x08420808` 的所有读者（池为空时会不会炸）

| 地址 | 所在函数 | 读/写 | PC 上会执行吗 | 池为空时 |
|---|---|---|---|---|
| `0x00075454` | `0x00075440` | 读 | **已替换**（`dxr_rtas_pool_alloc_0x75440`） | 不执行 |
| `0x002191C0` | 独立 thunk | 读 | 会 | 有判空：`0x002191C7 test rcx,rcx; 0x002191CA je` |
| `0x00292024` | `0x00291A00` | 读 | 会（只在该函数 `0x00291A97` 一处打过补丁，其余原样） | **无判空**：`0x0029202F mov rax,[rcx]` 直接解引用 |
| `0x016F223B` | `0x016EF290`（`bvh_frame_update`） | 读 | 会 | **无判空**：`0x016F2242 mov rax,[rcx]`、`0x016F2245 call [rax+0x128]` |
| `0x04EE290D` | `0x04EE28E0` | 读 | 会 | **无判空**：`0x04EE291B mov rax,[rcx]` |
| `0x00BFAFBD`、`0x00BFAFD9` | `0x00BFAFB0`（释放路径） | 读 | 会（我们只在自己地址上截走，非自家地址转给它） | 有判空：`0x00BFAFC4 test rcx,rcx; 0x00BFAFC7 je 0xbfafed` |
| `0x02483969` | `0x02482C70`（关机清理） | 读 | 会 | 未判空即传参：`0x02483969 mov rcx,[0x08420808]`、`0x02483970 call 0x58367a0` |
| `0x0248397E` | `0x02482C70` | 写 0 | 会 | 把指针清空（关机） |

`0x084207F0`（尺寸缓存）10 处、`0x084207E0`（配置尺寸）4 处都是纯数据读写，不解引用对象，池为空不会出错。

### 8.5 要改的话改哪里（只写方案，没有实施）

要让游戏根本不申请这 500 MB，最小改动点是 `0x00BFB47C`（`call 0x5b1a6e0`，5 字节 `e8 5f f2 f1 04` → 5 个 `cc`），
并把 `0x00BFB481` 写 `0x084207F0` 的那 7 字节一起去掉，使"尺寸缓存"也保持 0。但按 8.1 的两条理由，
现在不能上这个补丁：先要解决 8.2 的分配失败，并且要给 8.4 里那 4 处补上判空（或在构建期把它们改成走空实现）。

**接下来该做的是**：先查清 8.2 的失败是谁引起的（是不是我们替换的 `0x00075440` 让游戏那边的"已用字节"失真），
再谈删池。

### 8.6 补记（DSH-6）：账目的两条写入路径与 `+0x80` 的真实来源

- **加**：全 `.text` 只有 4 处写 `[0x08420800]`，都在 `0x054933C0` 里——
  `0x0549355D add qword ptr [rip+0x2f8d29c], rax`、`0x0549357E`、`0x0549379D`、`0x05493901`（同一形状）。
  它的调用者：`0x016EF290`（`0x016F2231`）、`0x0325ED20`（`0x0325ED70`）、`0x056F6F90`（`0x056F6F9B`、`0x056F6FB8`）。
- **减**：2 处，都在 `0x00BFAEA0`（"批量释放 BVH 记录"函数，按 0x30 步长遍历 `[0x0840A4D0 + idx*16]` 的数组）——
  `0x00BFAEEE sub qword ptr [rip+0x782590b], rax`（rax 由 `0x00BFAEEB shr eax,2` 从记录标志里取尺寸），
  `0x00BFAF6E sub qword ptr [rip+0x782588b], rax`。
- **关键**：我们的补丁打在 `0x00BFAFA0`（原字节 `e9 0b 00 00 00`，是 `jmp 0x00BFAFB0` 的 5 字节 thunk），
  而"减账"指令在 `0x00BFAEA0`——**是另一个函数、另一段代码，不在补丁覆盖范围内**，PC 上照常执行。
  所以"加账还在走、减账被跳过"的怀疑不成立。
- **`vtable +0x80` 返回什么**：池对象 vtable 在 `0x061883A0`（`0x05B1A7F1 lea rax,[rip+0x66dba8]`、`0x05B1A7F8 mov [rsi],rax`）。
  `+0x80` 槽 = `0x04EE2960`（VA `0x144EE2960`），它加锁后 `add rsi,0x38` 再 `call 0x04EE29A0`；
  `0x04EE29A0` 就是 `mov rax,[rcx+0x50]` —— 即 **`[池对象 + 0x88]`**，不是全局 `[0x08420800]`。
  对象布局：`+0x20` = 池基址 VA、`+0x30` = 池大小（都从 `0x05B1A7FB/0x05B1A7FF` 写入），
  `+0xC0` 槽 = `0x04E96400`：`mov rax,[rcx+0x20]; cmp rax,rdx; setbe`、`add rax,[rcx+0x30]; cmp rax,rdx; seta` → "地址是否在池内"。

### 8.7 补记（DSH-7）：两处内存闸门的"需求"来自 `[记录+0x38]`

- **`0x04EE28E0` 有两条闸门，DSH-5 与 DSH-6 各说对一半**：
  1. `0x04EE28E8 mov rax,[0x0840DB10]`（待记）、`0x04EE28EF mov rdx,[0x084207F0]`（池长缓存）、
     `0x04EE28F6 sub rdx,[0x08420800]`（减已用）→ `0x04EE28FD add rax,rdi` → `0x04EE2900 cmp rax,rdx` →
     `0x04EE2903 ja 0x4ee293d`：**"待记 + 需求 > 池长 − 已用"**（DSH-5 的说法）；
  2. `0x04EE292A call 0x04ee2960`（可用字节）→ `0x04EE292F cmp rax,rdi` → `0x04EE2932 jb 0x4ee293d`：
     **"可用 < 需求"**（DSH-6 的说法）。两条都跳同一个 `0x04EE294C` 自增。
- **需求寄存器来源**：`rdi = edx`（`0x04EE28E6 mov edi,edx`），而 `0x04EE28E0` 的全部 5 个调用点都先做
  `mov edx, dword ptr [记录 + 0x38]`（`0x0326A6FD`、`0x0326B6BE`、`0x04EE1C27`、`0x04EE22A1`、`0x0503C1E7`）。
  所以两条闸门比的是**同一个 32 位字段 `[记录+0x38]`**。
- **`0x00292042` 的 `rsi` 也是它**：`0x0029202B mov esi, dword ptr [r14+0x38]`，`r14 = rdi + rdx + 0x10`
  （`0x00291F97 lea r14,[rdi+rdx+0x10]`）。
- **单位**：32 位整数，与 64 位可用字节直接比较；释放路径 `0x00BFAEEB shr eax,2` 说明记录里的尺寸字段
  有一份是以 4 字节为单位的，但闸门用的 `+0x38` 是原值。

### 8.8 补记（DSH-8）：`[0x0840DB10]`（"待记"）是谁加、谁清

- **加**：12 处 `add qword ptr [0x0840DB10], rX`——`0x00075343`(`0x00075240`)、`0x00293707`、`0x002939C2`(`0x00291A00`)、
  `0x0326A725`(`0x03269CD0`)、`0x0326B6F3`(`0x0326B1E0`)、`0x0326C043`(`0x0326BE60`)、`0x04EE15B5`(`0x04EE12F0`)、
  `0x04EE1C48`、`0x04EE22D3`(`0x04EE1950`)、`0x0503C22C`、`0x0503C82B`(`0x0503B340`)、`0x0552D78D`(`0x0552D4C0`)。
  另有成功路径回写：`0x00291FF1 add rdx,[0x0840DB10]` → `0x00292019 mov [0x0840DB10],rdx`（待记 += 需求）。
- **写满**：失败分支 `0x00292058/5F`、`0x0029360E/15`、`0x04EE162C/33` 把 `[0x084207F0]`（500.00）直接写进待记；
  同窗口后续构建的闸门 1（`0x04EE2900`：待记+需求 > 池长−已用）因此必然失败，形成级联。
- **清零**：`0x056F6FD9 mov qword ptr [0x0840DB10],0`，在 `0x056F6F90` 里；同函数还清零两张失败计数表
  （`0x056F6FB1 mov [0x0840DB20],rsi`、`0x056F6FCD mov [0x0840DB28],rsi`），并在前各调 `0x00BFAEA0`（批量释放、减已用）
  与 `0x054933C0`（加已用）。它只有一个调用点 `0x056F6CE5`（函数 `0x056F6CE0`）→ **一次调用 = 一个预算窗口**。
- 实测：`pb_city_1` 第一次失败时待记只有 408.88 MB（`t_anc=32.04`），第一次待记≥450 在其后 0.5 s；失败行里
  "待记==尺寸缓存(500.00)" 只有 3/272。所以"待记≈500"是**失败的结果**（被写满），不是原因。

### 8.9 补记（DSH-9）：需求的来源与这道预算守的东西

- **`0x0007595c` 是间接调用指令**（`ff 15 36 e6 71 06` = `call [0x06793F98]`，IAT 槽被我们改指
  `gta6_native_rtas_get_prebuild_info`），所在函数 `0x00075480..0x00075A08`（BVH 记录构建/提交）。
- **prebuild 的回答进记录的 `+0/+8/+0x10`**：`0x00075962 vmovaps xmm0,[r14]` → `0x00075976 vmovups [rdi],xmm0`
  （result→`+0`、scratch→`+8`）→ `0x00075994 mov [rdi+0x10],rbx`（update scratch）。
- **`[记录+0x38]` 是另一个字段**：`0x000758E8 mov r14,[rsi+8]` → `0x000758EF call 0x4e6cf90`（算下标）→
  `0x00075902 mov rax,[r14+rax*8]` → `0x00075906 mov rax,[rax+0x38]` → `0x0007590A mov [rdi+0x38],rax`。
  这是 EXE 里**唯一**写该字段的地方。所以"待记"加的数不是我们的 prebuild 尺寸。
- **待记 → 已用**：`0x054933C0` 的 4 处 `add [0x08420800],rax` 加的是实际分配字节，不是需求值。
- **500/250/700**：`0x0325E740` 按 `ecx` 分支（0→250 MiB、3→700 MiB、其余看 `call 0x75140`，非 0→250、0→500）；
  PC 实测 `[0x084207E0]=500.0 MB` → 走 500 MiB 档。
- **线索 5 不成立**：`0x056F6F99 xor esi,esi` 之后 `0x056F6FB1 mov [0x0840DB20],rsi`、`0x056F6FCD mov [0x0840DB28],rsi`
  把**两个**失败计数槽都清零；不存在"上窗口的值留在另一个槽"。

### 8.10 补记（DSH-10）：需求的真正来源与重建规模

- `0x00075480` 是 BVH 记录构建的虚函数（无直接调用者）。`rsi`=构建请求：
  `[rsi]` 几何体数组（0x30 步长）、`[rsi+8]` 槽表、`[rsi+0x10]` 标志（bit28 顶层/底层、bits26..27 模式、低 26 位几何体数）、
  `[rsi+0x20]` 记录、`[rsi+0x28]` 输出。
- **记录 `+0x38` 由 `0x00075303` 写**（不是 0x7590A）：`0x000752E1 mov rax,[rcx+0x68]` → `0x000752EB call 0x51aaa0`
  → `0x000752F7 bzhi rcx,rax,0x30` → `0x00075303 mov [rsi+0x38],r8`（`(word[rsi+0x3e]<<48)|size`），
  随后 `0x00075343 add [0x0840DB10],rax` 把低 48 位加进"待记"。
- `0x51AAA0` → `0x5121690`：`r10=[rcx+0x30]`（**Xbox BVH4 blob**），
  `rax=[r10+0x38]`、`edx=[r10+0x14]`，`test r9d,0x2040; cmove rdx,rcx; add rdx,rax; mov [rsi],rdx`
  —— 需求 = **blob 头字段之和**，不是我们的 prebuild 回答。另一路 `[blob+0x20]!=0` 走 `call [vtable+0x40]`。
- 我们的 prebuild 回答进记录 `+0/+8/+0x10`（`0x75962`→`0x75976`、`0x75994`）；prebuild 的 IAT 槽全 EXE 只有 3 处使用
  （`0x7595C`、`0x04EE2B31`、`0x056AC171`，最后一个无直接调用者=虚函数）。
- **`0x056F6F90` 清"待记"是有条件的**：`0x056F6FC7 mov eax,[0x0840A4F4]` → `0x056F6FD4 test` → `0x056F6FD7 jne`
  → 只有为 0 才 `0x056F6FD9 mov qword ptr [0x0840DB10],0`。该 gate 的写者只有 `0x0325EAE5`（=0）与 `0x05B2862F`（=edx）。
  实测 `pk_city_1b` 里 gate 非 0 的行 273/281 —— **"待记"大部分时间不清零**。

### 8.11 补记（DSH-11）：闸门、需求、已用、待记的静态收尾

- **闸门 1/2**（`0x04EE28E0`）：`0x04EE28E8 mov rax,[0x0840DB10]`、`0x04EE28EF mov rdx,[0x084207F0]`、
  `0x04EE28F6 sub rdx,[0x08420800]`、`0x04EE28FD add rax,rdi`、`0x04EE2900 cmp rax,rdx`、`0x04EE2903 ja 0x4ee293d`；
  第二道 `0x04EE292F cmp rax,rdi` / `0x04EE2932 jb 0x4ee293d`（`rax` 来自 `0x04EE292A call 0x04ee2960`）。
- **需求**：`0x00075303 mov qword ptr [rsi+0x38], r8`，`r8 = (word[rsi+0x3e]<<48) | 尺寸`，
  尺寸来自 `0x000752EB call 0x51aaa0` → `0x51AAB0` → `0x5121690`：
  `0x51216A3 mov r10,[rcx+0x30]`（记作"头结构"）、`0x51216D6 mov rax,[r10+0x38]`、`0x51216F9 mov edx,[r10+0x14]`、
  `0x512170A add rdx,rax`、`0x512170D mov [rsi],rdx`；另一路 `0x5121765 mov edx,[rsi+0x38]`、
  `0x5121768 mov rax,[rdi]`、`0x512176B call qword ptr [rax+0x40]`、`0x51217BB add [rsi],rdx`（`rdi=[头结构+0x20]`）。
- **已用**不是我们的 slab 字节：`0x054933C0` 在 `0x5493558 mov eax, dword ptr [r15+r14+0x38]` 之后
  `0x549355D add qword ptr [0x08420800], rax`，加的是那张 **0x790 步长表**（`0x054933DC lea r11,[0x0840D870]`）里
  条目的 `+0x38`，不是我们分配器返回的字节。实测 `arena_used_mb` 最大 33.06 MB，而我们活着的光追显存
  `dxr_rtas_local_mb` 最大 1140.1 MB。
- **待记变小**：`0x056F6FD9 mov qword ptr [0x0840DB10],0` 是唯一清零，且被 `0x056F6FC7 mov eax,[0x0840A4F4]` /
  `0x056F6FD7 jne` 挡住；`0x0840A4F4` 是"在途表项计数"（`0x05B285FE mov eax,[0x0840A4F4]`、
  `0x05B28625 lea edx,[rax+1]`、`0x05B2862F mov [0x0840A4F4],edx` 自增；`0x0325EAE5 mov dword ptr [0x0840A4F4],0` 清零）。
  另有 `0x016EF5F5 mov qword ptr [0x0840DB10],rcx`（在 `0x016EF290` 里，值来自 rcx）会**覆盖**而不是减小。

### 8.12 补记（2026-12-12 方案修订）：87 处全量引用、机制更正与可实施改造方案

本轮纯静态取证（真卡 0 次、WARP 0 次、未改 `runtime/` 与 `tools/pe_relinker/`），通过 `tools/bench/scan_rt_budget_refs.py` 产出 8 个预算全局变量全量引用表 [RT_BUDGET_REFS.tsv](docs/native/RT_BUDGET_REFS.tsv)（共 **87 条**，分布于 30 个函数；`.pdata` 内 86 条 + `.pdata` 外叶函数 `0x002191C0` 1 条），并在 `tools/bench/analyze_rtas_ledger.py` 新增“显存账”一节，全面修订了 [RT_BUDGET_GATE_PLAN.md](docs/native/RT_BUDGET_GATE_PLAN.md)。关键新发现与对 8.10～8.11 的更正：

1. **预算三字段的真实物理含义与对 8.10/8.11 的两项更正**：
   - **`[0x0840DB10]`（待记）** = 本帧已留存 + 新建 + 紧缩的 BLAS 字节累计；**每帧开头**在 `0x016EF290` 被清零（`0x016EF586 xor ecx,ecx` → `0x016EF5F5 mov [0x0840DB10],rcx`），而非“不知何值的覆盖”；重置函数 `0x056F6F90` 中的 `0x056F6FD7 jne 0x56f6fea` 仅是先遍历 `[0x0840A4F4]` 个 `0x0840A500` 视图表项，循环末尾 **`0x056F7019 je 0x56f6fd9`** 会跳回并**无条件清零 `[0x0840DB10]`**（更正 8.10/8.11 关于“gate 非 0 挡住清零”的误读）。
   - **`[0x08420800]`（已用）** = 上 1～2 帧从 `[0x0840D870]` 双缓冲哈希表淘汰、正位于 `[0x0840A4D0]` 延迟释放队列中等待 GPU 回收的 BLAS 字节（`0x054933C0` 入队加、`0x00BFAEA0` 释放减）；因此在 `pk_city_1b` 中 `arena_used_mb`（0.5 s 采样）最大 33.06 MB，而逐次追踪 `used_in`（158,356 行）等于 0 占 61,052 行（38.6%）、中位 0.45 MiB、p99 6.52 MiB、传送瞬间最大 338.09 MiB。
   - **`[0x0840A4F4]`（在途计数）** = 固定容量 8 的已注册 TLAS 视图数组 `0x0840A4F0`（步长 `0x460`）计数，与 500 MB 池无直接依赖。
2. **全部 5 处预算比较与 6 处 `0x04EE28E0` 调用点**：
   - 同式 `待记 + 需求 > 池长 − 已用` 除 `0x04EE28E0`（全 `.text` 共 **6** 个调用点，含旧版遗漏的第 6 处 `0x0552D76A`）外，还内联于 `0x00291FE0`（闸门 2，含 R1 与 W1）、`0x00293850`（闸门 3，紧缩分配与旧块释放入口）、`0x04EE1536`（闸门 4，紧接 `0x04EE155C call 0x75230`）与 `0x0503C7CB`（闸门 5，紧接 `0x0503C7F2 call 0x75230`）。
   - `[对象+0x20]` 为 `0x78` 字节 SwissTable 槽位中的**未紧缩 BLAS GPU VA**（`= [BvhEntry+0x18]`，由 `0x04EE1561`/`0x0503C7F7` 写入非 0，由 `0x000752CD`/`0x002938E5` 释放旧块后清 0）；仅在其为 0（闸门 2 还要求 `+0x28` 紧缩 VA 亦为 0）时才进入池最大空闲块检查（R1/R3）。
3. **11 处池指针（`0x08420808`）安全边界**：
   - `0x00075454` 已由 `gta6_native_rtas_pool_alloc` 取代；`0x002191C0`、`0x00BFAFBD/D9`（`0x00BFAFB0`）、`0x02483969`（R4 传参给自判空的 `0x058367A0`，且后续 `0x00BFAE70 -> 0x00093420` 同样自判空）均无需补丁；仅 **R1（`0x00292024`）、R2（`0x016F223B`）、R3（`0x04EE290D`）** 无判空解引用。
   - R2 所调 `+0x128`（`0x0078AFA0`）与 `+0x70`（`0x0078AFF0`）不写任何内存、`+0x80`（`0x04EE2960 -> 0x04EE29A0`）仅懒缓存池对象自身 `[+0x88]` 且返回值 `eax` 未被读取，只 NOP `0x016F223B..0x016F224A`（16 B），`0x016F2236 call 0x2191c0` 保持不动。
4. **显存账与推荐改造路线（做法乙：先换 5 处闸门 + 消 R1/R2/R3，再删 500 MB 池）**：
   - `pk_city_1b`（进 3D 后 152 行）：超出 DXGI 预算最大 `2034.1` / 中位 `1777.0` / 最小 `638.9 MB`；`dxr_rtas_local_mb` 最大 `1140.1` / 中位 `1012.1 MB`（`slab_mb` 512.0–640.0 MB + `ded_mb` 500.0 MB）；三重逐毫秒/逐字节证据链证实 500.0 MB 即光追池（`seq=5` `t_us=4516000` `use_pool=1` `524288000 B` == `vram_top_items.tsv` `created_ms=4516` `w=524288000` == `rtas_ledger.tsv` `pool_found=1`）。
   - 去池后中位仍超 DXGI 预算约 **1277.0 MB**（显存仍回不到预算内），因此替换函数**不能**比 `DXGI 预算 − 当前占用`（全为负会全拒），而改为比 `dxr.rs` 真实 `RTAS_SLAB_LIVE_BYTES + need` 对比原生 RTAS 工作集上限（正常 `1024 MiB`、超预算保底 `768 MiB`；已有 BLAS 留存 `existing_va != 0` 原则放行，紧缩释放路径恒放行）。
   - 推荐 **乙-1**（7 条 Capstone 核验补丁 + 3 个原生函数，池仍在；1 WARP + 1 真卡）→ **乙-2**（`0x00BFB477: 74 0f -> eb 0f` 跳过建池与写池长；1 WARP + 2 真卡），合计 **2 次 WARP、3 次真卡**。


