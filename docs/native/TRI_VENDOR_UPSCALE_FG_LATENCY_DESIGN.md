# 三厂商原生超分、帧生成与低延迟全量架构设计（AMD FSR 2.4 + Intel XeSS 3.0.2 + NVIDIA Streamline 2.14.16 + AMD Anti-Lag 2）

- **文档状态**：实施中（回滚 tag：`pre-tri-vendor-upscale-016`）
- **归类**：原生后端（`runtime/native/src/{xess,antilag2,fsr,framegen,present,pc_settings,osd}.rs`）、原生设置 UI（`runtime/platform/src/pc_gfx_settings_ui.rs`）、打包与安装器（`scripts/{package_playtest,publish_update}.ps1`, `tools/installer/Program.cs`）、第三方许可声明（`THIRD_PARTY_NOTICES.txt`）
- **架构红线（[`AGENTS.md`](../../AGENTS.md)）**：
  1. **零运行时桥、零 Hook、零内存破解**：三大栈全部直接调用官方未修改 PC 原生 D3D12 SDK 与原生 PC `ID3D12Device*` / `ID3D12GraphicsCommandList*` / `ID3D12Resource*` / `IDXGISwapChain4*`。
  2. **默认全关、零开销、零画质退化**：干净首局保持 `1:1 原生 TAA2`、`FrameGen=OFF`、`LowLatency=OFF`，0 次加载 FFX / Streamline / XeSS / Anti-Lag 2 动态库，0 代理交换链，每帧仅 1 次 relaxed atomic 判断。
  3. **官方验签与诚实不可用态**：`libxess.dll` / `libxess_fg.dll` / `libxell.dll` 强制通过 `WinVerifyTrust` + `CN=Intel Corporation` 验签；`sl.interposer.dll` 保持 `NVIDIA` 验签；`Anti-Lag 2` 仅在 AMD 显卡通过驱动已加载的 `amdxc64.dll!AmdExtD3DCreateInterface` 探测。缺组件 / WARP / 非支持硬件 / 初始化失败一律诚实回退并在设置页写明原因，绝不产出重复假帧或静默空转。
  4. **指标严格隔离**：XeSS-FG / DLSS-G / FSR FG 生成的插帧绝不计入 `AGENTS.md §4` 帧耗时门禁（`frame_times_3d.tsv`）与 3 秒 Present 看门狗；OSD 开启插帧时强制双口径显示 `Nat XX (YY.Yms) -> Disp ZZ [XeFG xN]`。
  5. **干净首局 PSO 零冷编**：新增或触发的任意引擎侧 PSO 均纳入内置热集清单，并通过干净 Step 8 `--prewarm-pso --fresh` 验证。

---

## 1. 三大官方 SDK 核对基线（100% 原始文件哈希取证）

| 栈 | 官方版本与来源 | 二进制文件与 SHA-256 | 许可 |
|---|---|---|---|
| **AMD FidelityFX FSR SDK** | **`v2.4.0`**（2026-10-28，`GPUOpen-LibrariesAndSDKs/FidelityFX-SDK`；核验与本地 `redist/ffx/` 逐字节一致，已内置 RX 6000 RDNA2 / RX 7000 / RX 9000 / Ryzen AI 掌机官方 FSR 4.1.2 INT8 + FSR 3.1.6 + FSR FG 4.0.2） | • `amd_fidelityfx_loader_dx12.dll` (`2.3.0.4555`, 39,184 B, `E2191D3C...21ECB`)<br>• `amd_fidelityfx_upscaler_dx12.dll` (`4.1.2.4555`, 57,664,272 B, `AAD4FCCC...CCACE`)<br>• `amd_fidelityfx_framegeneration_dx12.dll` (`4.0.2.4555`, 29,679,376 B, `E6843252...77BB6`) | MIT |
| **Intel XeSS 3 SDK** | **`v3.0.2`**（2026-07-24，`intel/xess`，`XeSS_SDK_3.0.2.zip`） | • `redist/xess/libxess.dll` (`2.0.2.68`, 77,795,704 B, `CN=Intel Corporation`, `251659DD...5B7`)<br>• `redist/xess/libxess_fg.dll` (`1.3.1.78`, 22,957,432 B, `CN=Intel Corporation`, `EC5E0C65...B27`)<br>• `redist/xess/libxell.dll` (`1.3.2.10`, 415,368 B, `CN=Intel Corporation`, `D2030DCD...8C7`) | Intel Simplified Software License (Oct 2022) + MIT 头文件 |
| **AMD Anti-Lag 2 SDK** | **`v2.0.0a / main`**（`GPUOpen-LibrariesAndSDKs/AntiLag2-SDK`，纯头文件 `ffx_antilag2_dx12.h`） | **0 外部 DLL**（动态探测已加载的 `amdxc64.dll!AmdExtD3DCreateInterface`，查询 `IAmdExtAntiLagApi` `{44085fbe-e839-40c5-bf38-0ebc5ab4d0a6}`） | MIT |
| **NVIDIA Streamline SDK** | **`v2.14.16`**（现有 `redist/streamline/`） | `sl.interposer.dll` + `nvngx_dlss.dll (310.9.16)` + `nvngx_dlssg.dll (310.9.16)` + Reflex/PCL | MIT 框架 + NVIDIA Redist |

