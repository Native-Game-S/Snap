# 游戏内实时性能监控 OSD（`OSD.md`）

> 本文档说明 `doomsday` 游戏内实时性能监控 OSD（MSI Afterburner / RTSS 风格）的热键、环境变量、各项指标口径、字体与渲染实现、开销实测及已知限制。
> 实现位于 [`runtime/native/src/osd.rs`](../../runtime/native/src/osd.rs)、[`runtime/native/src/osd_font.rs`](../../runtime/native/src/osd_font.rs)、[`runtime/native/src/internal_shaders.rs`](../../runtime/native/src/internal_shaders.rs)、[`runtime/native/src/profile.rs`](../../runtime/native/src/profile.rs)、[`runtime/native/src/present.rs`](../../runtime/native/src/present.rs)、[`runtime/platform/src/pc_input.rs`](../../runtime/platform/src/pc_input.rs) 与 [`runtime/platform/src/pc_kbm.rs`](../../runtime/platform/src/pc_kbm.rs)。

---

## 1. 设计边界

- **默认关闭**：启动后处于关闭态，每帧 Present 路径仅执行 1 次 `OSD_STATE.load(Ordering::Relaxed)`；未开启时不创建任何 D3D12 资源、不启动采集线程、不插入 GPU 时间戳查询。
- **游戏内原生叠加**：直接绘制到游戏 SwapChain 后备缓冲，不新建独立窗口、不建系统托盘图标、不加设置界面、不修改启动器（`doomsday启动器.exe`）。
- **纯原生实现**：零 Xbox 兼容桥特征（`bridge_guard` 桥特征标记增量 `0`），零运行期着色器编译（离线 SM 6.0 DXIL），零外部字体版权或额外第三方依赖。
- **不改变既有基准口径**：OSD 仅作实时观感监控，不替代 `frame_times_3d.tsv` 或 `tools/bench/` 跑测脚本的测量与验收统计。

---

## 2. 热键与环境变量

| 开关 / 环境变量 | 默认值 | 说明 |
|---|---|---|
| 默认热键 | **`F10`**（`VK_F10 = 0x79`） | 上升沿触发开/关切换（按住不连发）。 |
| `GTA6_OSD_HOTKEY` | `0x79` | 覆盖切换热键的虚拟键码（十六进制，带或不带 `0x` 前缀，有效范围 `0x01..0xFE`，例如 `7A` / `0x7A` 为 `F11`）。 |
| `GTA6_OSD_START` | 关闭（未设置或 `0`） | 设为 `1` / `true` / `on` 时启动即开启 OSD（用于自动化验证与截图）。 |
| `GTA6_OSD_LOG_SNAP` | 关闭 | 诊断开关：设为 `1` / `true` / `on` 时按 ~4 Hz 将 OSD 当前各字段数值记录到 `doomsday_native.log`（`[OSD_SNAP]`）。 |

### 输入拦截与日志

1. **Win32 消息层（`present.rs`）**：在 `WndProc` 中拦截 `WM_KEYDOWN` 与 `WM_SYSKEYDOWN`（Windows 下 `F10` 走系统键消息 `WM_SYSKEYDOWN`），仅当 `lparam` bit 30 为 `0`（首次按下上升沿）时切换状态；同时吞掉对应的 `WM_KEYUP` / `WM_SYSKEYUP`，避免 `F10` 透传给 `DefWindowProcA` 激活 Win32 菜单栏导致画面暂停。
2. **原生键鼠层（`pc_kbm.rs`）**：`KbmCollector::push_keyboard_packet` 在 Raw Input 入口吞掉 OSD 热键，不进入 RAGE `ioKeyboard` 或玩法动作；`GTA6_KBM_TEST_SCRIPT`（隔离桌面诊断脚本）已支持 `F1..F12`，脚本触发 OSD 热键时通过 `doomsday_native.dll` 导出 `gta6_native_osd_toggle` 切换并同样从游戏输入中吞掉。
3. **日志留痕**：每次开关切换均在 `doomsday_native.log` 输出一行 `OSD: on (source=..., hotkey=0x...)` 或 `OSD: off (source=..., hotkey=0x...)`。

---

## 3. 指标定义、统计窗口与数据来源

