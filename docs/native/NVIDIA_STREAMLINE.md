# NVIDIA DLSS / DLSS Frame Generation / Reflex 原生接入说明

> 原始贡献者与致谢：`ENiGMiST4X`（`Native-Game-S/doomsday#7`，`Co-authored-by: ENiGMiST4X <365728740+ENiGMiST4X@users.noreply.github.com>`）完成了原生 NVIDIA DLSS / DLAA / DLSS-G / Reflex 集成核心方案；本仓在此基础上按 [AGENTS.md](../../AGENTS.md) 进一步重构为**零桥、零 FFX 翻译、默认 3-OFF 零开销、按需惰性初始化、游戏原生「图形 → 超分」同页配置**。

## 1. 架构设计（零运行时桥 / 零 FFX 翻译）

1. **DLSS Super Resolution / DLAA 直连 RAGE 原生 `FSR` 类（零 FFX 结构翻译）**：
   - 通过 `tools/pe_relinker/src/dlss_native_patches.rs` 的 5 处构建期 EXE 补丁直接接入 RAGE 外部超分类（`0x028ef1d0..0x028f0668`）：
     1. `dlss_native_create_0x28ef22f` (`0x028ef22f`) → `gta6_native_dlss_try_create`：创建原生 DLSS 视口与上下文（直接由 `fsr_obj` 读写渲染/输出尺寸与抖动相位数）。
     2. `upscaler_destroy_ctx_0x28ef512` (`0x028ef512`) → `gta6_native_upscaler_destroy_ctx`：统一原生销毁路由（DLSS 直接清理，AMD FSR 透传 `gta6_native_fsr_destroy`）。
     3. `dlss_native_jitter_0x28ef5db` (`0x028ef5db`) → `gta6_native_dlss_try_jitter`：原生 Halton(2,3) 抖动序列。
     4. `dlss_native_dispatch_0x28eff80` (`0x028eff80`) → `gta6_native_dlss_try_dispatch`：在 RAGE 原生资源屏障（`color`/`depth`/`mvec` → `0x103`，`output` → `0x105`）完成之后、FFX 结构体拼装之前直接接管，直读 `sga::ImageView*`（含 mip 移位尺寸）、原生 `sga::Image*` 曝光（`[params+0x30]` → `0x102` `NON_PIXEL_SHADER_RESOURCE`）、原生 Direct CL（`0x04e34010`/`0x00188430`）与原生 Mip LOD 偏移（`0x013f44a0`），零 `FfxDispatchDescUpscaleView` / `d3d12_state_from_ffx` 翻译。
     5. `dlss_native_gpumem_0x28f061f` (`0x028f061f`) → `gta6_native_dlss_try_gpu_mem`：直接查询 `slDLSSGetState` 显存估算。
   - AMD FSR 路径（`gta6_native_fsr_{create,destroy,query,dispatch}`）100% 保持纯净，不混入任何 DLSS 分支。

2. **默认 3-OFF 零开销 + 按需惰性激活 + 完整退回原生 DXGI 交换链**：
   - 当启动时 DLSS、DLSS-G、Reflex 三项均为关闭（或非 NVIDIA GPU）时：
     - `streamline::boot()` 立即返回，**0 DLL 加载、0 `slInit`、0 `ID3D12CommandQueue` 代理、0 `IDXGISwapChain` 代理**。
     - `create_present_queue()` 返回 `None`，使用纯原生 `ID3D12CommandQueue`。
     - `create_swap_chain()` 返回 `None`，使用纯原生 `IDXGISwapChain4`。
   - 局内任一项开启时，`present.rs::switch_streamline_swap_chain()` 经 `slSetD3DDevice`（Streamline 官方手动接入路径）惰性加载 `sl.interposer.dll`（先校验 Authenticode 签名及 NVIDIA Corporation 主体）并切至 Streamline 交换链；全部关闭时，设置 Reflex Off、卸载 DLSS-G、清空资源标签并销毁代理交换链，完整退回纯原生 DXGI 交换链。
   - 仅当启动配置即请求 DLSS-G 且硬件/HAGS 就绪时，才在设备创建期通过 Streamline 代理设备创建 Present 队列（`sl.dlss_g.dll` 创建期可见性）；在原生路径中已彻底删除 PR #7 的 `BD-018`（常驻代理）与 `BD-019`（`MFG Unlocker` 未公开注册表覆写）。

