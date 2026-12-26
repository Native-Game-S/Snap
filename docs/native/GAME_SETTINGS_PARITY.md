# 游戏原始设置与构建期路径补丁全量盘点（`GAME_SETTINGS_PARITY.md`）

> 前置标签：`pre-console-settings-parity`（`83ef612`）
> 总原则：**只修错误，不改游戏原本的画质与特性设置，不用构建期补丁替游戏选退路**。除 `a 类`（PC 显示输出分辨率、窗口、`1:1` 渲染比例、60Hz 帧率上限与 Present 节奏）外，其余所有 `b 类` 运行时设置覆盖与构建期强制分支补丁一律恢复为 Xbox Series X 原样；游戏原值会走到的光追路径统一用离线 `RayQuery` 转换器通用规则与分配/构建期原生数据补齐。

---

## 一、运行时写入游戏设置块（`CSettings`，`0x6F8` 字节）与全局显示状态全量盘点

### 1.1 游戏原始值取证方法与证据
- **静态反汇编核验**：启动期 `0x05b56b1a: call 0x01d6fe80` → `0x05b56b25: call 0x05b56b90`（`0x05b56bcc: call 0x0501ad20` 返回 `2` = Xbox Series X Scarlett，置 `[rsi+0x6f0] = 0xbeefbabe` 并跳入 `0x01d704f0` 填入 Series X 原厂画质预设），随后在 `0x05b56b3b` 首次调用 `0x01d70c40`（`frame_settings_mgr_apply`）。
- **运行时写前实读日志证据**（在 `apply_settings_rage` 写入任何字段前读取传入的 `settings` 块）：
  ```text
  [   0.132s] [native] CSettings_ORIG[call#0 flag=60368641]: 0x490_gamma=15 0x49c_desFps=30 0x4a0_dirShad=2 0x4a8_gi=1 0x4ac_preset=0.00 0x4b4_light=1 0x4b8_locShad=2 0x4bc_mirror=2 0x4c0_ptfx=1 0x4c4_refl=0 0x4c8_sss=1 0x4cc_taa=2 0x4d0_tess=2 0x4d4_tex=2 0x4d8_vol=4 0x4dc_water=4 0x4f0_async=1 0x4f4_alphaTr=2 0x4f8_bvh=2 0x56c_mblur=1 0x588_rtDirShad=0 0x58c_rtLocShad=0 0x590_rtLodShad=0 0x591_rtDynShad=1 0x594_scaleMode=0 0x5b8_ssro=2 0x5c4_xferQ=1 0x5e0_volLight=1 0x5ec_watLight=2 0x5f0_watReflW=512 0x5f4_watReflH=256 0x5f8_watSsr=1 0x618_mapMsaa=0 0x619_vrs=0 0x638_legUi=0 0x63c_legUiW=0 0x640_legUiH=0 0x654_outW=3840 0x658_outH=2160 0x660_fpsCap=30 0x664_vsync=2
  ```

### 1.2 运行时设置字段逐项盘点与分类表

