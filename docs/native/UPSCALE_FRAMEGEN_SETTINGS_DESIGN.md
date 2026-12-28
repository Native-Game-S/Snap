# 超分、帧生成、游戏内设置页与画质调整页原生设计文档（`UPSCALE_FRAMEGEN_SETTINGS_DESIGN.md`）

> **文档状态**：**Phase 2 已落地并通过 WARP (Debug+GBV)、RX 9070 (Wave64) 全量逐项 A/B + 热切安全 + 干净首局与 RTX 4060 Ti (Wave32) 1440p & 4K 双卡验收**（基于 `pre-upscale-phase2` = `2261993`；未合并 `master`、未推远端、未发版）  
> **工作树与分支**：`<worktree-repo>`（分支 `features/upscale-settings-design`，回滚 tag：`pre-upscale-design` = `1c013dd`、`pre-upscale-phase1` = `5ee6602`、`pre-upscale-design-r2` = `b40e4c1`、`pre-upscale-phase2` = `2261993`；主仓 `<repo>` 与其余 worktree 只读未改）  
> **架构红线**（[`AGENTS.md`](../../AGENTS.md)）：
> 1. 纯 Windows / D3D12 原生，**终态零运行时转发 / 翻译 / 模拟 / Hook / 伪造结果**；允许且鼓励构建期 EXE 改写（`tools/pe_relinker`）、离线资产/着色器转换、原生 D3D12/Win32 实现。
> 2. **默认画质零退化**：干净首局默认保持 `2560×1440`（或桌面物理分辨率）**1:1 原生渲染、Series X 等价画质、不默认开启降采样超分、不默认锁帧、不开垂直同步**；严禁调用/伪造 Xbox Series X / Series S 主机档位切换（`0xbeefbabe` / `0xdeadbeef` / `IsLockhart()`）充当画质预设。
> 3. **PSO 零冷编红线**：超分或画质档位启用任何新着色器/PSO，必须在合入前纳入随包内置预热清单（`pso_hot_seed_w{wave}_v6.bin`），以干净首局 `--prewarm-pso --fresh` 下 `fg_fresh_pso = 0`、`cold_compile = 0`、`load_miss = 0` 为验收门槛。
> 4. **帧生成指标隔离红线**：帧生成插帧**严禁**计入 `AGENTS.md §4` 帧耗时验收（平均 `≤ 16.67 ms`、`1% low ≤ avg × 1.25`、`>33.3 ms = 0`）。
> 5. **许可与隔离红线**：不复制任何 GPL-3.0 代码（`<reference-larp-repo>` 仅作只读语义对照）；不碰 `hc_*` / XNetworking / Xbox Live / 遥测路径。
>
> **证据标注约定**：文中每一技术判断均显式标注 **`[已核实]`**（有只读反汇编 RVA、源码行号或历史实测日志支撑）、**`[已证伪]`**（与原假设相反且有直接反证）或 **`[需真卡验证]`**（附验证路线、开关与判据）。所有 RVA 为相对 `game_scarlett_master.exe`（`<xbox-1.0.2.1-original-dir>\game_scarlett_master.exe`，只读）的 8 位小写十六进制偏移。

---

> **2026-12-28 补充**：新增 NVIDIA DLSS / DLAA、DLSS 帧生成与 Reflex 选项，见 [`NVIDIA_STREAMLINE.md`](NVIDIA_STREAMLINE.md)。本文其余部分描述 TAA2 与 AMD FSR。

## 目录