3. **WDDM 2.7 HAGS 原生查询与运行期健壮性**：
   - 通过 `gdi32.dll` `D3DKMTOpenAdapterFromLuid` + `D3DKMTQueryAdapterInfo(KMTQAITYPE_WDDM_2_7_CAPS = 70)` 位 1（`HwSchEnabled`）在不加载任何 Streamline DLL 的前提下精确识别 HAGS 开关状态，未开启时返回 `Unavail::HagsDisabled (6)` 并在原生设置页明确提示。
   - `queue::note_render_submit(kind)` 仅追踪 Direct 队列（`kind == 0`），排除 Async Compute / Copy 队列干扰 Reflex `RenderSubmit` 标记。
   - `streamline::on_simulation_start()` 绑定在真实主线程同步点 `gta6_native_diag_main_sync`。
   - 暂停/菜单/读盘/淡入淡出/分辨率变化/设备重置/关闭时向 Streamline 下发 `ResourceTag::null` 清空滞留输入标签；帧生成关闭或退出阶段禁止 `evaluate_dlss` 锁死 `DLSS_FAILED`；`drain_swap_chain` 同步等待 `DLSSGState::inputsProcessingCompletionFence`；DLSS-G 严格校验 `bIsVsyncSupportAvailable` 并拒绝半刷新率 VSync=2。
   - 全部热路径（`try_evaluate_dlss`、`configure_generation`、`clear_dlssg_tags_on_token`）使用栈上定长数组，零每帧堆分配。

## 2. 游戏原生设置页（`图形 → 超分`，与 AMD FSR 同页）

- `runtime/platform/src/pc_gfx_settings_ui.rs` 与 `runtime/native/src/pc_settings.rs`（`PC_SETTINGS_CABI_VER = 4`，`PcSettingsRuntimeStatusC` 92 字节）将 NVIDIA 选项直接整合至原版「图形 → 超分」子组：
  - **非 NVIDIA GPU（AMD / Intel）**：严格保持原有 **5 行**（超分方式 / 渲染比例 / 锐度 / 帧生成 / 垂直同步），不暴露任何 NVIDIA 专属选项。
  - **NVIDIA GPU**：在同一「超分」子组内扩展为 **8 行**（超分方式含 `NVIDIA DLSS / DLAA`、DLSS 预设 `自动 / K / J / M / L / E / D`、渲染比例、锐度、帧生成含 `NVIDIA DLSS-G`、帧生成倍率 `2x..max`、NVIDIA Reflex `关闭 / 开启 / 开启+增强`、垂直同步），完整复用原生 EFIGS 英文 ASCII + 简体中文双语体系与显存预算估算。
- 未新增独立启动器 Runtime 标签页，未包含 `MFG Unlocker`。

## 3. 官方 NVIDIA Streamline SDK v2.14.16 运行时 DLL 与分发说明