---

## 2. 硬件支持矩阵与严格互斥规则

| 能力 | NVIDIA RTX | AMD RX 6000/7000/9000 / 掌机 | Intel Arc | WARP |
|---|---|---|---|---|
| **超分 (`UpscaleMode`)** | TAA2 / FSR 3.1 / **Intel XeSS 3** / **NVIDIA DLSS 4.5** | TAA2 / **AMD FSR 4.1 (INT8/FP8)** / **Intel XeSS 3** | TAA2 / FSR 3.1 / **Intel XeSS 3 (XMX)** | TAA2 |
| **帧生成 (`FrameGenMode`)** | 关 / FSR FG 2x / **Intel XeFG 2x** / **DLSS-G 2x–6x** | 关 / **AMD FSR FG 2x** / **Intel XeFG 2x** | 关 / FSR FG 2x / **Intel XeFG 2x–4x** | 不可用 |
| **低延迟 (`LowLatencyMode`)** | 关 / **NVIDIA Reflex (On / Boost)** / *XeLL (随 XeFG 自动)* | 关 / **AMD Anti-Lag 2** / *XeLL (随 XeFG 自动)* | 关 / **Intel XeLL** | 不可用 |

### 强制互斥约束（遵循各厂商官方文档硬要求）
1. **交换链代理单活**：任意时刻至多存在一个代理交换链拥有者：`None`（纯原生 DXGI）/ `Streamline`（DLSS-G）/ `XeFg`（Intel XeSS-FG）。切换帧生成后端时，在 `present.rs::switch_vendor_swap_chain` 中完整等待 GPU 空闲 → 停止旧插帧 → 释放所有 backbuffer 与 UI target → 销毁旧交换链对象（确保 COM 引用计数归零后再调 `xefgSwapChainDestroy` / Streamline 卸载）→ 创建新交换链。
2. **低延迟单活**：
   - 启用 **Intel XeSS-FG** 时：强制自动创建并绑定 **Intel XeLL**（`xefgSwapChainSetLatencyReduction`），并**自动压制 NVIDIA Reflex 与 AMD Anti-Lag 2**（严格满足 XeSS-FG 文档 §Connect with XeLL：`Latency reduction solutions other than XeLL are not supported`）。
   - 启用 **NVIDIA DLSS-G** 时：强制启用 **NVIDIA Reflex**（`On` 或 `On+Boost`），并压制 XeLL / Anti-Lag 2。
   - 启用 **AMD FSR FG** + **AMD Anti-Lag 2** 时：在主渲染提交后调用 `MarkEndOfFrameRendering`，在插帧与真实帧各自 `Present` 前调用 `SetFrameGenFrameType(true/false)`。
   - **XeLL 独立模式仅在 Intel GPU（`vendor_id == 0x8086`）开放**（严格遵循 XeLL 文档 §Cross-vendor support：非 Intel 卡必须通过 XeSS-FG 上下文运行 XeLL，不暴露空转开关）。

---

## 3. 核心模块设计与输入语义对齐