- [A. 超分（Upscaling）完整设计](#a-超分upscaling完整设计)
- [B. 帧生成（Frame Generation）可行性、口径与风险](#b-帧生成frame-generation可行性口径与风险)
- [C. 游戏内设置页面布局（原生零自绘 · 逐项可调）](#c-游戏内设置页面布局原生零自绘--逐项可调)
- [D. 画质调整页（逐项可调全量清册与反汇编定论）](#d-画质调整页逐项可调全量清册与反汇编定论)
- [E. 分阶段实施排期与独立验证计划](#e-分阶段实施排期与独立验证计划)
- [F. 许可合规与待拍板决定（8 项）](#f-许可合规与待拍板决定8-项)

---

## A. 超分（Upscaling）完整设计

### A.1 RAGE 现有 TAA / 超分管线全链路取证

通过直接反汇编只读原盘 `game_scarlett_master.exe` 并核对当前 `runtime/native/src/{fsr,cmdlist,queue,present}.rs`、`tools/pe_relinker/src/main.rs` 与着色器清册，得到以下关键事实：

1. **RAGE 原生内置多态 Upscaler 架构，已同时包含 `TAA2` 与 `AMD FidelityFX FSR 3.1+` `[已核实]`**：
   - 原版 Xbox 游戏直接携带 `amd_fidelityfx_loader_xbox.dll`（13 KB）与 `amd_fidelityfx_upscaler_xbox.dll`（786 KB）。
   - Upscaler 工厂函数 `0x007e93b0(mode)`（初始化遍历 `0..=7` 于 `0x00876110`）在 Scarlett 二进制中**仅实现了两个具体后端**（`0..=5` 均返回 `NULL`）：
     - **`mode = 6`：`TAA2`**（全局单例 `g_taa2_upscaler @ 0x07b99040`，虚表 `0x06300bf0`，共 17 个虚函数槽）；
     - **`mode = 7`：`FSR`**（全局单例 `g_fsr_upscaler @ 0x07b98e08`，虚表 `0x06300b50`，共 17 个虚函数槽）。
   - 4 个 FFX API 导入跳板已在 [`tools/pe_relinker/src/main.rs`](../../tools/pe_relinker/src/main.rs)（`0x05f3ff90..0x05f3ffc0`，IAT `0x06793fc8..0x06793fe0`）静态重链接至 [`runtime/native/src/fsr.rs`](../../runtime/native/src/fsr.rs#L105-L167)：
     - `0x05f3ff90` → `gta6_native_fsr_create`（唯一调用点 `0x028ef1d0@0x028ef2cc`）
     - `0x05f3ffa0` → `gta6_native_fsr_destroy`（唯一调用点 `0x028ef470@0x028ef512`）
     - `0x05f3ffb0` → `gta6_native_fsr_dispatch`（唯一调用点 `0x028ef700@0x028f03db`）
     - `0x05f3ffc0` → `gta6_native_fsr_query`（调用点 `0x028ef1d0@0x028ef30f` [`GETJITTERPHASECOUNT=0x10004`]、`0x028ef560@0x028ef625` [`GETJITTEROFFSET=0x10005`]、`0x028f0610@0x028f0651` [`GETGPUMEMORYUSAGE=0x10008`]）。

2. **为何 FSR 在当前 PC 端处于休眠态，以及引擎现成的热切换机制 `[已核实]`**：
   - 选型函数 `0x007e93f0` 调用 `0x00075140`（`IsLockhart()` = `XSystemGetDeviceType() == 6`）。当 `IsLockhart() == 0`（Series X / 当前 PC）时，`0x007e93f0` **直接硬返回 `6`（`TAA2`）**；仅当 `IsLockhart() != 0` 且 `[0x07b9846c]` 的 bit `0x40` 置位（由 FSR `vt[1] = 0x05ebe2d0` 探测设置）时才返回 `7`（`FSR`）。
   - **运行时切换基础设施已原生存在**：`0x0290b2a0` 每帧/设置更新时比对 `0x007e93f0()` 返回值与当前激活模式 `[0x07b98498]`（`g_active_upscaler_mode`）；若不一致，自动调用 `0x0290b260` 销毁旧实例（`vt+0x18`），再调用 `0x0575a080(new_mode)` 创建新实例（`vt+0x10`）并更新全局单活指针 `[0x07b98478]`（`g_active_upscaler`）。
   - 因此 **TAA2 与 FSR 天然单活互斥**：不需要任何运行时拦截或屏蔽，切至 `mode = 7` 时引擎自动跳过 `TAA2::Dispatch (0x028f1ea0)` 改跑 `FSR::Dispatch (0x028ef700)`。

3. **`scalingMode`（`CSettings + 0x594`）零售精确语义全表 `[已核实]`**：
   - 数据流：`CSettings + 0x594`（`CGraphicsSettings + 0x144`）→ `ApplyGraphicsSettings (0x022434a0@0x0224358f)` 调用 `0x05eb77a0` 写入全局 `[0x085642b4]` → 渲染分辨率规划 `0x01de4030@0x01de4076` 读取 `[0x085642b4]` 并调用 `0x03e3fbf0(scalingMode, &num, &denom)`。
   - `0x03e3fbf0` 查两张 15 项 `u32` 只读表（分子 `0x0655bc78`、分母 `0x0655bcb4`），`scalingMode == 0` 或 `> 15` 均返回 `1/1`：

| `scalingMode` | 分子/分母 | 缩放比例 | 1440p 内部渲染分辨率 | 2160p 内部渲染分辨率 | 语义归类 |
|---:|:---:|---:|---|---|---|
| **`0`** | `1 / 1` | **100.00%** | `2560 × 1440` | `3840 × 2160` | 原生 1:1（当前 PC 默认） |
| `1` | `1 / 2` | **50.00%** | `1280 × 720` | `1920 × 1080` | 2.0× 超分（对应 FSR 性能） |
| `2` | `2 / 3` | **66.67%** | `1706 × 960` | `2560 × 1440` | 1.5× 超分（对应 FSR 质量 / XSX 动态下限） |
| `3` | `3 / 4` | **75.00%** | `1920 × 1080` | `2880 × 1620` | 1.33× 超分（对应 FSR 超高质量） |
| `4` | `4 / 5` | **80.00%** | `2048 × 1152` | `3072 × 1728` | 轻度降采样 |
| `5` | `5 / 6` | **83.33%** | `2133 × 1200` | `3200 × 1800` | 轻度降采样 |
| `6` | `7 / 8` | **87.50%** | `2240 × 1260` | `3360 × 1890` | 轻度降采样 |
| `7` | `9 / 10` | **90.00%** | `2304 × 1296` | `3456 × 1944` | 轻度降采样 |
| `8` | `11 / 12` | **91.67%** | `2346 × 1320` | `3520 × 1980` | 微调降采样 |
| `9` | `14 / 15` | **93.33%** | `2389 × 1344` | `3584 × 2016` | 微调降采样 |
| `10` | `29 / 30` | **96.67%** | `2474 × 1392` | `3712 × 2088` | 微调降采样 |
| `11` | `5 / 4` | **125.00%** | `3200 × 1800` | `4800 × 2700` | 超采样（SSAA） |
| `12` | `3 / 2` | **150.00%** | `3840 × 2160` | `5760 × 3240` | 超采样（SSAA） |
| `13` | `7 / 4` | **175.00%** | `4480 × 2520` | `6720 × 3780` | 超采样（SSAA） |
| `14` | `2 / 1` | **200.00%** | `5120 × 2880` | `7680 × 4320` | 超采样（SSAA） |
| `15` | `5 / 2` | **250.00%** | `6400 × 3600` | `9600 × 5400` | 超采样（SSAA） |

4. **动态分辨率上下限与当前 1:1 补丁 `[已核实]`**：
   - `0x01de4105` 调用 `0x007e92f0` → `g_active_upscaler->vt+0x48`（`InitScale`）、`vt+0x50`（`GetMinRenderRes`）、`vt+0x58`（`GetMaxRenderRes`）：
     - `TAA2::InitScale (0x028f1e70)` 原版写 `min_scale (+0x90) = 2/3`（`0x3f2aaaab`）、`max_scale (+0x94) = max(0x01fb4300(), 2/3)`。当前 [`tools/pe_relinker/src/main.rs`](../../tools/pe_relinker/src/main.rs#L4300-L4330) 已将其替换为 [`gta6_native_taa2_init_scale`](../../runtime/native/src/cmdlist.rs#L3044-L3066)，默认将 `+0x90` 与 `+0x94` 同时锁定为 `1.0f`（并提供默认关闭的诊断开关 `GTA6_DIAG_RENDER_SCALE_PCT=50..99`）。
     - `FSR::GetMinRenderRes (0x028ef680)` 在 `IsLockhart()==0` 下将输出乘 `1.0`，在 `IsLockhart()!=0` 下乘 `2/3`；`FSR::GetMaxRenderRes (0x028ef6f0)` 直接返回输出宽高（`1.0×`）。因此**若要让 FSR 按用户所选缩放比例运行**，除解锁 `0x007e93f0` 返回 `7` 外，还需同步由 `scalingMode (0x594)` 与 `GetMinRenderRes (0x028ef680)` / `InitScale` 统一提供目标固定渲染比例（`min == max == target_scale`），关闭不可控的 DRS 自动漂移（或在二期作为独立“动态分辨率”开关开放）。

5. **实际着色器管线核实（纠正 `TL_PS_TAA_Upscale` 假设） `[已证伪 / 已核实]`**：
   - **`TL_PS_TAA_Upscale` 不存在 `[已证伪]`**：在 `game_scarlett_master.exe`、`assets/shaders.names.tsv` 与双波 `shaders.comp_names.{w32,w64}.tsv` 中均为 **`0` 命中**。
   - **实际存在的 TAA / 深度放大 / FSR 掩码着色器 `[已核实]`**：
     - `TAA2:CS_TAA2_Resolve_dcad0c81_Wrapped`（`189706aae8c113b8613c5ee20c427420`，RX 9070 1440p 实测 `0.332–0.386 ms`，见 [`PERF_TABLES_R18.md`](PERF_TABLES_R18.md#L95)）、`TAA2U:CS_TAA2_Resolve_dcad0c81_Wrapped`（`62a3f49e5be7c38f`）、`TAA_Utilities:CS_Disocclusion`（`0.113–0.132 ms`）以及 `TAA2:CS_TAA2_{EntityMask,UnpackEntityMask,CopyEntityMask}`。
     - T2 深度放大：`postfx:CS_DepthUpscale_ba568097_Wrapped`（`8785ab1537cc04cc83b8a66b1f90de1a`），当 `render_dim != output_dim` 时由原生 [`t2_depth_upscale_ps`](../../runtime/native/src/cmdlist.rs#L2816-L2895)（`0x025f3da0`）处理。
     - **`FSRCreateMasks:CS_CreateMasks_83b3318e_Wrapped`（`8a6a61a8949c4001aacad8672b62dd92`）已就绪**：在 `shaders.comp_names.w64.tsv`（`f6550dd172667042`）与 `shaders.comp_names.w32.tsv`（`a4e7ffeb04161479`）中均已离线翻译并通过 `dxil.dll` 校验（`shader_failures.tsv = 0 B`）！**仅需将其哈希加入 Step 8 内置 PSO 热集清单**即可在干净首局实现 `cold_compile = 0`。

6. **Jitter、Motion Vectors、Depth、曝光与掩码输入全链路核实 `[已核实]`**：
   - **Jitter 来源**：引擎通过 `0x006e30c0` 统一调 `g_active_upscaler->vt[8]`。TAA2（`0x006e30d0`）支持固定表 / Halton(2,3) / R2 序列；FSR（`0x028ef560`）直接调 `ffxQuery(GETJITTEROFFSET = 0x10005)`（若 `[rcx+0x149]==1` 则用 R2 序列 `0.7548776 / 0.5698402`），与渲染器完全对齐。
   - **FSR Dispatch（`0x028ef700`）全部输入核实**：
     - 辅助 Pass：当 `[rdi+0x98]==1` 时先派发引擎自带 `FSRCreateMasks` 计算着色器生成 Reactive Mask（`[rdi+0xb0]`）与 Transparency & Composition Mask（`[rdi+0xc8]`）。
     - 7 张 GPU 资源全部经 `0x028f0b30` / `0x028f0b40` 直接从 `sga::Image + 0x20` 取出**真实 PC `ID3D12Resource*`** 并调用原生 `ID3D12Resource::GetDesc` 填入 `FfxApiResource`（**零地址翻译、零资源包装桥**）：Color (`[rbx+0x00]`)、Depth (`[rbx+0x08]`)、Motion Vectors (`[rbx+0x28]`)、Output (`[rdi+0x88]`/`[rdi+0x58]`)、Reactive (`[rdi+0xb0]`)、Transparency (`[rdi+0xc8]`)、Exposure (`[rbx+0x30]`)。
     - 标量参数：Jitter 符号取反（`0x028f00ea..0x028f0114`）、`motionVectorScale = (1.0, 1.0)`（`0x05fc6ed8`）、`renderSize` & `upscaleSize`、`enableSharpening` / `sharpness`（读 `[rdi+0x130] > 0.0` 直接控制原生 RCAS！）、`frameTimeDelta`（`[rbx+0x38]`）、`preExposure = 1.0f`、`reset`（`[rbx+0x3d]`）、`cameraNear / cameraFar`（`[rbx+0x40]`，按 `[rdi+0x147]` 反转深度自动交换）、`cameraFovAngleVertical`（`[rbx+0x48]`）、真实 PC `ID3D12GraphicsCommandList*`（`[r12+0x127c8]`），派发完毕后调用 `0x04e8a9e0` 使 RAGE 命令列表状态缓存失效。

7. **HDR、输出格式与 UI 合成点核实 `[已核实]`**：
   - 交换链：[`present.rs:2477`](../../runtime/native/src/present.rs#L2477-L2505) 当前固定创建 3 缓冲 `DXGI_FORMAT_R8G8B8A8_UNORM` SDR Flip-Model `IDXGISwapChain4`，开启 `ALLOW_TEARING`、移除 `WAITABLE_OBJECT`（`b374428`），在 `Present` 前严格释放 `direct_queue_lock`（[`present.rs:4980`](../../runtime/native/src/present.rs#L4980-L4985)）。
   - UI 合成点：
     - 非 4K 输出（如 `2560×1440`、`1920×1080`）：[`queue.rs:760`](../../runtime/native/src/queue.rs#L760-L767) 设置 `CSettings + 0x638 = 1`（`legacyUiFlag`）与 `3840×2160`，RAGE 在 `0x05eb2590` 渲染独立 4K UI 纹理，[`present_rage`](../../runtime/native/src/queue.rs#L584-L610) 将 3D 场景 `src` 与独立 `ui` 分别送入 [`present.rs:4603-4689`](../../runtime/native/src/present.rs#L4603-L4689) 做独立 Alpha 混合（`ONE / INV_SRC_ALPHA`）后再画 OSD。→ **超分完全发生在 3D 后处理阶段，UI 始终保持原生 4K 画布缩放，绝不被降采样糊化**。
     - 4K 输出（`3840×2160`）：当前 `legacyUiFlag = 0`，`0x05eb2590@0x05eb25b8` 直接返回，UI 绘制入 4K 主 RT（仍在 3D 超分输出之后，超分同样不糊 UI，但对帧生成有重要影响，见 §B.1）。
   - HDR 状态：原版 `DisplaySetting` 含 `HDR` 项（`0x06c59870`, JOAAT `0xe65683e1`），但 PC 交换链当前为纯 SDR `RGBA8_UNORM`（未配置 `R10G10B10A2_UNORM` / `R16G16B16A16_FLOAT` 及 `DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`），故超分与画质页首版均基于 SDR 输出设计，并在接口上预留 HDR 格式透传（`ID3D12Resource::GetDesc` 已自动感知格式）。

8. **接通 PC 原生 FSR 必须修复的 4 处精确缺口 `[已核实]`**：

| # | 位置 | 现状问题 | 原生修复方案（0 运行时翻译桥）与 Phase 1 实测闭环 |
|---:|---|---|---|
| **G-1** | `game_scarlett_master.exe` `0x028ef287` | 硬编码 `mov qword ptr [rdx], 0x1000002`（`FFX_API_CREATE_CONTEXT_DESC_TYPE_BACKEND_XBOX`），PC FFX DLL 不识别并直接失败 | **`[已闭环]`** `pe_relinker` 构建期补丁 `fsr_backend_dx12_0x28ef287` 将立即数改写为 `0x00000002`（`BACKEND_DX12`）；`[0x08759d00]` 存真实 PC `ID3D12Device*` |
| **G-2** | `runtime/native/src/fsr.rs` | 旧版仅搜索 `amd_fidelityfx_dx12.dll`（FSR 3.1.0–3.1.3），不识别 FFX SDK 2.0 加载器 | **`[已闭环]`** `fsr.rs` 优先加载 `amd_fidelityfx_loader_dx12.dll`（配同目录 `amd_fidelityfx_upscaler_dx12.dll`），次选回退 `amd_fidelityfx_dx12.dll`；不可用时诚实返回失败、0 假上下文并回退 `mode = 6 (TAA2)` |
| **G-3** | `0x028ef2b3`（`0x1000b` 版本头 `0x1001001`） | 创建链附带 Xbox 时期 `ffxCreateContextDescUpscaleVersion (0x1001001)` | **`[已闭环 · 0 额外补丁]`** AMD FFX SDK 2.0 官方二进制（`loader v2.3.0.4555` + `upscaler v4.1.2.4555`）在 Wave32 WARP Debug+GBV 与 RX 9070 Debug Layer 下直接接受 `chain=[0x10000 -> 0x2 -> 0x1000b]`，`ffxCreateContext res=0`（1/1） |
| **G-4** | `0x028ef7b1..0x028ef8af` & `0x028f0054/73` | `FSRCreateMasks` 输出的 Reactive / Transparency 贴图以 `UNORDERED_ACCESS`（FFX state=`2`）传入 `ffxDispatch` | **`[已闭环 · 0 额外补丁]`** Wave32 WARP Debug+GBV 与 RX 9070 Debug Layer（`p1_lr_debug_fsr67`，`ffxDispatch 3,614/3,614 res=0`）实测 FFX DX12 后端自行插入正确 `UAV -> SRV` 屏障，**`D3D12_DEBUG_SUMMARY: total=0`** |

---

### A.2 候选超分方案技术对比

| 维度 | 方案 1：原生 RAGE `TAA2` + 渲染比例 | 方案 2：RAGE 原生 `FSR 3.1+`（FFX SDK 2.0） | 方案 3：Intel XeSS（`libxess.dll`） | 方案 4：NVIDIA DLSS / Streamline |
|---|---|---|---|---|
| **集成点** | 复用现有 `g_taa2_upscaler (0x07b99040)`，改写 `gta6_native_taa2_init_scale` 与 `scalingMode` | 复用引擎内置 `g_fsr_upscaler (0x07b98e08)` + `FSRCreateMasks` + 现有 `fsr.rs` 4 导出 + 4 处构建期修复 | 引擎无内置后端，需新增外挂 `Upscaler` 适配路径并接管 `Jitter`/`Dispatch`/资源屏障 | 引擎无内置后端，需接 Streamline/NGX SDK、AppID 与外挂 `Dispatch` |
| **所需输入** | 引擎自带全部输入（零改动） | 引擎 `0x028ef700` 已齐备全部 7 张图与相机参数 | Color/Depth/MV/Exposure/Jitter + Reactive（需自行从引擎提取并转换坐标/缩放语义） | Color/Depth/MV/Exposure/Jitter + Reactive（需额外转换与 Streamline 代理） |
| **硬件覆盖** | 全厂商（AMD / NV / Intel / 核显） | **全厂商**（FSR 3.1.x 全卡通用；RDNA4 驱动可自动通过 SDK 2.0 升级 FSR 4） | 全厂商（Arc 走 XMX，A/N 卡走 DP4a） | **仅 NVIDIA RTX**（GTX / AMD / Intel 全部不可用） |
| **许可与分发合规** | 100% 引擎原生，无新增第三方 | **MIT License**（AMD FidelityFX SDK 2.0 开源且官方二进制可自由随闭源包分发，仅需在 `THIRD_PARTY_NOTICES.txt` 附 MIT 声明） | Intel 专有可再分发 EULA（需按条款签署/随包附 Intel EULA，闭源 DLL 不可改） | NVIDIA 专有 SDK EULA + 商业/应用注册限制（高分发合规风险） |
| **与游戏 TAA 互斥** | 本身即 TAA2 | 引擎 `0x0290b2a0` 原生单活切换，**自动互斥** | 需人工屏蔽 `TAA2` 并代发 Jitter，易错位 | 同 XeSS，且 Streamline 默认钩子与零桥原则冲突 |
| **Pass / 显存影响** | 仅增加 `t2_depth_upscale_ps`（`<0.1 ms`）；0 新增第三方池 | `FSRCreateMasks` + FFX Compute Passes（估算 `~0.6–1.2 ms`，替代 `TAA2_Resolve 0.38 ms`），FFX 临时缓冲 `~30–60 MiB` | DP4a 在非 Intel 卡开销 `~1.5–2.5 ms`，显存 `~80–150 MiB` | Tensor Core `~0.5–1.0 ms`，但显存 + 驱动依赖重 |
| **风险评级** | **极低**（已在 `GTA6_DIAG_RENDER_SCALE_PCT` 验证框架） | **低–中**（引擎原生链路完整，仅需核验 G-1..G-4 与 PSO 预热） | **中–高**（输入语义适配易出鬼影/偏移，且增加维护面） | **高**（仅限单厂商 + EULA 限制 + Streamline 钩子风险） |

**架构推荐结论**：
- **Phase 1 主推方案 1 + 方案 2**：**原生 `TAA2` 渲染比例 + RAGE 原生 `AMD FidelityFX FSR 3.1+`（基于 FFX SDK 2.0 `amd_fidelityfx_loader_dx12.dll`）**。
- 理由：完全零运行时翻译桥、直接复用游戏自带 `FSRCreateMasks` 与多态 `g_fsr_upscaler` 槽位、MIT 许可对闭源发版完全合规、全厂商 GPU 通用且 RDNA4 自动受益于 FSR 4。
- **XeSS / DLSS 处置**：首版**不接入**；在配置 Schema（`upscaling.mode`）中保留枚举扩展位，留待未来如有明确社区需求且完成独立 EULA 合规审查时，以“用户自备官方 DLL 按需加载”的纯可选插件方式评估。

---

### A.3 默认值、档位体系、锐化与“真正生效”判据

1. **默认配置（干净首局，100% 保持 Series X 画质基线）**：
   - `超分模式`：**`原生（TAA2）`**
   - `超分质量`：置灰（原生模式不适用）
   - `渲染比例`：**`100%`**（`scalingMode = 0`，`1:1` 渲染）
   - `锐化强度`：**`0%`**（关闭额外锐化，保持原版画面）

2. **可选模式与档位映射**：
   - **超分模式（`upscaling.mode`）**：
     - `native_taa`（**原生 TAA2**，始终可用）
     - `fsr3`（**AMD FSR 3**，仅当 `amd_fidelityfx_loader_dx12.dll` 或 `amd_fidelityfx_dx12.dll` 加载且 `ffxQuery` 成功时可用；否则诚实置灰显示“未检测到 FSR 组件”）
   - **超分质量（`upscaling.quality`，仅 `mode = fsr3` 时解锁）**：
     - `native_aa` — **原生抗锯齿（100%）**：`1.00×`（启用 FSR Native AA，关闭降采样）
     - `ultra_quality` — **超高质量（75%）**：`1.33×`（对应零售 `scalingMode = 3`：`3/4`，1440p → `1920×1080`）
     - `quality` — **质量（67%）**：`1.50×`（对应零售 `scalingMode = 2`：`2/3`，1440p → `1706×960` / 4K → `2560×1440`，**开启超分时的推荐档位**）
     - `balanced` — **平衡（59%）**：`1.70×`（1440p → `1504×846` 偶像素对齐，经 `InitScale` 精确设定）
     - `performance` — **性能（50%）**：`2.00×`（对应零售 `scalingMode = 1`：`1/2`，1440p → `1280×720` / 4K → `1920×1080`）
     - `custom` — **自定义**：解锁下方“渲染比例”滑块
   - **渲染比例滑块（`upscaling.render_scale_pct`）**：
     - 允许范围：**`50% ~ 100%`，步长 `5%`**（原生 `TAA2` 模式下直接可用；`FSR 3` 模式下仅 `quality = custom` 时可调，其余档位只读显示对应百分比）。
     - **为何首版禁止 `< 50%` 与 `> 100%`（SSAA）**：
       - `< 50%`：[`PERF_TABLES_R18.md §2/§3`](PERF_TABLES_R18.md#L52-L81) 实测表明 1440p 下“固定开销”占 `47.3% ~ 60.7%`，且市区 720p 已撞 CPU/提交气泡上限；低于 50% 性能几乎不再提升，反而大幅劣化画质并可能触及引擎内部四分之一分辨率缓冲的最小尺寸断言。
       - `> 100%`（零售 `scalingMode 11..15` = 125%–250%）：1440p 原生 `img_rt_ds_uav` 已达 `2,115 MiB`（`DXGI LOCAL ~10.0 GiB`），150% 将使其暴增至 `~4.7 GiB` 引发 8–16 GB 显卡频繁换出/TDR，且 `t2_depth_upscale_ps` 与 `TAA2` 下采样路径未经验证。
   - **锐化强度（`upscaling.sharpness_pct`）**：
     - 范围 **`0% ~ 100%`，步长 `5%`**（默认 `0%`）。
     - `FSR 3` 模式下写入 `g_fsr_upscaler + 0x130`（`0.0..=1.0`，`0x028f032d` 自动控制原生 RCAS `enableSharpening` 与 `sharpness`，已在 RX 9070 RCAS 0% vs 50% A/B 实证生效）；
     - **`[已证伪原假设 / 已核实]`**：反汇编证实 `CSettings + 0x620` 实为 **`manualMipBias`**（浮点 `-10..10`，经 `0x013f3f60 -> 0x013f4500 -> 0x02475f80 -> 0x012b9680` 覆写全局采样器 `MipLodBias`），**并非 TAA 锐化**；真实原生 TAA 锐化开关为 `CSettings + 0x5b0`（`sharpenEnabled`，经 `0x01bf6090` 写 `[0xab467ff]`），强度 `[0xab46804]` 来自 `CSettings + 0x2c8`（`0x004506e0`），将在 Phase 2/3 作为独立项暴露。

3. **“真正生效”的 4 条刚性验收判据（缺一不可）**：
   1. **管线与尺寸核验**：启动/切换日志明确打印实际内部渲染分辨率与输出分辨率，误差 `≤ 2 px`（偶像素对齐）；FSR 开启时 `gta6_native_fsr_dispatch` 计数 = 3D 渲染帧数且返回值恒为 `FFX_API_RETURN_OK (0)`；`FSRCreateMasks` PSO `cold_compile = 0`。
   2. **互斥核验**：`PROF=1` Pass 表中，开启 FSR 时 `CS_TAA2_Resolve` 次数必须为 **`0.0/f`**；切回原生 TAA2 时 `ffxDispatch` 为 **`0.0/f`** 且 `CS_TAA2_Resolve` 恢复 `1.0/f`（杜绝双超分叠加）。
   3. **真卡 GPU 收益核验 `[需真卡验证]`**：在纯 GPU 受限场景（`veg_walk`、`coast_walk` `2560×1440`，`PROF=1`），开启 `FSR 质量 (67%)` 相对 `原生 100%` 时，“随分辨率变”Pass 组（`veg_walk` 基线 `9.51 ms`、`city_walk` 基线 `8.31 ms`）GPU 耗时下降 **`≥ 30%`**，整帧 GPU Busy 净降 **`≥ 2.5 ms`**（扣除 FSR 自身耗时后），且 `t2_depth_upscale_ps` 零 D3D12 报错。
   4. **画质与稳定性核验 `[需真卡验证]`**：固定回归帧 `"是为了我妈才偷的"` 与 `city_walk`/`drive` 运动截屏 `magenta = 0`，细线/栅栏/车尾灯/植被无明显重影或闪烁，HUD/中文字幕保持 4K 锐利不模糊。

### A.4 Phase 1 最小闭环落地与 RX 9070 / WARP 实测结果 `[已核实]`

1. **核心落地内容（零运行时桥、默认全关 1440p 1:1 零退化）**：
   - **`tools/pe_relinker/src/main.rs`（新增 3 条构建期补丁，合计 `1,427` 条，2-pass SHA-256 逐字节一致 `73D2AFBD...837`）**：
     - `fsr_backend_dx12_0x28ef287`：`BACKEND_XBOX (0x1000002)` → `BACKEND_DX12 (0x2)`；
     - `upscaler_select_mode_0x7e9411`：解除 `IsLockhart()` 硬限制，交由 `gta6_native_select_upscaler_mode` 按默认关闭配置返回 `6 (TAA2)` 或 `7 (FSR)`；
     - `fsr_get_render_res_0x28ef680`：替换 `FSR::vt[10]`（`GetMinRenderRes`）至 `gta6_native_fsr_get_render_res`，按所选渲染比例输出偶像素对齐内部尺寸并写 `fsr + 0x130` 原生 RCAS 锐度。
   - **`runtime/native/src/{fsr,cmdlist,queue,present,profile,prewarm,pso_heavy_keys}.rs`**：
     - 完整支持默认关闭环境变量 `GTA6_UPSCALE_MODE`（`taa2`/`fsr`）、`GTA6_RENDER_SCALE`（`native_100`/`ultra_quality_75`/`quality_67`/`balanced_59`/`performance_50`/整数 `50..100`）、`GTA6_SCALING_MODE`（`0..10`，拒 `>100%` SSAA）、`GTA6_FSR_SHARPNESS`（`0..100`）并兼容旧 `GTA6_DIAG_RENDER_SCALE_PCT`；
     - `fsr.rs` 接入官方 AMD FFX SDK 2.0 MIT 二进制（实测体积：**`amd_fidelityfx_loader_dx12.dll` `39,184 B` + `amd_fidelityfx_upscaler_dx12.dll` `57,664,272 B` = `55.04 MiB` fat binary**），缺失或禁用时诚实回退 `mode = 6 (TAA2)` 且 `0` 假上下文；
     - `profile.rs` 顶部 `Display:` 行改为动态输出实际内部渲染分辨率、超分器与 RCAS 锐度（例：`Display: 2560x1440 (Render=1706x960 (quality_67, 66.67%), Upscaler=FSR3(RCAS=0.50), FrameGen=OFF)`）；
     - **随包内置 PSO 热集闭环（`AGENTS.md §2`）**：捕获并离线 100% 反查（`82/82` 命中）全部 FSR 与 `1706×960` 缩放路径新增 PSO 键写入 `pso_heavy_keys.rs`（`HOT_PREWARM_MANIFEST_KEYS_HI64 3,051→3,122 (+71)`、`HOT_PREWARM_CS_ORIG_KEYS_HI64 1,726→1,741 (+15)`、`HOT_PSO_RAGE_HASHES 2,338→2,363 (+25)`），干净 Step 8（`--prewarm-pso --fresh`）产出 `pso_hot_seed_w64_v6.bin` **`3,337` 键（`53,408 B`, 精确 `+82`）** + `pso_hot_seed_descs_w64_v6.bin` `1,671` 项（`98,311 B`），`PASS_FAST (60/60, miss=0)`。
2. **门禁、WARP 与 RX 9070 实测证据（全部 `WinSta0\gta6-bench HDESK+PEB`，PRE/POST HC `0.02–0.06 ms PASS`，搬运全 `0`，`DxcCache/DxCache/D3DSCache +0.00M,+0f`）**：
   - **单测与守卫**：`gta6_native 115/115`、`pe_relinker 33/33`、`gta6_platform 62/62` 全过；`bridge_guard.py --report --check-inventory EXIT 0`（`runtime/ 132,937` 行，桥标记 **`5`** [`DepthUavBlitter: 5`, 0 新增]，`4B 385 / 5B 1427`，`R2 = 2`）。
   - **Wave32 WARP 75 s Debug+GBV（4 趟）**：`fsr67`（前后 2 趟）、`taa75`、`fsr_unavail` 均 `ExitCode=0`、`D3D12_DEBUG_SUMMARY: total=0`、`srv=0 uav=0`、`plib rc_after=0`；`fsr_unavail` 诚实回退 `mode=6`（`create=0/0`）。
   - **RX 9070 3D Debug Layer（`p1_lr_debug_fsr67`）**：`ffxCreateContext res=0`、`ffxDispatch 3,614/3,614 res=0 (err=0)`、**`D3D12_DEBUG_SUMMARY: total=0`**、`13.93 ms/f (71.80 fps)`。
   - **RX 9070 `veg_walk` `PROF=1` A/B/C（核验 §A.3 4 条刚性判据）**：
     - `原生 100%`：`17.73 ms/f (56.40 fps)`、`Global GPU Busy Union = 16.414 ms/f`、`VRAM = 8,052.9 MiB`、`CS_TAA2_Resolve = 0.330 ms (1.00/f)`；
     - `TAA2 67%`：`15.18 ms/f (65.89 fps)`、`GPU Busy = 13.323 ms/f (-3.091 ms)`、`VRAM = 7,394.7 MiB (-658.2 MiB)`、`TAA2U:CS_TAA2_Resolve = 0.860 ms (1.00/f)`；
     - `FSR 67% RCAS 50%`：**`14.95 ms/f (66.88 fps, -2.78 ms / +18.6%)`**、**`GPU Busy = 13.074 ms/f (-3.340 ms / -20.3%，超过 ≥2.5 ms 门槛)`**、`VRAM = 7,622.2 MiB (-430.7 MiB)`、**`CS_TAA2_Resolve = 0.000 ms (0.00/f)`**（严格互斥），`CS_FinalGather (-55.7%)` / `CS_ScreenProbes_TemporalResolve (-56.2%)` / `CS_ShadowRenderTiledCascadesAlphaCB (-60.0%)` / `CS_GenerateMaterialMasks (-53.7%)` / `CS_ScreenSpaceBentCones (-75.7%)` / `Other Raster 2RTV (-46.8%)` 全面满足缩放降载预期。
   - **热集收口后 RX 9070 干净首局 S1（零本机热键，`fg_fresh_pso=0`, `cold_compile=0`, `load_miss=0`, `>33.3=0`）**：
     - `p1_final_city_fsr67`（FSR 67% RCAS 50%，`PROF=0`）：**`14.04 ms/f (71.22 fps)`** / `1% low 22.22 ms` / `>33.3=0` / **`WORLD_ANCHOR fg_disk_hit = 0/0.0 ms`** / 全程 **`1/0.3 ms (comp=0)`**（收口前 `23/6.7 ms [comp=8]`）；
     - `p1_final_newgame_fsr67`（`"是为了我妈才偷的"`，FSR 67% RCAS 50%，`PROF=lite`）：**`11.57 ms/f (86.44 fps)`** / `1% low 20.84 ms` / `>33.3=0` / **`WORLD_ANCHOR 0/0.0 ms`** / 全程 **`4/1.6 ms (comp=0)`**，`out_f26574_t51.0s.png` `magenta=0` 4K 中文字幕锐利；
     - `p1_final_veg_taa67`（TAA2 67%，`PROF=lite`）：**`13.63 ms/f (73.38 fps)`** / **`1% low 18.10 ms (1.328×)`** / `max 22.11 ms` / `>25=0` / `WORLD_ANCHOR 1/0.2 ms` / 全程 **`2/0.5 ms (comp=0)`**（收口前 `22/9.0 ms [comp=8]`）；
     - `p1_drive_fsr67`（Batch 2B 正常骑行）：**`15.30 ms/f (65.35 fps)`** / `1% low 20.22 ms (1.322×)` / `max 23.97 ms` / `>25=0`（注：热集收口后 `p1_final_drive_fsr67` 全程 `fg_disk_hit` 由 `56/13.5 ms (comp=9)` 降至 `24/6.3 ms (comp=1)`、`WORLD_ANCHOR 0/0.0 ms`，但中途 `t=53.8s` 遭遇路人击倒进入黑屏复活加载导致其 `TELEPORT_STEADY_SUMMARY` 混入低耗时加载帧，稳态帧时以正常完成骑行的 `p1_drive_fsr67` 为准）。
   - **默认 1440p 1:1 非回归（未设任何超分环境变量）**：`p1_def_city1209 16.64 ms (60.09 fps)`、`p1_def_city2148 16.37 ms (61.09 fps, >33.3=0, 全程 fg_disk_hit=0/0.0 ms)`、`p1_def_drive_real 18.55 ms (53.91 fps, >33.3=0)`，全趟 `3d_render=2560x1440`。
   - **诚实未覆盖边界**：远程 RTX 4060 Ti 16 GB（`nvgpu`，Wave32）本轮网络不可达（`Connection refused`），Wave32 真卡实测与 4060 Ti 带宽受限加速比待 `nvgpu` 恢复在线后补齐。

---

## B. 帧生成（Frame Generation）可行性、口径与风险

### B.1 技术前提与架构可行性取证

官方 AMD FidelityFX Frame Generation（FFX SDK 2.0 `amd_fidelityfx_framegeneration_dx12.dll`，MIT 许可）提供两种接入方式，与本仓架构兼容性截然不同：

| 对比项 | 方式 1：代理交换链（`ffxCreateContextDescFrameGenerationSwapChainForHwndDX12`） | 方式 2：显式/手动派发（`NO_SWAPCHAIN_CONTEXT_NOTIFY` + `PREPARE_V2` + `FRAMEGENERATION`） |
|---|---|---|
| **与零桥红线契合度** | **冲突**：接管 `IDXGISwapChain4`，形成运行时代理转发层 | **契合**：`present.rs` 保留唯一真实 `IDXGISwapChain4`，无代理对象 |
| **与 `b374428` Present 修复兼容性** | **冲突**：隐藏内部队列锁与 Present 调用，破坏 `direct_queue_lock` 锁外 Present 与无 `WAITABLE` 约束 | **完全兼容**：沿用 [`present.rs:4980`](../../runtime/native/src/present.rs#L4980) 锁外 `Present(0, ALLOW_TEARING)` |
| **与原生 UI / OSD / 截图 / 看门狗兼容性** | 冲突：OSD、4K UI 混合、`OUTDOOR_CAP` 截屏与 `on_present_begin/complete` 3 秒熔断被绕过或错乱 | **完全兼容**：插帧仅对 HUDless 3D 场景执行，随后再经 `UiCompositeState` 与 `osd::record_draw` 合成清晰 UI |
| **所需额外引擎信息** | 同右侧 | Depth、MVs、Jitter、Near/Far、FOV（`0x028ef700` 已齐备）+ **世界相机位置与 `Up/Right/Forward` 基向量 `[需静态补追并真卡验证]`** |

**关键取证与硬约束**：
1. **UI 分离与 4K 鬼影缺口 `[已核实]`**：
   - 在 `1080p / 1440p` 下，[`queue.rs:760`](../../runtime/native/src/queue.rs#L760-L767) 已置 `legacyUiFlag = 1`（`3840×2160`），`present_rage(pp_scene, pp_ui)` 天然拿到**纯净 HUDless 场景纹理 + 独立 4K UI 纹理**。显式派发 FG 只插值 `src`，再对插帧与真实帧分别叠加同一份清晰 `ui` → **先天无 HUD/小地图/字幕鬼影**。
   - **但在原生 4K（`3840×2160`）下**，`queue.rs:760` 保持 `legacyUiFlag = 0`，`0x05eb2590@0x05eb25b8` 提前返回，UI 被直接烘入 `src`。若在 4K 开启 FG，必须先验证 `legacyUiFlag = 1` + `3840×2160` 在 4K 输出下的正确性（多占 1 张 `3840×2160` RGBA8 RT ≈ `31.6 MiB`），否则 4K 必须诚实标记 FG 暂不可用，绝不放任 UI 鬼影。
2. **与 `GTA6_EXP_INFLIGHT_2` 严禁叠加 `[已核实]`**：
   - [`PERF_SPRINT_20261225.md §5`](PERF_SPRINT_20261225.md#L106-L114) 已证伪当前直接开启 `max_inflight = 2` 会在第 8 帧因 RAGE `[0x0a9437b4] = 2` 双槽动态缓冲覆写引发 GPU TDR；且 [`MIP_STREAM_AND_3SLOT_20261225.md`](MIP_STREAM_AND_3SLOT_20261225.md) 表明多 1 帧在途会直接增加 `+1.0` 整帧输入延迟。
   - 帧生成本身需缓存 `Frame N-1` 与 `Frame N` 生成中间帧 `N-0.5`（固有增加 `≥ 1` 帧显示延迟），因此 **FG 必须固定运行于 `max_inflight = 1` 之下**，绝不可与多帧在途叠加。
3. **Present 节拍（Pacing）与 `ALLOW_TEARING`**：
   - 显式派发模式下，每完成 1 帧真实渲染需按半帧间隔依次呈递“插帧 → 真实帧”。在开启 `ALLOW_TEARING` 且不锁帧时，若连续背靠背执行两次 `Present(0, ALLOW_TEARING)`，插帧会被立即顶掉或撕裂在屏幕同一位置，导致体感反而更卡。
   - 必须依托已有高精度时钟（`runtime/native/src/timer_res.rs`）实施半帧周期节拍（`pacing_sleep = ema_native_frame_ms / 2`）并在无 VRR 显示器上建议开启 VSync 或合理限帧；具体平滑度 **`[需真卡验证]`**。
4. **HDR 兼容边界**：当前为 SDR `R8G8B8A8_UNORM`，与 FFX FG 直接对齐；未来如启用 HDR 交换链，需同步向 FFX FG 传递 `FFX_FRAMEGENERATION_ENABLE_HIGH_DYNAMIC_RANGE` 及 10/16-bit 表面格式。

---

### B.2 指标口径红线与无 Reflex / Anti-Lag 时的延迟控制

1. **AGENTS §4 性能验收口径红线（不可妥协）**：
   - 任何时候，**帧生成插帧绝不计入 `AGENTS.md §4` 目标达标判定**（平均 `≤ 16.67 ms`、`1% low ≤ avg × 1.25`、`>33.3 ms = 0` 一律以关闭 FG、原生 1:1 渲染的真实帧耗时为准）。
   - `frame_times_3d.tsv` 保持只记录真实引擎提交周期 `native_frame_ms`；FG 仅额外输出独立诊断统计行（`fg_enabled`、`fg_generated_frames`、`fg_dispatch_ms`、`fg_pacing_err_ms`）。
   - **看门狗独立防欺骗**：`on_present_begin/complete` 3 秒卡死熔断与引擎帧心跳必须严格绑定到**真实渲染帧**，绝不允许插帧逻辑伪装成“帧还在推进”掩盖主渲染死锁。

2. **UI / OSD / 日志双口径区分**：
   - **OSD**（扩展 [`docs/native/OSD.md`](OSD.md)）：
     - FG 关闭时：`60.4 fps | 16.6 ms`
     - FG 开启时强制显示双口径：**`原生 55 fps (18.2 ms) → 显示 110 fps [FG ×2]`**，绝不单独只显示 `110 fps`。
   - **设置页说明栏（`InfoPanel`）**：明确提示“开启后通过插帧将显示帧率提升至约 2 倍，但会增加约 1 帧操作延迟且不改善原生掉帧；建议原生帧率 ≥ 45 fps 时开启。”

3. **无 Reflex / Anti-Lag 时的延迟控制策略**：
   - 为坚持“零厂商运行时渲染分支”，首阶段不接入 NVIDIA Reflex / AMD Anti-Lag 2 闭源 SDK。
   - 延迟抑制靠三项原生通用手段：① 维持 `max_inflight = 1`（天然省去常规 2–3 帧 CPU 排队延迟）；② 建议配合 `帧率上限` 预留 `~5%` GPU 负载余量（避免 GPU 100% 满载引发命令队列堆积，例如 120 Hz 屏原生限 55–58 fps）；③ 在原生帧率低于 30 fps 时于 UI/OSD 给出高延迟提示。

---

### B.3 风险清单与诚实不可用态

| 风险项 | 触发条件 | 缓解措施 |
|---|---|---|
| **UI 鬼影 / 字幕重影** | 4K 输出下 `legacyUiFlag = 0` 使 UI 混入 `src` | 显式派发仅插值 HUDless `src`；4K 下先验证 `legacyUiFlag = 1`，未通过前 4K 置灰禁用 FG |
| **切镜头 / 进暂停菜单单帧错乱** | 场景瞬切未传递 `reset = true` | 复用 `UpscalerDispatchParams` 中的 `reset` 位（`[rbx+0x3d]`）与菜单状态切换强制重置 FG 历史 |
| **高刷屏节拍抖动 / 撕裂** | 144/200 Hz 下 `ALLOW_TEARING` 背靠背 Present | 引入半帧高精度节拍间隔并实测 1% low 显示帧间隔抖动 |
| **多显示器拖拽 / DPI 切换** | 窗口跨不同刷新率显示器或 `Alt+Enter` 触发 `ResizeBuffers` | `ResizeBuffers` 回调同步销毁并按新尺寸重建 FG 上下文，失败时自动回退关闭 FG |
| **伪造开启（红线）** | 缺失 `amd_fidelityfx_framegeneration_dx12.dll`、WARP 软光栅或创建失败 | 严格返回不可用，UI 置灰显示具体原因（如“未检测到帧生成组件”），**绝不静默重复提交旧帧充数** |

---

### B.4 帧生成明确建议

> **结论：做，但明确延后至 Phase 4（超分 + 画质页 + 原生设置页全部验收之后）；只做显式派发模式（`NO_SWAPCHAIN_CONTEXT_NOTIFY`），绝不做代理交换链。**

理由：
1. 当前核心痛点在 1440p 原生性能（`drive` 均值 `18.29 ms`、`1% low` `26 ms`）及中低端 8–12 GB 卡流畅游玩；**Phase 1 超分 + Phase 2 画质细调**能直接降低真实 GPU/VRAM 负载并真正改善操作响应，投入产出比远高于帧生成。
2. 帧生成依赖相机基向量反汇编取证、4K UI 分离验证、半帧 Present 节拍调优与双口径 OSD/看门狗改造，前置风险较高；先让超分与设置页稳定落地，Phase 4 再独立开分支验证帧生成最稳妥。

---

### B.5 Phase 4 实证结果：显式派发帧生成、相机基向量、4K UI 分离、双卡验收与 `Ultra*` PSO 清零收口 `[已核实]`

#### B.5.1 前置逆向与架构取证定论
1. **RAGE 世界相机基向量（100% 静态+活体核实）**：直接调用 RAGE 原生 `camInterface::GetRenderedFrame (0x0520bd90)` 读取 16 字节对齐 `Mat4x4`（`Row 0 = +Right`、`Row 1 = +Forward`、`Row 2 = +Up` [Z-up]、`Row 3 = Position`），在 `runtime/native/src/framegen.rs::extract_camera_basis_from_rage_mat` 执行 Gram-Schmidt 正交归一化，防止微小浮点漂移触发 AMD FFX 校验告警；结合 `0x017be982` 唯一通用 `Upscaler::Dispatch` 构建期补丁（`upscaler_dispatch_fg_prepare_0x17be982`，`pe_relinker` 2-pass SHA-256 逐字节一致）同步截取 `Depth (DXGI 19 -> FFX 28)`、`MotionVectors (DXGI 34 -> FFX 18)`、实时 TAA2/FSR Jitter、Near/Far/FOV 与 `reset` 标志，**支持原生 TAA2 100% 与 AMD FSR 3.1+ 全缩放档位**。
2. **4K 独立 UI 画布分离（RX 9070 真卡实证）**：在 `queue.rs::apply_settings_rage` 放开 4K 下 `legacyUiFlag = 1` + `3840×2160` 独立 UI RT。RX 9070 `p4_4k_ui_split`（`GTA6_D3D12_DEBUG=1` `total=0`）与 `p4_4k_fsr67_fg_on` 实证 `4K_UI_SPLIT_VERIFIED: disp=3840x2160 ui_present=true ui_dims=3840x2160 fmt=28 ui_comp=1`，4K 暂停菜单及 3D 场景 HUD 均 100% 锐利无鬼影（且运行期保留硬保护：若未来任意 4K 路径出现 `ui_present=false`，自动诚实置灰关闭 FG，不破坏 HUD）。
3. **跨卡 FFX SDK 2.0 关键修补（RX 9070 RDNA4 MLFI vs RTX 4060 Ti FSR 3.1.5）**：`amd_fidelityfx_framegeneration_dx12.dll`（v4.0.2.4555，MIT，`29,679,376 B`，已登记 `THIRD_PARTY_NOTICES.txt`）在 RDNA4 上自动走 MLFI 路径，在非 RDNA4（NVIDIA RTX 4060 Ti 等）走跨厂商 FSR 3.1.5 Analytical OpticalFlow 路径（`0xfc73f` 严格校验 `presentColor.description.type == 2 [FFX_API_RESOURCE_TYPE_TEXTURE2D]`）。首轮远程 RTX 4060 Ti 实测捕获该 `TEXTURE1D (1)` 枚举笔误（`first_err=3`），修正为 SDK 2.0 规范 `FFX_API_RESOURCE_TYPE_TEXTURE2D = 2`（+ `RENDERTARGET|UAV` 用途位）并隔离 Enhanced Barrier（RAGE `src`）与 Legacy Barrier（FFX 专用暂存 `input_tex`/`output_tex`）后，**双卡（RX 9070 + RTX 4060 Ti）均实现 `D3D12_DEBUG=1 total=0` 与 `first_err=0`**。
4. **零代理、零假帧、默认关、指标隔离与双口径 OSD**：
   - 全程仅用 `FFX_FRAMEGENERATION_FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY (0x08)` + `ffxConfigure` + `ffxDispatch(PREPARE_V2 0x2000c)` + `ffxDispatch(FRAMEGENERATION 0x20003)`，**0 代理交换链**；默认关时 **0 次加载 FG DLL**（日志 `FG_MENTIONS=0`）；固定 `max_inflight = 1`；
   - 插帧 `N-0.5` 提交与呈递严格隔离于 `frame_times_3d.tsv`、`PRESENT_FRAME_COUNT`、`WORLD_FRAME_COUNT` 与 3 秒 Present 看门狗之外；切镜头 / 暂停菜单 / 淡出 / 首帧强制 `reset=true` 并跳过插帧呈递（0 重复假帧）；
   - 开启并活跃插帧时，精简/详细 OSD 强制输出双口径 `FPS Nat XX (YY.Yms) -> Disp ZZ [FG x2]`，设置页画质子页新增 `AMD FSR 帧生成`（`关` / `AMD FSR 帧生成`，缺组件/WARP/4K 未分离/初始化失败诚实置灰写明中文原因、零 `「」`；快捷预设绝不静默打开 FG），持久化至 `settings.json` v2 `frame_generation.mode`。

#### B.5.2 双卡真卡实证与 `Ultra*` PSO 清零收口（`build/runs/phase4_*`）
- **离线门禁与 WARP**：单测 `gta6_native 127/127 + gta6_platform 67/67 + pe_relinker 33/33 PASS`；`pe_relinker` 2-pass SHA-256 逐字节一致（`1,428` 补丁，仅新增 `upscaler_dispatch_fg_prepare_0x17be982`）；`bridge_guard.py --report --check-inventory EXIT 0`（`runtime/ 144,546` 行，桥特征标记 `59` [`DepthUavBlitter: 5` 真实桥 + `shadow: 54` JSON 键误报，**+0 新增**]）；Wave32 WARP 75 s Debug+GBV（`GTA6_FG_MODE=fsr3_fg`）`WARP_EXIT_CODE=0 / avail=0(warp_unsupported) / fg_generated_frames=0 / D3D12_DEBUG_SUMMARY total=0`。
- **RX 9070（Wave64，隐藏桌面 `WinSta0\gta6-bench HDESK+PEB`，PRE/POST HC `0.02–0.03 ms PASS`）**：
  - **1440p TAA2 + FG ON（`D3D12_DEBUG=1` + `GTA6_FG_DEBUG=1`）**：`p4_1440p_fg_on_city_dbg` 与修后 `p4_b4_fg_on_dbg` 均 **`D3D12_DEBUG_SUMMARY: total=0` / 0 FFX 校验告警 / `first_err=0`**；`p4_b4_fg_on_dbg` 干净首局 `fg_generated_frames=2,447`（`disp=0.286 ms, pace_err=0.024 ms, resets=3`）、`load_hit(fg)=0 / load_miss(fg)=0 / cold_compile=0`；真插帧像素对验证（`GTA6_FG_CAP_INTERP=1`）`view_91 vs view_81 MAE=1.219 (7.50% >3)`、`view_92 vs view_82 MAE=2.359 (17.93% >3)`，轮廓发丝窗框锐利无重影；暂停菜单自动复位卸除 `[FG x2]`、退出后无痕恢复；
  - **1440p FSR 67% + FG ON（`p4_1440p_fsr67_fg_on_city`）**：`fg_generated_frames=4,108`（`prepare=4113/0, dispatch=4111/0, disp=0.293 ms, pace_err=0.026 ms`），30 s 稳态原生 `15.48 ms (64.6 fps, >33.3=0)` → OSD 显示 **`Nat 63 (15.9ms) -> Disp 126 [FG x2]`**（`GPU 100% busy 13.0 ms`）；
  - **1440p `drive` + FG ON（`p4_1440p_fg_on_drive`）**：30 s 稳态原生 `19.15 ms (52.2 fps, 1% low 23.85 ms [1.25×], >33.3=0)` → OSD **`Nat 53 -> Disp 105 [FG x2]` / `Nat 61 -> Disp 121 [FG x2]`**，左上血量/体力 HUD 锐利无鬼影、0 TDR；
  - **4K (`3840×2160`) FSR 67% + FG ON（`p4_4k_fsr67_fg_on`）**：`4K_UI_SPLIT_VERIFIED`，`fg_generated_frames=2,524`（`prepare=2529/0, dispatch=2527/0, disp=0.275 ms, pace_err=0.027 ms, resets=3`），OSD **`Nat 47 (21.4ms) -> Disp 93 [FG x2]`**，4K 暂停菜单自动复位且原生 UI 锐利无鬼影；
  - **缺 DLL 诚实不可用态与可用设置 UI**：`p4_1440p_missing_dll_ui` 实证 `avail=0(missing_dll) / fg_generated_frames=0`，设置页置灰锁定 `AMD FSR 帧生成：不可用（缺少官方组件） 1 / 1`；`p4_b4_ultra_clean_v2` 实证可用态 `AMD FSR 帧生成：关 1 / 2 < >` 且快捷预设 `极高*` 不静默开启 FG；
  - **Phase 3 `Ultra*` 冷编 PSO 随包收口（`AGENTS.md §2`）**：经干净 Step 8 + `GTA6_PSO_CAPTURE_COLD=1` 捕获 `129` 条（`gfx=6, mesh=123`）`Ultra*` 热切冷编至 `G6TC`、修复 `pso_prewarm --replay-capture` 同 DXIL 多 `orig_key` 选键使 `129/129` 逐字节回环导出并合入 `tools/pso_prewarm/gfx_pso_manifest.tsv.gz`（`106,567 → 106,696` 行）及 `pso_heavy_keys.rs`（`HOT_PSO_RAGE_HASHES 2,406→2,487`、`HOT_PREWARM_MANIFEST_KEYS_HI64 3,172→3,573`、`HOT_PREWARM_CS_ORIG_KEYS_HI64 1,784→1,799`）。重跑干净 Step 8（`96,505` PSO，`pso_hot_seed_w64_v6.bin` `3,594` 键，`PASS_FAST 60/60`）后干净首局实测：
    - 默认 FG OFF `city_walk`（30 s 稳态）：`17.71 ms (56.5 fps, 1% low 27.15 ms, >33.3=1)`、`FG_MENTIONS=0`、`cold_compile=0 / load_miss(fg)=0 / fg_fresh_pso=0 / fg_disk_hit=1 (0.9 ms)`、`drop_cap=0`；
    - 默认 FG OFF `drive`（30 s 稳态）：**`15.81 ms (63.2 fps, 1% low 23.62 ms, >33.3=0)`**、`FG_MENTIONS=0`、`cold_compile=0 / load_miss(fg)=0 / fg_fresh_pso=0 / fg_disk_hit=7 (3.2 ms)`；
    - `Ultra*` 热切干净首局（`p4_b4_ultra_clean_v2`）：冷编由 **`129 (6.1 ms)` 压降至 `1 (mesh=1, 0.1 ms, -99.2%)`**、`fg_disk_hit` 由 `19 (2.9 ms)` 压降至 `1 (1.3 ms)`，含 PSO 的 `>50 ms` 卡顿帧 `= 0`。
- **RTX 4060 Ti 16 GB（`nvgpu`，Wave32，`--cpu-profile compat`，`WinSta0\gta6-bench HDESK+PEB`，PRE/POST HC `0`）**：
  - `nv_p4_1440p_fg_off_def`：`EXIT=0`，0 次加载 FG DLL，原生 1440p TAA2 `24–25 fps (40.8–41.1 ms)`；
  - `nv_p4_1440p_fg_on_taa2`：`EXIT=0`，**`fg_generated_frames=1,295`**（`prepare=1303/0, dispatch=1301/0, first_err=0, disp=0.315 ms, pace_err=0.140 ms`），OSD **`Nat 22 (44.7ms) -> Disp 45 [FG x2]`**；
  - `nv_p4_1440p_fg_on_fsr67`：`EXIT=0`，**`fg_generated_frames=1,858`**（`prepare=1866/0, dispatch=1864/0, first_err=0, disp=0.299 ms, pace_err=0.158 ms`），OSD **`Nat 30 (33.6ms) -> Disp 60 [FG x2]`**（`FSR3 67% 1706×960→2560×1440 | FG x2`），3 组截屏全部目检清晰无鬼影。

---

## C. 游戏内设置页面布局（原生零自绘 · 逐项可调）

### C.1 现有 RAGE 原生设置流与架构约束取证 `[已核实]`

本仓已在 `master` 通过 [`runtime/platform/src/pc_settings_ui.rs`](../../runtime/platform/src/pc_settings_ui.rs)（2,304 行，验收记录见 [`KBM_IMPL.md §9`](KBM_IMPL.md)）验证了 **“零自绘覆盖层、100% 融入 GTA VI 原生设置页”** 的可行性与稳定性：

1. **主菜单与暂停菜单共享同一套原生流与数据提供器**：
   - 顶层 `SettingsMenuDataProvider` 由主菜单“设置”与游戏内暂停菜单“设置”共用；原生列表支持键鼠滚轮、键盘方向键与手柄无缝导航，右侧自带原生 `InfoPanel` 说明栏与底部动作提示条。
   - `pc_settings_ui.rs` 已有 27 处构建期 5 字节 `pe_relinker` 补丁覆盖完整生命周期：`CText::Get (0x00b85cf0)`、`DP_PopulateCat (0x0239d1b0)`、`ItemSrc_Populate (0x0239d470)`、`OnRadioPressed (0x023accd0)`、`RestoreSingle (0x023a70b0)`、`RestoreAll (0x023a6f10)`、`HasUnapplied_DP (0x0239abd0)`、`HasUnapplied_Gen (0x022476b0)`、`ApplyControlScheme (0x023a5ed0)`、`RevertControlScheme (0x023a71c0)`、`CommitGeneralSettings (0x023a5a50)`、`RestorePreviousSettings (0x023a7180)`、`ApplyDisplaySetting (0x023a7250)`、`DP_Close (0x023a5b90)`。

2. **10 个原生顶层分类与为何不新增第 11 个 Tab**：
   - `0x0324a230` 硬编码 10 个原生设置分类枚举：
     - `0x8cb118f1` **`DisplaySetting`（显示）**：反射表 `rage__fwGraphicsSettings (0x06c37010)` 中标记 `DSP` 的原生 **5 项**（`0x470 hdr`、`0x474 hdrIntensity`、`0x484 hdrPeakBrightness`、`0x488 hdrBlackLevels`、`0x490 gamma`），另附原生安全区校准入口；
     - `0x7a62ca2d` **`GraphicsSetting`（画质）**：反射表标记 `GFX` 的原生 **21 项**（`rage__fwGraphicsSettings` 19 个画质叶子字段 `0x494..0x4dc` + `rage__fwSystemSettingsCollection` 的 2 个子结构 `0x4e0 advancedGraphics` [80 字段] 与 `0x628 video` [9 字段]），在 Xbox 端被 `0x02243190`（54-case 平台可见性开关）隐藏；
     - `0x1b243adf` **`ControlsSetting`（控制）**：已承载 PC 键鼠设置与改键；
     - 其余 7 个：`InputsSetting (0x85556c49)`、`CameraSetting (0xb2a81841)`、`AudioSetting (0xb86613ff)`、`UISetting (0xe1fae40b)`、`GameplaySetting (0xbd09c566)`、`GeneralSetting (0x16c6ca54)`、`AccountSetting (0x5926d505)`。
   - **限制与决策**：新增第 11 个顶层 Tab 需改动 `data.rpf` UI 流布局与 `0x0324a230` 多处硬编码分发；而原生已经自带 **`显示`** 与 **`画质`** 两个独立顶层页签且自带官方图标与中英文名称。因此**不新增顶层 Tab，直接复用原生 `DisplaySetting` + `GraphicsSetting`**，并在 `GraphicsSetting` 内按功能分区用原生 `subheader`（`0x0239e120`）组织全部逐项可调画质项。

3. **列表容量、控件类型与本地化限制核实**：
   - **列表长度与滚动（适配逐项可调列表）**：`ControlsSetting` 已平稳验证 `~70` 行动态项（含多个 `subheader`）无滚动与渲染异常。修订后 `DisplaySetting` 约 **`10–12` 行**；`GraphicsSetting` 主体逐项列表 **`66` 项独立可调项 + 1 行可选预设快捷入口 + 10 个 `subheader`（约 77 行）**，另有 **`14` 项专家级贴图流送微调**（`0x52c..0x558` 12 项分类 `texLodScale_*` + `0x55c` + `0x560`）通过尾部独立 `toggle` 开关（`显示高级贴图流送微调`，默认收起、展开后合计 `~92` 行）按需展开，既保证**每个可调项均独立可调**，又保持常规浏览清晰流畅（Phase 3 实测 `95` 行级滚动性能与焦点稳定性）。
   - **控件类型**：`data.rpf`（`0x12074000` / `0x1207e000`）原生支持 `stepper`、`slider`、`toggle`、`subheader`、`value`、`value_link`、`radio_toggle`。其中 `NativeRadioItem (0x58)`、`NativeFloatSliderItem (0x80)`、`NativeToggleItem (0x70)` 已在 `pc_settings_ui.rs` 完成 `offset_of!` 编译期校验；多档步进控件 `NativeStepperItem`（构造链在 `0x0239ef50` / `0x0239f930` / `0x0239f9c0`）在 Phase 3 补齐反射偏移核实与 `offset_of!` 断言后用于所有多档枚举项（单行 `< 低 | 中 | 高 | 极高 >`），避免展开式 `radio` 导致列表膨胀至 200+ 行；只读信息（刷新率、显存占用）使用 `value` 项。
   - **本地化与字体红线**：沿用 `CText::Get (0x00b85cf0)` 的 `0x7F00_0001..=0x7F0F_FFFF` 双相位（P0/P1 交替）哈希池，**零修改 `data.rpf` 文本包**，同时支持原地刷新不重置滚动条，且按当前游戏语言自动切换简中 / 英文。**字体已知约束**：GTA VI 简中字体缺少 `「」` 字符，所有中文 UI 文案统一使用全角 `“”` 或 `()`（`KBM_IMPL.md §9`）。

---

### C.2 顶层分组与逐页控件布局（含 ASCII 线框图）

#### 顶层分组总览
| 顶层页签（原生 ID） | 负责内容 | 备注 |
|---|---|---|
| **显示**（`DisplaySetting 0x8cb118f1`） | 显示器选择、显示模式、分辨率、刷新率(只读)、帧率上限、垂直同步、HDR 状态(SDR 阶段诚实置灰)、原生校准（亮度/安全区）、性能监控 OSD | PC 显示与输出节奏集中于此（覆盖原生 5 项 `DisplaySetting` + `video` 显示项 + PC OSD） |
| **画质**（`GraphicsSetting 0x7a62ca2d`） | **逐项可调列表**（10 分区：可选一键预设 / 超分抗锯齿与锐化 / 帧生成 / 光照与 GI / 阴影与光追阴影 / 光追几何反射与水体 / 体积雾与粒子 / 贴图流送与过滤 / 几何地形植被与毛发 / 角色与后处理 + 尾部可展开高级贴图流送微调） | **每个经核实可调项独立一行原生控件**；默认值 = Series X 原值；预设仅作可选“一键套用”快捷方式 |
| **控制**（`ControlsSetting 0x1b243adf`） | 现有 PC 键鼠灵敏度、图标与全键位改键 | 保持现有 `pc_settings_ui.rs` 不动 |
| **音频 / 镜头 / 界面 / 游戏 / 通用** | 保留 RAGE 原生设置项 | 零干扰 |

#### 页 1：`显示`（`DisplaySetting`）ASCII 线框图与控件清单

```text
+--------------------------------------------------+------------------------------------+
|  [显示]   画质   控制   镜头   音频   界面   ...  |                                    |
+--------------------------------------------------+  说明（原生 InfoPanel）             |
|  ── 显示输出 ──────────────────────────────────   |  渲染输出分辨率                     |
|  输出显示器                < 主显示器 (0) >       |                                    |
|  显示模式                  < 无边框窗口 >         |  设置游戏窗口与后备缓冲区的输出     |
|  分辨率                    < 2560 × 1440 >       |  分辨率。默认使用当前桌面分辨率。   |
|  显示器刷新率（只读）        200 Hz              |                                    |
|  帧率上限                  < 无限制 >             |  生效方式：应用后立即生效           |
|  垂直同步                  [ 关 ]                 |  （分辨率变更提供 15 秒自动回滚）   |
|  HDR 输出（暂不可用）      [ 关 · 当前为 SDR ]    |                                    |
|                                                  |                                    |
|  ── 画面校准（原版保留）───────────────────────   |                                    |
|  亮度校准（Gamma）         进入 >                 |                                    |
|  安全区校准                进入 >                 |                                    |
|                                                  |                                    |
|  ── 性能监控（PC 原生 OSD）────────────────────   |                                    |
|  显示性能监控（OSD）       [ 关 ]                 |                                    |
|  OSD 显示模式              < 精简 >               |                                    |
+--------------------------------------------------+------------------------------------+
|  [Enter/A] 修改   [Space/X] 应用更改*   [R/Y] 恢复默认   [Esc/B] 返回                   |
+---------------------------------------------------------------------------------------+
```

| 控件名 | 控件类型 | 绑定目标 / `CSettings` 偏移 | 可选值（**默认加粗**） | 生效时机 | 置灰 / 联动规则 |
|---|---|---|---|---|---|
| 输出显示器 | `stepper` | `display.output_index` → `0x648` (`outputIndex`, `0x0224350d`) + DXGI 枚举 | 枚举已连接显示器（**默认 `0` 主显示器**） | 应用后即时 | 仅单显示器时只读显示主显示器名称 |
| 显示模式 | `stepper` | `display.window_mode` → `present.rs` | **无边框窗口** / 窗口化 | 应用后即时 | 仅切换窗口样式并触发 `ResizeBuffers` |
| 分辨率 | `stepper` | `display.width/height` → `0x654/0x658` (`resolutionFullscreen`) + 联动 `0x638..0x640` (`uiOverlay/uiResolution`) | 枚举当前显示器支持分辨率（**默认桌面物理分辨率**，如 `2560×1440`） | 应用后即时（15 s 确认回滚） | 非 4K 自动置 `0x638=1, 0x63c/0x640=3840×2160`；窗口化下不大于桌面尺寸 |
| 显示器刷新率 | `value`（只读） | `0x64c/0x650` (`refreshRate`) ← `query_refresh_rage`（`0x0a9438d4`） | 当前 Win32 刷新率（如 `200 Hz`） | 只读 | 始终只读 |
| 帧率上限 | `stepper` | `display.fps_cap` → `0x660` (`frameRateLimit`, `0x0224359a`/`0x02241fd0`) + 限帧器（替代死字段 `0x49c desiredFPS`） | **无限制 (0)** / `30` / `40` / `60` / `90` / `120` / `144` / `165` / `200` | 应用后即时 | 写入 `0x660` 时须在 Phase 2 核验与时间步 `[0x06849844]`（`0x022435ea`）兼容性 `[需真卡验证]` |
| 垂直同步 | `toggle` / `stepper` | `display.vsync` → `0x664` (`vSync`, 原版 `0..2`) + `present.rs` `Present(sync_interval)` | **关 (0)** / 开启 (1) / 半刷 (2, 可选) | 应用后即时 | 开启时关闭 `ALLOW_TEARING` 标志改走 `Present(1, 0)`；`0x65c tripleBuffered` 在 PC 固定 3 缓冲 Flip-Model 不另设开关 |
| HDR 输出与 4 项 HDR 校准 | `toggle`（置灰） | `0x470 hdr` / `0x474 hdrIntensity` / `0x484 hdrPeakBrightness` / `0x488 hdrBlackLevels` / `0x48c hdrFilmicMode` | 当前固定 **关（SDR 交换链）** | 暂不可调 | 当前 `present.rs:2477` 固定 SDR `R8G8B8A8_UNORM`，诚实置灰提示“需 HDR 交换链支持”；4 项 HDR 校准子项随主开关隐藏 |
| 亮度校准（Gamma） | 原生 `value_link` | `0x490 gamma`（`0..30 step 1`，**Series X 原值 `15`**，`0x01e777e0@0x01e77a3c`） | RAGE 原生 `StateSDRCalibration` | 原生即时 | 保留原版不动 |
| 安全区校准 | 原生 `value_link` | RAGE 原生 `StateSafeZoneCalibration` | 保留原版 | 原生即时 | 保留原版不动 |
| 显示性能监控（OSD） | `toggle` | `osd.enabled` → `runtime/native/src/osd.rs` | **关** / 开 | 即时 | 与 `F3` 快捷键双向同步 |
| OSD 显示模式 | `stepper` | `osd.mode` → `osd.rs` | **精简（帧率/帧时）** / 详细（含显存/超分/FG 双口径） | 即时 | OSD 关闭时置灰 |

#### 页 2：`画质`（`GraphicsSetting`）逐项可调 ASCII 线框图

> **设计原则**：画质页为**完整逐项可调列表**，每个经反汇编核实具有活跃渲染消费的画质字段（以及 2 项 PC 原生控点 AF/DoF 与超分/帧生成）均拥有独立原生控件行，**默认严格保持 Series X 原厂值**。顶部 `画质预设（一键套用）` 仅为可选快捷填充工具，不隐藏、不折叠任何常规画质项，也绝不作为唯一入口。每行在右侧原生 `InfoPanel` 显示：中文说明、生效方式（`即时生效` / `帧边界重建` / `需重启游戏`）、预计 GPU 与显存影响。

```text
+--------------------------------------------------+------------------------------------+
|  显示   [画质]   控制   镜头   音频   界面   ...  |                                    |
+--------------------------------------------------+  显存预算（只读，原生 DXGI 实测）   |
|  ── 快捷预设（可选一键套用）───────────────────   |  当前/预计：8.0 GiB / 11.8 GiB     |
|  画质预设（一键套用）      < 高（XSX原厂） >      |  [██████████████░░░░░░]  68% 正常  |
|                                                  +------------------------------------+
|  ── 超分、抗锯齿与锐化（6项）──────────────────   |  说明（原生 InfoPanel）             |
|  超分模式                  < 原生（TAA2） >       |  方向光阴影（CSM）                  |
|  超分质量（置灰）          < — >                  |                                    |
|  渲染比例                  [========●] 100%      |  控制太阳/月光级联阴影贴图分辨率    |
|  抗锯齿质量                < 高 (2) >             |  （1280 / 1536 / 2048 / 4096）。    |
|  画面锐化开关              [ 开 ]                 |                                    |
|  锐化强度                  [===●=====] 1.00      |  Series X 原值：高 (2048)           |
|                                                  |  生效方式：帧边界重建 / 需重启*     |
|  ── 帧生成（Phase 4，1项）─────────────────────   |  性能影响：高（基线 1.13 ms）       |
|  AMD FSR 帧生成            < 关 >                 |                                    |
|                                                  |                                    |
|  ── 光照与全局光照（4项）──────────────────────   |  标注说明：                         |
|  全局光照（GI）            < 中 (1) >             |   [帧] 帧边界自动重建（Phase 2 核验 |
|  环境光照质量              < 中 (1) >             |        PC 显存池安全，失败则重启）  |
|  直接光照质量              < 中 (1) >             |   *    启动期静态分配，需重启生效   |
|  时段与大气色调质量        < 中 (1) >             |                                    |
|                                                  |                                    |
|  ── 阴影与光追阴影（12项）─────────────────────   |                                    |
|  方向光阴影（CSM）[帧]     < 高 (2) >             |                                    |
|  局部光阴影 [帧]           < 高 (2) >             |                                    |
|  柔和阴影过滤 [帧]         < 低 (0) >             |                                    |
|  屏幕空间接触阴影          [●========] 0.0        |                                    |
|  世界高度远景阴影          [●========] 0.0        |                                    |
|  草地阴影                  < 中 (1) >             |                                    |
|  半透明物体阴影            < 低 (0) >             |                                    |
|  彩色半透明阴影            [ 关 ]                 |                                    |
|  粒子投射阴影              [ 关 ]                 |                                    |
|  动态物体光追阴影          [ 开 ]                 |                                    |
|  光追方向阴影*             < 关 (0) >             |                                    |
|  光追局部阴影*             < 关 (0) >             |                                    |
|                                                  |                                    |
|  ── 光追几何、反射与水体（8项）────────────────   |                                    |
|  光追几何范围（BVH）*      < 高 (2) >             |                                    |
|  反射质量 [帧]             < 标准 (0) >           |                                    |
|  镜面反射质量 [帧]         < 高 (2) >             |                                    |
|  水面光照质量 [帧]         < 高 (2) >             |                                    |
|  水面反射分辨率 [帧]       < 512 × 256 >         |                                    |
|  水体物理模拟 [帧]         < 高 (2) >             |                                    |
|  水面波浪模拟 [帧]         < 高 (2) >             |                                    |
|  水面曲面细分 [帧]         < 高 (2) >             |                                    |
|                                                  |                                    |
|  ── 体积雾与天气粒子（5项）────────────────────   |                                    |
|  体积光照质量 [帧]         < 中 (1) >             |                                    |
|  体积光线步进质量 [帧]     < 中 (1) >             |                                    |
|  体积步进解除分辨率上限[帧][ 关 ]                 |                                    |
|  粒子特效质量              < 中 (1) >             |                                    |
|  粒子光照质量 [帧]         < 低 (0) >             |                                    |
|                                                  |                                    |
|  ── 贴图、流送与过滤（8项）────────────────────   |                                    |
|  贴图流送质量              < 极高 (3) >           |                                    |
|  各向异性过滤（AF）        < 游戏默认 >           |                                    |
|  人物配饰最高贴图*         < 极高 (3) >           |                                    |
|  载具最高贴图*             < 中 (1) >             |                                    |
|  高精度载具并发数*         < 0 >                  |                                    |
|  武器最高贴图*             < 中 (1) >             |                                    |
|  全局贴图偏移（Mip Bias）  [====●====] 0.0        |                                    |
|  全局贴图细节倍率          [========●] 1.00       |                                    |
|                                                  |                                    |
|  ── 几何、地形、植被与毛发（16项）─────────────   |                                    |
|  世界视距（LOD）           [========●] 1.00       |                                    |
|  载具细节偏移              [●========] 0.0        |                                    |
|  曲面细分质量              < 高 (2) >             |                                    |
|  地形细节质量 [帧]         < 低 (0) >             |                                    |
|  深层地表形变 [帧]         < 高 (2) >             |                                    |
|  树木渲染质量              < 低 (0) >             |                                    |
|  树木曲面细分              [ 关 ]                 |                                    |
|  远景植被替身（Imposter）  < 中 (1) >             |                                    |
|  半透明与植被透光          < 高 (2) >             |                                    |
|  地面装饰分辨率缩放 [帧]   < 1 >                  |                                    |
|  贴花质量                  < 高 (2) >             |                                    |
|  载具与物体损伤模型        [ 开 ]                 |                                    |
|  毛发渲染质量 [帧]         < 低 (0) >             |                                    |
|  毛发显存预算 [帧]         < 45 MB (0) >          |                                    |
|  毛发物理模拟质量          < 低 (0) >             |                                    |
|  皮毛显示质量              < 标准 (1) >           |                                    |
|                                                  |                                    |
|  ── 角色与后处理特效（6项）────────────────────   |                                    |
|  次表面散射（SSS）[帧]     < 标准 (1) >           |                                    |
|  景深（DoF）               < 标准 (1) >           |                                    |
|  动态模糊开关              [ 开 ]                 |                                    |
|  动态模糊强度              [==●======] 1.0        |                                    |
|  动态模糊采样上限          [====●====] 16         |                                    |
|  镜头光晕分辨率            < 1/4 (2) >            |                                    |
|                                                  |                                    |
|  ── 专家贴图流送微调（可展开 14 项）───────────   |                                    |
|  展开分类贴图流送倍率      [ 关 ]                 |                                    |
|  （展开后逐项呈现 12 项分类 texLodScale_*、       |                                    |
|    smallCullThreshold、maxTexUpgradesPerFrame）   |                                    |
+--------------------------------------------------+------------------------------------+
|  [Enter/A] 修改   [Space/X] 应用更改*   [R/Y] 恢复默认   [Esc/B] 返回                   |
+---------------------------------------------------------------------------------------+
```

> 注：线框图括号中标注的数值中，已由 `GAME_SETTINGS_PARITY.md §1.1` 实读确认的字段为 Series X 实机初值；尚未出现在 41 字段旧日志行中的字段（如 `0x4b0`、`0x51c`、`0x520`、`0x5bc`、`0x5c8` 等）暂标 C++ 构造器 `0x05812bf0/0x05812c70` 与 `data.rpf idx=427` 基础值，**Phase 2 第一步将扩印 `CSettings_ORIG` 全部 117 字段，按 Series X `platform:/data/settings/presets.zmt`（键 `0xbeefbabe`）实际初值锁定默认显示**（见 §D.3 逐项详表）。

**核心联动与置灰规则**：
1. **`超分模式 = 原生（TAA2）`**：`超分质量` 置灰、`渲染比例` 解锁（50%–100%，步长 5%）、`抗锯齿质量`（`0x4cc`）解锁、`画面锐化开关`（`0x5b0`）与 `锐化强度`（`CSettings+0x2c8`）联动控制原生 TAA 锐化（`0x5b0=关` 时 `锐化强度` 置灰）。
2. **`超分模式 = AMD FSR 3`**：`超分质量` 解锁（原生 AA / 超高质量 75% / 质量 67% / 平衡 59% / 性能 50% / 自定义）、`抗锯齿质量` 置灰（显示“由 FSR 接管”）、`画面锐化开关` 自动跟随 `锐化强度 > 0%`、`锐化强度` 直接驱动原生 RCAS（`g_fsr+0x130`，0%–100% 步长 5%，默认 0%）；非 `自定义` 档位时 `渲染比例` 只读显示对应百分比。
3. **诚实不可用态**：未检测到官方 `amd_fidelityfx_loader_dx12.dll` / `amd_fidelityfx_dx12.dll` 时，`AMD FSR 3` 置灰提示“未检测到组件”；`AMD FSR 帧生成` 在 Phase 4 前不呈现，落地后缺失 DLL / WARP / 未分离 UI 的 4K 均诚实置灰；`光追方向阴影 (0x588)` 与 `光追局部阴影 (0x58c)` 在 Phase 2 核验 `>0` 档位全部 RT 阴影着色器与 PSO 预热前仅开放原厂值 `0` 并注明原因。
4. **单向快捷预设（绝不绑定或锁死单项）**：用户调整**任意单项**后，`画质预设（一键套用）` 自动显示 **`自定义`**；反之，仅当用户主动拨动 `画质预设` 时，才会将对应推荐模板一次性填入各单项草稿（并即时刷新显存估算），随后仍可自由覆写其中任意一项。
5. **从属项联动**：`动态模糊开关 = 关` 时，`动态模糊强度`（`0x574`）与 `动态模糊采样上限`（`0x570`）置灰；`展开分类贴图流送倍率 = 关` 时隐藏尾部 14 项专家微调行（不重置其草稿值）。

---

### C.3 应用 / 取消 / 恢复默认 / 保存流程与持久化 Schema（v2 · 逐项独立键）

#### 1. 三级生效机制与交互状态流（完全复接 RAGE 原生状态机）

反汇编 `ApplyGraphicsSettings (0x022434a0)`、`NeedsReset (0x022448c0)` 与 `0x021b7a40..0x021b8934` 注册的 **47 个唯一帧边界重建回调**（总回调链 `0x075de450`）证实，RAGE 原生具备三级生效路径：
- **① 即时生效（`Immediate`）**：每帧直读或 `ApplyGraphicsSettings (0x022434a0)` 直写全局标量/配置表（如 `0x524` 视距、`0x4b4` 光照、`0x56c/570/574` 动态模糊、`0x564/528..560` 贴图流送、`0x620` Mip Bias、PC 原生 AF 128 槽重建 `0x02475f80`、`0x5c8/5cc/5d0` 树木/植被、`0x59c/5a0/5a4/5a9` 阴影细项、`0x4f4/4fc/500/4d0/514/520` 等），**点击“应用”后当帧/下一帧立即生效，无须重建 RT**。
- **② 帧边界重建（`Frame Reset`）**：被 `NeedsReset (0x022448c0)` 比对并在帧边界触发 47 个子系统重建回调的字段（如 `cb[12] 0x03292f80` CSM `0x4a0`、`cb[19] 0x026204b0 -> 0x05b82dd0` 水体 `0x5ec..0x60c`、`cb[21] 0x0355b020` 环境光 `0x494`、`cb[23] 0x0261dc30` SSS `0x4c8`、`cb[26] 0x032b53e0` 反射 `0x4c4`、`cb[28] 0x05b696a0` 体积雾 `0x5e0/5e4/5e8`、`cb[31] 0x057097c0` GI `0x4a8`、`cb[41] 0x025d9fa0` 装饰 `0x504`、`cb[43] 0x03289540` 地形 `0x5bc`、`cb[44] 0x032bbf50` 毛发显存预算 `0x51c`、`cb[46] 0x057db5e0` 深层地表 `0x508` 等）。**PC 端安全约束**：虽然 RAGE 引擎设计了不重启的帧边界 RT 重建，但 PC 原生后端使用独立显存放置堆（placed alias pool）与帧栅栏回收，**Phase 2 必须对每个 `Frame Reset` 项真卡实测运行期切换 0 D3D12 报错、0 显存泄漏、0 TDR；凡未通过安全核验者，自动降级划入“③ 需重启”集合**。
- **③ 需重启生效（`Restart`）**：启动期静态池分配或初始化单次读取字段（如 `0x4f8 bvhQuality` 池大小 `250/500/700 MB` [`0x056f6cc0 -> 0x0325e740`]、`0x580 pedPropMaxTextureQuality` [`0x05ccbf20`]、`0x5d8/0x5dc` 载具高精贴图 [`0x01a66010`]、`0x610 weaponMaxTextureQuality` [`0x01d90340`]，以及 Phase 2 中被判定不适合运行期重建的项）。

```text
[进入显示/画质页]
    │ 克隆 active_cfg -> draft_cfg（草稿），原生 UI 逐项显示 draft_cfg
    ▼
[用户逐项调整（或选一键预设批量填草稿）]
    │ draft_cfg != active_cfg ──> HasUnapplied_DP (0x0239abd0) 返回 true
    │                              └─ 高亮“应用更改”，返回时弹原生“放弃未保存更改？”确认窗
    ├─ [取消 / 返回并放弃] ──> RestorePreviousSettings (0x023a7180): draft_cfg = active_cfg
    ├─ [恢复单项默认 / 恢复全部默认]
    │      └─ RestoreSingle (0x023a70b0) / RestoreAll (0x023a6f10):
    │         逐项恢复至 Series X 原厂值（仍经“应用”确认生效）
    └─ [点击“应用”]
          │
          ├─ ① 显存预算校验（StateVerifySettingsMemoryBudget）：
          │      预计 LOCAL VRAM > DXGI QueryVideoMemoryInfo().Budget × 0.95 时弹原生警告
          │      （TITLE_SETTINGS_NO_MEMORY / BODY_SETTINGS_NO_MEMORY），允许“取消”或“仍然应用”
          │
          ├─ ② 分类生效执行（主线程 / 渲染帧边界安全点）：
          │      - 显示/分辨率变化 -> present.rs ResizeBuffers + 15 秒“保留此分辨率？”自动回滚倒计时
          │      - 即时项 -> 写 CSettings 工作副本 + ApplyGraphicsSettings (0x022434a0) + 原生 AF 重建 0x02475f80
          │      - 超分模式/比例/RCAS -> 更新目标状态供 0x0290b2a0 下一帧安全销毁并重建 Upscaler
          │      - 经 Phase 2 核验安全的 Frame Reset 项 -> 经原生 NeedsReset (0x022448c0) 在帧边界触发回调重建
          │      - 需重启项 -> 仅落盘持久化，不扰动当前会话运行期静态池
          │
          ├─ ③ 原子写盘持久化（StateSaveSettings）：
          │      写入 settings.json.tmp -> FlushFileBuffers -> MoveFileExW(REPLACE_EXISTING) 覆盖 settings.json
          │
          └─ ④ 重启提示（StateSettingsRequireGameRestart）：
                 仅当 draft_cfg 与 boot_cfg 在“需重启字段集合”存在净差异时，弹原生重启提示
                 （BODY_SETTINGS_SAVE_RESTART）；若用户改回原启动值，自动消除重启提示。
```

#### 2. 持久化路径统一与优先级
- **统一路径**：**`%LOCALAPPDATA%\doomsday\settings.json`**（与现役 [`pc_kbm_config.rs:1253-1276`](../../runtime/platform/src/pc_kbm_config.rs#L1253-L1276) `kbm_config.json` 同目录）；支持测试隔离环境变量 `GTA6_SETTINGS_PATH` / `GTA6_TEST_LOCALAPPDATA`（自动化跑测严禁污染用户配置）。
- **生效优先级**：`显式诊断/覆盖环境变量（默认空）` > `settings.json`（仅覆写 JSON 中显式存在且合法的独立键） > `Series X 原厂默认（platform:/data/settings/presets.zmt 键 0xbeefbabe）`。

#### 3. `settings.json`（Schema v2 · 每个可调项一个独立键）

> **核心修订**：删除 Schema v1 的粗粒度打包键，改为**每个可调项一个独立显式键**；`graphics.preset` 仅为可选元数据记录（`"custom"` / `"high_series_x"` / `"medium"` / `"low"` / `null`），**运行时加载一律按独立逐项键生效，绝不依赖 `preset` 反推覆盖单项**；缺失某键时该项自动沿用 Series X 原厂值（保障干净升级与前向兼容）。

```json
{
  "schema_version": 2,
  "display": {
    "output_index": 0,
    "window_mode": "borderless",
    "width": 2560,
    "height": 1440,
    "fps_cap": 0,
    "vsync": 0
  },
  "upscaling": {
    "mode": "native_taa",
    "quality": "quality",
    "render_scale_pct": 100,
    "fsr_sharpness_pct": 0
  },
  "frame_generation": {
    "mode": "off"
  },
  "graphics": {
    "preset": "high_series_x",
    "taa_quality": 2,
    "sharpen_enabled": true,
    "taa_sharpen_intensity": 1.0,
    "global_illumination_quality": 1,
    "ambient_lighting_quality": 1,
    "lighting_quality": 1,
    "timecycle_quality": 1,
    "directional_shadow_quality": 2,
    "local_shadow_quality": 2,
    "shadow_soft_shadows": 2,
    "directional_ss_shadow_quality": 0.0,
    "world_height_shadow_quality": 0.0,
    "shadow_grass_shadows": 1,
    "shadow_alpha_shadow_quality": 1,
    "shadow_alpha_tinted_shadows": true,
    "shadow_particle_shadows": true,
    "rt_dynamic_shadows": true,
    "rt_directional_shadows": 0,
    "rt_local_shadows": 0,
    "bvh_quality": 2,
    "reflection_quality": 0,
    "mirror_quality": 2,
    "water_lighting_quality": 2,
    "water_reflection_res_x": 512,
    "water_reflection_res_y": 256,
    "water_simulation_quality": 2,
    "water_surface_wave_sim_quality": 2,
    "water_tessellation_quality": 0,
    "volumetrics_lighting_quality": 1,
    "volumetrics_raymarch_quality": 1,
    "volumetrics_raymarch_res_unclamped": false,
    "particle_quality": 1,
    "particle_lighting_quality": 2,
    "texture_streaming_quality": 1,
    "anisotropic_filtering": "game_default",
    "ped_prop_max_texture_quality": 3,
    "vehicle_max_texture_quality": 3,
    "vehicle_hd_count": 2,
    "weapon_max_texture_quality": 1,
    "manual_mip_bias": 0.0,
    "tex_lod_scale_global": 1.0,
    "lod_scale": 1.0,
    "vehicle_lod_bias": 0.0,
    "tessellation": 2,
    "terrain_quality": 1,
    "deepsurface_quality": 2,
    "tree_quality": 1,
    "tree_tessellation_enabled": false,
    "imposter_quality": 1,
    "alpha_transmission": 2,
    "decoration_resolution_shift": 0,
    "decal_quality": 2,
    "damage_models_enabled": true,
    "hair_quality": 2,
    "hair_gpu_memory_budget": 2,
    "hair_simulation_quality": 2,
    "fur_display_quality": 1,
    "subsurface_scatter_quality": 1,
    "dof_quality": 2,
    "motion_blur": true,
    "motion_blur_scale": 1.0,
    "motion_blur_limit": 16.0,
    "lens_flares_res_div_exp": 2,
    "expert_texture_lod": {
      "tex_lod_scale_mat_high": 0.25,
      "tex_lod_scale_mat_med": 0.5,
      "tex_lod_scale_mat_low": 1.0,
      "tex_lod_scale_buildings": 1.0,
      "tex_lod_scale_objects": 1.0,
      "tex_lod_scale_hd": 1.0,
      "tex_lod_scale_orphan_hd": 1.0,
      "tex_lod_scale_lod": 2.0,
      "tex_lod_scale_slod1": 4.0,
      "tex_lod_scale_slod2": 8.0,
      "tex_lod_scale_slod3": 16.0,
      "tex_lod_scale_slod4": 32.0,
      "small_cull_threshold": 1.0,
      "max_tex_upgrades_per_frame": 5
    }
  },
  "osd": {
    "enabled": false,
    "mode": "compact"
  }
}
```
> **容错与升级规则**：JSON 缺失、截断或单键越界时，仅对非法字段按原版合法区间 clamp 或回退至 Series X 原厂值并记日志，绝不崩溃或产生非法 `CSettings` 状态；若旧版 `schema_version = 1` 文件存在，自动单向迁移至 v2 独立键。

#### 4. 与 `apply_settings_rage`（`queue.rs:732`）的衔接时机
- **启动期**：`0x05b56b1a -> 0x01d6fe80`（Ctor 基础默认）→ `0x05b56b25 -> 0x05b56bc0 -> 0x01d704f0`（从 `platform:/data/settings/presets.zmt` 加载键 `0xbeefbabe` 填入 Series X 原厂值）→ `0x05b56b3b` 首次进入 [`apply_settings_rage`](../../runtime/native/src/queue.rs#L732-L780)。此时：
  1. 完整读取并快照全量 117 字段 `CSettings_ORIG`（作为“恢复默认”的唯一权威真源，杜绝手工硬编码漂移）；
  2. 写入 PC 显示字段（`0x648/0x654/0x658/0x660/0x664` + 联动 `0x638..0x640`）以及 `settings.json` 中**与原值不同且经 Phase 2 核实有效**的独立画质/超分字段（干净首局无 `settings.json` 时，画质字段 100% 不写入，与 `GAME_SETTINGS_PARITY.md` 逐字节等价）；
  3. 记录 `boot_cfg` 快照（供运行期判定重启提示），再调原 `0x01d70c40`。
- **运行期**：点击“应用”后经跨 DLL 原子接口把新配置提交至 `doomsday_native.dll`，在渲染线程帧边界按上述三级机制分别执行即时写入、安全 Frame Reset（或标记需重启）与 `present.rs` 交换链状态同步。

---

## D. 画质调整页（逐项可调全量清册与反汇编定论）

### D.1 逐项可调核心原则与可选一键预设定位

1. **逐项可调为唯一主体架构**：画质页**不再围绕预设档位组织**；凡经反汇编核实具有真实活跃渲染消费的画质字段（以及 PC 原生控点 AF、DoF、超分与帧生成），均在 `GraphicsSetting` 页中提供**独立控件行**与 `settings.json`（v2）**独立配置键**，玩家可按任意组合单独调节。
2. **默认值 = Series X 原厂值**：干净首局无 `settings.json` 时，画质字段 100% 沿用 Series X 原厂值（`0x05b56bc0 -> 0x01d704f0` 从 `platform:/data/settings/presets.zmt` 载入键 `0xbeefbabe`），零写覆盖、零退化；“恢复默认”始终恢复至启动期从 `CSettings_ORIG` 完整采集的 Series X 原厂快照。
3. **严禁主机档位切换 `[红线]`**：严格遵守 `路线_低配畅玩与画质选项_20261224.md`，**绝不通过修改 `[rsi+0x6f0]`（`0xbeefbabe` / `0xdeadbeef`）或伪造 `IsLockhart() (0x00075140)` 切换 Series S 预设**。
4. **“画质预设”降格为可选一键套用快捷方式**：
   - 经全量反汇编核实，`CSettings + 0x4ac`（`graphicsQualityPreset`，float，XSX 原值 `0.00`）为无渲染消费的复合 UI 元字段（见 §D.4）。
   - PC 端若在列表顶部保留 `画质预设（一键套用）`（`低 / 中 / 高（XSX 原厂） / 极高* / 自定义`），其唯一作用是在用户主动拨动时将一组推荐值批量填入下方各独立项草稿；改任意单项立即自动切回 `自定义`，且 `settings.json` 加载时**只按逐项独立键生效，忽略 `preset` 字段**。

---

### D.2 全量 117 个原生设置字段穷举索引与别名映射 `[已核实]`

通过静态解码只读原盘 `game_scarlett_master.exe` 中 `parStructure` 反射元数据（`rage__fwSystemSettingsCollection @ 0x06c39268`，基址 `CSettings + 0x450`），穷举全部 **`117`** 个原生显示/画质/高级画质/视频字段（含原生 **`DisplaySetting` 5 项**、原生 **`GraphicsSetting` 21 项**、`advancedGraphics` **80 项**、`video` **9 项**），并核清全部底层别名与 PC 原生替代映射：

| 反射结构（`CSettings` 基址） | 字段总数 | 归类拆分（100% 覆盖、零遗漏） |
|---|---:|---|
| **`rage__fwGraphicsSettings`**（`+0x460`，反射头 `0x06c37010`） | **28** | ① **`DisplaySetting` (`DSP`) 5 项**：`0x470 hdr`、`0x474 hdrIntensity`、`0x484 hdrPeakBrightness`、`0x488 hdrBlackLevels`、`0x490 gamma`（其中 `0x490` 原生可用，4 项 HDR 需 HDR 交换链）；<br>② **HDR 内部元数据 4 项**：`0x478`、`0x47c`、`0x480`、`0x48c`（暂不可调）；<br>③ **`GraphicsSetting` (`GFX`) 19 叶子字段**（`+0x494..+0x4dc`）：**12 项活跃直接可调**（`0x494/4a0/4a8/4b0/4b4/4b8/4bc/4c0/4c4/4c8/4cc/4d0`）+ **1 项已被 PC 原生替代**（`0x498 AF` → `create_sampler`+`0x02475f80`）+ **2 项别名/上层接管**（`0x49c desiredFPS` → `0x660`；`0x4a4 fsrQuality` → Phase 1 `fsr.rs`）+ **4 项复合 UI 元字段**（`0x4ac/4d4/4d8/4dc`，见下表别名展开） |
| **`rage__fwAdvancedGraphicsSettings`**（`+0x4e0`，反射头 `0x06c38580`；原生 `GraphicsSetting` 第 20 项子结构） | **80** | ① **63 项活跃可调字段**：`0x4f4/4f8/4fc/500/504/508/50c/514/51c/520/524`、`0x528..0x560`（15 项贴图 LOD/流送）、`0x564/568/56c/570/574/578/580/588/58c/591/594/59c/5a0/5a4/5a9/5ac/5b0/5bc/5c8/5cc/5d0/5d4/5d8/5dc/5e0/5e4/5e8/5ec/5f0/5f4/604/608/60c/610/614/61c/620`；<br>② **16 项 Scarlett 静态裁剪（0 渲染消费）**：`0x4f0/510/518/57c/584/590/598/5a8/5b4/5b8/5c0/5c4/5f8/5fc/600/618`；<br>③ **1 项仅 init 读一次且未接 PC 后端**：`0x619 vrsEnabled` |
| **`rage__fwVideoSettingsBase`**（`+0x628`，反射头 `0x06c38b10`；原生 `GraphicsSetting` 第 21 项子结构） | **9** | ① **4 项进入 `显示页` 独立控件**：`0x648 outputIndex`、`0x654/658 resolutionFullscreen`、`0x660 frameRateLimit`、`0x664 vSync`；<br>② **1 项只读展示**：`0x64c/650 refreshRate`；<br>③ **4 项内部自动联动/固定**：`0x638 uiOverlay`、`0x63c/640 uiResolution`（非 4K 自动 `1 / 3840×2160`）、`0x644 adapterIndex`（单卡默认 `0`）、`0x65c tripleBuffered`（PC 交换链固定 3 缓冲） |
| **合计（`CSettings + 0x460..0x664`）** | **117** | 另加 **PC 原生 / 非 `+0x450` 独立控点**：`超分模式/质量/渲染比例/FSR RCAS (g_fsr+0x130)`、`原生 TAA 锐化强度 (CSettings+0x2c8)`、`各向异性过滤 AF (descriptors.rs + 0x02475f80)`、`景深 DoF (DoFManager+0x1b8)`、`帧生成 (Phase 4)`、`显示模式`、`OSD 开关与模式` |

#### 同底层字段别名与替代关系总表 `[已核实]`

| 表面字段（死字段 / 元字段 / 旧字段） | 实际底层生效控点（唯一权威） | 核实依据 |
|---|---|---|
| `0x4ac graphicsQualityPreset` | PC `settings.json` 可选快捷模板（展开填入全部单项） | 0 渲染消费点；仅做 UI 批量填草稿 |
| `0x4d4 textureQuality`（复合元字段） | `0x564 textureStreamingQuality` + `0x528..0x560`（LOD/剔除/升级率）+ `0x580/5d8/5dc/610`（分类上限）+ `0x620 manualMipBias` | `0x4d4` 在 Scarlett 0 消费点；真实贴图流送全部由上述 21 项驱动 |
| `0x4d8 volumetricsQuality`（复合元字段） | `0x5e0 volumetricsLightingQuality` + `0x5e4 volumetricsRaymarchQuality` + `0x5e8 volumetricsRaymarchResolutionUnclamped` | `0x4d8` 在 Scarlett 0 消费点；`cb[28] 0x05b696a0` 与 `0x022436c7..db` 消费上述 3 项 |
| `0x4dc waterQuality`（复合元字段） | `0x5ec waterLightingQuality` + `0x5f0/5f4 waterReflectionResX/Y` + `0x604/608/60c`（模拟/波浪/细分） | `0x4dc` 在 Scarlett 0 消费点；`cb[19] -> 0x05b83070` 消费上述 6 项 |
| `0x5fc waterReflectionQuality`（死字段） | `0x5f0 waterReflectionResX` + `0x5f4 waterReflectionResY` | `0x5fc` 仅残留 `NeedsReset 0x02244ac3`；`0x05b830cf/d8` 直读 `0x5f0/0x5f4` |
| `0x49c desiredFPS`（死字段） | `0x660 video.frameRateLimit` | `0x49c` 0 消费点；`0x0224359a` 与 `0x02241fd0` 均消费 `0x660` |
| `0x498 anisotropicFiltering`（Scarlett 裁剪） | PC 原生 `descriptors.rs:2336 create_sampler` 覆写 `MaxAnisotropy` + `0x02475f80` 128 槽即时重建 | `0x498` 仅残留 `NeedsReset 0x0224497c`；原生采样器创建唯一出口为 `0x012b96b0 -> 0x012b9800` |
| `0x4a4 fsrQuality`（仅控旧锐化系数） | Phase 1 原生 `fsr.rs`（`upscaling.mode/quality` + `0x594 scalingMode`） | `0x01bf6090` 仅用 `0x4a4` 置 `[0xab4680c]` 决定是否混入 tunable `0x5ac36059`；实际超分由 `0x007e93f0`/`0x028ef680` 控制 |
| `0x510 fsrSharpen`（死字段） | FSR 原生 RCAS `g_fsr_upscaler + 0x130`（`0x028f032d`） | `0x510` 0 消费点（`[0xab46810]` 读 tunable `0x5ac36059` 于 `0x05786d86`）；Phase 1 RCAS 0% vs 50% 已真卡实证 |
| `0x5b4 sharpenIntensity`（死字段） | `CSettings + 0x2c8`（`0x004506e0 -> [0xab46804]`，读于 `0x017c0cb4` / `0x029063d6`） | `0x5b4` 0 消费点；`data.rpf idx=427` 证实真实 `sharpenIntensity` 位于 `CSettings + 0x2c8`（Ctor `1.0f`） |

---

### D.3 逐项可调画质完整清单（主列表 66 项 + 专家贴图流送 14 项 = 80 项）

> **原值标注约定（Phase 2 已全部通过 `[CSettings_ORIG_117]` 真卡实读锁定，零猜测值）**：
> - **`[XSX实读]`**：来自 Phase 2 在 `apply_settings_rage` 首次写前实时采集的全量 117 字段 `[CSettings_ORIG_117]`（`presets.zmt` 键 `0xbeefbabe`，见 §D.6.1）；其中 **16 项活跃字段**被 `presets.zmt` 覆写了 Ctor 初值（下表与 Schema v2 示例已全部按实读校准）。
> - **生效时机标注**：`即时` = `ApplyGraphicsSettings (0x022434a0)` 当帧/下帧直生效；`帧边界重建 (0x022429d0 已验证)` = `NeedsReset (0x022448c0)` 触发对应原生回调，**Phase 2 已在 RX 9070 D3D12 Debug Layer 下实测代表项 3× 往返切换 `total=0` / 0 泄漏 / 0 TDR**；`需重启` = 启动期静态分配，改后弹重启提示。
> - **安全封顶项（Phase 2 真卡捕获拦截）**：`global_illumination_quality=3`（霓虹绿玻璃/车身反射错乱 + `+6.26 ms` + 100 条未入包 PSO → 代码层硬封顶 `0..=2`）；`water_surface_wave_sim_quality=1`（进 3D 确定性 `0xc0000005` 崩溃于 `doomsday.exe+0x2f19014` → 代码层硬锁定 `2`）。详情见 §D.6 与 [`OPEN_ISSUES.md`](OPEN_ISSUES.md)。

#### 表 D-1：画质页主列表逐项可调清单（66 项独立可调项，按页面 9 大功能分区排列）

| # | 中文显示名（无缺字） | 官方字段名与 `CSettings` 偏移 / 控法 | Series X 原值 | 原版全部合法档位 / 取值范围 | 生效时机 | 消费点 RVA / 源码证据 | GPU / VRAM 影响 |
|---:|---|---|---|---|---|---|---|
| **一、超分、抗锯齿与锐化（6 项）** | | | | | | | |
| 1 | 超分模式 | PC `upscaling.mode`（`fsr.rs` + `0x007e9411`） | **`原生 (TAA2)`** `[实证]` | `原生 (TAA2)` / `AMD FSR 3`（缺 DLL 诚实置灰） | 帧边界重建（`0x0290b2a0`） | `runtime/native/src/fsr.rs`、`0x007e93f0`、`0x0290b2a0` | **RX 9070 实测**：`veg_walk` FSR 67% 相对原生 100% 帧时 `-2.78 ms (+18.6%)`、GPU Busy `-3.34 ms (-20.3%)`、VRAM `-430.7 MiB`（`CS_TAA2_Resolve=0`） |
| 2 | 超分质量 | PC `upscaling.quality`（`fsr.rs`） | **置灰（原生模式）** | `原生 AA (100%)` / `超高质量 (75%)` / `质量 (67%)` / `平衡 (59%)` / `性能 (50%)` / `自定义` | 帧边界重建 | `runtime/native/src/fsr.rs`、`0x028ef680` | 67% 已实测 `-3.34 ms / -431 MiB`；其余档位 `待 Phase 2 实测` |
| 3 | 渲染比例 | `scalingMode` (`+0x594`, `ENUM`) + `fsr.rs` `InitScale` | **`100%` (`0`)** `[XSX实读]` | 原版 `0..15`（`50%..250%`）；首版安全开放 **`50% ~ 100%`（步长 `5%`，含零售 `0..10`）**，禁 `>100%` SSAA | 帧边界重建（`NeedsReset 0x022449f7`） | `0x0224358f -> 0x05eb77a0 -> [0x85642b4]`、`0x03e3fbf0`、[`cmdlist.rs:3044`](../../runtime/native/src/cmdlist.rs#L3044) | **RX 9070 实测**：TAA2 67% `veg_walk` GPU Busy `-3.09 ms`、VRAM `-658.2 MiB` |
| 4 | 抗锯齿质量 | `taa` (`+0x4cc`, `ENUM`) | **`2`（高）** `[XSX实读]` | 原版 `0..2`；首版开放 **`标准 (1)` / `高 (2)`**（禁 `0` 防破坏依赖时域降噪的 GI/反射；FSR 时置灰） | 帧边界重建（`NeedsReset 0x02244948`） | `0x0224358a -> 0x01bf6090`（`>0` 启 TAA，`==1` 写 `[0xab4681e]`） | 基线 `CS_TAA2_Resolve 0.33–0.39 ms`；`1 vs 2` 差值 `待 Phase 2 实测` |
| 5 | 画面锐化开关 | `sharpenEnabled` (`+0x5b0`, `BOOL`) | **`开 (1)`** `[Ctor基值]` | `关 (0)` / `开 (1)`（FSR 模式下与 RCAS 强度联动） | **即时** | `0x01bf6095 -> [0xab467ff]`，消费 `0x017c0cab` | 极低（单后处理 Pass），`待 Phase 2 实测` |
| 6 | 锐化强度 | FSR：`g_fsr+0x130` RCAS；TAA：`CSettings+0x2c8` | **FSR `0%` / TAA `1.0`** `[Ctor基值]` | FSR：`0% ~ 100%`（步长 `5%`）；TAA：原版 `0.0 ~ 4.0`（步长 `0.05`，替代死字段 `0x5b4`） | **即时** | FSR `0x028f032d`；TAA `0x004506e0 -> [0xab46804]`，消费 `0x017c0cb4` / `0x029063d6` | **RX 9070 实测**：FSR RCAS 0% vs 50% 性能差 `<0.1 ms`；TAA 锐化 `待 Phase 2 实测` |
| **二、帧生成（Phase 4 落地后呈现，1 项）** | | | | | | | |
| 7 | AMD FSR 帧生成 | PC `frame_generation.mode`（Phase 4 显式派发） | **`关`** | `关` / `AMD FSR 帧生成`（WARP/缺 DLL/未分离 UI 4K 诚实置灰） | 帧边界重建 | §B.1 显式派发 `NO_SWAPCHAIN_CONTEXT_NOTIFY` | 仅提升显示帧率（绝不计入 AGENTS §4），`待 Phase 4 实测` |
| **三、光照与全局光照（4 项）** | | | | | | | |
| 8 | 全局光照（GI） | `globalIlluminationQuality` (`+0x4a8`, `ENUM`) | **`1`（中）** `[XSX实读]` | **`低 (0)` / `中 (1)` / `高 (2)`**（`3` 档经 Phase 2 真卡捕获霓虹绿玻璃/车身反射错乱 + `+6.26 ms` + 100 未入包 PSO，**已在 `pc_settings.rs` 硬封顶禁用**） | 帧边界重建（`0x022429d0` Debug `total=0`） | `0x057097c0 -> 0x05451e10 -> 0x06b4d760` | **RX 9070 实测**：`0` 省 `-0.61 ms`、`2` 增 `+220 MiB`（均 100% 干净）；`3` 禁用 |
| 9 | 环境光照质量 | `ambientLightingQuality` (`+0x494`, `ENUM`) | **`1`（中）** `[Ctor基值]` | `低 (0)` / `中 (1)` / `高 (2)` / `极高 (3)`（原版 `0..3`） | 帧边界重建（`cb[21] 0x0355b020` / `NeedsReset 0x02244962`） | `0x022436e0 -> [0x8fcfa2c]`、`cb[21] -> 0x05bef8d0`、`0x00cfe140` 4 档表 `0x87674b0` | `待 Phase 2 实测` |
| 10 | 直接光照质量 | `lightingQuality` (`+0x4b4`, `ENUM`) | **`1`（中）** `[XSX实读]` | 原版 `0..3`（实际消费分支 `0` vs `>0`，Phase 2 实核 `1/2/3` 是否同效，若同效精简为 `低(0)/高(1)`） | **即时** | `0x00ff0120@0x00ff1566`（`cmp [rax+0x64], 0`） | 基线 `Deferred Lighting 0.83–1.11 ms`；`待 Phase 2 实测` |
| 11 | 时段与大气色调质量 | `timecycleQuality` (`+0x61c`, `ENUM`) | **`1`（中）** `[Ctor基值]` | `低 (0)` / `中 (1)` / `高 (2)` / `极高 (3)`（原版 `0..3`） | **即时** | `0x03281e3c`、`0x015e77f0@0x015e78c0`、`0x052a9590@0x052a95c0` | `待 Phase 2 实测` |
| **四、阴影与光追阴影（12 项）** | | | | | | | |
| 12 | 方向光阴影（CSM） | `directionalShadowQuality` (`+0x4a0`, `ENUM`) | **`2`（高: 2048）** `[XSX实读]` | `低 (1: 1280)` / `中 (0: 1536)` / `高 (2: 2048)` / `极高 (3: 4096)*`（原版 `0..3`，注意非单调映射） | 帧边界重建（`cb[12] 0x03292f80` / `NeedsReset 0x02244989`） | `0x00cc38a0` / `0x05ad09f0 -> 0x01ce8bb0 -> 0x063deff8` | 基线 CSM **`1.13 ms`**（`0.85+0.28`）；降 `1280` 预计省显存与 GPU，`待 Phase 2 实测` |
| 13 | 局部光阴影 | `localShadowQuality` (`+0x4b8`, `ENUM`) | **`2`（高）** `[XSX实读]` | `低 (0)` / `中 (1)` / `高 (2)` / `极高 (3)*`（原版 `0..3`） | 帧边界重建（`NeedsReset 0x02244996`） | `0x03281ce0`（`>=2`）、`0x00229c60`（`==3`）、`0x00cc1a70`、`0x02243775 -> 0x05edeb90`（`>=3`） | 夜间/多灯场景降载，`待 Phase 2 实测` |
| 14 | 柔和阴影过滤 | `shadowSoftShadows` (`+0x5ac`, `ENUM`) | **`2`（高: 11 tap）** `[XSX实读]` | `低 (0: 2 tap)` / `中 (1: 7 tap)` / `高 (2: 11 tap)` / `极高 (3: 12 tap)`（原版 `0..3`） | 帧边界重建（`0x022429d0` Debug `total=0`） | `0x05ad09f8 -> 0x05ad0af0 -> 0x05ad0b10`（写 `[0x84ddd54]`） | **RX 9070 实测**：`1/3` 均 `Err=0` 干净，`presets.zmt` 实读为 `2` |
| 15 | 屏幕空间接触阴影 | `directionalScreenSpaceShadowQuality` (`+0x50c`, `FLOAT`) | **`0.0`** `[Ctor基值]` | `0.0 ~ 1.0`（步长 `0.1`） | **即时** | `0x05ad0a66 -> 0x05ad0b50`、`0x015eaf50@0x015eb1c7` | `待 Phase 2 实测` |
| 16 | 世界高度远景阴影 | `worldHeightShadowQuality` (`+0x614`, `FLOAT`) | **`0.0`** `[Ctor基值]` | `0.0 ~ 1.0`（步长 `0.1`） | **即时** | `0x05ad09fd..0x05ad0a5e`（插值 `[0x84de798/9c]`）、`0x015eaf50@0x015eb2ca` | `待 Phase 2 实测` |
| 17 | 草地阴影 | `shadowGrassShadows` (`+0x5a4`, `ENUM`) | **`1`（中）** `[Ctor基值]` | `关 (0)` / `标准 (1)` / `高 (2)`（原版 `0..2`） | **即时** | `0x022436f4 -> 0x058cb810` | `veg_walk` 草地阴影降载，`待 Phase 2 实测` |
| 18 | 半透明物体阴影 | `shadowAlphaShadowQuality` (`+0x59c`, `ENUM`) | **`1`（中）** `[XSX实读]` | `低 (0)` / `中 (1)` / `高 (2)`（原版 `0..2`） | **即时** | `0x00cc3b90` | **RX 9070 实测**：`0/2` 均 `Err=0`（`veg` `16.88→17.06 ms`） |
| 19 | 彩色半透明阴影 | `shadowAlphaTintedShadows` (`+0x5a0`, `BOOL`) | **`开 (1)`** `[XSX实读]` | `关 (0)` / `开 (1)` | **即时** | `0x00cc3b10`、`0x05ad0a73 -> [0x84dce25]` | **RX 9070 实测**：关 `Err=0`（`veg` `16.90 ms`） |
| 20 | 粒子投射阴影 | `shadowParticleShadows` (`+0x5a9`, `BOOL`) | **`开 (1)`** `[XSX实读]` | `关 (0)` / `开 (1)` | **即时** | `0x00cc3b1f`、`0x05ad0a87 -> [0x84dce34]` | **RX 9070 实测**：关 `Err=0` |
| 21 | 动态物体光追阴影 | `rtDynamicShadows` (`+0x591`, `BOOL`) | **`开 (1)`** `[XSX实读]` | `关 (0)` / `开 (1)` | **即时** / 帧边界重建 | `0x05b28110@0x05b28119` | **RX 9070 实测**：关 `Err=0`（`15.89 ms`） |
| 22 | 光追方向阴影* | `rtDirectionalShadows` (`+0x588`, `ENUM`) | **`0`（关/仅远景）** `[XSX实读]` | **`0..2` 已实证可用**（`CS_RTShadowTrace32TemporalHQ_{2,4,8}RPP + DenoiseX/Y`，新增 PSO 已入热集） | 帧边界重建 / 需重启 | `0x00cc38a0`、`0x03281ce0@0x03281dd8`、`0x05ad0a96 -> 0x01ce8bb0` | **RX 9070 实测**：RT Trace `+0.36 ms`, RTAS `0.44→0.69 ms`，接触硬化阴影清晰无伪影，干净 S1 `DHit=1` |
| 23 | 光追局部阴影* | `rtLocalShadows` (`+0x58c`, `ENUM`) | **`0`（关）** `[XSX实读]` | **`0..2` 已实证可用**（新增 PSO 已入热集） | 帧边界重建 / 需重启 | `0x05b28110@0x05b28127`、`0x03281ce0@0x03281d5f` | **RX 9070 实测**：`1/2` 均 `Err=0` 干净 |
| **五、光追几何、反射与水体（8 项）** | | | | | | | |
| 24 | 光追几何范围（BVH） | `bvhQuality` (`+0x4f8`, `ENUM`) | **`2`（高: 500 MB）** `[XSX实读]` | `低 (0: 250 MB)` / `中 (1: 500 MB)` / `高 (2: 500 MB)` / `极高 (3: 700 MB)*`（原版 `0..3`） | **需重启**（启动期分配 BVH 池） | `0x056f6cc0 -> 0x0325e740`、`0x02243751 -> 0x05ed8050 -> [0x6ade5bc]` | 基线 `dxr_rtas 448–694 MiB`、动态 BLAS+TLAS `0.47–0.58 ms`；降 `0` 为 8 GB 显存关键项，`待 Phase 2 实测` |
| 25 | 反射质量 | `reflectionQuality` (`+0x4c4`, `ENUM`) | **`0`（标准混合光追）** `[XSX实读]` | `标准 (0: 128 探针)` / `高 (1: 256 探针)*` / `极高 (2/3)*`（原版 `0..3`） | 帧边界重建（`cb[26] 0x032b53e0` / `NeedsReset 0x022449a3`） | `0x02243602 -> 0x0599c810`、`0x05702710` | `0` 已走混合 SSR+BVH；`1..3` 升档开销 `待 Phase 2 实测` |
| 26 | 镜面反射质量 | `mirrorQuality` (`+0x4bc`, `ENUM`) | **`2`（高）** `[XSX实读]` | `低 (0)` / `中 (1)` / `高 (2)` / `极高 (3)*`（原版 `0..3`） | 帧边界重建（`cb[20] 0x025ef710` / `NeedsReset 0x022449b0`） | `0x001949e0 -> 0x00194a00`、`0x007b4cb0`、`0x025ef720`、`0x05c754a0` | 室内镜子/车辆后视镜场景降载，`待 Phase 2 实测` |
| 27 | 水面光照质量 | `waterLightingQuality` (`+0x5ec`, `ENUM`) | **`2`（高）** `[XSX实读]` | 原版 `0..3`（`0x05b830e1` 检 `!=0`，Phase 2 实核各档差异） | 帧边界重建（`cb[19] 0x026204b0` / `NeedsReset 0x02244ab4`） | `cb[19] -> 0x05b82dd0 -> 0x05b83070@0x05b830e1` | `coast_walk` 水面渲染，`待 Phase 2 实测` |
| 28 | 水面反射分辨率 | `waterReflectionResX` (`+0x5f0`) / `Y` (`+0x5f4`, `INT`) | **`512 × 256`** `[XSX实读]` | 原版各 `0..4096`；UI 步进 `256×128` / `384×192` / `512×256` / `1024×512*`（JSON 独立 X/Y 键） | 帧边界重建（`cb[19] 0x026204b0`） | `0x05b83070@0x05b830cf/d8` | 水面反射 RT 显存与海岸渲染负载，`待 Phase 2 实测` |
| 29 | 水体物理模拟 | `waterSimulationQuality` (`+0x604`, `ENUM`) | **`2`（高）** `[Ctor基值]` | `低 (0)` / `中 (1)` / `高 (2)` / `极高 (3)*`（原版 `0..3`） | 帧边界重建（`cb[19]` / `NeedsReset 0x02244ae1`） | `0x05b83070@0x05b830ec`（qword 低 32 位写入水体配置） | `待 Phase 2 实测` |
| 30 | 水面波浪模拟（**已封顶锁定**） | `waterSurfaceWaveSimQuality` (`+0x608`, `ENUM`) | **`2`（高）** `[XSX实读]` | **仅 `2`（Phase 2 实测 `=1` 于 `doomsday.exe+0x2f19014` 确定性 `0xc0000005` 崩溃，已硬锁定禁用）** | 锁定不可调 | `0x05b83070@0x05b830ec`（qword 高 32 位） | 降档崩溃，UI 不暴露（见 `OPEN_ISSUES.md`） |
| 31 | 水面曲面细分 | `waterTessellationQuality` (`+0x60c`, `ENUM`) | **`0`（低: 512 网格）** `[XSX实读]` | `低 (0: 512 网格)` / `中 (1: 768 网格)` / `高 (2: 1024 网格)`（原版 `0..2`） | 帧边界重建（`cb[19]`） | `0x05b83070@0x05b83101..0x05b831f7` | **RX 9070 实测**：`1/2` 均 `Err=0`（Water `1.71→1.83 ms`） |
| **六、体积雾与天气粒子（5 项）** | | | | | | | |
| 32 | 体积光照质量 | `volumetricsLightingQuality` (`+0x5e0`, `ENUM`) | **`1`（中）** `[XSX实读]` | `低 (0)` / `中 (1)` / `高 (2)*` / `极高 (3)*`（原版 `0..3`） | 帧边界重建（`cb[28] 0x05b696a0` / `NeedsReset 0x02244a78`） | `0x022436d5 -> 0x05ed7bb0 [0x849ad3c]`、`0x01eed8f0 -> 0x050cd6a0`（4×40B 表 `0x08420d80`） | 基线 `scattering_transmittance_system 0.71–1.05 ms`；`待 Phase 2 实测` |
| 33 | 体积光线步进质量 | `volumetricsRaymarchQuality` (`+0x5e4`, `ENUM`) | **`1`（中）** `[Ctor基值]` | `低 (0)` / `中 (1)` / `高 (2)*` / `极高 (3)*`（原版 `0..3`） | 帧边界重建（`cb[28]` / `NeedsReset 0x02244a43`） | `0x022436c7 -> 0x05ed7ba0 [0x849ad38]`、`0x00a95730`（4×80B 表 `0x08420c40`） | 与体积云/雾步进采样强相关，`待 Phase 2 实测` |
| 34 | 体积步进解除分辨率上限 | `volumetricsRaymarchResolutionUnclamped` (`+0x5e8`, `BOOL`) | **`关 (0)`** `[Ctor基值]` | `关 (0)` / `开 (1)*` | 帧边界重建（`cb[28]` / `NeedsReset 0x02244a56`） | `0x01eed8f0@0x01eed98a` | 开启可能抬高体积光分辨率，`待 Phase 2 实测` |
| 35 | 粒子特效质量 | `particleQuality` (`+0x4c0`, `ENUM`) | **`1`（中）** `[XSX实读]` | `低 (0)` / `中 (1)` / `高 (2)*` / `极高 (3)*`（原版 `0..3`） | **即时** | `0x0224361f -> 0x05a82130`（自旋锁即时更新）、`0x02243785 -> [0x690bfc8]` | 烟尘/爆炸重载稳 1% low，`待 Phase 2 实测` |
| 36 | 粒子光照质量 | `particleLightingQuality` (`+0x578`, `ENUM`) | **`2`（高）** `[XSX实读]` | `低 (0)` / `中 (1)` / `高 (2)` / `极高 (3)*`（原版 `0..3`） | 帧边界重建（`NeedsReset 0x02244a87`） | `0x02243622 -> 0x05a82130` | **RX 9070 实测**：`1` `Err=0` 干净 |
| **七、贴图、流送与过滤（8 项主项 + 表 D-1b 专家微调 14 项）** | | | | | | | |
| 37 | 贴图流送质量 | `textureStreamingQuality` (`+0x564`, `ENUM`) | **`1`（中）** `[XSX实读]` | `低 (0)` / `中 (1)` / `高 (2)` / `极高 (3)`（原版 `0..3`；替代元字段 `0x4d4`） | **即时** | `0x02243661 -> 0x021f9650` | **RX 9070 实测**：`0→2` VRAM `8,750→8,970 MiB (+220 MiB)` |
| 38 | 各向异性过滤（AF） | PC 原生 `anisotropic_filtering`（替代裁剪字段 `0x498`） | **`游戏默认`** | `游戏默认` / `关闭 (1×)` / `2×` / `4×` / `8×` / `16×` | **即时**（采样器覆写） | [`descriptors.rs:2336`](../../runtime/native/src/descriptors.rs#L2336) `create_sampler` 覆写 `MaxAnisotropy`（保留点采样/PCF/MIN-MAX） | **RX 9070 实测**：`1×→16×` 仅 `+0.15–0.24 ms`，砖面斜角清晰度显著提升 |
| 39 | 人物配饰最高贴图 | `pedPropMaxTextureQuality` (`+0x580`, `ENUM`) | **`3`（极高）** `[XSX实读]` | `低 (0)` / `中 (1)` / `高 (2)` / `极高 (3)`（原版 `0..3`） | **需重启** | `0x05ccbf20 -> [0x78955c8]` | **RX 9070 实测**：`0` `Err=0` 干净 |
| 40 | 载具最高贴图 | `vehicleMaxTextureQuality` (`+0x5d8`, `ENUM`) | **`3`（极高）** `[XSX实读]` | `低 (0)` / `中 (1)` / `高 (2)` / `极高 (3)`（原版 `0..3`） | **需重启** | `0x01a66010@0x01a6606b` | **RX 9070 实测**：`0/3` `Err=0` 干净 |
| 41 | 高精度载具并发数 | `vehicleHDCount` (`+0x5dc`, `INT`) | **`2`** `[XSX实读]` | `0 ~ 10`（步长 `1`） | **需重启** | `0x01a66010@0x01a66060` | **RX 9070 实测**：`4` `Err=0`（VRAM `+192 MiB`） |
| 42 | 武器最高贴图 | `weaponMaxTextureQuality` (`+0x610`, `ENUM`) | **`1`（中）** `[Ctor基值]` | `低 (0)` / `中 (1)` / `高 (2)` / `极高 (3)`（原版 `0..3`） | **需重启** | `0x01d90340@0x01d903c0 -> [0xa9e8a10]` | 武器贴图显存上限，`待 Phase 2 实测` |
| 43 | 全局贴图偏移（Mip Bias） | `manualMipBias` (`+0x620`, `FLOAT`) | **`0.0`** `[Ctor基值]` | 原版 `-10.0 ~ +10.0`（步长 `0.1`）；UI 建议安全区间 `-2.0 ~ +2.0`（JSON 允原版区间） | **即时** | `0x013f3f60@0x013f43fa -> 0x013f4500 -> 0x02475f80 -> 0x012b9680`（即时覆写采样器 `MipLodBias`） | 正值省带宽/减清晰度，负值增锐度/增带宽，`待 Phase 2 实测` |
| 44 | 全局贴图细节倍率 | `texLodScale_Global` (`+0x528`, `FLOAT`) | **`1.0`** `[Ctor基值]` | `0.1 ~ 1.0`（步长 `0.05`） | **即时** | `0x0224366c..0x02243696 -> [0x7453e20]` | 全局流送 mip 切换距离倍率，`待 Phase 2 实测` |
| **八、几何、地形、植被与毛发（16 项）** | | | | | | | |
| 45 | 世界视距（LOD） | `lodScale` (`+0x524`, `FLOAT`) | **`1.0`** `[Ctor基值]` | 原版反射 `0.75 ~ 1.00`（步长 `0.05`）；底层 `0x05edebc0` 合法 clamp `0.0..1.0`（`50 + x×950` 米），UI 开放 **`0.50 ~ 1.00`（步长 `0.05`）** | **即时** | `0x0224360a -> [0xa15e200] -> 0x05edebc0 -> 0x06b520b0` | 降低远景 DrawCall（市区 `3,297/f`）与描述符（`24k–36k/f`），兼降 CPU/GPU，`待 Phase 2 实测` |
| 46 | 载具细节偏移 | `vehicleLodBias` (`+0x5d4`, `FLOAT`) | **`0.0`** `[Ctor基值]` | `0.0 ~ 1.0`（步长 `0.1`） | **即时** | `0x02243720 -> 0x05eef340 -> [0x8fe0850]` | 车流密集区几何 LOD，`待 Phase 2 实测` |
| 47 | 曲面细分质量 | `tessellation` (`+0x4d0`, `ENUM`) | **`2`（高）** `[XSX实读]` | `关 (0)` / `中 (1)` / `高 (2)` / `极高 (3)`（原版 `0..3`；`0x02607a00` 显式处理 `0/1/2`） | **即时** | `0x02243738 -> 0x02607a00` | 近景几何曲面细分开销，`待 Phase 2 实测` |
| 48 | 地形细节质量 | `terrainQuality` (`+0x5bc`, `ENUM`) | **`1`（中）** `[XSX实读]` | `低 (0)` / `中 (1)` / `高 (2)` / `极高 (3)*`（原版 `0..3`） | 帧边界重建（`cb[43]`） | `0x0224375c -> 0x03289530`、`cb[43] -> 0x03289550` | **RX 9070 实测**：`0→2` VRAM `+206 MiB`，GBuf `+0.08 ms` |
| 49 | 深层地表形变 | `deepsurfaceQuality` (`+0x508`, `ENUM`) | **`2`（高）** `[XSX实读]` | `低 (0)` / `中 (1)` / `高 (2)` / `极高 (3)*`（原版 `0..3`） | 帧边界重建（`cb[46]`） | `0x0224373e -> 0x02607a00`、`cb[46]` | **RX 9070 实测**：`0` `Err=0`（`veg` `17.01 ms`） |
| 50 | 树木渲染质量 | `treeQuality` (`+0x5c8`, `ENUM`) | **`1`（中）** `[XSX实读]` | `低 (0)` / `中 (1)` / `高 (2)` / `极高 (3)*`（原版 `0..3`） | **即时**（4× 热切已验） | `0x022436ff -> 0x05eb7870` & `0x02243715 -> 0x05ebb990` | **RX 9070 实测**：`0→2` `veg` GPU `16.91→17.08 ms` |
| 51 | 树木曲面细分 | `treeTessellationEnabled` (`+0x5cc`, `BOOL`) | **`关 (0)`** `[XSX实读]` | `关 (0)` / `开 (1)*` | **即时** | `0x022436e9 -> 0x05ebb980 -> [0x876fea0]` | **RX 9070 实测**：开 `Err=0` 干净 |
| 52 | 远景植被替身（Imposter） | `imposterQuality` (`+0x5d0`, `ENUM`) | **`1`（中）** `[XSX实读]` | `低 (0)` / `中 (1)` / `高 (2)` / `极高 (3)`（原版枚举） | **即时** | `0x0224370a -> 0x05eb78d0` | **RX 9070 实测**：`0→2` VRAM `+358 MiB` |
| 53 | 半透明与植被透光 | `alphaTransmission` (`+0x4f4`, `ENUM`) | **`2`（高）** `[XSX实读]` | 原版 `0..3`（UI `低 (0)` / `高 (2)`） | **即时**（4× 热切已验） | `0x0224372d -> 0x058a5900` | **RX 9070 实测**：`0` 降 `veg` GPU `-0.28 ms` |
| 54 | 地面装饰分辨率缩放 | `decorationResolutionShift` (`+0x504`, `INT`) | **`0`（全分辨）** `[XSX实读]` | `0`（全分辨） / `1`（1/2） / `2`（1/4） / `3`（1/8） | 帧边界重建（`cb[41]`） | `cb[41] -> 0x01dbdd70` | **RX 9070 实测**：`2` `Err=0` 干净 |
| 55 | 贴花质量 | `decalQuality` (`+0x500`, `ENUM`) | **`2`（高）** `[XSX实读]` | `低 (0)` / `中 (1)` / `高 (2)` / `极高 (3)` | **即时** | `0x02243639 -> [0xa49ec7c]` | **RX 9070 实测**：`0` `Err=0` 干净 |
| 56 | 载具与物体损伤模型 | `damageModelsEnabled` (`+0x4fc`, `BOOL`) | **`开 (1)`** `[XSX实读]` | `关 (0)` / `开 (1)` | **即时** | `0x0224362d -> [0x99f6fc0]` | **RX 9070 实测**：关 GPU `-0.90 ms`，Mesh `889→813` |
| 57 | 毛发渲染质量 | `hairQuality` (`+0x4b0`, `ENUM`) | **`2`（高）** `[XSX实读]` | `低 (0)` / `中 (1)` / `高 (2)` / `极高 (3)` | 帧边界重建（`NeedsReset 0x022449ca`） | `0x02243767 -> 0x059d8fc0` | **RX 9070 实测**：`0/1/3` 均 `Err=0` 干净 |
| 58 | 毛发显存预算 | `hairGpuMemoryBudget` (`+0x51c`, `ENUM`) | **`2`（90 MB）** `[XSX实读]` | `45 MB (0)` / `60 MB (1)` / `90 MB (2)` / `120 MB (3)` | 帧边界重建（`cb[44]`） | `cb[44] -> 0x056fde60`、`0x00cbd480` | **RX 9070 实测**：`0/1/3` `Err=0`（VRAM `7,768..7,931 MiB`） |
| 59 | 毛发物理模拟质量 | `hairSimulationQuality` (`+0x520`, `ENUM`) | **`2`（高: 100人/8）** `[XSX实读]` | `低 (0)` / `中 (1)` / `高 (2)` / `极高 (3)` | **即时** | `0x0224376a -> 0x059d8fc0` | **RX 9070 实测**：`0/1/3` 均 `Err=0` 干净 |
| 60 | 皮毛显示质量 | `furDisplayQuality` (`+0x514`, `ENUM`) | **`1`（标准）** `[XSX实读]` | `标准 (1)` / `高 (2)` | **即时** | `0x014b5e80@0x014b62d0` | **RX 9070 实测**：`2` `Err=0` 干净 |
| **九、角色与后处理特效（6 项）** | | | | | | | |
| 61 | 次表面散射（SSS） | `subsurfaceScatterQuality` (`+0x4c8`, `ENUM`) | **`1`（标准: 半分辨）** `[XSX实读]` | `低 (0)` / `标准 (1)` / `高 (2)` | 帧边界重建（`cb[23]`） | `0x05705360` | **RX 9070 实测**：`0` `Err=0`（`mirror` `14.81 ms`） |
| 62 | 景深（DoF） | PC 原生 `dof_quality`（`DoFManager` 控制） | **`2`（高）** `[XSX实读]` | `关 (0)` / `标准 (1)` / `高 (2)` | **即时**（4× 热切已验） | `DoFManager [0x09e24e70]+0x1b8`、`[0x07b943c8]+0x128` | **RX 9070 实测**：`0/1/2` 启动与运行期热切全通 `Err=0` |
| 63 | 动态模糊开关 | `motionBlur` (`+0x56c`, `BOOL`) | **`开 (1)`** `[XSX实读]` | `关 (0)` / `开 (1)` | **帧边界重建**（实测 `needs_reset=1`，4× 热切已验） | `0x00ca4290@0x00ca42bd -> [0x92c766c]` | **RX 9070 实测**：关 GPU `-0.71 ms`（`15.46 ms`） |
| 64 | 动态模糊强度 | `motionBlurScale` (`+0x574`, `FLOAT`) | **`1.0`** `[Ctor基值]` | `0.0 ~ 4.0`（步长 `0.1`） | **即时** | `0x00ca4290@0x00ca42ad -> [0x92c7674]` | 与动态模糊开关联动，`待 Phase 2 实测` |
| 65 | 动态模糊采样上限 | `motionBlurLimit` (`+0x570`, `FLOAT`) | **`16.0`** `[Ctor基值]` | `8.0 ~ 32.0`（步长 `1.0`） | **即时** | `0x00ca4290@0x00ca4299 -> [0x92c7670]` & `[0x92c76bc]` | 高速驾驶模糊采样半径，`待 Phase 2 实测` |
| 66 | 镜头光晕分辨率 | `lensFlaresScreenResDivExponent` (`+0x568`, `INT`) | **`2`（1/4）** `[Ctor基值]` | 原版 `0..8`（按 `1 / 2^x` 缩放，推荐 UI `0..4`：`全 / 1/2 / 1/4 / 1/8 / 1/16`） | 帧边界重建 / **即时** | `0x05bca770@0x05bca780` | 极低，`待 Phase 2 实测` |

#### 表 D-1b：尾部可展开“专家贴图流送微调”独立项清单（14 项，全活跃即时生效）

以下 14 个 `advancedGraphics` 隐藏（`HID`）字段全部由 `ApplyGraphicsSettings (0x022434a0)` 实时写入引擎流送全局数组，在 `settings.json`（v2）各自拥有独立键，在画质页尾部通过 `展开分类贴图流送倍率` 开关独立可调（默认保持原厂值，面向低显存精细压榨或进阶玩家）：

| # | 中文显示名 | 官方字段名与偏移 | Ctor 默认（待 Phase 2 实核） | 原版合法范围 | 生效时机 | 消费点 RVA | GPU / VRAM 影响 |
|---:|---|---|---:|---|---|---|---|
| 67 | 高阶材质贴图倍率 | `texLodScale_Mat_High` (`+0x52c`, `FLOAT`) | `0.25` | `0.1 ~ 100.0` | **即时** | `0x0224366c..96 -> [0x7453e24]` | `待 Phase 2 实测` |
| 68 | 中阶材质贴图倍率 | `texLodScale_Mat_Med` (`+0x530`, `FLOAT`) | `0.50` | `0.1 ~ 100.0` | **即时** | `0x0224366c..96 -> [0x7453e28]` | `待 Phase 2 实测` |
| 69 | 低阶材质贴图倍率 | `texLodScale_Mat_Low` (`+0x534`, `FLOAT`) | `1.00` | `1.0 ~ 100.0` | **即时** | `0x0224366c..96 -> [0x7453e2c]` | `待 Phase 2 实测` |
| 70 | 建筑贴图细节倍率 | `texLodScale_Buildings` (`+0x538`, `FLOAT`) | `1.00` | `1.0 ~ 100.0` | **即时** | `0x0224366c..96 -> [0x7453e30]` | `待 Phase 2 实测` |
| 71 | 场景物件贴图倍率 | `texLodScale_Objects` (`+0x53c`, `FLOAT`) | `1.00` | `1.0 ~ 100.0` | **即时** | `0x0224366c..96 -> [0x7453e34]` | `待 Phase 2 实测` |
| 72 | 近景高精度贴图倍率 | `texLodScale_HD` (`+0x540`, `FLOAT`) | `1.00` | `1.0 ~ 100.0` | **即时** | `0x0224366c..96 -> [0x7453e38]` | `待 Phase 2 实测` |
| 73 | 独立高精度贴图倍率 | `texLodScale_OrphanHD` (`+0x544`, `FLOAT`) | `1.00` | `1.0 ~ 100.0` | **即时** | `0x0224366c..96 -> [0x7453e3c]` | `待 Phase 2 实测` |
| 74 | 一级远景贴图倍率 | `texLodScale_LOD` (`+0x548`, `FLOAT`) | `2.00` | `1.0 ~ 100.0` | **即时** | `0x0224369e..b5 -> [0x7453e40]` | `待 Phase 2 实测` |
| 75 | 二级远景贴图倍率 | `texLodScale_SLOD1` (`+0x54c`, `FLOAT`) | `4.00` | `1.0 ~ 100.0` | **即时** | `0x0224369e..b5 -> [0x7453e44]` | `待 Phase 2 实测` |
| 76 | 三级远景贴图倍率 | `texLodScale_SLOD2` (`+0x550`, `FLOAT`) | `8.00` | `1.0 ~ 100.0` | **即时** | `0x0224369e..b5 -> [0x7453e48]` | `待 Phase 2 实测` |
| 77 | 四级远景贴图倍率 | `texLodScale_SLOD3` (`+0x554`, `FLOAT`) | `16.00` | `1.0 ~ 100.0` | **即时** | `0x0224369e..b5 -> [0x7453e4c]` | `待 Phase 2 实测` |
| 78 | 五级远景贴图倍率 | `texLodScale_SLOD4` (`+0x558`, `FLOAT`) | `32.00` | `1.0 ~ 100.0` | **即时** | `0x022436bd -> [0x7453e50]` | `待 Phase 2 实测` |
| 79 | 小物体贴图剔除阈值 | `smallCullThreshold` (`+0x55c`, `FLOAT`) | `1.00` | `1.0 ~ 100.0` | **即时** | `0x02243651 -> [0x684984c]` | `待 Phase 2 实测` |
| 80 | 每帧最大贴图升阶数 | `maxTexUpgradesPerFrame` (`+0x560`, `INT`) | `5` | `5 ~ 10`（步长 `1`） | **即时** | `0x02243645 -> [0x6849848]` | 抑制高速驾驶流送帧抖动，`待 Phase 2 实测` |

#### 原“表 D-2”全项穷尽追查最终定论速查表 `[已核实 · 零悬案]`

| 原表 D-2 待查项 | 最终确定结论 | 详细依据与去向 |
|---|---|---|
| **`0x4d4` 贴图质量** | **元字段不可直调 → 已由 21 项活跃子项替代纳入表 D-1/D-1b** | `0x4d4` 本体为复合 UI 元字段（0 渲染消费）；真实贴图流送由 `0x564`（`0x021f9650`）、`0x528..0x560`、`0x580/5d8/5dc/610` 与 `0x620 manualMipBias` 完整控制（表 D-1 #37、#39–#44 + 表 D-1b #67–#80） |
| **`0x4d8` 体积雾/云** | **元字段不可直调 → 已由 3 项活跃子项替代纳入表 D-1** | `0x4d8` 本体为复合 UI 元字段（0 渲染消费）；真实体积管线由 `0x5e0`、`0x5e4`（`0x00a95730` 表 `0x08420c40`）、`0x5e8`（`0x01eed98a`）控制（表 D-1 #32–#34） |
| **`0x4dc` 水体质量** | **元字段不可直调 → 已由 6 项活跃子项替代纳入表 D-1** | `0x4dc` 本体为复合 UI 元字段（0 渲染消费）；真实水体由 `0x5ec`、`0x5f0/5f4`、`0x604`、`0x608`、`0x60c`（`0x05b83070` 网格 256/512/768/1024）控制（表 D-1 #27–#31） |
| **`0x588 / 0x58c` 光追方向/局部阴影** | **可调（活跃消费点已定位）→ 纳入表 D-1 #22/#23** | `0x588` 消费于 `0x00cc38a0`/`0x03281ce0`/`0x05ad09f0`（40 支 `rtdirectionalshadows` 着色器）；`0x58c` 消费于 `0x05b28110`（驱动 43+ 渲染函数）与 `0x03281ce0`；原厂为 `0`，`>0` 须在 Phase 2 核验 RT PSO 完备并补入热集后解锁 |
| **各向异性过滤（AF）** | **PC 端可调（即时生效）→ 纳入表 D-1 #38** | Scarlett `0x498` 被 `#if RSG_PC` 裁剪（仅残留 `NeedsReset 0x0224497c`），但 PC 原生 [`descriptors.rs:2336`](../../runtime/native/src/descriptors.rs#L2336) `create_sampler` 接管唯一采样器创建出口 `0x012b96b0 -> 0x012b9800`，覆写 `MaxAnisotropy`（`1×..16×`）并调原生 128 槽即时重建 `0x02475f80` 即可零桥即时生效 |
| **景深（DoF）** | **PC 端可调 → 纳入表 D-1 #62** | 未暴露在 `CSettings`，但 `DoFManager [0x09e24e70]+0x1b8`（`0x05745070@0x05745131`）与 `[0x07b943c8]+0x128`（`0x05745340@0x05745374`：`0=关, 1=标准, 2=高`）控制 17 支 `DepthOfField` 着色器，Phase 2 实核运行期切换安全性 |
| **毛发质量（`smh_*`）** | **可调（3 项独立字段）→ 纳入表 D-1 #57–#59** | `0x4b0 hairQuality`（发丝/顶点/LOD bias `0x0633deac`）、`0x51c hairGpuMemoryBudget`（`cb[44]` `45/60/90/120 MB`）、`0x520 hairSimulationQuality`（`40/80/100/120` 模拟人数）均由 `0x059d8fc0` / `0x056fde60` 活跃消费 |
| **`0x524` 世界视距初值** | **已定位 Ctor 默认 `1.0f` 与精确覆写源 → 纳入表 D-1 #45** | `0x05812c70@0x05812ced`（`0x61798e0[0]`）与 `data.rpf idx=427` 均为 `1.0f`，反射区间 `[0.75..1.0, step=0.05]`；加密 `platform:/data/settings/presets.zmt`（键 `0xbeefbabe`）覆写值在 Phase 2 首帧 `apply_settings_rage` 扩印实读锁定 |
| **`0x5b8 ssro` / `0x590 rtLodShad` / `0x5f8 watSsr` / `0x618 mapMsaa`** | **确实不可调 → 归入 §D.4** | 全量 324 个设置调用者 + 91 个 `0x0504c1b0` 调用者 + 155 个间接被调者 + 47 个 Frame-Reset 回调均为 0 渲染消费，`ssro` 着色器 0 支，属 Scarlett 构建 `#if RSG_PC` 静态裁剪死字段 |
| **`0x619` VRS** | **确实不可调（当前后端未接入）→ 归入 §D.4** | 仅 `0x05778730` init phase=2 读一次置 `[0x8770388]`，全库 0 支 VRS 着色器且当前 PC D3D12 后端未启 VRS 管线 |

---

### D.4 确实不可调的项与反汇编硬证据 `[已核实]`

**穷尽扫描范围说明**：对只读原盘 `game_scarlett_master.exe` 执行了四层全量交叉引用与数据流扫描——① 全部 **`324`** 个引用 `SettingsManager (0x0aad3ce0)` 或调用其 getter 的函数；② 全部 **`91`** 个 `GetGraphicsSettings (0x0504c1b0/0x0504c1c0)` 调用者及其 **`155`** 个下游间接被调者；③ `NeedsReset (0x022448c0)` 与 `0x021b7a40..0x021b8934` 注册的全部 **`47`** 个唯一 Frame-Reset 回调（递归深度 0..3）；④ `assets/shaders.names.tsv` 全量着色器清册。凡下列归类为“确实不可调”的项，均已证实在 Scarlett 二进制中**不存在任何活跃渲染消费代码或当前 PC 交换链/后端未接入对应特性**，绝不向玩家暴露假开关：

#### 1. 复合 UI 元字段（4 项，已由表 D-1 / D-1b 真实子项完整替代）
| 偏移 | 官方字段名 | 不可直调的反汇编原因 | 真实替代方案 |
|---|---|---|---|
| `+0x4ac` | `graphicsQualityPreset` | 仅存于结构体拷贝/序列化（`0x02243880`/`0x02245220`），324 个调用者中 **0 渲染消费点** | 画质页顶部可选“一键套用”快捷填充 |
| `+0x4d4` | `textureQuality` | 原 PC 前端展开用复合字段，Scarlett 中 **0 渲染消费点** | 已由 `0x564`、`0x528..0x560`、`0x580/5d8/5dc/610`、`0x620` 完整替代 |
| `+0x4d8` | `volumetricsQuality` | 原 PC 前端展开用复合字段，仅出现于拷贝 `0x02243880`，**0 渲染消费点** | 已由 `0x5e0`、`0x5e4`、`0x5e8` 完整替代 |
| `+0x4dc` | `waterQuality` | 原 PC 前端展开用复合字段，**0 渲染消费点** | 已由 `0x5ec`、`0x5f0/5f4`、`0x604`、`0x608`、`0x60c` 完整替代 |

#### 2. Scarlett 主机构建 `#if RSG_PC` 静态裁剪死字段（18 项，0 渲染消费）
| 偏移 | 官方字段名 | Ctor / XSX 原值 | 反汇编静态证据（为何确实不可调） | PC 替代状态 |
|---|---|---:|---|---|
| `+0x498` | `anisotropicFiltering` | `0` | 仅残留于 `NeedsReset (0x0224497c)` 与拷贝 `0x02243880`；唯一采样器构造 `0x012b96b0` 直接读资产静态值、不读 `0x498` | **已由 PC 原生 `create_sampler` + `0x02475f80` 替代（表 D-1 #38）** |
| `+0x49c` | `desiredFPS` | `30` | 四层全量扫描 **0 渲染/节拍消费点**（唯一引用仅为 `parStructure` 反射与结构体拷贝） | **已由 `0x660 video.frameRateLimit` 替代（显示页）** |
| `+0x4f0` | `asyncComputeEnabled` | `1` | 四层全量扫描 **0 消费点**；Scarlett 异步计算队列路径硬编码开启，无运行期开关分支 | 不可调（原生异步计算常开） |
| `+0x510` | `fsrSharpen` | `0.2` | 四层全量扫描 **0 消费点**；`[0xab46810]` 实际在 `0x05786d86` 从 tunable `0x5ac36059` 加载 | **已由 `g_fsr+0x130` RCAS 替代（表 D-1 #6）** |
| `+0x518` | `grassLod` | `1.0` | 四层全量扫描 **0 消费点**（草地剔除/阴影仅消费 `0x5a4` 与 `0x524`） | 确实不可调 |
| `+0x57c` | `pedMaxTextureQuality` | `3` | 四层全量扫描 **0 消费点**（人物贴图上限仅剩 `0x580 pedPropMaxTextureQuality` 存活于 `0x05ccbf20`） | 确实不可调（已暴露 `0x580`） |
| `+0x584` | `POMQuality` | `1` | 四层全量扫描 **0 消费点**；`shaders.names.tsv` 中 `pom` / `parallax` 相关着色器 **`0` 支** | 确实不可调（主机版已裁除 POM） |
| `+0x590` | `rtLODLightShadows` | `0` | 四层全量扫描 **0 消费点**（仅序列化 `0x02242a30`/`0x02245220`） | 确实不可调 |
| `+0x598` | `scatteringVolumeQuality` | `1` | 仅残留于 `NeedsReset (0x02244a69)` 与拷贝/序列化 `0x02243880`/`0x02245220`，**0 渲染消费点** | 确实不可调（体积散射由 `0x5e0/5e4` 控制） |
| `+0x5a8` | `shadowLongShadows` | `0` | 仅残留于拷贝 `0x02243880` 与序列化，**0 渲染消费点** | 确实不可调 |
| `+0x5b4` | `sharpenIntensity` | `1.0` | 四层全量扫描 **0 消费点**；`[0xab46804]` 实际由 `0x004506e0` 读 `CSettings + 0x2c8` | **已由 `CSettings+0x2c8` 替代（表 D-1 #6）** |
| `+0x5b8` | `ssroSampleCount` | `2` | 四层全量扫描 **0 消费点**；`shaders.names.tsv` 中 `ssro` 着色器 **`0` 支** | 确实不可调（主机版已裁除 SSRO） |
| `+0x5c0` | `terrainShadowQuality` | `1` | 仅残留于 `NeedsReset (0x02244aa5)` 与拷贝 `0x02243880`，**0 渲染消费点** | 确实不可调（地形细节由 `0x5bc` 控制） |
| `+0x5c4` | `transferQueuesEnabled` | `1` | 四层全量扫描 **0 消费点**；PC 端传输队列由原生后端固定管理 | 确实不可调 |
| `+0x5f8` | `waterReflectionSSR` | `1` | 四层全量扫描 **0 消费点**（`0x05b83070` 跳过 `+0x1a8` 不读取） | 确实不可调 |
| `+0x5fc` | `waterReflectionQuality` | `1` | 仅残留于 `NeedsReset (0x02244ac3)`，**0 渲染消费点** | **已由 `0x5f0/0x5f4` 水面反射分辨率替代（表 D-1 #28）** |
| `+0x600` | `waterRefractionQuality` | `1` | 仅残留于 `NeedsReset (0x02244ad2)`，**0 渲染消费点** | 确实不可调 |
| `+0x618` | `mapMSAA` | `0` | 仅残留于序列化 `0x02245220`，**0 渲染消费点** | 确实不可调 |

#### 3. 架构未接入项与内部联动/固定项（14 项）
- **`+0x619 vrsEnabled`**（`BOOL`, XSX `0`）：仅在初始化函数 `0x05778730`（init phase=2）读取一次写入 `[0x8770388]`；全库 `0` 支 VRS 着色器且当前 PC 原生 D3D12 后端未接 `RSSetShadingRate`，故暂不暴露。
- **HDR 8 项**（`DSP` 4 项 `0x470 hdr` / `0x474 hdrIntensity` / `0x484 hdrPeakBrightness` / `0x488 hdrBlackLevels` + `0x48c hdrFilmicMode` + 3 项内部元数据 `0x478/47c/480`）：当前 `present.rs:2477` 固定 SDR `R8G8B8A8_UNORM` 交换链，待未来实现 10/16-bit HDR 交换链与 `DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020` 后一并解锁；当前在显示页诚实置灰提示。
- **`+0x4a4 fsrQuality`**（`UINT 0..4`, Ctor `0`）：仅在 `0x01bf6090` 置 `[0xab4680c]` 影响旧锐化系数混合，并不切换 FFX SDK 2.0 超分比例；实际 FSR 模式与档位由 Phase 1 原生 `fsr.rs` 控制，不重复暴露。
- **`video` 4 项内部联动/固定字段**：`0x638 uiOverlay` 与 `0x63c/0x640 uiResolution`（非 4K 输出自动锁定 `1 / 3840×2160` 保持 UI 锐利）、`0x65c tripleBuffered`（PC Flip-Model 交换链固定 3 缓冲）、`0x644 adapterIndex`（单卡默认 `0`，未来多卡可选扩展）。

---

### D.5 显存预算、恢复默认、重启/帧边界安全阀与 PSO 预热衔接

1. **显存预算评估（`StateVerifySettingsMemoryBudget`）**：
   - 以原生 `IDXGIAdapter3::QueryVideoMemoryInfo(DXGI_MEMORY_SEGMENT_GROUP_LOCAL)` 实时读取真实显卡预算 `Budget`（例如 RX 9070 `~11.8 GiB`、8 GB 卡 `~7.1 GiB`），并以 `vram_ledger` 当前实时占用为基准，叠加经 Phase 2 逐项标定的显存增量表（`delta_vram_mb(resolution, render_scale, bvh, dir_shadow, water_refl, hair_budget, tex_stream, ...)`）在右侧 `InfoPanel` 顶部展示预计显存占用条。
   - 超过 `Budget × 0.95` 时标红并在点“应用”时弹出原生 `TITLE_SETTINGS_NO_MEMORY` / `BODY_SETTINGS_NO_MEMORY` 预警（允许用户确认继续，不强行剥夺控制权）。
2. **恢复默认与重启提示**：
   - **恢复默认**：支持单项恢复（`RestoreSingle 0x023a70b0`）与整页恢复（`RestoreAll 0x023a6f10`），严格恢复至启动期记录的 `CSettings_ORIG` Series X 原厂值（显示页回到桌面物理分辨率/无限制/VSync 关；画质页每项独立回到 Series X 原厂值、超分回到 `原生 TAA2 100%`），仍经“应用”确认生效。
   - **帧边界重建安全阀与重启提示**：对每个标有 `[帧]`（`NeedsReset 0x022448c0`）的项，仅在 Phase 2 真卡验证运行期切换无 D3D12 报错、无显存泄漏、无 TDR 后才允许运行期触发回调；未通过验证的项与静态启动池项统一归入“需重启集合”。仅当 `draft_cfg` 与 `boot_cfg` 在需重启集合上产生净差异时，保存后触发原生 `BODY_SETTINGS_SAVE_RESTART` 提示；若用户改回启动原值，自动消除重启提示。
3. **PSO 预热闭环（严格遵守 `AGENTS.md §2`）**：
   - Phase 1 已将 FSR 与 `1706×960` 缩放路径全部 82 个新增 PSO 键写入 `pso_heavy_keys.rs`，干净 Step 8 产出 `3,337` 键并通过 `cold_compile = 0` 验收；
   - **Phase 2 逐项硬门槛**：每验证通过一个可调画质项及其开放档位（尤其是 `0x4a8 GI`、`0x4a0 CSM`、`0x4c4 反射`、`0x4c8 SSS`、`0x5e0/5e4 体积`、`0x5ec..0x60c 水体`、`0x5ac 柔和阴影`、`0x4b0 毛发`、`0x588/58c 光追阴影`），必须将新触发的每一个 PSO 键（`disk_key` / RAGE hash / CS `orig_key`）写入随包内置热集常量，并在清空本机热键后执行完整 Step 8 `--prewarm-pso --fresh` 干净首局验收，确保切换任意已开放档位 **`fg_fresh_pso = 0`、`cold_compile = 0`、`load_miss = 0`**；凡产生无法预热或崩溃的特定档位，必须记入 `OPEN_ISSUES.md` 且不得在 UI 中放开。

### D.6 Phase 2 真卡全量实证结果：117 字段实读、双卡 A/B、安全封顶、热切核验与 PSO 热集总收口 `[已核实]`

#### D.6.1 全量 117 字段 Series X 原值实读锁定（`[CSettings_ORIG_117]`，`0x6f0_presetKey=0xbeefbabe`）

在 `apply_settings_rage` 首次写前对 `CSettings` 全量 117 字段 + `+0x2c8` 执行无副作用快照（实测日志 `p2_final_def_city/doomsday_native_*.log`），实证 `platform:/data/settings/presets.zmt`（键 `0xbeefbabe`）相对 C++ Ctor 覆写了以下 **16 项活跃字段**（加 `0x4a4_fsrQ=2` 及 3 项复合元字段 `0x4d4=2 / 0x4d8=4 / 0x4dc=4`），原生 `DoFManager` 初值为 `mgr+0x1b8=2, imp+0x128=2, imp+0x178=1`：

| 偏移与字段 | Ctor 基值 | **XSX 实读 (`0xbeefbabe`)** | 偏移与字段 | Ctor 基值 | **XSX 实读 (`0xbeefbabe`)** |
|---|---:|---:|---|---:|---:|
| `+0x4b0 hairQuality` | `0` | **`2`（高）** | `+0x5a0 shadowAlphaTinted` | `0` | **`1`（开）** |
| `+0x504 decorationResShift` | `1` | **`0`（全分辨）** | `+0x5a9 shadowParticleShadows` | `0` | **`1`（开）** |
| `+0x51c hairGpuMemBudget` | `0` (45M) | **`2`（90 MB）** | `+0x5ac shadowSoftShadows` | `0` (2t) | **`2`（11 tap）** |
| `+0x520 hairSimQuality` | `0` | **`2`（100人/8）** | `+0x5bc terrainQuality` | `0` | **`1`（中）** |
| `+0x564 textureStreamingQuality` | `3` | **`1`（中）** | `+0x5c8 treeQuality` | `0` | **`1`（中）** |
| `+0x578 particleLightingQuality` | `0` | **`2`（高）** | `+0x5d8 vehicleMaxTexQuality` | `1` | **`3`（极高）** |
| `+0x59c shadowAlphaShadowQuality` | `0` | **`1`（中）** | `+0x5dc vehicleHDCount` | `0` | **`2`** |
| `+0x60c waterTessellationQuality` | `2` | **`0`（512 网格）** | `+0x524 lodScale` / `+0x2c8 taaSharp` | `1.0` / `1.0` | **`1.000` / `1.000`**（未覆写） |

> 默认无 `settings.json` 与环境变量时，`runtime/native/src/pc_settings.rs` 对画质字段执行 **0 次写入**，100% 保持上述 Series X 原值逐字节等价。

#### D.6.2 RX 9070（1440p）逐项 A/B 核心结论与 2 项真卡捕获安全封顶（108 趟，`build/runs/phase2_ab_rx9070/`）

全部运行经 `<gpu-queue>/queue.ps1 -Owner upscale`、`WinSta0\gta6-bench HDESK+PEB`、PRE/POST `gpu_healthcheck 100` PASS、`d3d12_errors=0`（除 `wat_wave_1` 预期捕获崩溃外全 `ExitCode=0`）：

1. **2 项安全封顶（真卡捕获并在 `pc_settings.rs` 硬拦截，附单元测试）**：
   - **`global_illumination_quality = 3`（硬封顶至 `0..=2`）**：RX 9070 实测 GI Pass 从 `2.87 → 7.88 ms`（整帧 GPU `+6.26 ms`，新增 `100` 条未预热 PSO），且目检 `gi_3/captures/out_f23647_t31.6s.png` 出现**严重霓虹绿玻璃窗与车身反射错乱**；`gi=0`（GPU `15.56 ms`, `-0.61 ms`）、`gi=1`（默认）、`gi=2`（GPU `16.21 ms`, VRAM `+220 MiB`）三档画面 100% 干净。
   - **`water_surface_wave_sim_quality = 1`（硬锁定至 `2`）**：进 3D 当帧于 `doomsday.exe+0x2f19014 <- 0x2f1581a <- 0x21c2278` 稳定触发 **`0xc0000005`（`READ target=0xffffffffffffffff`）** 崩溃，Phase 3 UI 严禁暴露降档。
2. **高收益性能/显存与高价值 PC 原生升级项（RX 9070 1440p 实测）**：
   - **超分全档位（`city_walk` 基线 `17.71 ms / GPU 16.17 ms / VRAM 8,799 MiB`）**：FSR `100% Native AA` `17.51 ms (GPU 16.00)` → `75%` `15.61 ms (GPU 13.60, -15.9%)` → `67%` `15.77 ms (GPU 12.66, -21.7%)` → `59%` `15.05 ms (GPU 12.33, -23.7%)` → `50%` `14.52 ms (GPU 11.47, -29.1%, VRAM -1,010 MiB)`；`TAA2 75%` `15.30 ms (GPU 13.60)`；`veg_walk` FSR `67%` `18.68 → 15.33 ms (65.2 fps, GPU 17.28→13.97 ms)`。全部 `magenta=0`，无重影。
   - **核心降载 / 显存减负项**：`bvh_0`（RTAS `-30%`, GPU `-0.68 ms`, VRAM `-157 MiB`）、`locshad_0/1/3`（VRAM `-215 / -101 / +287 MiB`）、`csm_1(1280)/0(1536)/2(2048)/3(4096)`（GPU `15.52 / 15.76 / 16.17 / 16.34 ms`, VRAM `-65..+135 MiB`, `3` 档阴影边缘肉眼更锐）、`light_0`（GPU `-0.91 ms`）、`dmg_off`（GPU `-0.90 ms`, Mesh `889→813`）、`veh_lod_1`（GPU `-0.85 ms`）、`lod_050/075`（Mesh `889→847–854`）、`alpha_tr_0`（`veg` GPU `-0.28 ms`）、`imposter_0→2`（VRAM `+358 MiB`）、`terrain_0→2`（VRAM `+206 MiB`）、`tex_stream_0→2`（VRAM `8,750→8,970 MiB, +220 MiB`）、`mirror_0→3`（室内镜子 `14.57→15.61 ms`, VRAM `+246 MiB`, 镜面清晰度显著提升）、`vol_ray_0→2`（VRAM `+251 MiB`）。
   - **PC 原生升级项**：
     - **PC 原生 AF（`1×/4×/16×`，`descriptors.rs`）**：人行横道砖面斜角纹理从 `1×` 糊化 → `16×` 锐利清晰，仅 `+0.15–0.24 ms` GPU，零破坏点采样/阴影 PCF/MIN-MAX 采样器；
     - **原生光追方向阴影 & 局部阴影（`rt_directional_shadows=1/2`, `rt_local_shadows=1/2`）**：实证切换至原生 `CS_RTShadowTrace32TemporalHQ_{2,4,8}RPP + DenoiseX/Y`（`+0.36 ms` RT Trace, RTAS `0.44→0.69 ms`），接触硬化阴影清晰无伪影，全部新增 PSO 已并入随包热集；
     - **PC 原生 DoF（`dof_quality=0/1/2`）与原生 WaitableTimer 限帧（`fps_cap=30/60`）**：DoF 启动与运行期写入 `DoFManager+0x1b8` / `imp+0x128` 实证生效；`fps_cap=30` 实测 `33.33 ms / 30.0 fps`（`1% low 33.77 ms`），`vsync=1` 正确取消 `ALLOW_TEARING`。
   - **其余常规验证项（全部 `ExitCode=0 / Err=0 / magenta=0`）**：`refl 1/2`、`vol_lit 0/2`、`vol_unclamped`、`sh_soft 1/3`、`sh_ss 1`、`sh_wh 1`、`sh_grass 0/2`、`sh_alpha 0/2`、`sh_tint off`、`sh_ptfx off`、`rt_dyn off`、`manual_mip_bias -1.0/+1.5`（肉眼可见 mip 锐/软变化）、`tex_lod_glob 0.5`、`ped_prop/veh/wep/veh_hd/expert_tex_low`、`tree 0/2`、`tree_tess`、`tess 0`、`deepsurf 0`、`decal 0`、`decor 2`、`ptfx 0`、`ptfx_lit 1`、`amb_lit 0`、`tc 0`、`hair 0/1/3`、`fur 2`、`sss 0`、`mblur off/hi`、`lens 4`、`taa 1`、`sharp off/hi` 及水体 7 项（`wat_lit 0`, `wat_res 256/1024`, `wat_sim 0/3`, `wat_tess 1/2`）。

#### D.6.3 运行期热切换安全验证（`p2_live` 10 趟 + `settings.json` E2E 3 趟）

- **5 项即时切换（`ApplyGraphicsSettings 0x022434a0` / `DoFManager`）**：`lod_scale`、`dof_quality`、`tree_quality`、`alpha_transmission`、`motion_blur` 各 4 轮热切全部 `ExitCode=0`、`Err=0`（注：实测 `motion_blur` 命中原生 `NeedsReset=1`，Phase 3 按 `Frame Reset` 路径提交）。
- **5 项 `NeedsReset` 帧边界重建（`ApplyPendingSettings 0x022429d0` + `GTA6_D3D12_DEBUG=1`）**：`directional_shadow_quality`、`global_illumination_quality`、`volumetrics_lighting_quality`、`shadow_soft_shadows`、`water_reflection_res_x`（实测 `needs_reset=0` 走即时路径）各 3 轮热切全部 `ExitCode=0`、**`D3D12_DEBUG_SUMMARY: total=0`**、0 显存泄漏、0 PC 放置堆别名冲突、0 TDR。
- **`settings.json` 端到端闭环（RX 9070 3 趟）**：`e2e_v2_json`（v2 加载 FSR 67% + AF 16× + DoF 1 + 5 项 CSettings，70.2 fps）、`e2e_v1_migrate`（v1 自动原子迁移落盘 v2 且非法 `render_scale_pct=125` 拒绝夹紧至 `100%`）、`e2e_corrupt_json`（坏 JSON 自动备份 `.corrupt` 并干净回退 Series X 默认）。

#### D.6.4 双卡验证：RTX 4060 Ti 16 GB（`nvgpu`, Wave32, 1440p & 4K，`--cpu-profile compat`）

远程 RTX 4060 Ti 16 GB（NVIDIA 560.94, i5-12490F）经干净 Step 8 `--prewarm-pso --fresh --wave 32`（`96,377` PSO，`45.1 s`，`load_err=0 / failed=0 / miss=0`）实测全 10 趟 `ExitCode=0 / Err=0 / Frsh=0 / cold_compile=0 / load_miss=0 / magenta=0`：

| 场景与分辨率 | 模式 / 档位 | 内部渲染 | 均帧 (FPS) | GPU Busy | 显存 (VRAM) | 相对原生增益 |
|---|---|---|---:|---:|---:|---|
| **1440p `city_walk`** | 原生 TAA2 100% | `2560×1440` | `41.11 ms (24.3)` | `38.95 ms` | `8,002 MiB` | 基线 |
| **1440p `city_walk`** | TAA2 75% | `1920×1080` | `34.69 ms (28.8)` | `32.23 ms` | `7,077 MiB` | `+18.5% fps / GPU -17.3%` |
| **1440p `city_walk`** | **FSR 质量 67%** | `1706×960` | **`33.79 ms (29.6)`** | **`28.20 ms`** | **`7,039 MiB`** | **`+21.7% fps / GPU -27.6% / -963 MiB`** |
| **1440p `city_walk`** | FSR 性能 50% | `1280×720` | `33.64 ms (29.7)` | `22.77 ms` | `6,635 MiB` | `GPU -41.5% / -1,367 MiB`（CPU 受限） |
| **1440p `veg_walk`** | FSR 67% + AF 16× + CSM 1 | `1706×960` | `36.52 ms (27.4)` | `34.50 ms` | `6,477 MiB` | `Err=0, DHit=5` |
| **4K `city_walk`** | 原生 TAA2 100% | `3840×2160` | `65.85 ms (15.2)` | `63.80 ms` | `9,735 MiB` | 基线 |
| **4K `city_walk`** | FSR 超高质量 75% | `2880×1620` | `49.20 ms (20.3)` | `47.30 ms` | `9,003 MiB` | `+33.8% fps / GPU -25.9% / -732 MiB` |
| **4K `city_walk`** | FSR 质量 67% | `2560×1440` | `49.29 ms (20.3)` | `47.41 ms` | `8,503 MiB` | `+33.6% fps / GPU -25.7% / -1,232 MiB` |
| **4K `city_walk`** | FSR 平衡 59% | `2258×1270` | `40.40 ms (24.8)` | `38.62 ms` | `8,027 MiB` | `+63.0% fps / GPU -39.5% / -1,708 MiB` |
| **4K `city_walk`** | **FSR 性能 50%** | `1920×1080` | **`34.58 ms (28.9)`** | **`32.74 ms`** | **`7,617 MiB`** | **`+90.4% fps / GPU -48.7% / -2,118 MiB`** |

#### D.6.5 随包 PSO 热集总收口与最终干净首局验收（`build/runs/phase2_final_rx9070/`）

- **热集增量写入 `pso_heavy_keys.rs`**：合并 Phase 2 全部新增有效档位 PSO 键（`HOT_PREWARM_MANIFEST_KEYS_HI64 3,122→3,172 [+50]`、`HOT_PREWARM_CS_ORIG_KEYS_HI64 1,741→1,784 [+43]`、`HOT_PSO_RAGE_HASHES 2,363→2,406 [+43]`）；干净 Step 8 `--prewarm-pso --fresh --wave 64` 产出 **`pso_hot_seed_w64_v6.bin` `3,430` 键（`+93` vs Phase 1 `3,337`）**，`PASS_FAST (60/60, miss=0, ge20ms=0)`。
- **最终 RX 9070 干净首局 S1（8/8 `ExitCode=0 / d3d12_errors=0 / cold_compile=0 / load_miss=0 / fg_fresh_pso=0 / STUTTER_WITH_PSO=0 / 搬运全 0 / 16/16 PNG magenta=0`）**：
  - 默认 0 环境变量 / 无 `settings.json` 30 s 稳态：`city_walk` **`17.09 ms (58.5 fps, >33.3=0, DHit=0)`**、`veg_walk` **`16.74 ms (59.7 fps, DHit=1 [not_in_seed=0])`**、`drive` **`17.70 ms (56.5 fps, DHit=9/2.5 ms [comp=0])`**、`newgame`（`"是为了我妈才偷的"`）**`13.11 ms (76.3 fps, >33.3=0, DHit=3/0.9 ms)`**；
  - 代表档位干净首局：`fsr67_rt`（FSR 67% + RT 方向阴影 1 + AF 16× + CSM 3 + LOD 0.75）**`15.72 ms (63.6 fps, WA=0, DHit=1/0.2 ms)`**、`low_75`（低画质 + TAA2 75% `veg_walk`）**`13.82 ms (72.3 fps, 1% low 19.34 ms, VRAM 7,268 MiB, DHit=0)`**、`fps30` **`33.33 ms (30.0 fps, 1% low 33.77 ms, DHit=1)`**、`high_shad`（`locShad=3 + GI=2 + RT Loc=1`）**`16.25 ms (61.5 fps, WA=0)`**（注：其 `DHit=549/9.7 ms [p50=16 µs]` 经离线核键证实 **`544/546`（99.63%）已在热种子内**，系 DXGI 预算短暂波动触发 `MEM_PRESSURE MODERATE` 令 `PSO_LRU` 驱逐 `1,681` 项后的内存库微秒级回读，真正 `not_in_seed=2`，已记入 [`OPEN_ISSUES.md`](OPEN_ISSUES.md)）。

### D.7 Phase 3 原生设置页逐项控件落地与 RX 9070 真卡实证结果 `[已核实]`

#### D.7.1 原生控件逆向、零新顶层 Tab 布局与安全隔离架构
- **原生多档步进控件（`runtime/platform/src/pc_gfx_settings_ui.rs`）**：逆向核实并落地 RAGE 原生 **`NativeLabelStepperItem`**（`cls_Special 0x0687ddf8`, `0xcfc54ad4`, `0x80` B）与 **`NativeIntStepperItem`**（`cls_Int 0x0687e480`, `0xe87016bd`, `0x80` B），连同 `NativeRadioItem` / `NativeFloatSliderItem` / `NativeToggleItem` 全部加编译期 `offset_of!` 断言；实证 RAGE `sort_and_count_groups (0x0239e0a0)` 按 `order` **降序**排布（遂以 `600 [15s 回滚条] / 500 [子页单选] / 490..390 [画质分组] / 100..199 [原版显示项] / 10 [应用与重置]` 精准保序）；以双相动态哈希 `H_STEP_LBL_P0/P1` 写入 `name_hash (+0x1c)` 在行内直接呈现实时中文值（`"{项名}：{当前档位}"`），零滚动复位且全量单测零 `「」` 缺字；通过延迟 `GFX_PENDING_REPOPULATE`（在 UI 线程下一帧 `poll_periodic_refresh` 重建）彻底消除 `ShowExpertTexToggle` 展开时 `ToggleWidget` 回调后读空 `[widget+0x30]` 的访问违规。
- **零新顶层 Tab、零新增 `pe_relinker` 补丁、零 Mods 第 9 Tab 冲突**：复用原版 **`DisplaySetting (0x8cb118f1)`**（`设置` 第 4 页签），顶部 Group 0 原生 `RadioToggle` 切换 **`显示设置`**（25 设置 / 39 行，含 Win32/DXGI 真实显示器与分辨率枚举、无边框/窗口化、只读桌面刷新率、WaitableTimer 帧率上限、VSync、诚实只读 SDR HDR、与 F10 双向同步的原生 OSD 开关与精简/详细模式、保留原版亮度/安全区/视觉特效/色盲校准项，15 s 回滚激活时顶部插入 2 项确认/恢复按钮共 27 设置 / 43 行）与 **`画质设置（逐项可调）`**（快捷预设一键草稿填充 + 10 组 `subheader` 承载全部 **66 项独立活跃控件** + 安全锁定的只读 `水面波浪模拟质量=2` + 尾部默认折叠的 **`显示高级贴图流送微调（14 项）`**；折叠态 **73 设置 / 99 行**，展开态 **87 设置 / 113 行**）。
- **三级生效边界与 25 项 `Restart-Only` 硬隔离（`runtime/native/src/pc_settings.rs` + `gta6_native.def` `#384..#388`）**：
  - **即时生效（`Immediate`）**：FPS 上限、VSync、OSD 开关/模式、AF 128 槽原生重建（`0x02475f80`）、`manual_mip_bias`、DoF、`lod_scale` 等全部无池重建项与 14 项专家流送微调（走 `0x022434a0` / 直写）；
  - **帧边界重建（`Frame Reset`）**：显示输出/窗口/分辨率（带 15 s 回滚状态机）、FSR 3.1+ / 渲染缩放热切，以及 Phase 2 `D3D12_DEBUG=1 total=0` 已核验的 5 项 `NeedsReset` 画质项（`csm_quality`、`global_illumination_quality 0..=2`、`volumetrics_lighting_quality`、`soft_shad`、`motion_blur`），走 `ApplyPendingSettings (0x022429d0)`；
  - **需重启游戏（`Restart-Only`，25 项，1:1 对齐 UI 徽标）**：5 项启动池（`bvh_quality`、`ped_prop_max_texture_quality`、`vehicle_max_texture_quality`、`vehicle_hd_count`、`weapon_max_texture_quality`）+ 2 项光追阴影初始化项（`rt_dir_shad`、`rt_loc_shad`）+ 3 项毛发预算/曲面细分项（`hair_gpu_memory_budget`、`water_tessellation_quality`、`tree_tessellation_enabled`）+ 15 项尚未逐项完成运行期帧重建压测的 `NeedsReset` 字段（遵循 `§D.5.2` 安全阀）；通过 `IN_LIVE_RUNTIME_APPLY` 与 `present::current_frame() > 0` 双重守卫确保**运行期绝不改写其 `CSettings` 内存**，原子落盘 `settings.json` v2 后于下一次冷启动 `live_only=false` 完整生效，并在右侧 `InfoPanel` 诚实提示重启（改回启动原值自动消除）。
- **原生 OSD 扩展（`runtime/native/src/osd.rs`）**：支持 `精简`（2 行：FPS/帧时/1% low/>33.3ms）与 `详细`（+ GPU/VRAM/CPU/温度/频率/功耗 + `UPSC FSR3/TAA2 scale% RCAS% render->output`），并与 `F10` 快捷键双向同步；默认关闭且零渲染开销。

#### D.7.2 门禁、Wave32 WARP 75 s Debug+GBV 与 RX 9070 专项真卡实证（`build/runs/phase3_rx9070/`）
- **单测与架构守卫**：`gta6_native 122/122`、`gta6_platform 66/66`、`pe_relinker 33/33` 全绿；`bridge_guard.py --report --check-inventory EXIT 0`（`runtime/ 141,940` 行，桥特征标记总数 **`59`** [`DepthUavBlitter: 5` 真实桥 + `shadow: 54` Phase 2 JSON 键名误报，**相对 `pre-upscale-phase3` 精确 +0**]，`4B 390 / 5B 1427`，`WARP_ONLY=False`）。
- **Wave32 WARP 75 s Debug+GBV（`build/runs/phase3_warp_75s/`，`WinSta0\gta6-bench HDESK+PEB`）**：`WARP_EXIT_CODE=0`，`D3D12_DEBUG_SUMMARY: total=0 (distinct_ids=0, warp_id622_wave32_gt4=0)`，`DESC_UNALIGNED_STRUCT_SUMMARY: srv=0 uav=0`，`plib rc_after=0`。
- **RX 9070 1440p 专项真卡验收（全经 `queue.ps1 -Owner upscale`、`WinSta0\gta6-bench HDESK+PEB`、PRE/POST `gpu_healthcheck 100` `0.02–0.03 ms PASS`、全部关键截图经视觉目检）**：
  1. **`r1_ui_full`（显示子页全遍历 + 脏态弹窗）**：`EXIT_CODE=0`；验证顶部到底部全部 25 项（含真实 `显示器 1 (2560x1440) DISPLAY1`、锁定只读刷新率/HDR、OSD、原版校准项）零重叠、零缺字、KBM 1:1 精准步进、未保存切换 Tab 弹出原生确认框。
  2. **`r2_gfx_live_debug_v3`（`GTA6_D3D12_DEBUG=1`，画质全遍历 + 专家展开 + 热切 + 详细 OSD）**：`EXIT_CODE=0`，**`D3D12_DEBUG_SUMMARY: total=0`**；手柄（`DOWN+A`）切入画质子页、`极高*`→改 `AMD FSR 3.1+ 质量 (67%)` 自动将快捷预设翻回 **`自定义`** 且同步联动渲染缩放滑块与 DXGI 显存条、`GI` 封顶 `2`（`3` 不可达）、`水面波浪模拟质量` 锁定 `2 (1/1)`、展开 14 项专家流送至 **87 设置 / 113 行** 0 崩溃、点击应用原子落盘 `settings.json` v2 并诚实提示需重启、`live_only=true` 仅写入 21 项安全字段（0 触碰 25 项重启项）、运行期触发 `ApplyPendingSettings (0x022429d0) DONE` + `rebuilt 128 native samplers (0x02475f80)`（AF 16×）+ `ffxCreateContext res=0 (1706x960->2560x1440)` + 开启 7 行详细 OSD（目检 `out_f25276_t40.0s.png` / `out_f26258_t58.0s.png`）。
  3. **`r3a_cold_restore_rollback_osd`（冷重启恢复 + 15 s 回滚超时自动恢复 + 精简 OSD + 手柄 `X` 单项重置 + 整页重置）**：`EXIT_CODE=0`、`d3d12_errors=0`；冷启动 `live_only=false` 完整恢复全部 43 项覆盖（目检 3D 室外 `out_f21588_t3.0s.png` 含 `UPSC FSR3 67% 1706x960->2560x1440` 详细 OSD）；切换分辨率 `2560x1440 -> 1920x1200` 触发真实交换链缩放（`1280x800->1920x1200`, `24/27`, `out_f22612_t17.5s.png`）并挂载顶部 15 s 回滚条，静置 15.0 s 超时后自动回退 `2560x1440` 并显示 `"15 秒未确认，已自动回退至原分辨率与窗口模式。"`（`out_f23490_t33.5s.png`）；切换精简 OSD 后退出至活体 3D 验证 2 行精简 OSD（`out_f24214_t44.8s.png`）；手柄 `X` 单项还原 `CsmQuality`（`4/4 -> 3/4`，`out_f25232_t58.7s.png`）及整页 `恢复画质为 Series X 默认` 落盘还原为 `"preset": "high_series_x"` / `"native_taa" 100%`（`out_f25680_t66.1s.png` + `settings_after.json`）。
  4. **`r3b_corrupt_json` + `r3b_clean_first_run` + `r3c_main_menu_*`**：损坏 JSON 实机自动备份为 `settings.json.corrupt` 并干净回退 Series X 默认（`EXIT_CODE=0`）；清空 `pso_hot_keys*` 且无 `settings.json` 的干净首局实现 **0 次 `CSettings` 画质写入、`cold_compile=0`、`load_miss=0`、`fg_fresh_pso=0`、运行时搬运全 `0`**；同时通过 `r3b`/`r3c` 截图实证本 Xbox Series X 开发版（`930.048.020`）登录后直入 3D 剧情且暂停→`游戏`无 `"退出至标题界面"` 项，3D 暂停菜单为本包唯一可达设置入口（详记入 [`OPEN_ISSUES.md`](OPEN_ISSUES.md)）。

---

## E. 分阶段实施排期与独立验证计划

每一阶段均可独立开分支、打回滚 tag、单独验证与回滚；**所有 WARP/真卡验证一律经 `<gpu-queue>/queue.ps1` 排队、先跑 `tools/gpu_healthcheck`（≤100 ms）、并在隐藏隔离桌面 `WinSta0\gta6-bench`（`tools/bench/hidden_desktop.ps1`）内执行**。

| 阶段 | 范围与核心产出 | 前置依赖 | 独立验收门槛（必须全过） |
|---|---|---|---|
| **Phase 0 + Design R2（已完成）** | 静态逆向取证 + `UPSCALE_FRAMEGEN_SETTINGS_DESIGN.md`（R1 初始定稿 + **R2 逐项可调与 117 字段全量定论修订**） | 无 | 文档经审核、全 117 字段与表 D-2 零悬案、`bridge_guard EXIT 0` 无变动 |
| **Phase 1：超分最小闭环（双卡已验收）** | ① `pe_relinker` 3 条补丁（`0x028ef287`、`0x007e9411`、`0x028ef680`）；② `fsr.rs` 支持 FFX SDK 2.0 加载器+回退；③ 全部 82 个 FSR/缩放 PSO 键编入内置预热清单（`3,337` 键） | 待拍板 #1/#2/#3 | ① 单测 `115+33+62` + `pe_relinker` 2-pass 一致 **`[PASS]`**；② Wave32 WARP 75s Debug+GBV 4 趟 `total=0` **`[PASS]`**；③ RX 9070 & RTX 4060 Ti（Phase 2 补齐 Wave32 1440p & 4K）全满足 §A.3 4 条判据、`cold_compile=0`、`magenta=0` **`[PASS]`**；④ `bridge_guard EXIT 0` 桥标记 `5`（`0` 新增） **`[PASS]`** |
| **Phase 2：逐项真卡 A/B 验证 + 配置持久化（v2）（已验收）** | ① `[CSettings_ORIG_117]` 锁定 `presets.zmt (0xbeefbabe)` 全部 117 字段 Series X 原值（实测纠正 16 项与 Ctor 差异）；② `pc_settings.rs` 实现 Schema v2 原子读写 / v1→v2 迁移 / 坏 JSON `.corrupt` 回退 / 拒 `>100%` SSAA；③ 落地 PC 原生 AF（`descriptors.rs`）、DoF（`DoFManager`）、WaitableTimer 限帧与 VSync；④ RX 9070 108 趟 A/B + 10 趟热切（含 Debug Layer `total=0`）+ RTX 4060 Ti Wave32 1440p & 4K 10 趟；拦截并硬封顶 `gi=3`（霓虹绿错乱）与 `water_surface_wave_sim_quality=1`（`0xc0000005`）；⑤ 新增 93 条 PSO 键入 `pso_heavy_keys.rs`（种子 `3,337→3,430`） | Phase 1 | ① 单测 `120+33+62` **`[PASS]`**；② Wave32 WARP 75s Debug+GBV（默认+v2 配置）`total=0` **`[PASS]`**；③ 干净 Step 8 `3,430` 键 `PASS_FAST (60/60)` + RX 9070 8/8 干净首局 `cold_compile=0 / load_miss=0 / fg_fresh_pso=0 / Err=0 / magenta=0` **`[PASS]`**；④ RTX 4060 Ti Wave32 1440p & 4K 10/10 **`[PASS]`**；⑤ `bridge_guard --report --check-inventory EXIT 0`（真实桥标记仍 `5`，`+54` 为 JSON/env 键字面 `shadow` 误报） **`[PASS]`** |
| **Phase 3：逐项原生设置页控件落地（已验收）** | ① 逆向核实 `NativeLabelStepperItem (0xcfc54ad4)` / `NativeIntStepperItem (0xe87016bd)` 并加 `offset_of!` 编译期断言；② 复用 `DisplaySetting (0x8cb118f1)` 零新顶层 Tab 落地显示子页（25 项 / 39 行）+ 画质子页（**主列表 66 项独立原生控件 + 安全锁定项 + 可选一键预设 + 尾部可展开 14 项专家贴图流送微调**，折叠 73/99 行、展开 87/113 行）；③ 接入脏态检测、手柄 `X` 单项恢复、整页恢复 Series X 默认、15 秒分辨率回滚、DXGI 显存预算条与 25 项 `Restart-Only` 硬隔离提示；④ 扩展原生 OSD 精简/详细模式并与 F10 双向同步 | Phase 2 + 待拍板 #5/#6/#7 | ① 单测 `122+66+33` + `bridge_guard EXIT 0`（桥标记 `59` [+0]）+ Wave32 WARP 75 s Debug+GBV `total=0` **`[PASS]`**；② RX 9070 键鼠/手柄遍历显示与画质全部逐项控件（含展开 14 项专家微调至 87/113 行）0 崩溃/0 滚动复位/0 缺字 `「」` **`[PASS]`**；③ `GTA6_D3D12_DEBUG=1` 热切 FSR 67% + AF 16× + Frame Reset `total=0`、快捷预设自动翻回“自定义”、25 项重启项运行期 0 改写且冷重启完整恢复 **`[PASS]`**；④ 15 秒分辨率回滚超时自动恢复、损坏 JSON `.corrupt` 回退、单/整页重置、精简/详细 OSD 及干净首局 0 写入 `cold_compile=0` 全通 **`[PASS]`**（注：本开发版无独立主菜单设置页，记入 `OPEN_ISSUES.md`） |
| **Phase 4：帧生成专项（显式派发）（双卡已验收）** | ① 反汇编并核实 `camInterface::GetRenderedFrame (0x0520bd90)` Z-up 基向量与正交化；② 验证 4K `legacyUiFlag=1` 独立 UI 画布（`4K_UI_SPLIT_VERIFIED`）；③ 以 `NO_SWAPCHAIN_CONTEXT_NOTIFY` 显式派发接入 `amd_fidelityfx_framegeneration_dx12.dll`（零代理交换链、默认关 0 DLL 加载、固定 `max_inflight=1`、修正 `TEXTURE2D=2` 打通跨厂商 FSR 3.1.5）；④ 落地半帧节拍、强制双口径 OSD、设置页逐项控件与诚实不可用态、看门狗/指标严格隔离，并收口 Phase 3 `129` 条 `Ultra*` 冷编 PSO 入清单与随包热集 | Phase 3 + 待拍板 #4 | ① 单测 `127+67+33` + 2-pass `pe_relinker` 一致 + `bridge_guard EXIT 0`（桥标记 `59` [+0]） **`[PASS]`**；② Wave32 WARP 75s Debug+GBV `avail=0(warp_unsupported) / total=0` & 缺 DLL UI 诚实置灰 **`[PASS]`**；③ RX 9070（1440p TAA2 Debug+FG_DEBUG `total=0` / 1440p FSR67 `Nat 63→Disp 126` / `drive` / 4K FSR67 `Nat 47→Disp 93` + 暂停复位 + 真插帧像素差分 `MAE 1.22–2.36`）& RTX 4060 Ti（Wave32 1440p TAA2 `Nat 22→Disp 45` / FSR67 `Nat 30→Disp 60`, `first_err=0`）全通 **`[PASS]`**；④ 干净 Step 8 `106,696` 行 / `3,594` 键 + 干净首局默认 FG OFF `FG_MENTIONS=0 / cold_compile=0`、`Ultra*` 冷编 `129→1 (0.1ms)` **`[PASS]`** |
| **Phase 5：双卡干净首局全路线回归** | RX 9070（Wave64）+ RTX 4060 Ti（Wave32）全路线（`city_walk`/`veg_walk`/`coast_walk`/`suburb_walk`/`drive`/`newgame`）干净首局验收 | Phase 1–4 | ① 默认 1440p 1:1 零退化；② 全部路线 `fg_fresh_pso=0`、`cold_compile=0`、`d3d12_errors=0`；③ 固定回归帧 `"是为了我妈才偷的"` 目检等价；④ `bridge_guard --report --check-inventory` `EXIT 0`、零新增桥标记 |

### Phase 2 逐项真卡验证批次划分与排期影响评估

改为“逐项可调（主列表 66 项 + 专家 14 项 = 80 项）”后，Phase 2 验证工作量相对原“17 项核心 + 3 预设”显著上升，采用**分 6 批次流水化自动化 A/B + 汇总热集收口**避免无效盲测（每批先过 WARP 门禁，再在 RX 9070 隐藏桌面 `WinSta0\gta6-bench` 排队实测）：
1. **Batch P2-0（基础框架 + 全量 117 字段实读）**：扩印 `CSettings_ORIG` 117 字段锁定 `presets.zmt` 真实原值，落地 `settings.json` v2 加载器、PC 原生 AF（`create_sampler` + `0x02475f80`）与 DoF 控点，验证默认无 JSON 0 退化。
2. **Batch P2-1（高收益 GPU/VRAM 核心组 · 10 项）**：`0x4a8 GI`、`0x4a0 CSM`、`0x4b8 局部阴影`、`0x4f8 BVH`、`0x4c4 反射`、`0x5e0/5e4/5e8 体积`、`0x524 视距`、`0x4f4 半透明`——重点测 1440p GPU ms、VRAM 降幅与 8 GB 显存减负表。
3. **Batch P2-2（水体、阴影细项与光追阴影组 · 16 项）**：`0x5ec/5f0/5f4/604/608/60c` 水体 6 项（`coast_walk`）、`0x5ac/50c/614/5a4/59c/5a0/5a9/591` 阴影 8 项，以及高风险升档项 `0x588/58c` 光追阴影（单独审 RT 着色器完备性与 PSO 增量）。
4. **Batch P2-3（贴图流送、AF 与专家 14 项组 · 22 项）**：`0x564`、`AF (1×..16×)`、`0x580/5d8/5dc/610`、`0x620 Mip Bias`、`0x528` 及 `0x52c..0x560` 14 项——重点核验 8 GB 显存下流送减负与画质/闪烁权衡。
5. **Batch P2-4（几何、地形、植被、毛发与后处理组 · 20 项）**：`0x494/4b4/61c`、`0x4bc`、`0x4c0/578`、`0x4d0/5bc/508/5c8/5cc/5d0/5d4/504/500/4fc`、`0x4b0/51c/520/514` 毛发/皮毛 4 项、`0x4c8 SSS`、`DoF`、`0x56c/570/574`、`0x568`、`0x5b0/+0x2c8`、`0x4cc`。
6. **Batch P2-5（Frame-Reset PC 显存池安全压测 + 随包内置 PSO 热集总收口）**：对所有标记 `NeedsReset` 的项执行连续 20 次运行期来回切换（Debug Layer 0 报错、VRAM 0 泄漏、0 TDR），不通过者强制标“需重启”；汇集 P2-1..P2-4 全部新 PSO 键写入 `pso_heavy_keys.rs`，跑干净 Step 8 `--prewarm-pso --fresh` 与干净首局全路线验证 `cold_compile = 0`。

---

## F. 许可合规与待拍板决定（8 项）

### F.1 新增第三方组件许可合规核对

- **AMD FidelityFX SDK 2.0（`amd_fidelityfx_loader_dx12.dll`、`amd_fidelityfx_upscaler_dx12.dll`、`amd_fidelityfx_framegeneration_dx12.dll`）**：
  - 许可证：**MIT License**（Copyright © Advanced Micro Devices, Inc.）。
  - 合规结论：**允许原样随闭源产物分发，无 Copyleft 传染**；已在 [`THIRD_PARTY_NOTICES.txt`](../../THIRD_PARTY_NOTICES.txt) PART C 新增 AMD FidelityFX SDK MIT 版权与许可全文，并在 [`LICENSE_AUDIT.md`](LICENSE_AUDIT.md) 登记来源、版本与 SHA-256。
- **Intel XeSS / NVIDIA DLSS（Streamline / NGX）**：
  - 均为厂商专有闭源许可（非 MIT/Apache），存在再分发声明、应用注册或厂商独占约束；首版不随包引入，保持 `doomsday_native.dll` / `doomsday_platform.dll` 100% 宽松许可闭源清洁状态。
- **GPL 边界**：本文所有设计未复制 `<reference-larp-repo>` 任何代码行；唯一 GPL-3.0 组件仍严格隔离于离线独立进程 `tools/shader_compiler.exe`。

### F.2 待用户拍板决定清单（8 项）

| # | 决策项 | 推荐方案 | 备选方案与影响说明 |
|---:|---|---|---|
| **1** | **首版超分技术栈范围** | **推荐：`原生 TAA2 渲染比例 + RAGE 原生 AMD FSR 3.1+`（FFX SDK 2.0，全卡通用且 RDNA4 自动兼容 FSR 4）** | 备选：仅做原生 TAA2 渲染比例（画质明显弱于 FSR）；或同期接入 XeSS/DLSS（工期翻倍且引入专有 EULA 风险） |
| **2** | **官方 FSR 3.1+（MIT）DLL 是否随发版包分发** | **推荐：随包分发官方未修改 MIT 二进制（Phase 1 实测体积：`amd_fidelityfx_loader_dx12.dll` `39 KiB` + `amd_fidelityfx_upscaler_dx12.dll` `55.00 MiB` fat binary，合计 `55.04 MiB`；已在 `THIRD_PARTY_NOTICES.txt` 完整署名；注：较原预估 2–4 MiB 偏大，打包时需评估 zip 压缩后增量或可选按需下载）** | 备选：不随包，由启动器按需下载或用户自备放入目录（包体零增加，缺失时诚实回退原生 TAA2） |
| **3** | **渲染比例范围与超采样（>100%）策略** | **推荐：预设档位（100% / 75% / 67% / 59% / 50%）+ 自定义滑块 `50% ~ 100%`（步长 `5%`），首版禁用 `>100%` SSAA** | 备选：放开零售 `scalingMode 11..12`（125%–150%），但 16 GB 卡亦存在显存溢出与 `t2_depth_upscale_ps` 未验证风险 |
| **4** | **帧生成（FG）是否做及落地排期** | **推荐：做，但延后至 Phase 4；仅采用显式派发（`NO_SWAPCHAIN_CONTEXT_NOTIFY`），默认关，强制 OSD 双口径且绝不计入 AGENTS §4** | 备选 A：暂不做 FG（专注原生 60 fps + 超分）；备选 B：提至 Phase 2（会拖慢超分/画质页落地，风险高） |
| **5** | **游戏内设置页顶层分组方式** | **推荐：复用 RAGE 原生 `显示（DisplaySetting）` + `画质（GraphicsSetting）`（内部用 `subheader` 分 10 区承载全部逐项控件 + 尾部可展开专家微调），不新增第 11 个顶层 Tab** | 备选：新增独立“超分与帧生成”或“高级画质”顶层 Tab（需修改 `data.rpf` UI 布局与 `0x0324a230` 枚举，维护成本高） |
| **6** | **多档枚举控件实现形态（已因逐项列表升级为必选项）** | **必须：Phase 3 逆向并验证 RAGE 原生 `NativeStepperItem`（单行 `< 低 \| 中 \| 高 \| 极高 >`）**；逐项列表含 45+ 个多档枚举项，必须单行步进才能控制在 ~77–92 行流畅滚动 | 备选：全部复用 `NativeRadioItem` 展开子项将使列表暴增至 220+ 行，体验严重恶化，**不再推荐** |
| **7** | **配置文件持久化路径** | **推荐：统一存放在 `%LOCALAPPDATA%\doomsday\settings.json`**（Schema v2 逐项独立键，与现有 `kbm_config.json` 同目录） | 备选：使用 `%LOCALAPPDATA%\GTA6-PC\settings.json`（与 `RELEASE_NAMING.md` 及现有 `doomsday` 目录割裂） |
| **8** | **高于 Series X 档位（如 GI 2/3、CSM 4096、BVH 700M、SSS 全分辨、RT 阴影 `>0`）的开放策略** | **推荐：逐项验证、逐项放开**——Phase 2 对每一项的高于 Series X 档位单独做真卡稳定性/显存/PSO 预热验收，过一项放开一项，未通过或需大额 PSO/显存者先在单项内隐藏并记入 `OPEN_ISSUES.md` | 备选：一期全部锁定不超过 Series X 上限（最稳妥但限制高端 24 GB 卡体验）；或未经逐项 PSO 收口直接全放开（违反 `AGENTS.md §2` 红线，禁止） |
