# 游戏内实时性能监控 OSD（`OSD.md`）

> 本文档说明 `snap` 游戏内实时性能监控 OSD（窄排版灵动深色半透风格，无 GPU 背景模糊开销，精简 / 标准 / 详细三档）的热键、环境变量、三档布局与指标口径、渲染实现、开销控制及已知限制。
> 实现位于 [`runtime/native/src/osd.rs`](../../runtime/native/src/osd.rs)、[`runtime/native/src/osd_ui.rs`](../../runtime/native/src/osd_ui.rs)、[`runtime/native/src/pc_settings.rs`](../../runtime/native/src/pc_settings.rs)、[`runtime/platform/src/pc_gfx_settings_ui.rs`](../../runtime/platform/src/pc_gfx_settings_ui.rs)、[`runtime/native/src/internal_shaders.rs`](../../runtime/native/src/internal_shaders.rs)、[`runtime/native/src/profile.rs`](../../runtime/native/src/profile.rs)、[`runtime/native/src/present.rs`](../../runtime/native/src/present.rs) 与 [`runtime/platform/src/pc_kbm.rs`](../../runtime/platform/src/pc_kbm.rs)。

---

## 1. 设计边界

- **默认关闭**：启动后处于关闭态，每帧 Present 路径仅执行 1 次 `OSD_STATE.load(Ordering::Relaxed)`；未开启时不创建任何 D3D12 资源、不启动采集线程、不插入 GPU 时间戳查询。
- **游戏内原生叠加（零额外模糊 Pass）**：直接绘制到游戏 SwapChain 后备缓冲，不新建独立窗口、不建系统托盘图标、不修改启动器（`SnapLauncher.exe`），也不拷贝后备缓冲做实时背景模糊。
- **窄排版、低横向占用**：固定锚定右上角，纵向流式排布，即使开启帧生成（`Nat → Disp`）与超分缩放路径，2560×1440 下横向宽度仍严格控制在屏幕宽度的 **8%–10%** 以内，且垂直方向完全位于右侧按键提示（`keybind_hud`）之上互不重叠。
- **纯原生实现**：零 Xbox 兼容桥特征（`bridge_guard` 桥特征标记增量 `0`），零运行期着色器编译（复用离线 SM 6.0 DXIL `VS_UI_COMPOSITE` / `PS_UI_COMPOSITE`），零外部字体版权或额外第三方依赖。
- **不改变既有基准口径**：OSD 仅作实时观感监控，不替代 `frame_times_3d.tsv` 或 `tools/bench/` 跑测脚本的测量与验收统计。

---

## 2. 热键、设置页与环境变量

| 开关 / 环境变量 | 默认值 | 说明 |
|---|---|---|
| 开/关热键 | **`F10`**（`VK_F10 = 0x79`） | 上升沿触发开/关切换（按住不连发），与游戏内设置页双向实时同步。 |
| 切档热键 | **`Shift+F10`** / **`Ctrl+F10`** | 游戏内实时循环切换三档：`精简 → 标准 → 详细 → 精简`（若当前为关闭态，则先以当前档位开启）。 |
| 游戏内设置页 | 显示 → 性能监视器 | 提供「性能监视器 (OSD)」（开/关）与「监视器视图」（`精简 / 标准 / 详细`），写入 `%LocalAppData%\Snap\settings.json`。 |
| `GTA6_OSD_HOTKEY` | `0x79` | 覆盖热键的虚拟键码（十六进制，带或不带 `0x` 前缀，有效范围 `0x01..0xFE`）。 |
| `GTA6_OSD_START` | 关闭（未设置或 `0`） | 设为 `1` / `true` / `on` 时启动即开启 OSD（用于自动化验证与截图）。 |
| `GTA6_OSD_MODE` | `standard` | 覆盖初始档位：`compact`（精简）/ `standard`（标准）/ `detailed`（详细）。 |
| `GTA6_OSD_LOG_SNAP` | 关闭 | 诊断开关：设为 `1` / `true` / `on` 时按 ~4 Hz 将 OSD 档位、坐标与字段汇总写入 `snap_native.log`（`[OSD_SNAP]`）。 |

### 输入拦截与日志