| 位置 / 偏移 | 字段名（类型） | 游戏原值（Series X） | 我们原来写的值（`RT ON` / `RT OFF`） | 当初为什么写 | 分类 | 目标状态 |
|---|---|---:|---|---|:-:|---|
| `settings + 0x4a8` | `graphics.globalIlluminationQuality`（`i32`） | **`1`**（Medium） | `1` / *(未写，保持 `1`)* | 臆测需手动指定 Series X GI 中档 | **b 类** | **已恢复原样（删除写入，用游戏原值 `1`）** |
| `settings + 0x4c4` | `graphics.reflectionQuality`（`i32`） | **`0`**（Hybrid SSR+BVH） | `0` / *(未写，保持 `0`)* | 误以为 `0` 是纯 SSR 不调 BVH；实测反汇编 `0x03593d7f..0x03593da7` 证明游戏原值 `0` 下仍调用 `HasValidTLAS(0)` 执行混合 SSR + BVH 回退（`CS_RaytraceVBuffer_ShaderBinning{_WithFar}`） | **b 类** | **已恢复原样（删除写入，用游戏原值 `0` 并补齐 `sr_tracing` 离线 `RayQuery`）** |
| `settings + 0x4f8` | `advancedGraphics.bvhQuality`（`i32`） | **`2`**（High） | **`1`（降级！）** / **`0`（关闭！）** | `RT OFF` 为关光追写 `0`；`RT ON` 未读原值，凭猜测把主机原值 `2`（高档 BVH 级联距离/剔除）降成了 `1` | **b 类** | **已恢复原样（删除写入，恢复游戏原值 `2`）** |
| `settings + 0x588` | `advancedGraphics.rtDirectionalShadows`（`i32`） | **`0`** | `0` / `0` | 误以为写 `0` 即全走 CSM；实际游戏原值 `0` 下 `CRTDirectionalShadows` 仍通过主场景 TLAS 跑远景光追阴影 `CS_RTDistantShadowTrace*` | **b 类** | **已恢复原样（删除写入，用游戏原值 `0` 并补齐 `rtdirectionalshadows` 离线 `RayQuery`）** |
| `settings + 0x58c` | `advancedGraphics.rtLocalShadows`（`i32`） | **`0`** | `0` / `0` | 早期关光追阴影写入 | **b 类** | **已恢复原样（删除写入，用游戏原值 `0`）** |
| `settings + 0x590` | `advancedGraphics.rtLodLightShadows`（`u8`） | **`0`** | `0` / `0` | 早期关远距灯光光追阴影写入 | **b 类** | **已恢复原样（删除写入，用游戏原值 `0`）** |
| `settings + 0x591` | `advancedGraphics.rtDynamicShadows`（`u8`） | **`1`**（On） | **`0`（关掉了！）** / **`0`** | 未读原值，误把主机默认开启（`1`）的动态物体光追阴影覆盖成了 `0` | **b 类** | **已恢复原样（删除写入，恢复游戏原值 `1`）** |
| `settings + 0x5f8` | `advancedGraphics.waterReflectionSsr`（`u8`） | **`1`**（On） | `1` / `1` | `RT OFF` 阶段写入并沿用到 `RT ON` | **b 类** | **已恢复原样（删除写入，用游戏原值 `1`）** |
| `dxr::is_rt_active` | `gta6_settings.ini` `raytracing` / `GTA6_RAYTRACING` | **主机光追常开** | 支持 `off` 分支关闭 BVH | 早期拆 `t254` 时的过渡模式；WARP 75s 门禁实测在光追常开下直接通过，无需关光追模式 | **b 类** | **已删除关光追模式及全部 4 个 BVH 门控** |
| `settings + 0x594` | `advancedGraphics.scalingMode`（`i32`） | `0` | `0`（`1:1`） | 用户选定 PC `1:1` 原生渲染（不降采样放大） | **a 类** | **保留（PC 显示相关）** |
| `settings + 0x638` / `+0x63c` / `+0x640` | `video.legacyUiFlag` / `legacyUiSize`（`u8` + `u32 × 2`） | `0` / `0 × 0`（Series X 4K 输出） | 当输出 `(w,h) != (3840,2160)` 时写 `1` / `3840 × 2160`（4K 输出保持 `0 / 0 × 0`） | 非 4K 输出分辨率下启用 RAGE 原生 4K UI 渲染画布（`0x05eb2590`）并缩放到输出目标，消除 `2560×1440` 下 UI 放大 `1.5×`（面积 `2.25×`）的问题 | **a 类** | **保留（PC 非 4K 显示分辨率配套输入）** |
| `settings + 0x654` / `+0x658` | `video.resolutionFullscreen`（`u32 × 2`） | `3840 × 2160` | 桌面物理分辨率（`2560 × 1440`） | PC 窗口与交换链输出分辨率 | **a 类** | **保留（PC 显示相关）** |
| `settings + 0x660` | `video.frameRateLimit`（`u32`） | `30` | `60` | PC 显示器 60fps 帧率上限（主机原锁 30fps） | **a 类** | **保留（PC 显示相关）** |
| `exe+0x0760e660` / `exe+0x0a9438d4` | `query_refresh_rage`（替换 `0x02481ca0` Xbox DXGI TV 120Hz 探测） | Xbox TV 输出探测 | `0`（非 120Hz）与 `(60, 1)` Hz | PC 显示刷新率与 `SetFrameIntervalX` Present 节奏配套 | **a 类** | **保留（PC 显示相关）** |

> 核查全 `runtime/`（`native` + `platform`）所有 `base + 0x...` 访问确认：除上表 `apply_settings_rage` 与 `query_refresh_rage` 外，`runtime/` 无任何其他修改游戏 `CSettings` 或画质全局变量的代码。

---

## 二、构建期补丁（`tools/pe_relinker` 全量 `1,173` 项审计）中“替游戏做决定 / 改常量 / 跳分支”清单

