# NVIDIA DLSS、DLSS 帧生成与 Reflex（`NVIDIA_STREAMLINE.md`）

> 状态：用户已在一台 RTX 机器（4K）上确认 DLSS 75%（2880×1620→3840×2160）与 DLSS 帧生成 x2 可运行：OSD 截图 `Nat 42 (23.6ms) -> Disp 85`（当时的 `Disp` 为原生帧率 × 2 的推算值）。用户随后在 RTX 4090 / Ryzen 9 9950X3D / 32 GB 内存上实测本功能，反馈全部正常，**包括 MFG Unlocker**（口述，无日志与帧耗时数据；范围见 §5）；RTX 4090 上收到帧生成 / Reflex 开启时切换画质预设崩溃的反馈，首个候选修复无效，用户确认第二版修复可用（见 [`OPEN_ISSUES.md`](OPEN_ISSUES.md) 末节）。真卡清单见 §6。

## 1. 功能与开关

全部默认关闭；默认画质（原生 1:1 TAA2）与默认呈现路径不变。未放入 NVIDIA DLL、或非 N 卡时，不加载任何 NVIDIA DLL，走原生交换链。

| 功能 | 设置页（图形 → 超分） | `settings.json` | 环境变量 |
|---|---|---|---|
| DLSS 超分（渲染比例 100% 时为 DLAA） | 超分模式 → NVIDIA DLSS / DLAA | `upscaling.mode = "dlss"` | `GTA6_UPSCALE_MODE=dlss` |
| DLSS 预设（默认 / J / K / L / M） | DLSS 预设 | `nvidia.dlss_preset = "k"` | `GTA6_DLSS_PRESET=k` |
| DLSS 帧生成 x2 ～ x6 | 帧生成 → NVIDIA DLSS，倍数在其下的“帧生成倍数”（FG Multiplier） | `frame_generation.mode = "dlssg_x2"`（… `_x6`） | `GTA6_FG_MODE=dlssg_x2` |
| MFG Unlocker（第三方，需重启） | MFG Unlocker（第三方） | `nvidia.mfg_unlocker = true` | `GTA6_MFG_UNLOCKER=1` |
| Reflex | NVIDIA Reflex 低延迟 | `nvidia.reflex = "on"` / `"boost"` | `GTA6_REFLEX=on` / `boost` |