1. **Win32 消息层（`present.rs`）**：在 `WndProc` 中拦截 `WM_KEYDOWN` 与 `WM_SYSKEYDOWN`（Windows 下 `F10` 走系统键消息 `WM_SYSKEYDOWN`），仅当 `lparam` bit 30 为 `0`（首次按下上升沿）时执行：按住 `Shift`/`Ctrl` 时调用 `osd::cycle_mode`，否则调用 `osd::toggle_visible`；同时吞掉对应的 `WM_KEYUP` / `WM_SYSKEYUP`，避免激活 Win32 菜单栏。
2. **原生键鼠层（`pc_kbm.rs`）**：`KbmCollector::push_keyboard_packet` 在 Raw Input 入口吞掉 OSD 热键，不进入 RAGE `ioKeyboard` 或玩法动作；`snap_native.dll` 导出 `gta6_native_osd_toggle` 与 `gta6_native_osd_cycle_mode` 供自动化脚本触发。
3. **日志留痕**：开关与切档均在 `snap_native.log` 输出 `OSD: on (source=..., mode=..., hotkey=0x...)`、`OSD: mode=... (source=...)` 或 `OSD: off (...)`。

---

## 3. 三档窄排版布局与指标口径

OSD 按 **4 Hz**（每 `0.25 s`）刷新显示内容；帧生成开启时**强制显示双口径**（`原生 FPS → 显示 FPS` + `[FG4 x2]`/`[DLSSG x3]`/`[XeFG x2]` 徽章），`frame ms`、`1% low`、`0.1% low` 与 `>33.3ms` 严格基于原生真帧计算（符合 `AGENTS.md §4`）。

| 档位 | 逻辑尺寸（1080p `1.00×`） | 1440p 实绘尺寸（`1.205×`） | 1440p 占宽比 | 展示内容 |
|---|---|---|---|---|
| **精简 (`compact`)** | `166×46`（FG `186×46`） | `~214×70`（含 6px 外阴影） | **~8.4%** | 状态语义点、FPS（FG 时 `Nat → Disp` + 徽章）、帧耗时 ms、30s `1% Low`、`>33.3ms` 计数。 |
| **标准 (`standard`，默认)** | `194×182` | `~248×234`（含外阴影） | **~9.7%** | 精简档 + 16s 峰值保留实时帧时间波形（`16.7 / 33.3ms` 虚线 + 卡顿红点）+ 单列纵向 GPU（% / `busy ms` / 温度）、VRAM、CPU、RAM 进度条。 |
| **详细 (`detailed`)** | `212×232`（FG `212×245`） | `~270×310`（含外阴影） | **~10.5%** | 标准档 + 30s `0.1% Low` + Frame ms vs GPU Busy 双轨示波器与 GPU 占比 + GPU 温度/频率/功耗 + 本地/共享 VRAM + CPU/RAM 双联紧凑条 + 分行窄排版 `UPSC` / `RES` / `FG` + 底部低延迟与 `PSO` 现编徽章。 |

### 数据来源与统计口径