### 3.1 `runtime/native/src/xess.rs`（Intel XeSS-SR + XeSS-FG + XeLL）
1. **XeSS-SR（复用 `fsr.rs` 既有 5 处 `pe_relinker` 构建期外部超分入口，0 新增 EXE 补丁）**：
   - `UpscaleMode::Xess = 3`（`"xess"`），`LIVE_BACKEND = BACKEND_XESS (3)`，使用 `XESS_CONTEXT_TAG` 哨兵指针；
   - 初始化于 `FSR::Create`（引擎已完成 GPU 排空），以 `safety::CpuDecompGuard::enter()` 保护首次 JIT 编译不触发 3s 卡死熔断；
   - 调用 `xessForceLegacyScaleFactors(ctx, true)` 使档位比例与 Snap 的 `NativeAA 100% / UQ 75% / Quality 67% / Balanced 59% / Performance 50%` 精确对齐，并在 `xessD3D12Execute` 传入实际 `(render_w, render_h)` 支持 `50..100%` 自定义滑块；
   - 输入约定与 RAGE 100% 核对一致：
     - `XESS_INIT_FLAG_INVERTED_DEPTH`（RAGE 反转深度 `near=1, far=0`）；
     - HDR 时设 `XESS_INIT_FLAG_ENABLE_AUTOEXPOSURE`，LDR 时设 `XESS_INIT_FLAG_LDR_INPUT_COLOR`；
     - 低分非 NDC 未去抖运动矢量（像素空间，当前帧指向前一帧，与 AMD FFX `mv_scale=(1,1)` 完全一致，无需 `HIGH_RES_MV` / `USE_NDC_VELOCITY` / `JITTERED_MV`）；
     - Jitter 为 `(-jx, -jy)`（与 FFX/DLSS 完全一致），使用 Halton(2,3) 序列且相数 `max(8, ceil(8 * (out_w / in_w)^2))`；
     - 资源状态：Color/Depth/MV 处于 `NON_PIXEL_SHADER_RESOURCE | PIXEL_SHADER_RESOURCE`（含 `NON_PIXEL_SHADER_RESOURCE` 读位），Output 处于 `UNORDERED_ACCESS`。
2. **XeSS-FG + XeLL**：
   - `FrameGenMode`: 新增 `XeFg2 = 7` (`"xefg_x2"`), `XeFg3 = 8` (`"xefg_x3"`), `XeFg4 = 9` (`"xefg_x4"`)；
   - 先创建 `xellD3D12CreateContext`，再创建 `xefgSwapChainD3D12CreateContext`，调用 `xefgSwapChainSetLatencyReduction(fg, xell)` 与 `xefgSwapChainGetProperties` 读取硬件真实 `maxSupportedInterpolations`（A/N 卡为 1 → `2x`，Intel Arc 最高 3 → `2x/3x/4x`）；
   - 初始化代理交换链使用 `xefgSwapChainD3D12InitFromSwapChainDesc`：`initFlags = XEFG_SWAPCHAIN_INIT_FLAG_INVERTED_DEPTH`、`maxInterpolatedFrames = XEFG_SWAPCHAIN_USE_MAX_SUPPORTED_INTERPOLATED_FRAMES`、`uiMode = XEFG_SWAPCHAIN_UI_MODE_BACKBUFFER_HUDLESS_UITEXTURE`（自动叠加 `sc.fg_ui[idx]` 清晰游戏 HUD + 提取 backbuffer 清晰 OSD/键位提示）；
   - 渲染线程（`framegen.rs::on_upscaler_dispatch`）以 `XEFG_SWAPCHAIN_RV_ONLY_NOW` 在 RAGE 打开的 Direct CL 上标记 `DEPTH` + `MOTION_VECTOR` 并提交 `xefgSwapChainTagFrameConstants`（含正交归一化 `CameraBasis` 构造的行主序 LH `viewMatrix` 与反转深度 `projectionMatrix`、`mv_scale=(1,1)`、`resetHistory`），随后恢复 RAGE CL 状态；
   - 呈递线程（`present.rs`）以 `XEFG_SWAPCHAIN_RV_UNTIL_NEXT_PRESENT` 标记 `HUDLESS_COLOR` (`src_res`, `COMMON`) 与 `UI` (`sc.fg_ui[idx]`, `COMMON`)，依次执行 `xellAddMarkerData(PRESENT_START)` → `xefgSwapChainSetPresentId(id)` → `Present` → `xellAddMarkerData(PRESENT_END)` → `xefgSwapChainGetLastPresentStatus` 更新双口径 OSD 统计；
   - 销毁顺序严格遵守 `release backbuffers -> drop proxy IDXGISwapChain4 -> xefgSwapChainDestroy -> xellDestroyContext`。

