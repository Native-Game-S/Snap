# 手玩“问题标记键”（`GTA6_USER_MARK`）使用与架构说明

> **适用版本**：第 20 轮起（`Play_User.bat` / `scripts/play_gta6.ps1` 默认开启；原生代码默认关闭，仅由环境变量启用）。

---

## 一、快速上手（给手玩测试者）

### 1. 用哪个启动器
直接双击或运行 **`<local-workspace>/Play_User.bat`**（内部经队列 `-Owner user` 调用 `scripts/play_gta6.ps1`）。
- 每次启动会自动创建一个**独立会话目录**（永不覆盖历史记录）：
  ```
  <repo>\build\playtests\session_YYYYMMDD_HHMMSS\
  ```
- 本功能已默认开启；同时已默认关闭每 30 秒一次的周期内存扫描（`GTA6_MEM_STATS`），避免自造卡顿干扰手玩判断（如需临时打开，可加 `-MemStats` 参数或设置 `GTA6_MEM_STATS=1`）。

### 2. 按哪个键
- **键盘快捷键：`F9`**（`VK_F9 = 0x78`）
  - 已核实游戏原生按键与 `pc_input.rs` 均未使用 `F9`，开启标记功能后会在输入层拦截 `F9`，不会透传给 RAGE 触发任何游戏动作。
  - **为什么没有手柄组合键**：当前 XInput 手柄的所有按键（含 View/Menu/LS/RS/LB/RB/十字键）在 3D 步行、开车、武器轮、菜单或过场中均绑定了游戏动作，且标准 XInput API 不暴露 Xbox 手柄的 Share 键；为避免任何场景误触游戏行为，现阶段只使用键盘 `F9`（可通过环境变量 `GTA6_USER_MARK_KEY=0x78` 自定义虚拟键码）。
- **按键反馈**：按下 `F9` 后会听到一声轻快的**双音提示音**（Windows 原生 `Beep`：1175 Hz → 1760 Hz），**画面上不绘制任何文字或图标**，确保截图和回溯画面 100% 干净。
- **防误触与零卡顿**：1.2 秒冷却去抖；所有写盘、PNG 压缩与 MP4 封装均在后台线程完成，按 `F9` 当帧不会造成卡顿。

### 3. 看到异常后怎么操作
**看到贴图闪烁、夜间灯光异常、穿模、花屏或卡顿后，哪怕已经过了几秒，直接按一下 `F9` 即可！**
每次按 `F9` 会自动往回保存：
- **按键前至少 15 秒的原生分辨率逐帧回溯视频**（`clip.mp4`，每呈现帧 1:1 编码、0 丢帧，单帧闪烁清晰可见）；
- **按键当帧的无损 PNG 截图**（`frame.png`，最终呈现给玩家的完整画面，含 HUD）；
- **按键前至少 30 秒的逐帧遥测数据**（`telemetry_30s.tsv`：帧号、时间戳、帧耗时、模式 `3D_WORLD/PAUSE_MENU/CUTSCENE/BOOT_MENU`、前台 PSO 现编、新贴图/流送量、主角/镜头坐标与朝向、游戏时钟、天气、显存/内存）；
- **一键复现传送预设**（`teleport.txt`，单行 `GTA6_TELEPORT=@raw:...`，可直接传送回同地点同视角同时间天气）；
- **日志对齐标记**：同时在 `gta6_native.log` 写入 `[USER_MARK] #N frame=... t_sec=... t_anc=... qpc=...`。