全量扫描 `tools/pe_relinker/src/main.rs`（`844` 项）与 `src/r2_08_patches.rs`（`329` 项）：除去纯机械性的 Xbox 底层 API/PM4 替换为原生 D3D12/Win32 调用（如 `sga::Buffer/Image/CommandList` 偏移与 PM4 跳过、Xbox D3D12X 描述符位掩码转 PC 描述符、已移除的 `xmem/d3d12_xs/xg_xs/acphal/bink2/libhttpclient/xgameruntime` 桩、PC 硬件 `256B` CBV 对齐要求 `P1.2` 及 `OI-009` PC `DSV|UAV` 伴生纹理绑定）外，涉及**渲染路径选择、特性开关、渲染比例或池断言**的补丁共 **48 处**，逐条盘点如下：

### 2.1 强制返回 `0` 的 19 处 `HasValidTLAS`（`0x04fd8550`）补丁 —— 全部属 `b 类`，逐组补齐离线 `RayQuery` 后删除补丁

| 组别 | 补丁位点 RVA（共 19 处） | 原指令 | 当前改写 | 所在函数与游戏原设置下的真实行为 | 分类与处置 |
|---|---|---|---|---|---|
| **G1. `LightMixer` 辐照度缓存采样**（1 处） | `0x03584193` | `call 0x04fd8550` | `xor eax,eax; nop3` | `0x03584170`（`indirect_light_probes` `pass=65 CS_LightMixer_SampleIrradianceCache`，**非 BVH 着色器**）：当 `[0x0876e0e0] != 0` 且 TLAS 有效时从光追 `IrradianceCache` 采样局部灯光混合，无需新着色器 | **b 类 → 已删除补丁（`ed44477`），恢复原字节 `call 0x04fd8550`** |
| **G2. 激光光追阴影**（1 处） | `0x016c9518` | `call 0x04fd8550` | `xor eax,eax; nop3` | `0x016c8260`：有激光光源时绑定 TLAS 派发 `deferred_tiled:CS_LaserLightShadowRaytracing`（`RT_NATIVE §5 #3`，`e4b6b945...`，**已在 `shaders.dxil.pak` 离线翻为 `RayQuery` `t248`**） | **b 类 → 已删除补丁（`ed44477`），恢复原字节 `call 0x04fd8550`** |
| **G3. 远景太阳光追阴影 `CRTDirectionalShadows`**（8 处） | `0x006b6cf8`、`0x006b6d56`、`0x006b6ec3`、`0x006b6ed0`、`0x00c4cf8b`、`0x015b4e0f`、`0x05375000`、`0x0537500f`（尾跳） | `call/jmp 0x04fd8550` | `xor eax,eax; [ret]; nop` | 即使游戏原值 `0x588 == 0`，Series X 仍在主场景 TLAS 有效时派发远景太阳光追阴影 `rtdirectionalshadows:CS_RTDistantShadowTrace*` / `CS_RTDistantLODLightShadow`（表 `#25..#49` 共 25 个模式 A 着色器，0 个读叶节点顶点，已由 `e2a310c` 离线通用支持非零 `tmin` 与 `instance_mask` 全量重编） | **b 类 → 已删除全部 8 处补丁（`20f6dbd`），恢复原字节 `call/jmp 0x04fd8550`** |
| **G4. `sr_tracing` / `sr_denoising` 混合镜面反射**（8 处） | `0x00a52d98`、`0x0358ef4f`、`0x03593cb6`、`0x03593d9a`、`0x03598ff0`、`0x0359a329`、`0x0359a3a8`、`0x055798eb` | `call 0x04fd8550` | `xor eax,eax; nop3` | **关键发现**：即使游戏原值 `0x4c4 == 0`（`bl == 0`），`0x0358ef4f` 与 `0x03593d7f..0x03593da7` 在 Series X 上仍调用 `HasValidTLAS(0)` 派发 `sr_tracing` 混合 SSR + BVH 回退（`#58/#59 CS_RaytraceVBuffer_ShaderBinning{_WithFar}`；全组 `#52..#59` 全部 8 个着色器已由 `e2a310c` 离线 `RayQuery` + 原生 `R-04` 编入 `shaders.dxil.pak`） | **b 类 → 已删除全部 8 处补丁（`aa2dc84`），恢复原字节 `call 0x04fd8550`** |
| **G5. GPU 粒子光追碰撞**（1 处） | `0x04fd82ca` | `call 0x04fd8550` | `xor eax,eax; nop3` | `0x04fd82b0`：当 `[0x09df71d1] & r9b` 为真时派发 `GpuParticleCollision:CS_CollisionRaytraced`（`#1`，已连同 `#2 CS_ComputeClosestDepth` 由 `e2a310c` 离线翻译，**59/59 全量固定视图 RT 着色器 100% 离线 `RayQuery`**） | **b 类 → 已删除补丁（`9be1469`），恢复原字节 `call 0x04fd8550`** |

### 2.2 GI / 探针 23 处 `dxr_gi_tlas_*` 与 4 处 BVH 构建期根门控 —— 全部属 `b 类`，已删除补丁恢复原字节