OSD 固定显示在屏幕右上角，等宽 ASCII 文本配半透明深色底框，标签为橙色、数值为白色，按 **4 Hz**（每 `0.25 s`）刷新显示内容：

```text
FPS     52  frame  19.2 ms
1% low  26.6 ms  >33.3ms   0
GPU   100%  busy   17.4 ms
VRAM   8.3/15.1 GB
CPU    23%  RAM 28.5/47.2 GB
GPU   temp 63C  clk 3080MHz  pwr 252W
```

| 行号 | 指标 | 统计窗口与公式 | 数据来源 |
|---|---|---|---|
| 第 1 行 | `FPS`、`frame ms` | `0.5 s`（`FPS_SMOOTH_WINDOW_SEC = 0.5`）滚动窗口算术平均帧耗时 $\overline{\Delta t}$，$\text{FPS} = 1000 / \overline{\Delta t}$。 | `present.rs` Present 侧单调 QPC 帧间隔（`exact_1f_ms`），与 `frame_times_3d.tsv` 同源。 |
| 第 2 行 | `1% low`、`>33.3ms` | `30.0 s`（`LOW1_WINDOW_SEC = 30.0`，环容量 `16,384` 帧；开启不足 30 s 时按已有全部样本计算）滚动窗口：`1% low` 为最慢 $k = \operatorname{clamp}(\lceil 0.01 \cdot n \rceil, 1, n)$ 帧的算术平均耗时（`ms`）；`>33.3ms` 为同一窗口内 `frame_ms > 33.3` 的帧数。 | 同上 Present 侧 QPC 帧间隔。 |
| 第 3 行 | `GPU %` | 约 `0.25 s` 后台采样；汇总各 GPU 引擎后取最大引擎利用率，范围为 `0–100%`。 | 动态加载 `pdh.dll` 订阅 `\GPU Engine(*)\Utilization Percentage`，按当前 D3D12 适配器 LUID（`luid_0xHIGH_0xLOW`）匹配（无 LUID 匹配时回退按当前 PID 匹配，适配 WARP）。在 Windows 11 HAGS 下 AMD RDNA4（RX 9070）的 PDH 3D/Compute 引擎可能返回 `0%`，因此当 AMD ADL2 可用时同步读取 `ACT_GFX`（`sensor[19]`）并取 `max(pdh, adl_act_gfx)`。 |
| 第 3 行 | `busy ms` | `0.5 s` 滚动窗口平均单帧 GPU 忙碌时长（`ms`）。 | `profile.rs` 硬件 D3D12 `ID3D12QueryHeap(TIMESTAMP)`：OSD 开启时懒分配 8 帧环 × `2,048` 槽/帧（支持单帧至多 `1,024` 条 Direct + Compute CL，读回缓冲共 `128 KB`），每条 CL 自包含 `EndQuery` + `ResolveQueryData`，GPU 完成后按时间区间并集（`merge_union_ns`）合并；若 `GTA6_PROFILE` 已开启，直接复用完整分析器的全局 GPU 并集结果，零重复查询。 |
| 第 4 行 | `VRAM` | 约 `0.25 s` 后台采样，保留 1 位小数（按 GiB = $1024^3$ 字节换算，界面简写为 `GB`）。 | 当前 `IDXGIAdapter3::QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL)` 返回的 `CurrentUsage / Budget`。 |
| 第 5 行 | `CPU %`、`RAM` | `CPU %` 为两次后台采样间隔的整机 CPU 繁忙占比；`RAM` 为 `(TotalPhys - AvailPhys) / TotalPhys`（按 GiB 保留 1 位小数）。 | Win32 `GetSystemTimes` 差值与 `GlobalMemoryStatusEx`。 |
| 第 6 行（可选） | `temp`、`clk`、`pwr` | 约 `0.25 s` 后台只读采样；不可用时整行省略，不打印告警或错误。 | 动态加载 `atiadlxx.dll`，调用 `ADL2_Main_Control_Create` → `ADL2_Adapter_AdapterInfoX2_Get` → `ADL2_New_QueryPMLogData_Get`，读取 `TEMP_EDGE`（`sensor[8]`，°C）、`CLK_GFXCLK`（`sensor[1]`，MHz）、`BOARD_POWER`（按优先级 `sensor[73] / 58 / 38`，W）。 |