### 4. 文件存在哪里、退出后怎么交给我
每次关闭游戏后，`play_gta6.ps1` 会自动把整份运行日志（`gta6_native.log`、`gta6pc.log`、`stutter_frame_times.tsv`）归档到本次会话目录下的 `logs\`，目录结构如下：

```
build\playtests\session_YYYYMMDD_HHMMSS\
├── logs\
│   ├── gta6_native.log            # 含 [USER_MARK] #N 对齐行
│   ├── gta6pc.log
│   └── stutter_frame_times.tsv
├── mark_001_t121.4s_f17764\
│   ├── frame.png                  # 按键当帧无损原生截图
│   ├── clip.mp4                   # 按键前 >=15s 原生分辨率 VFR H.264 视频
│   ├── frames_pts.tsv             # 视频帧序号 <-> 游戏帧号 / QPC 精确对照表
│   ├── telemetry_30s.tsv          # 按键前 >=30s 逐帧遥测
│   ├── teleport.txt               # 一行可直接用于 GTA6_TELEPORT 的复现预设
│   └── mark.json                  # 结构化元数据
└── index.html                     # 运行离线整理脚本后生成的会话总览页
```

**生成可视化摘要页（可选，推荐）**：
```powershell
python tools/user_mark/summarize_marks.py "<repo>\build\playtests\session_YYYYMMDD_HHMMSS"
```
脚本会自动为每个 `mark_*` 生成：
- `summary.html` / `summary.md`：当帧截图、可播放回溯视频、12 格关键帧拼图（`keyframes.png`）、30 秒帧耗时与事件曲线（`frametime_chart.png`）、PSO/卡顿/贴图突发事件表、一键传送字符串；
- **A-B-A 单帧闪烁自动扫描**（调用 `tools/bench/flicker/detect.rs` -> `build/detect.exe`）：输出 `flicker_candidates.tsv` 以及头号候选的 `A / B / A` 三联图（`flicker_tri_*.png`，红框标出异常块位置）。

**如何提交问题给我**：直接把对应的 `session_YYYYMMDD_HHMMSS` 目录路径（或指定其中某个 `mark_00N_*` 目录）发给我，附一句话说明你当时看到的现象即可。

---

## 二、环境变量参考（默认关闭）

| 环境变量 | 默认值 | 说明 |
|---|---|---|
| `GTA6_USER_MARK` | `0`（关） | 设为 `1` 启用问题标记键与回溯编码环（`play_gta6.ps1` 自动打开） |
| `GTA6_USER_MARK_DIR` | `build\playtests\session_<unix>` | 本次会话保存目录 |
| `GTA6_USER_MARK_KEY` | `0x78`（`F9`） | 自定义触发快捷键的 Win32 虚拟键码（十六进制或十进制） |
| `GTA6_USER_MARK_SEC` | `16.5` | 压缩环目标回溯秒数（确保对齐前导 IDR 后 `>= 15.0 s`） |
| `GTA6_USER_MARK_QP` | `21,23` | H.264 Main CQP 的 `I,P` 量化参数（越小画质越高、体积越大） |
| `GTA6_USER_MARK_AUTO_SEC` | 未设置 | 自动化验证用定时触发（如 `^22.0` 表示传送落稳后 22 秒自动打标） |
| `GTA6_USER_MARK_MUTE` | `0` | 设为 `1` 关闭 `Beep` 提示音（自动化测试使用） |

---

## 三、技术路线选型与对比

本功能采用 **纯原生 D3D12 硬件视频管线（`ID3D12VideoDevice3`：`ID3D12VideoProcessor` + `ID3D12VideoEncoder` H.264 Main CQP）+ 纯 Rust 零拷贝流式 VFR MP4 封装器**。

| 方案 | 优点 | 缺点 / 排除原因 | 结论 |
|---|---|---|---|
| **D3D12 原生视频编码（选用）** | 1. 标准 Windows D3D12 API，跨 AMD/NVIDIA/Intel 无厂商分支；<br>2. 独立 `VIDEO_PROCESS` / `VIDEO_ENCODE` / `COPY` 队列，与 3D/Compute 管线分离；<br>3. RX 9070 XT 实测 `2560×1440` 编码耗时 `2.37 ms/帧（422 fps）`，显存仅 `55.7 MiB`，16.7s 压缩环内存仅 `~47 MiB`；<br>4. 精确到帧序号与 QPC 的 VFR 封装，不依赖外部 `ffmpeg`；<br>5. 搭便车复用 `Present` 命令列表（0 额外 `ExecuteCommandLists` / `Signal`） | WARP 软件渲染器不支持硬件编码（已自动降级为遥测 + 无损 PNG 模式） | **采用** |
| Media Foundation 硬件编码 | 系统自带封装与编解码器 | 需引入 D3D11on12 / D3D11 互操作纹理共享与额外 COM 状态机，跨 API 同步重、内存提交更高 | 不采用 |
| 内存存缩小原始帧 | 实现最简单 | 1440p 原分辨率 15 秒 @ 60 fps 原始 RGBA 需 `12.6 GiB` 内存（直接爆 28 GiB 上限）；缩小分辨率会抹掉小块贴图/像素级闪烁 | 不采用 |
| 显卡驱动即时回放（Adrenalin / ShadowPlay） | 现成工具 | 与游戏内部帧号/QPC/遥测无法 1:1 对齐；按厂商分裂（A 卡/N 卡不同设置）；无法自动生成传送预设和日志对齐行 | 不采用 |