运行时位于 `<exe_dir>\streamline\`（支持环境变量 `GTA6_STREAMLINE_DIR` 覆盖），仅在首次启用 DLSS / DLSS-G / Reflex 且校验 Authenticode（Subject CN 含 `NVIDIA Corporation`）通过后按需加载：

| 文件名 | FileVersion | 字节数 | SHA-256 |
|---|---|---:|---|
| `sl.interposer.dll` | `2.14.16.0` | 652,928 | `B1D7395AEBD7B9722841D64DCF7433680020B6A8E421F851C16D5BA0C2182EDF` |
| `sl.common.dll` | `2.14.16.0` | 843,904 | `38EEA3B4209AFC455636EA372B5933D65FCC13BECEC6C84D101DCFC4D8648F75` |
| `sl.dlss.dll` | `2.14.16.0` | 422,016 | `18871EEA87C90345DA97D8109FAA81EA7D5840E8D99B51B55B0E46CFA177F84E` |
| `sl.dlss_g.dll` | `2.14.16.0` | 637,056 | `3ED9538DF724993BEA8A050195A6A78B9C8C8A566D5B05ADE477AAB3C390E90F` |
| `sl.pcl.dll` | `2.14.16.0` | 360,064 | `5698C38E722318681F215C9FE68E45B9BEDD51378ACC699D8EEE26E961E57770` |
| `sl.reflex.dll` | `2.14.16.0` | 388,736 | `443577E869352436FF7EC8F4D9C90418D3E95368436CE219261E0F4F07A38122` |
| `nvngx_dlss.dll` | `310.9.16.0` | 58,956,912 | `D00B5B0AB29C3CA101B70C3A5ECB3A01B7EF33766A3383A28A18623083E6123E` |
| `nvngx_dlssg.dll` | `310.9.16.0` | 7,506,544 | `8D59D49B36410DD6B62FEF2503A5871D347415BD85D943FA0848563A95DD50C7` |

- **再分发许可核对与随包内置方案**：
  - 随仓维护于 `redist/streamline/`（8 个未修改官方签名生产 DLL + 4 份原文许可/声明：`LICENSE_MIT.txt`、`nvngx_dlss.license.txt`、`reflex.license.txt`、`3rd-party-licenses.txt`，不含 `sl.nvperf.dll`），经 `scripts/package_playtest.ps1` 打包至发布包 `assets/streamline/`，由 `scripts/publish_update.ps1` 逐项校验完整性，并在启动器 `SyncRuntimeDllsStatic` 按 SHA-256 自动同步至用户输出目录 `<output>\assets\streamline\`（兼容既有旧版启动器自动更新白名单 `assets/*`，未新增启动器标签页）。
  - 体积开销：原始 `66.54 MiB`（`69,768,160 B`），ZIP Deflate 压缩后仅增加 **`34.53 MiB`**（小于已内置的 `redist/ffx/`）。
  - 许可条款逐项核对（原文均随包附带于 `assets/streamline/` 并在 `THIRD_PARTY_NOTICES.txt` Part C / Part D 声明）：
    1. **MIT（Streamline 框架与插件）**：`sl.interposer.dll`、`sl.common.dll`、`sl.dlss.dll`、`sl.pcl.dll`、`sl.reflex.dll` 的 Streamline 框架层及 `runtime/native/src/streamline.rs` 手写 ABI 结构体均按 `LICENSE_MIT.txt` + `3rd-party-licenses.txt` 随包保留声明即可自由二进制再分发。
    2. **NVIDIA RTX SDKs License + RTX Supplement（v. 2024-03-14，`nvngx_dlss.license.txt`）**：覆盖 `nvngx_dlss.dll`、`nvngx_dlssg.dll`、`sl.dlss_g.dll`。§1(c) 与 §2(a) 明确允许以未修改的目标码形式内置于具有实质附加功能的应用程序中随包再分发，前提为：仅在受支持的 NVIDIA GPU 上运行（`vendor_id == 0x10DE`，已在代码强制执行）、不得作为独立产品拆包再分发（§4(b)）、不得修改或绕过限制（`MFG Unlocker` 已彻底删除）、不得与 Copyleft 许可混合传染（§4(e)，运行时与启动器均为闭源专有，独立离线 GPL-3.0 `tools/shader_compiler.exe` 从不链接或加载 Streamline）、不得暗示 NVIDIA 赞助/背书（§4(c)）或未经书面许可使用 NVIDIA 图形商标 Logo（Supplement §7.2(c)）。仅面向**商业发行**时才须按 Supplement §4 在发行前向 `https://developer.nvidia.com/sw-notification` 提交软件通知（非商业测试包不触发；此外上述专有二进制仅随闭源发布包与私有仓 `redist/` 分发，不得提交至公开开源仓库）。
    3. **NVIDIA Reflex Low Latency SDK Supplement（v. 2020-12-09，`reflex.license.txt`）**：覆盖 `sl.reflex.dll` 中的 Reflex 组件；§1.1(iii) / §1.2 允许随应用程序二进制再分发，要求仅限 NVIDIA GPU、保留版权许可并按 Supplement §3.1 在界面保留 `"NVIDIA Reflex"` 归属文案（已在原生设置页与 OSD 满足），无预发行通知要求。
  - 若文件被用户手动删除，游戏仍会在所有硬件上平稳回退至原生 TAA2 / AMD FSR，不崩溃并在设置页诚实提示缺失状态。

## 4. 实测验证记录（2026-12-29，隐藏桌面 `WinSta0\gta6-bench`）

- **单测与门禁**：`cargo test --release --offline --locked -p gta6_native -p gta6_platform -p pe_relinker` 全部通过（`181 + 131 + 46 = 358 passed / 0 failed`）；`bridge_guard.py --check-inventory` 退出码 `0`（`4B 418 / 5B 1513`），桥特征标记总数维持 `5`（仅既有 `DepthUavBlitter: 5`，0 新增桥特征，0 新增 `BD-*`）。
- **WARP Wave32 75 s Debug + GBV**：`ExitCode=0`，`D3D12_DEBUG_SUMMARY: total=0 distinct_ids=0`，`[Streamline]` 行数 `0`。
- **AMD Radeon RX 9070（1440p 1:1 `city_1209` 30 s + 设置页 + AMD FSR 4 & FSR FG 非回归）**：
  - 原生「画质 → 超分辨率与帧生成」严格保持 5 行（无 NVIDIA 行），识别 `AMD FSR 4 (4.1.2)` 与 `AMD FSR 4 帧生成 (4.0.2)`。
  - 反序配对 A/B（3-OFF 对比 `694d19d` 原版）：`694d19d` `avg=16.38 ms/f (61.07 fps) / med=16.11 ms` vs `feat/dlss-native (3-OFF)` `avg=16.64 ms/f (60.09 fps) / med=16.15 ms`（中位差 `+0.04 ms/f`，`cold_compile=0`，`fg_fresh_pso=0`，`[Streamline]` 行数 `0`）。
  - AMD FSR 75% + FSR FG 非回归：`fg_generated_frames=1970`，`fg_dispatch_ms=0.328`，`first_err=0`，`[Streamline]` 行数 `0`。
- **NVIDIA GeForce RTX 4060 Ti 16 GB（Wave32，驱动 560.94，Windows 10 22H2，HAGS 关闭未重启）**：
  - 3-OFF 热基线（8 个 Streamline DLL 在场）：`rc=0`，`[Streamline]` 行数 `0`，`avg=37.39 ms/f (26.74 fps)`，`med=37.17 ms`，`d3d12_errors=0`。
  - 原生「画质 → 超分辨率与帧生成」8 行截图确认含 `DLSS 预设`、`帧生成倍数`、`NVIDIA Reflex 低延迟`，并如实提示 `NVIDIA DLSS 帧生成不可用原因：需要开启 Windows 硬件加速 GPU 计划 (HAGS) 并重启系统`。
  - DLSS Quality 67% (`1706×960 → 2560×1440`) + Preset K + Reflex On（30 s）：`dlss_ok=1873 / dlss_err=0`，`reflex_sleeps=2276`，`avg=32.81 ms/f (30.48 fps)`（无 Reflex 睡眠趟 `avg=28.95 ms/f / 34.54 fps`），`d3d12_errors=0`，`magenta=0`。
  - DLAA 100% (`2560×1440`) + Preset K + Reflex Boost + 真卡 D3D12 Debug Layer：`dlss_ok=976 / dlss_err=0`，`reflex_sleeps=1453`，`D3D12_DEBUG_SUMMARY: total=0 distinct_ids=0`，`magenta=0`。
  - 局内热关全停恢复（DLSS + Reflex On → 原生 TAA2 + Reflex Off）：`dlss_ok=1354 / dlss_err=0`，完整输出 `[Streamline] all NVIDIA features OFF -> deactivated; restoring pure native DXGI swapchain (0 overhead)` 并重建纯原生 `IDXGISwapChain4`，退出汇总 `active=false`。
  - **未实测项**：因 `nvgpu` 当前 HAGS 为关且规则禁止擅自重启测试机，DLSS-G 实际插帧跑测（需 HAGS 开启的 RTX 40/50）留待开启 HAGS 后补测。