---

## 4. 字体、着色器与渲染实现

- **内嵌字库来源**：[`runtime/native/src/osd_font.rs`](../../runtime/native/src/osd_font.rs) 内嵌仓库原创 `8×16` 单色 ASCII 位图字库（`0x20..=0x7E` 共 95 个可打印字形，CC0 / Public Domain，零外部字体版权）。运行时打包为 `128×128 R8_UNORM` 纹理图集（16×8 网格；0 号格填 `0xFF` 用作半透明深色底框，1..=95 号格对应 ASCII）。
- **离线预编译着色器**：`VS_OSD`（`3,416 B`）与 `PS_OSD`（`3,936 B`）由 Windows SDK `dxc.exe`（SM 6.0，`vs_6_0` / `ps_6_0`）离线预编译并嵌入 [`runtime/native/src/internal_shaders.rs`](../../runtime/native/src/internal_shaders.rs)，运行期零着色器编译。
- **懒初始化与无多余屏障**：
  - 首次开启 OSD 时创建 RootSignature、按交换链 `DXGI_FORMAT` 缓存的 PSO、`128×128 R8_UNORM` 图集（初始状态 `COMMON`，首帧经 `COMMON → COPY_DEST → PIXEL_SHADER_RESOURCE` 上传一次）及三缓冲持久映射上传顶点缓冲（每槽 `192 KB`，上限 `1,024` 四边形 / `6,144` 顶点）。
  - 绘制挂接在 `present.rs` 交换链后备缓冲已处于 `RENDER_TARGET` 状态、最终 `RENDER_TARGET → PRESENT` 屏障之前；常规路径（`ui_comp` 已执行）零额外资源屏障；窗口 `ResizeBuffers` 后自动刷新后备缓冲 RTV。
  - 文本与网格每 `0.25 s`（4 Hz）重建一次，中间帧通过槽位代号缓存直接复用既有顶点缓冲。
- **缩放与 HDR 适配**：
  - 分辨率 `< 1440p`（如 `1920×1080`）使用 `1×` 整数像素缩放；`≥ 1440p`（宽 ≥ 2560 或高 ≥ 1440，如 `2560×1440`、`3840×2160`）使用 `2×` 整数像素缩放，固定距右上角 `16 px`。
  - PSO 按后备缓冲格式自适应创建，支持 SDR（`R8G8B8A8_UNORM` / `B8G8R8A8_UNORM` / `R10G10B10A2_UNORM`）与 HDR scRGB（`R16G16B16A16_FLOAT`，按 sRGB→线性转换并乘 `2.5` 纸白系数避免过暗）。

---

## 5. 生命周期与开销实测

### 开关生命周期

- **默认关闭**：`OSD_STATE == STATE_OFF`；零 D3D12 对象分配、零 `doomsday-osd-telemetry` 线程、零 PDH/ADL2 加载、零 GPU 时间戳查询。
- **开启**：启动 `doomsday-osd-telemetry` 线程，启用 `profile::set_osd_gpu_ts_active(true)`，并在下一次 Present 时懒建渲染资源。
- **再次按下热键关闭**：`profile::set_osd_gpu_ts_active(false)` 立即停止后续 CL 的时间戳写入；后台采集线程在 ≤ 25 ms 内退出并释放 PDH 查询句柄、销毁 ADL2 上下文及调用 `FreeLibrary(atiadlxx.dll)`；窗口销毁（`WM_DESTROY`）时同样触发 `osd::shutdown()`。

### 自动化与 RX 9070 实机验收（`build/runs/r_osd/`）

1. **单元测试**：`cargo test --release --offline --locked -p gta6_native -p gta6_platform -p pe_relinker -p rpf9_cooker -p bink_cooker` **`137/137 PASS`**（新增 11 项：`osd::tests` 10 项 + `pc_kbm::tests::test_osd_hotkey_swallowed_and_script_f10_parsed` 1 项）。
2. **Wave32 WARP 75 s Debug + GBV 门禁**（`1920×1080`、`1×` 缩放、`WinSta0\gta6-bench`）：
   - `warp_w32_osd_on`（`GTA6_OSD_START=1`）：`ExitCode=0`，**`D3D12_DEBUG_SUMMARY total=0 distinct_ids=0`**，目检 1080p `1×` 5 行 OSD 清晰（WARP 环境自动省略 AMD 第 6 行，截图 `build/runs/r_osd/warp_w32_osd_on/warp_osd_1080p.png`）；
   - `warp_w32_osd_off`（默认关闭对照）：`ExitCode=0`，**`D3D12_DEBUG_SUMMARY total=0 distinct_ids=0`**，零 OSD 日志与资源分配。