| 组别 | 补丁位点 RVA | 当前改写 | 当初为什么写 | 分类与处置 |
|---|---|---|---|---|
| **G6. 23 处 GI & Probe `HasValidTLAS` 包装** | `0x0027fd0c`、`0x0027fecd`、`0x00ad5717`、`0x0202fa3f`、`0x03567dd6`、`0x03568393`、`0x0356b770`、`0x0356b8d3`、`0x0356c0c4`、`0x0356f381`、`0x03574686`、`0x0357502f`、`0x03575d36`、`0x0357995d`、`0x03579ccd`、`0x0357a9a8`、`0x0357af80`、`0x0357b9b2`、`0x03580e33`、`0x0358192e`、`0x035820e7`、`0x03582bd0`、`0x0358320f` | `CallExport -> gta6_native_has_valid_tlas_gi` | 仅用于在 `raytracing=off` 或 `GTA6_RT_BUILD_ONLY=1` 时返回 `0`；主机光追常开下恒转发 `0x04fd8550` | **b 类 → 已删除全部 23 处补丁与 `gta6_native_has_valid_tlas_gi` 导出（`3f77209`），恢复原字节 `call 0x04fd8550`** |
| **G7. 4 处光追关时的 BVH/TLAS 根门控** | `0x00cc572c`（`bvh_gate_template_a`）、`0x00cc576f`（`bvh_gate_template_b`）、`0x0093cd9c`（`bvh_gate_frame_update`）、`0x0022c941`（`bvh_gate_tlas_alloc`） | `CallExport/JumpToExport -> gta6_native_bvh_*` | 仅用于在 `raytracing=off` 时跳过建 BLAS/TLAS；75s WARP `Debug+GBV` 菜单门禁已在光追常开下零报错通过 | **b 类 → 已删除全部 4 处补丁与对应导出（`3f77209`），恢复原字节直调 `0x05c0c2b0`/`0x0325d620`/`0x016ef290`/`0x0022c990`** |

### 2.3 显示比例、UI 池断言与 PC 硬件架构适配补丁分类

| 位点 RVA | 标签 | 作用与原因 | 分类与处置 |
|---|---|---|---|
| `0x028f1e78` | `taa2_native_1to1_scale_0x28f1e78` | 将 `TAA2` 渲染比例下限从主机 `2/3`（`1440p -> 2160p`）设为 `1.0f`，使 `2560x1440` 输出下 3D 按 `2560x1440` `1:1` 渲染并保留 `TAA2` 抗锯齿（用户明确选定） | **a 类（PC 显示相关） → 保留** |
| `0x0247ad45`（原绕过 `0x0247af2b` 已删） | `swapchain_discrete_vram_uma_pool_zero_0x247ad45` | 原生后端中 SwapChain RT（`0x0247ae8f`）与 4K UI RT（`0x05eb2590`）直接驻留独立显存（`DEFAULT` 堆），在 Xbox UMA 扫描池分配器 `0x056a2a60` 中占用为 `0` 字节；将 `0x0247ad45` 的 UMA 扫描池预算设为 `0` 字节，并**删除 `swapchain_uma_budget_assert_0x247af2b`**，使 `0x0247af2b`（`0 <= 0x1fffff`）原版断言无补丁直通 | **a 类 / PC 独立显存适配 → 已实施（`8cf1484`）：删除 `0x0247af2b` 断言绕过补丁并改在 `0x0247ad45` 给出真实 `0` 字节 UMA 预算** |
| `0x00291a97`、`0x032631b2` | `dxr_static_bypass_prebaked_*` | PC D3D12 驱动不存在 Xbox RDNA2 `core_bvh4.rpf` 预烘焙节点树的 `Rehydrate` 接口（`OI-016`），静态 Drawable 必须走无预烘焙分支从 `.g6rg` 原生三角形建 PC BLAS | **PC D3D12 硬件架构适配 → 保留** |
| `0x055aceff` | `dxr_tlas_inst_flags_pc_0x55aceff` | 在唯一实例标志辅助函数末尾屏蔽 Xbox 私有高 2 位 `0xC0`，直接产出 PC DXR 合法的 `0x0..0xF` `InstanceFlags`（零运行时扫描） | **PC D3D12 硬件规范适配 → 保留** |
| `0x02215a20` | `warp_rage_hang_thread_0x2215a20` | 仅在 `is_warp == true` 诊断软光栅下不启动 RAGE 30s 心跳线程；**真卡运行 `100%` 原样调用 `0x02215a60` 创建心跳线程** | **WARP 门禁专用（真卡原样直通） → 保留** |