| 指标 | 统计窗口与公式 | 数据来源 |
|---|---|---|
| `FPS`、`frame ms` | `0.5 s`（`FPS_SMOOTH_WINDOW_SEC = 0.5`）滚动窗口算术平均帧耗时 $\overline{\Delta t}$，$\text{FPS} = 1000 / \overline{\Delta t}$。 | `present.rs` Present 侧单调 QPC 帧间隔（`exact_1f_ms`），与 `frame_times_3d.tsv` 同源。 |
| `1% low`、`0.1% low`、`>33.3ms` | `30.0 s`（`LOW1_WINDOW_SEC = 30.0`，环容量 `16,384` 帧）滚动窗口：最慢 $k_1 = \operatorname{clamp}(\lceil 0.01 n \rceil, 1, n)$ 与 $k_{0.1} = \operatorname{clamp}(\lceil 0.001 n \rceil, 1, k_1)$ 帧的算术平均耗时（`ms`），以及 `frame_ms > 33.3` 帧数。 | 同上 Present 侧 QPC 帧间隔。 |
| 实时波形（Sparkline） | `64` 格 × `0.25 s` = `16 s` 滚动历史；每格若出现 `>33.3 ms` 帧则保留峰值防止毛刺被平均抹平，否则取 `0.25 s` 均值；详细档叠加 GPU `busy ms` 第二轨。 | `OsdMetricsWindow` 4 Hz 采样环。 |
| `GPU %`、`busy ms` | `GPU %` 由 `pdh.dll` `\GPU Engine(*)\Utilization Percentage` 按适配器 LUID 聚合，并与只读厂商传感器（AMD ADL2 `ACT_GFX` / NVIDIA NVAPI `DynamicPstates`）取 `max` 抵消 Win11 HAGS 偏差；`busy ms` 取 `profile.rs` 硬件 D3D12 时间戳并集 `0.5 s` 均值。 | `pdh.dll` + AMD ADL2 / NVIDIA NVAPI（只读）+ `profile.rs` 硬件时间戳。 |
| `VRAM`（本地 + 共享） | `0.25 s` 后台查询 `LOCAL`（`CurrentUsage / Budget`）与 `NON_LOCAL` 共享显存（≥ `0.1 GB` 时详细档显示 `+x.xS`）。 | `IDXGIAdapter3::QueryVideoMemoryInfo`。 |
| `CPU %`、`RAM` | `0.25 s` 后台查询整机 CPU 繁忙占比与物理内存已用/总量。 | Win32 `GetSystemTimes` 与 `GlobalMemoryStatusEx`。 |
| `temp`、`clk`、`pwr` | 只读后台采样；不可用字段自动省略，不报错误。 | AMD：`atiadlxx.dll`（温度/频率/板卡功耗）；NVIDIA：`nvapi64.dll`（温度/核心频率/GPU 利用率；公开 NVAPI 无板卡功耗故省略）。 |
| `UPSC` / `RES` / `FG` / `LAT` / `PSO` | 详细档每 `0.25 s` 读取当前超分器与缩放路径、帧生成统计、低延迟状态（`REFLEX` / `AL2` / `XeLL`）及 `pipeline::fg_fresh_pso_total()` 前台现编计数。 | `fsr.rs`、`framegen.rs`、`streamline.rs`、`antilag2.rs`、`xess.rs`、`pipeline.rs`。 |

---

## 4. 视觉与渲染实现（`osd_ui.rs` + `osd.rs`）

- **灵动深色半透底板（无真实模糊开销）**：在纯 CPU `PremulCanvas`（预乘 `RGBA8`）中通过单次解析 SDF 绘制圆角深灰蓝半透渐变卡片、柔和外投影、顶部微弱反光高光与 `1 px` 亮边；不拷贝游戏画面、不执行背景模糊着色器。
- **零版权矢量字体**：`OsdTextEngine`（`thread_local!` 按缩放系数缓存，RAII 释放零 GDI 句柄泄漏）使用 Windows 系统自带矢量字库（数字大字 `Bahnschrift` → `Segoe UI`，等宽数值 `Consolas`，界面标签 `Segoe UI`），启动时经 `GetGlyphIndicesW` 校验字形覆盖（`→`/`·`/`°` 不支持时自动回退 ASCII，零豆腐块）。
- **亚线性分辨率缩放**：`s = (screen_h / 1080.0).powf(0.65).clamp(0.82, 1.75)`（1080p `1.00×`、1440p `1.205×`、4K `1.57×`），避免旧版 1440p 粗暴 `2×` 放大带来的巨大占位。
- **单次原生 D3D12 合成**：复用离线预编译的 `VS_UI_COMPOSITE` + `PS_UI_COMPOSITE`（点采样 1:1 像素对齐），4 Hz 仅在刷新帧经三缓冲 `UPLOAD` 缓冲上传一次，其余帧零 CPU 光栅化、零上传、零多余屏障，仅 1 次 `DrawInstanced(3, 1, 0, 0)`（GPU 耗时约 `0.005 ms`）；切档改变尺寸时旧纹理/上传缓冲延迟 4 帧安全退役。

---

## 5. 已知限制

1. **NVIDIA 板卡功耗与 Intel 温度/频率**：公开只读 NVAPI 不提供整卡功耗（`W`），Intel 显卡与 WARP 不加载私有传感器 SDK，不可用项均诚实省略。
2. **Windows 11 HAGS 下 PDH 计数器特性**：AMD（ADL2）与 NVIDIA（NVAPI）均已通过硬件利用率补偿；其他厂商仍可对照硬件时间戳 `busy ms` 与 `frame ms` 判断 GPU 负载。
3. **仅作实时观感监控**：不影响、也不替代 `frame_times_3d.tsv` 与自动化性能验收脚本的统计口径。