3. **RX 9070 `2560×1440` 不锁帧热键实测**（`build/runs/r_osd/rx9070/newgame_1440p_osd_toggle/`，隐藏桌面 `WinSta0\gta6-bench HDESK+PEB`，PRE/POST 显卡体检均 `0.01 ms PASS`，`d3d12_errors=0`，运行时搬运全 `0`，4/4 截图 `magenta=0`）：
   - 通过 `GTA6_KBM_TEST_SCRIPT='@28000:150:F10;@54000:150:F10'` 在 3D 稳态中动态触发 `F10` 开启与关闭：
     - `t_anc=24.0s`（关闭）：右上角橙色像素 `0`，画面无 OSD；
     - `t_anc=48.0s` / `t_anc=51.0s`（回归帧“是为了我妈才偷的”，开启）：右上角 `2×` 6 行 OSD 清晰（`3,020` 橙色标签像素，见 `captures/out_f16379_t51.0s.png` 与 `osd_1440p_t51_crop.png`）；
     - `t_anc=56.5s`（再次按 `F10` 关闭）：右上角橙色像素 `0`，无残留。
   - **开销对比（同趟分段 + 同路线开启前基线）**：
     - Segment A（OSD OFF `[12.0..27.5s]`，`n=1,048`）：`14.80 ms/f (67.55 fps)`，`1% low = 31.10 ms`；
     - Segment B（OSD ON `[30.0..53.5s]`，`n=1,620`）：`14.51 ms/f (68.91 fps)`，`1% low = 26.76 ms`，`>33.3ms = 0`；
     - 完整 30 s 稳态窗 `[20.0..50.0s]` `13.95 ms/f (71.69 fps)`（对比开启 OSD 前 `93b1d06` 基线 `13.99 ms/f`，差 `-0.04 ms`）与 `[28.0..58.0s]` `15.32 ms/f (65.28 fps)`（对比 `93b1d06` 基线 `15.33 ms/f`，差 `-0.01 ms`），开关开销在测量噪声范围内。
   - **数值一致性**：
     - `t_anc=48.06s` / `50.91s` OSD 显示的 `frame ms`、`1% low`、`>33.3ms` 与 `frame_times_3d.tsv` 独立重算结果偏差均为 **`0.0 ms`**；
     - `[30..53s]` OSD `GPU 99.4% / busy 14.51 ms / temp 63.3°C / clk 3077 MHz / pwr 232 W` 与外置 `gpu_telemetry_monitor.py`（`adl_act_gfx 99.6% / temp 63.2°C / clk 3078 MHz / pwr 231 W`）吻合。

---

## 6. 已知限制

1. **仅限 ASCII 字符**：内置 `8×16` 位图字库仅覆盖 `0x20..=0x7E`，不渲染中文或其他 Unicode 字符。
2. **第 6 行温度 / 频率 / 功耗仅支持 AMD**：通过只读动态加载 `atiadlxx.dll` 实现；NVIDIA、Intel 及 WARP 环境不加载任何厂商私有 SDK，界面仅展示前 5 行核心指标。
3. **Windows 11 HAGS 下 PDH 计数器特性**：在部分开启 HAGS 的驱动组合下，Windows PDH `\GPU Engine(*)\Utilization Percentage` 对 3D/Compute 引擎可能上报偏低或 `0%`；AMD 环境已通过 ADL2 `ACT_GFX` 补偿，其他厂商环境仍可对照同行硬件 D3D12 时间戳 `busy ms` 与 `frame ms` 判断真实 GPU 负载。
4. **仅作实时观感监控**：不影响、也不替代 `frame_times_3d.tsv` 与自动化性能验收脚本的数据统计口径。