### 3.2 `runtime/native/src/antilag2.rs`（AMD Anti-Lag 2）
- 逐字段对齐 `ffx_antilag2_dx12.h`（编译期 `size_of` 单测锁定 `APIDataV1 == 32`、`APIDataV2 == 176`）；
- `boot()` 零加载仅记 `vendor_id`/`is_warp`；启用时查已加载的 `amdxc64.dll!AmdExtD3DCreateInterface`，创建 `IAmdExtAntiLagApi`；
- `lib.rs::gta6_native_diag_main_sync` 调用 `antilag2::on_simulation_start()`（与 Reflex / XeLL 并列，仅生效者运行）；
- `present.rs` 在主渲染提交后调用 `antilag2::mark_end_of_frame_rendering()`，FSR FG 显式插帧 `Present` 前调用 `antilag2::set_frame_gen_frame_type(true)`、真实帧 `Present` 前调用 `set_frame_gen_frame_type(false)`。

### 3.3 配置 Schema v2、C ABI 与设置 UI
- `PcSettingsFlatC` 保持 `reflex_mode` 扩展为统一低延迟枚举 `LowLatencyMode`（`0=Off, 1=ReflexOn, 2=ReflexBoost, 3=AntiLag2, 4=XeLL`）并在 `settings.json` 同时兼容读写 `"low_latency": { "mode": ... }` 与既有 `"nvidia": { "reflex": ... }`；
- `PcSettingsRuntimeStatusC` 扩展 XeSS-SR / XeSS-FG / XeLL / Anti-Lag 2 可用状态、不可用原因码、版本字符串与 `xefg_max_interpolated`，递增 `PC_SETTINGS_CABI_VER` 并以单测锁定 `snap_native` 与 `snap_platform` 两端结构体尺寸与偏移完全一致；
- `pc_gfx_settings_ui.rs`：
  - 超分模式支持 `原生 (TAA2)` / `AMD FSR 4/3.1` / `Intel XeSS 3` / `NVIDIA DLSS 4.5`；
  - 帧生成支持 `关` / `AMD FSR 帧生成` / `Intel XeSS 帧生成` / `NVIDIA DLSS 帧生成`，且帧生成倍率行同时服务于 `DLSS-G (2x–6x)` 与 `XeSS-FG (2x–4x, 按显卡能力上限裁剪)`；
  - 低延迟行面向全厂商统一开放（NVIDIA 显示 Reflex / Reflex+Boost；AMD 显示 AMD Anti-Lag 2；Intel 显示 Intel XeLL；选择 XeSS-FG 时在任意显卡上清晰提示自动由 Intel XeLL 接管）。

---

## 4. 验证计划
1. **离线门禁**：`cargo test`（含 XeSS / XeFG / XeLL / Anti-Lag 2 结构体布局、模式解析、互斥规则、UI 选项矩阵全单测）+ `bridge_guard.py --report --check-inventory`（0 新增桥标记）。
2. **WARP Debug Layer + GBV（隐藏桌面 `WinSta0\gta6-bench`）**：验证默认 OFF（0 DLL 加载）、`GTA6_UPSCALE_MODE=xess`（诚实不可用回退 TAA2）、`GTA6_FG_MODE=xefg_x2`（诚实不可用 0 假帧）、`GTA6_LOW_LATENCY=antilag2`（诚实不可用），均 `ExitCode=0`、`D3D12_DEBUG_SUMMARY: total=0`。
3. **RX 9070 真卡实测（隐藏桌面 + 队列 + 体检）**：
   - `GTA6_UPSCALE_MODE=xess`（Quality 67% & Native AA 100%，含 D3D12 Debug Layer 核验 `total=0` + 截图无花屏/鬼影）；
   - `GTA6_FG_MODE=xefg_x2`（含 D3D12 Debug Layer + 双口径 OSD `Nat -> Disp [XeFG x2]` + `xefgSwapChainGetLastPresentStatus framesPresented=2` + 零 UI 鬼影）；
   - `GTA6_LOW_LATENCY=antilag2`（单独 + 配合 `fsr3_fg` 验证 `IAmdExtAntiLagApi` 初始化 `S_OK` + 每帧 `Update` + `MarkEndOfFrameRendering` + `SetFrameGenFrameType` + OSD `AL2 On`）；
   - 热切测试（游戏内动态切换 `TAA2 ↔ FSR ↔ XeSS`、`OFF ↔ FSR FG ↔ XeFG`）与默认 1440p 1:1 非回归 + PSO 冷编检查（若有新增 PSO 键立即补入内置热集并重跑干净 Step 8 收口）。