- 预设同时用于所有质量档与 DLAA，应用后下一帧由 SDK 重建 DLSS 并重置历史。只提供官方头文件仍列为可用的 J / K / L / M；“默认”由 NVIDIA 按档位选择。非默认时 OSD 显示为 `DLSS-K`。
- DLSS、DLSS 帧生成、Reflex 与预设在设置页应用后**即时生效，无需重启**。前提是启动游戏时 DLL 已在 `streamline\` 中：只要是 N 卡且文件齐全，启动时就建立 Streamline 会话（即使三项全关）。
- 开关 DLSS 帧生成会重建一次交换链，画面可能短暂停顿或黑一下；各倍数之间切换不重建。
- DLSS 帧生成会自动开启 Reflex；选中期间菜单只提供“开启 / 开启 + 增强”，离开后恢复之前的 Reflex 设置。曾试过允许关闭：用户在 RTX 真卡上反馈，设为关闭后 Reflex 仍会恢复开启（SDK 头文件亦要求开启），故撤回。x3 及以上受驱动上报的 `numFramesToGenerateMax` 限制，超出时降到该上限；菜单只列出上限以内的倍数。
- DLSS 帧生成与 AMD FSR 帧生成互斥，但可即时互换：选 FSR 帧生成时先卸载 DLSS 帧生成插件。FSR 超分不受影响。

## 2. 需要的文件

仓库与发行包**不含** NVIDIA DLL。两种放入方式：

- **启动器“运行库”页（推荐）**：点“下载并安装”，从 NVIDIA 官方 GitHub 发布页下载 Streamline 2.14.16，从作者的 GitHub 发布页下载 MFG Unlocker 1.8.2，只把下列 DLL 放入输出目录的 `assets\streamline` 与 `assets\mfg`。URL、大小与 SHA-256 固定在 `tools/installer/LauncherRuntimes.cs`；校验失败、取消或文件被占用时保留原有 DLL。每次打开该页都会校验已安装的 DLL：正常显示“CRC 正常（SHA-256）”；缺失或不符（损坏或版本不同）时列出文件名，按钮变为“重新安装”。下载与解压只使用 `assets\.runtime_tmp_*`，成功、失败、取消或关闭窗口后都删除；若启动器被强行结束，下次启动时删除。
- **手动**：按下文放置。

手动放置时，从 NVIDIA 官方 [Streamline Releases](https://github.com/NVIDIA-RTX/Streamline/releases) 取 `bin/x64` 的**正式签名版**（不是 `development` 目录），接口按 2.14.x 头文件编写。放入游戏 EXE 同级的 `streamline\`：

| 功能 | 文件 |
|---|---|
| 公共 | `sl.interposer.dll`、`sl.common.dll`、`sl.pcl.dll` |
| DLSS | `sl.dlss.dll`、`nvngx_dlss.dll` |
| Reflex | `sl.reflex.dll` |
| DLSS 帧生成 | `sl.dlss_g.dll`、`nvngx_dlssg.dll`，以及 `sl.reflex.dll` |

搜索顺序：`build\streamline`、`build`、`<EXE 目录>\streamline`、`<EXE 目录>`。`GTA6_STREAMLINE_DIR` 可指定目录，设为 `none` 则禁用。`sl.interposer.dll` 加载前校验 Authenticode 签名及签名者；关闭 OTA 更新。

**许可**：Streamline 头文件与源码为 MIT；`nvngx_*.dll` 为 NVIDIA 专有许可。本仓库为 GPL-3.0，因此不随包分发，公开分发前须另行核实许可。

硬件要求：DLSS 需 GeForce RTX；DLSS 帧生成（不使用下述 MFG Unlocker 时）需 RTX 40 系及以上、Windows 10 20H1+ 并开启“硬件加速 GPU 计划”；多帧生成视显卡而定。是否可用以 `slIsFeatureSupported` 返回为准，不满足时保持原生路径并在设置页写明原因。

### 可选：第三方 MFG Unlocker

[MFG-Unlocker](https://github.com/dashdogy/MFG-Unlocker)（MIT，内含 Intel XeSS 数据）按其作者说明，可在 RTX 40、RTX 30 和 RTX 20 系列显卡上解锁 DLSS 多帧生成，固定倍数最高 6x。它**不是** NVIDIA 或本项目的组件，仓库与发行包不含该文件。

- 由启动器“运行库”页下载，或用户自行将 `MFGUnlocker.dll` 放入游戏 `assets\mfg\`（即 EXE 同级的 `mfg\`，与 NVIDIA DLL 分开），**保持原名**；不要再按其说明改名为 `version.dll` 等放在 EXE 旁，否则会重复加载。
- 设置默认关闭；N 卡且 Streamline 与该文件齐全时可开启，不要求 DLSS 帧生成已可用（RTX 30 / 20 要在它加载后才会上报支持，此路径未在真卡上验证）。开启后**下次启动**才在 `sl.interposer.dll` 之前加载；它会把自己固定在进程内，因此关闭也要重启。日志记录路径与结果。
- 它在内存中修改 NVIDIA 代码，不做签名校验；游戏因此无法启动时，删除 `assets\mfg` 文件夹即可。登记为 **BD-019**，不属于本项目的验收范围。
- 倍数上限仍取驱动上报值；它自带的菜单（默认 Backspace）改动的倍数不会回写本游戏设置。

## 3. 架构与取舍

代码在 `runtime/native/src/streamline.rs`，采用 Streamline **手动挂接**：不替换系统 DLL、不装 hook，引擎持有的设备与队列仍是原生对象。

- **必要例外**：DLSS 帧生成必须经手 `CreateCommandQueue` 与交换链的 `Present` / `GetBuffer` / `ResizeBuffers`。因此会话存在时（N 卡且用户放入了 DLL），Direct 队列与交换链经 Streamline 代理创建；引擎使用由 `slGetNativeInterface` 取回的原生队列。登记为 [`BRIDGE_DEBT.md`](BRIDGE_DEBT.md) **BD-018**。
- **即时开关 DLSS 帧生成**：`slInit` 时未请求的功能以后无法加载，故启动时一并请求；创建 Direct 队列后，若未选中就用 `slSetFeatureLoaded` 卸载，避免其关闭状态下的离屏渲染、额外拷贝与队列同步。之后选中或取消时，在呈现线程的帧边界按 SDK 指南 §18 执行：排空 GPU → 释放后备缓冲与交换链 → 加载 / 卸载插件 → 以相同参数重建交换链。最小化时推迟到恢复后。加载失败或带插件建交换链失败：停用 DLSS 帧生成并写日志；卸载失败：保持加载但关闭，不反复重试。
- **DLSS 超分**占用 RAGE 自带的外部超分槽（`mode 7`，与 FSR 相同），引擎的抖动、负 LOD 偏移、历史重置沿用。FSR 与 DLSS 互换时先退回 TAA2，让引擎销毁旧上下文再重建。
- **每帧数据**：`on_upscaler_dispatch` 从 RAGE 读取相机、深度、运动矢量，每帧调用一次 `slSetConstants`。
- **UI**：帧生成另需一张交换链尺寸的 UI 层，用现有 UI 合成 PSO 多画一次，**未新增 PSO**，无需扩充预热清单。
- **Reflex**：睡眠点在键鼠采样之前（`gta6_pc_kb_update`）。启用后帧率上限由 Reflex 执行，原呈现限帧器让位。
- 暂停、黑场时停止生成；镜头切换仅置 `reset`。

## 4. 指标口径

生成帧只用于 OSD 与退出汇总，**不计入** `frame_times_3d.tsv`、`PRESENT_FRAME_COUNT`、`WORLD_FRAME_COUNT` 与看门狗。DLSS 帧生成时 OSD 只显示 `slDLSSGGetState` 上报的数据：`Disp` 为约 0.5 秒窗口内驱动计数的实际显示帧率，`FG` 行为累计生成帧数、每个原生帧平均显示帧数与状态码；驱动不提供生成耗时与节奏误差，故不显示。Reflex 启用时详细模式另有 `REFLEX` 行（`On` / `On+Boost`），取 `slReflexSetOptions` 已接受的模式（含 DLSS 帧生成自动开启的情况），关闭时不显示。`AGENTS.md` §4 的验收仍以关闭超分与帧生成的原生帧为准。

## 5. 已做的验证（2026-12-28）

- Streamline 2.14.16 官方头文件编译出的结构体大小、偏移、枚举值与 Rust 侧一致。
- `gta6_native`（Wine，windows-gnu，合入 0.1.2 后）：170 项中 158 通过、12 失败；接入前同环境失败的是**同样 12 项**。
- `gta6_platform`（同上）：129 项中 126 通过、3 失败（NTFS junction、WMA 解码 MFT、依赖中文系统区域的 `test_ctext_dynamic_hashes_and_capture_text`）；未含本功能的 0.1.2 原版在同环境失败的是**同样 3 项**。
- 真卡（用户口述，RTX 4090 / Ryzen 9 9950X3D / 32 GB 内存；DLL 由用户在本机以 `x86_64-pc-windows-msvc` 工具链发布构建）：DLSS、DLSS 帧生成、Reflex、MFG Unlocker、启动器“运行库”页与切换画质预设均正常。未附日志，也未逐条对应 §6 清单，§6 中需核对日志或测量的项目仍待完成。
- 未做：MSVC 下的单元测试、WARP、3D 稳态帧耗时（含会话空载开销）、其他型号 N 卡（含 RTX 30 / 20 上的 MFG Unlocker）。

## 6. 真卡验收清单

按 `AGENTS.md` §6 执行，每趟只答一个问题：

1. 三项全关：无 DLL 时日志无 `[Streamline]` 会话；有 DLL 时日志有 `DLSS-G plugin unloaded` 与 `DLSS-G loaded=false`，且帧耗时与无 DLL 时一致（会话空载开销未测）。
2. 仅 Reflex：用 NVIDIA 的 Reflex 测试工具核对标记顺序与帧号配对。
3. DLAA：静止与平移镜头无抖动、拖影（核对抖动与运动矢量符号）。
4. DLSS 质量档：FSR ↔ DLSS ↔ TAA2 在菜单内反复切换，无崩溃。
5. DLSS 帧生成 x2：HUD 稳定、镜头切换无残影、暂停正常、改分辨率 / 全屏后恢复。
6. 即时开关：三项全关启动，进 3D 后依次开 Reflex、DLSS、DLSS 帧生成，再关闭、换 FSR 帧生成、换回，反复多次；核对日志的加载 / 卸载 / 建链记录、OSD `FG` 行与显存无持续增长。
7. x3 及以上（若显卡支持）与帧率上限的叠加效果。
8. DLSS 预设：3D 内依次切换默认 / J / K / L / M，核对日志 `preset=`、画面差异与显存无持续增长。
9. MFG Unlocker（RTX 40）：开启并重启后，日志有加载成功记录，先选 x2，再核对菜单是否出现更高倍数，以及 OSD `FG` 行的每原生帧显示帧数；关闭并重启后不再加载。
