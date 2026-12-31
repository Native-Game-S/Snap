# GTA VI PC 原生版 F9 一键复现包设计文档（第 1 轮录制端 + 第 2 轮 `--replay` 重放端）

> **对应目标**：v0.1.3 F9 复现专项（第 1 轮录制端已完成于 `5d3abae`；第 2 轮 `--replay` 重放端见第 6 节）。  
> **架构红线**：遵循 `AGENTS.md`，纯 Windows 原生实现，录制端在正式游玩（`GTA6_USER_MARK=1`）时默认开启（`GTA6_F9_REPRO` 与 `GTA6_F9_INCLUDE_SAVE` 默认 `1`，可设为 `0` 关闭；预热/基准自动化设置 `GTA6_USER_MARK=0` 保持零开销），重放端仅随 `--replay <mark_dir>` / `GTA6_REPLAY` 启用（关闭时零线程/零分配/单原子分支），零运行时 Xbox 翻译桥，绝不覆盖玩家存档 `SARC0000..SARC0015`，不修改 `hc_*`/Xbox Live/遥测服务，不伪造抓不到的状态（诚实标 `missing` / 分歧原因）。

---

## 1. 概述与设计目标

现有 F9 标记系统（`docs/native/USER_MARK.md`，`runtime/native/src/user_mark.rs`）在玩家按下 F9 时输出：
`clip.mp4`、`frame.png`、`frames_pts.tsv`、`telemetry_30s.tsv`、`teleport.txt`、`mem_ledger.txt`、`gpu_pass_top.txt`、`mark.json`。

本轮在不破坏既有 1.2 秒冷却、零主线程卡顿、后台写盘、失败不阻断截图/视频的前提下，向每个 F9 标记目录新增复现所需的三类核心产物：

```text
mark_001_t45.2s_f2810/
  ├── frame.png              (既有：无损原生分辨率标记帧)
  ├── clip.mp4               (既有：>=15s 硬件 H.264 回放视频)
  ├── frames_pts.tsv         (既有)
  ├── telemetry_30s.tsv      (既有：>=30s 逐帧遥测)
  ├── teleport.txt           (既有)
  ├── mem_ledger.txt         (既有)
  ├── gpu_pass_top.txt       (既有：3s 按需 GPU Pass Top)
  ├── mark.json              (扩展：新增 repro / save_snapshot / input_trace 字段)
  ├── save/
  │   ├── slot.sav           (新增：可重入复现存档主文件 = RAGE "Save Game Data" ASAV)
  │   ├── slot.hdr           (新增：对应 296B RAGE "Save Game Header"，供引擎直接加载)
  │   ├── slot_at_mark.sav   (可选：按 F9 当刻的即时快照，若 slot.sav 为窗口前滚动快照)
  │   └── slot_at_mark.hdr   (可选：slot_at_mark.sav 对应的 296B Header)
  ├── input_trace.bin        (新增：>=15s 覆盖至 slot.sav 起始帧的原始输入事件流)
  └── replay.json            (新增：起始帧、逐帧 dt 序列、版本/资产哈希、设置快照、RNG 种子、missing 清单)
```

### 1.1 因果窗口设计（为什么需要“滚动前窗口快照 + 当刻快照”）
要重放**按 F9 前 15 秒**的操作轨迹（`[t_mark - 15s .. t_mark]`），重放器必须从 **15 秒之前的存档** 开始加载，再顺播 `input_trace.bin` 与逐帧 `dt` 到达 `t_mark`。若只在按 F9 当刻才存档，则只能静态重现 `t_mark` 时刻的世界位置，无法重放前 15 秒的触发经过。

因此录制端采用**双层内存快照**（全部在 RAM 完成，0 磁盘写入，仅在按 F9 时由后台线程落盘）：
1. **2 槽滚动前窗口快照环（Rolling Pre-Window Ring）**：在 `3D_WORLD` 稳态下每隔 `15.0 s`（首帧进入 3D 约 2 s 后拍首张；可通过 `GTA6_F9_ROLLING_SAVE=0` 关闭或 `GTA6_F9_SNAP_INTERVAL_SEC` 调整）在内存静默生成一份 ~280 KiB 的 RAGE 存档，保留最近 2 份（总计 ~0.6 MiB RAM）。按 F9 时：
   - 优先选取满足 `t_mark - t_save >= 15.0 s` 的最新滚动快照作为 `save/slot.sav`（2 槽间隔 15 s 数学保证只要在 3D 中游玩 >= 15 s，就必然存在一份距 F9 为 `[15s, 30s]` 的前窗口快照）。
   - 同时把 `input_trace.bin` 与 `replay.json` 的逐帧 `dt` 环形缓冲保留时长设为 **35 秒**（硬内存上限 `<= 4 MiB`），保证事件流与 `dt` 序列始终完整覆盖 `[slot.sav 起始帧 .. mark_frame]`。
   - 若游玩尚不足 15 s 但已有早期滚动快照（如距 F9 4 s），使用该快照并诚实标注 `slot_role = "pre_window_short"` 及实际 `pre_window_sec`。
2. **当刻即时快照（At-Mark Snapshot）**：按 F9 时同步向 RAGE 存档队列投递一次即时内存快照，落盘为 `save/slot_at_mark.sav` + `save/slot_at_mark.hdr`；若此前尚未产生任何滚动快照（例如刚进 3D 1 秒就按 F9），则即时快照自动升格为 `save/slot.sav` + `save/slot.hdr`（`slot_role = "at_mark_fallback"`）。

---

## 2. RAGE 存档序列化链路与逆向结论（v1.0.2.1）

所有 RVA 均在只读原版 `<xbox-source-ro>\game_scarlett_master.exe`（ImageBase `0x140000000`）经 `.pdata` 与 Capstone 反汇编实测验证。

### 2.1 存档槽位与数据结构
- **槽位命名**：`0x28958a0` (`GetSlotType`) 支持 `0..15` 共 16 个槽位（`0..14` 手动存档 `SARC0000..SARC0014`，`15 = 0xf` 自动存档 `SARC0015`），由 `0x2895850` 按 `"SARC%04d"` 格式化。
- **数据缓冲单例**：`0x5ebd700(type)` 索引静态表 `0x62fc408`，共 5 个 `CSavegameDataBuffer`：
  - **Type 2 (`0x78b2488`)**：`SAVEGAME_SINGLE_PLAYER`（完整单人剧情存档，含 `CodeSaveBlock` + `ScriptSaveBlock`）。
  - Type 0 (`0x78b25d8`)、Type 1 (`0x78b2628`)、Type 3 (`0x78b24f8`)、Type 4 (`0x78b2568`) 为配置/辅助类型。
- **异步队列 `CSavegameQueue`**：
  - 24 槽循环指针队列 `0x78ccca0`，互斥锁 `0x78ccc80`（`0x4b40` 加锁 / `0x4d9dab0` 解锁），队尾 `0x78ccd60`、队头 `0x78ccd64`、计数 `0x78ccd68`。
  - 入队函数：`0x58e20f0 -> 0x1bfa970`（`CSavegameQueue::Push(op)`，线程安全，置 `[op+8] = 1`）。
  - 每帧推进：`0x1d79010`（`CGenericGameStorage::Update`），检查 `0x573670`（存档系统就绪）后调用队头 `op->vtable[+0x08]()`（`Update() -> bool`），返回 `true` 时出队（**不 `delete` op**）；随后调用 `0x28bb3f0` 刷新 HUD 转圈图标（由 `[0x78ccafd]` 控制）。
  - 关机取消：`0x28b7d70` 调用当前队头 `op->vtable[+0x10]()`（`Cancel()`）并清空队列。
  - 既有静态 op：`0x78b2680`（`CSavegameQueuedOperation_Autosave`，vtable `0x62fb500`，`Update = 0x28b80b0`）、`0x78cb768`（`ManualSave`，vtable `0x62fbe90`，`Update = 0x2899eb0`）。

### 2.2 完整序列化 -> 压缩 -> 加密/封装 -> RAM 截获链路
自定义纯 Rust `#[repr(C)] F9SaveSnapshotOp`（4 槽 vtable 匹配 `CSavegameQueuedOperation`，静态实例永不被 `delete`）直接入队 `CSavegameQueue`（`0x1bfa970`），自动与玩家手动存/读档、自动存档互斥，且**不调用 UI 弹窗、不置 HUD 转圈 `[0x78ccafd]`、不改 `CProfileSettings`**。执行步骤如下：

| 阶段 | 状态 | 调用 RAGE RVA | 作用与线程归属 |
|---|---|---|---|
| 1. 前置检查 | `Init` | 读 `[0x9df77c0]`、`[0x78ccd78]`、`[0x9df77c4]`、调 `0x573670`、`0x2894220` | 确认非读档期、存档系统就绪且 `CSavegameSave` 空闲，读取活跃 `user_idx = [0x78cce28]` |
| 2. 释放与划区 | `Alloc` -> `WaitAlloc` | `0x289a270(2)`、`0x289a290(0)` -> 轮询 `0x289a2b0()` | 清空 `CSavegameDataBuffer(2)` 并申请临时工作区 `0x78b2820` |
| 3. 刷统计量 | `Stats` -> `WaitStats` | `0x289a2c0(0)` -> 轮询 `[0x78b28b0]==0 && [0x78b28b1]==1` | 后台 worker `0x28b8940` (`0x332ee00`) 刷新统计块，主线程 `0xfee1b0` 完成交接 |
| 4. 脚本快照 | `Script` -> `WaitScript` | `0x289a320(4)` -> 轮询 `0x289a370()==0` | 触发主线程 `0xfee040 -> 0x29dc130(4) -> 0x29dca10`（`CScriptSaveData::SerializeScriptStructs`） |
| 5. 世界块构建 | `PreSave` -> `Count` -> `Build` -> `Ser` -> `WaitSer` | `0x289a390(2)` -> `0x289a3b0(2)` -> `0x289a3d0(2)` -> `0x289a3f0(2)` -> `0x289a430(2)` | worker `0x289c910` / `0x28b9080` + `parManager::SaveToStream` (`0x28af2a0`) 写出 `CodeSaveBlock` + `ScriptSaveBlock`（同时刷新进度 `[0x78b49e0]`） |
| 6. 后处理 | `PostAlloc` -> `PostRun` -> `PostWait` | `0x289b4f0(2,1)` -> `0x289b510(2)` -> `0x289b530(2)` -> 轮询 `0x289b570(2)==3` -> `0x289b550(2)` | worker `0x28b8700 -> 0x28b88f0` 完成 PSO 缓冲封装 |
| 7. 压缩 | `CompAlloc` -> `CompRun` -> `CompWait` | 检查 `0x289b590()` (`[0x78b24f4]`)；若为 1：`0x289b5a0(2)` -> `0x2220310` -> `0x289b5c0(0x78ccd88, cap, 1)` -> `0x289b630` -> `0x289b6d0` -> `0x289b700` | worker `0x28b8dc0 -> 0x28b8f60 -> 0x2220330` 压缩数据，写 `[0x78ccdb4]`（解压大小）与 `[0x78ccdb8]`（压缩大小），并自动释放 `0x78ccd88` |
| 8. ASAV + 加密 + RAM 截获 | `PackStart` -> `PackWait` | `0x289bad0(2)`、`0x289bbf0(2)`、`0x28bb570()`、`0x28d0270(&hdr_desc, 1, "SARC0000", disp)`；武装 `pc_xgameruntime` RAM 拦截 -> `0x28d4790` -> 轮询 `0x28d47b0` -> `0x28d47d0` | `0x28d1ea0 -> 0x28d2030` 写 368B `ASAV` 头并由 `[0x79f7530]` 加密，生成 296B `Save Game Header`（含双 CRC `0x4dd1900` & `0x28d1930`）；`pc_xgameruntime` 在 `gs_commit_update` 中拦截 `in_memory_f9` 更新，**零磁盘写入**直接把双 blob 交给内存槽位 |
| 9. 清理 | `CleanStart` -> `CleanWait` | `0x289b440(2)`、`0x58367e0()`、`0x289b980(2)` -> 轮询 `[0x78b4ab0]==1` | 与 `0x28b82a4` / `0x289aedd` 完全一致，彻底释放缓冲并恢复空闲 |

### 2.3 引擎读档校验与 `slot.sav` / `slot.hdr` 格式
读档函数 `0x28d3410` 同时读取 `"Save Game Header"`（296 B = `0x128`）和 `"Save Game Data"`（`>= 0x171` B）：
- **`slot.hdr`（`Save Game Header`，296 B）**：
  - `+0x00 u32 version = 6`
  - `+0x04 u32 data_len`（须严格等于 `slot.sav` 字节数）
  - `+0x08 u32 data_crc`（`0x4dd1900(data, data_len, 0)`）
  - `+0x0c u32 hdr_crc`（`0x28d1930(hdr)`）
  - `+0x10 u64 unix_timestamp`
  - `+0x18 u32 meta_flags`（由 `0x28bb570()` 计算，如 `0x04100200`）
  - `+0x1c u32 compressed_size`、`+0x20 u32 uncompressed_size`
  - `+0x24..0x127` 显示元数据
- **`slot.sav`（`Save Game Data`，368 B `ASAV` 头 + 加密压缩负载）**：
  - `+0x00 [u8; 4] = "ASAV"`、`+0x04 u32 = 2`、`+0x08 u32 crypto_mode = 1`、`+0x0c u32 = 3`
  - `+0x10 u32 flags = 0x180`、`+0x14 u32 hdr_size = 0x170`
  - `+0x18 u32 compressed_size`、`+0x1c u32 uncompressed_size`、`+0x20 u64 timestamp`
  - `+0x28..0x127` 256 B UTF-16LE 显示名、`+0x128..0x151` 42 B ASCII 槽名（`"SARC0000"`）
  - `+0x152 u8 is_autosave`、`+0x154 u32 meta_flags`、`+0x158 f32 completion_pct`、`+0x15c u32 slot_index`
  - `+0x168 u32 total_size`、`+0x170..` 加密压缩的 `CodeSaveBlock + ScriptSaveBlock` 负载。
- **验证重入方式**：只需把 `mark_XXX/save/slot.sav` 和 `slot.hdr` 复制到临时隔离目录 `<tmp_save_dir>/SARC0000/Save Game Data` 与 `Save Game Header` 并以 `GTA6_SAVE_DIR=<tmp_save_dir>` 启动游戏，RAGE 即可 100% 原生校验并加载进 3D 世界，全程不触碰玩家真实存档。

### 2.4 关键问题解答：任务中能否强制保存？
经完整反汇编核验，结论分为**技术可行性**与**语义边界**两层：
1. **锁检查位置（均位于上层门控，不在底层序列化器）**：
   - 脚本原生 `DO_AUTO_SAVE`（`0x4461180`，hash `0xc558fb942845f764` -> `0x44817f0`）检查三项：
     1. `0x4481830 -> 0x28bbb80` -> `byte [0x78b27f1]`（`ms_bAutosaveDisabled`，由任务/事件处理器 `0x2b1cb20 -> 0x28bbb70` 置 1）；
     2. `CProfileSettings` `[0xaad3ce0]` -> `byte [rax+0x410] == 1`（玩家是否开启自动存档）；
     3. `byte [0x9df77c0] == 0`（`ms_bSavegameDisabledDuringLoad`，由 `0x28bbf90` 控制）。
   - `CSavegameSave::BeginSave`（`0x28b82d0`）对 `slot < 0` 复查 `CProfileSettings+0x410`，并查 `[0x78ccd78] | [0x9df77c4] == 0`。
   - 暂停菜单“保存游戏”按钮（`0x23519e0`，hash `0xc817e308`）由 UI 门控 `0x5ca0bc0 -> 0x22ff180 -> 0x4042cd0` 灰显屏蔽。
2. **底层序列化器行为**：
   - `CSavegameDataBuffer(2)`（`0x289a270..0x289a450`）与 `CScriptSaveData::SerializeScriptStructs`（`0x29dca10`）**均不检查任务锁 `[0x78b27f1]`**！`0x29dca10` 仅检查已注册持久化结构体的脚本线程状态 `[thread+0x344] in {1, 2, 3}`（运行/等待，非死亡 `7`）。
   - 因此 `F9SaveSnapshotOp` 在任务中（`ms_bAutosaveDisabled == 1`）**可以安全序列化出合法、可被引擎校验加载的 `ASAV` 存档**，不会崩溃或损坏玩家槽位。
3. **语义局限（必须诚实告知与记录）**：
   - RAGE 的任务临时状态（正在执行的任务脚本线程 PC/调用栈/局部变量、任务脚本动态刷出的临时载具/NPC、过场动画导演状态）**未注册在 `CScriptSaveData`（`g_savedGlobals`）中**。
   - 因此，在任务中强制落盘的 `slot.sav` 重载后会回到**自由漫游 / 任务前持久化检查点**，而不是任务中途某个目标或过场帧。
   - 处理策略：
     - `F9SaveSnapshotOp` 在 `3D_WORLD` / `CUTSCENE` 下均允许执行（仅在 `BOOT_MENU`、读档中 `[0x9df77c0] != 0`、`warp_state != 0`、`load_scene_active != 0`、`switch_active != 0` 或队列正忙时安全跳过并记入 `missing`）。
     - 在 `replay.json` 与 `mark.json` 中诚实记录 `autosave_disabled`（读自 `[0x78b27f1]`）、`mode`、`save_semantic_scope`（`"full_freeroam"` vs `"mission_or_cutscene_checkpoint_only"`），以及当 `autosave_disabled == true` 时在 `missing` 中附加 `"mission_transient_script_stack"`。

---

## 3. 输入采集点与逐帧 `dt` / RNG 采集点

### 3.1 原始输入采集点（`runtime/platform/src/`）
所有采集点都在 `GTA6_USER_MARK=1` 时走快速原子判断（关闭时单次 `Relaxed` 原子加载，0 锁 0 分配），写入预分配的锁粒度极小的内存环形缓冲（覆盖 `>= 35 s`，硬内存上限 `4 MiB`）：

| 输入类型 | 代码接入点 | 采集字段 |
|---|---|---|
| 键盘消息（Win32） | `pc_kbm.rs` `KbmCollector::push_wnd_key_message` | PS/2 Set 1 `scan_code (u16)`、`e0` 标志、`vk (u16)`、`pressed (bool)`、`is_repeat`、`flags` |
| 键盘 Raw Input | `pc_kbm.rs` `KbmCollector::push_keyboard_packet` | 原始 `make_code`、`flags`、`vkey`、`pressed`（当 Raw Keyboard 生效时） |
| 鼠标 Raw Input | `pc_kbm.rs` `KbmCollector::push_mouse_packet` | 原始相对/绝对 `dx (i32)`、`dy (i32)`、`button_flags (u16)`、`wheel_delta (i16)`、`hwheel_delta (i16)`、`us_flags (u16)` |
| 鼠标大地图光标 | `pc_kbm.rs` `on_wnd_msg` (`WM_MOUSEMOVE`) | 归一化客户端坐标 `(norm_x: f32, norm_y: f32)` |
| 焦点与设备热插拔 | `pc_kbm.rs` `on_focus_lost` / `on_focus_gained` / `on_device_removed` | 事件类型（防重放期间卡键） |
| 手柄与合成输入 | `pc_input.rs` `gta6_pc_pad_poll_state` | `user_idx`、`buttons (u32, 14-bit)`、`lt/rt/lx/ly/rx/ry (6 x f32)`、`source_flags`（真实 XInput / `GTA6_AUTO_SCRIPT` / 合成测试输入）；仅在状态变化或每帧首采时记录，兼顾无损与低体积 |

每条输入事件均携带**三域精确时间锚点**：
- `qpc_raw: u64`（`QueryPerformanceCounter` 原始 64 位计数）
- `native_frame: u64`（`snap_native` Present 帧号）
- `rage_game_frame: u32`（`[exe + 0x0abbef44]` `g_GameTimer.frame_count`）
- `rage_sys_frame: u32`（`[exe + 0x0a94378c]` `g_SystemTimer.frame_count`）

### 3.2 逐帧 `dt` 与主循环采集点
在 RAGE 主时钟 `fwTimer::Update`（`0x22264d0`）之后（每帧由 `present.rs` -> `user_mark::on_frame_presented` 及主线程 `diag_teleport` 更新点采样）：
- `g_GameTimer`（`0x0abbef40`，28 B）：`+0x00 time_ms (u32)`、`+0x04 frame_count (u32)`、`+0x0c dt_sec (f32)`（暂停时为 `0`）。
- 非暂停游戏时钟（`0x0a943768`）：`+0x0c dt_sec`（`0x0a943774` `RVA_FRAME_DT`）。
- 系统实时时钟（`0x0a943788`）：`+0x00 time_ms`、`+0x04 frame_count (0x0a94378c)`、`+0x0c dt_sec (0x0a943794)`。
- 全局时间倍率：`[0x06df5b80]`（`f32`，由 7 槽 `0x6dd88f0..0x6dd8908` 汇合）。
- 暂停标志：`[0x0abbe2e0]`（`sm_bUserPause`）、`[0x0abbe2e1]`（`sm_bSystemPause`）。
- 墙壁帧耗时：`frame_ms`（`present.rs` QPC 精确相邻 Present 间隔）。
- 第 2 轮固定/回放 `dt` 注入点可行性：已确认 `0x22266d4` 处计算 `raw_dt_sec` 写入 `xmm7`，单点构建期补丁即可向全部 8 个 `fwTimer::Clock` 注入录制 `dt` 序列。

### 3.3 全局随机种子（`mthRandom`）采集点
RAGE `mthRandom` 迭代公式 `seed = (u32)seed * 0x5cdcfaa7 + (seed >> 32)`（64-bit MWC 状态）：
- `0x06df5b88`（主世界/玩法全局 `mthRandom`，228+ 引用点）
- `0x0ab7ef38`（次级引擎 `mthRandom`，63+ 引用点）
- `0x0ab4e7c0`（天气/环境 `mthRandom`，27+ 引用点）

本轮同时在**存档快照拍下瞬间**与**按 F9 瞬间**读取上述 3 个 64 位状态写入 `replay.json`；未覆盖的局部栈/线程内 `mthRandom` 与 CRT `rand` 状态诚实列在 `missing` 中（第 2 轮可复用 `diag_test_harness.rs` 的 8 个熵源钩子全量接管）。

---

## 4. 文件格式规范

### 4.1 `input_trace.bin` 二进制格式（v1，小端）
固定 **64 字节文件头** + 连续 **48 字节定长事件记录**（单条记录即可无损容纳完整 XInput 14-bit 按键 + 6 轴量化手柄状态、鼠标原始相对/绝对位移与双滚轮或 Win32 键盘消息；零解析歧义、高吞吐；60 fps + 1000 Hz 鼠标 30 秒实测约 `0.02..1.2 MiB`，受 4 MiB 硬内存上限保护）：

```text
Header (64 bytes, little-endian):
  0x00 [u8; 4]  magic            = b"G6IT"
  0x04 u16      version          = 1
  0x06 u16      header_size      = 64
  0x08 u16      record_size      = 48
  0x0a u16      flags            = bit0: truncated_by_cap, bit1: has_pad_events, bit2: has_kbm_events
  0x0c u32      record_count     = N
  0x10 u64      qpc_freq_hz
  0x18 u64      window_start_qpc
  0x20 u64      mark_qpc
  0x28 u64      start_native_frame
  0x30 u64      mark_native_frame
  0x38 u32      start_rage_game_frame
  0x3c u32      mark_rage_game_frame

Record (48 bytes, little-endian, repeated N times):
  0x00 u64      qpc_raw
  0x08 u64      native_frame
  0x10 u32      rage_game_frame
  0x14 u32      rage_sys_frame
  0x18 u8       kind:
                  1 = KEY_WND        (Win32 WM_KEYDOWN/UP/SYSKEY*)
                  2 = KEY_RAW        (Win32 WM_INPUT RIM_TYPEKEYBOARD)
                  3 = MOUSE_RAW      (Win32 WM_INPUT RIM_TYPEMOUSE)
                  4 = MOUSE_MAP_POS  (WM_MOUSEMOVE normalized client cursor)
                  5 = PAD_STATE      (XInput + synthetic pad poll snapshot)
                  6 = FOCUS_DEVICE   (focus lost/gained, device removed)
  0x19 u8       sub_flags:
                  KEY_WND/RAW:   bit0=pressed, bit1=e0, bit2=e1, bit3=is_repeat, bit4=syskey
                  MOUSE_RAW:     bit0=absolute, bit1=virtual_desktop
                  PAD_STATE:     bit0=connected, bit1=auto_script_active, bit2=kbm_merged
                  FOCUS_DEVICE:  1=focus_lost, 2=focus_gained, 3=device_removed
  0x1a u16      aux_u16          (KEY: vk; MOUSE_RAW: usButtonFlags; PAD: user_idx)
  0x1c u32      aux_u32          (KEY: scan_code | (raw_flags << 16); PAD: buttons_mask)
  0x20 [u8; 16] data:
                  KEY_WND/RAW:   u32 lparam_lo, u32 msg_id, u64 reserved=0
                  MOUSE_RAW:     i32 dx, i32 dy, i16 wheel, i16 hwheel, u16 us_flags, u16 pad=0
                  MOUSE_MAP_POS: f32 norm_x, f32 norm_y, i32 client_x, i32 client_y
                  PAD_STATE:     i16 lx_q, i16 ly_q, i16 rx_q, i16 ry_q, u16 lt_q, u16 rt_q, u32 pad_seq
                                 (axes quantized at exact 16-bit full scale: stick = round(v*32767),
                                  trigger = round(v*65535), lossless vs XInput's native i16/u8!)
                  FOCUS_DEVICE:  u64 device_handle_low, u64 reserved=0
```

48 字节对齐、`record_size = 48` 显式写入头部，便于第 2 轮重放器与 Python 校验脚本零拷贝读取。

### 4.2 `replay.json` 格式（Schema v1）
纯 UTF-8 JSON（零外部 serde 依赖，严格转义），包含以下顶层结构：
- `schema_version`: `1`
- `mark_index`, `created_unix_sec`, `qpc_freq_hz`
- `build`:
  - `version`（`VERSION` 文件）
  - `exe_name`, `exe_size`, `exe_blake3`（进程启动后台算一次缓存，不阻塞 F9）
  - `native_dll_size`, `platform_dll_size`
  - `rpf9_manifest_sha256`（`pc_rpf9_signatures.tsv` 内容 SHA-256，若存在）
  - `rt_geom_manifest_sha256`（`pc_rt_geom_signatures.tsv` 内容 SHA-256，若存在）
- `save`:
  - `status`（`"ok"` / `"at_mark_only"` / `"skipped_*"` / `"failed_*"`）
  - `slot_role`（`"pre_window"` / `"pre_window_short"` / `"at_mark_fallback"` / `"none"`）
  - `slot_sav_path`, `slot_sav_bytes`, `slot_sav_blake3`
  - `slot_hdr_path`, `slot_hdr_bytes`, `slot_hdr_blake3`
  - `at_mark_sav_path`, `at_mark_sav_bytes`（若存在）
  - `save_native_frame`, `save_rage_game_frame`, `save_rage_sys_frame`, `save_qpc`, `pre_window_sec`
  - `save_duration_ms`, `save_max_tick_us`, `save_ticks`, `autosave_disabled`, `save_semantic_scope`
  - `save_ped_pos` (`[x,y,z]`), `save_ped_heading_deg`, `save_cam_heading_deg`, `save_cam_pitch_deg`, `save_clock`, `save_weather_idx`（供第 2 轮在加载 RAGE 存档后的安全屋复活点基础上精确落位至拍快照瞬间的角色坐标与朝向）
- `window`:
  - `start_native_frame`, `mark_native_frame`, `start_rage_game_frame`, `mark_rage_game_frame`
  - `start_qpc`, `mark_qpc`, `span_sec`
- `input_trace`:
  - `file` (`"input_trace.bin"`), `bytes`, `record_count`, `blake3`, `truncated`, `kbm_records`, `pad_records`, `span_sec`
- `rng_seeds`:
  - `at_save`: `{ "mth_primary_0x06df5b88": "0x...", "mth_secondary_0x0ab7ef38": "0x...", "mth_ambient_0x0ab4e7c0": "0x..." }`
  - `at_mark`: 同上
- `settings`:
  - `display_resolution`: `[w, h]`, `adapter`, `warp`
  - `pc_settings_v2`: 直接内嵌 `pc_settings::serialize_settings_json` 活跃配置 JSON
  - `kbm_config`: 直接内嵌 `pc_kbm_config::serialize_config_json` 活跃键鼠配置 JSON
- `dt_frames`: 数组，逐帧记录 `[native_frame, rage_game_frame, rage_sys_frame, qpc_raw, wall_frame_ms, game_dt_sec, unpaused_dt_sec, sys_dt_sec, time_scale, pause_flags]`（紧凑数组格式，30 秒 60 fps = 1800 行约 120 KiB，与 `telemetry_30s.tsv` 逐帧对齐）
- `missing`: 字符串数组，**诚实列出未能完整捕获或无法单靠本包决定性重现的项**，例如：
  - `"thread_local_mth_random_and_crt_rand"`（未在普通 release EXE 下挂钩的局部随机源）
  - `"async_streaming_and_worker_schedule"`（DirectStorage/多线程流式完成时序）
  - `"mission_transient_script_stack"`（仅在 `autosave_disabled == true` 或 `mode == "CUTSCENE"` 时添加）
  - `"save_snapshot"`（若存档被跳过或失败，同时在 `save.status` 给明具体原因）

---

## 5. 第 2 轮确定性重放前提与风险兜底

### 5.1 确定性前提清单（供第 2 轮 `--replay` 使用）
1. **存档重入与安全屋落位校正（RX 9070 实测验证）**：将 `save/slot.sav` 与 `save/slot.hdr` 放入隔离 `GTA6_SAVE_DIR\SARC0000\Save Game Data` & `Save Game Header`，绕过玩家存档目录直接加载。RX 9070 实测确认 RAGE 原生加载 `slot.sav` 后会完整恢复世界时钟（例如 `14:22:41 -> 14:23:10`）、天气插值、统计量与 `g_savedGlobals`，但主角会复活在最近安全屋/唤醒检查点（如 `(-2111.68, -5490.27, 5.36)`）而非街头瞬时 XYZ；因此第 2 轮在存档加载就绪后需读取 `replay.json` 的 `save.save_ped_pos` / `save_ped_heading_deg` / `save_cam_heading_deg` / `save_cam_pitch_deg` 执行一次 `CWarpManager::SetWarp` 精确落位，再启动输入回放。
2. **逐帧 `dt` 回放**：在 `fwTimer::Update` (`0x22266d4`) 注入 `replay.json` 中的 `dt_frames` 序列（或在无精确帧对齐时使用固定步长），消除帧率波动导致的物理/车辆积分漂移；注意当加载过场/淡入期间 `Present` 帧率高于 `rage_game_frame` 推进速率时，按唯一 `rage_game_frame` 去重消费 `game_dt_sec`（实测去重累加误差 `< 0.05 s / 28 s`）。
3. **随机源接管**：在加载完成进入 3D 的首帧将 3 个全局 `mthRandom` 写回 `rng_seeds.at_save`，并在测试版 EXE 启用 `diag_test_harness` 的 8 处熵源钩子。
4. **原始输入注入**：按 `rage_game_frame` / `native_frame` 从 `input_trace.bin` 回放键盘、原始鼠标位移与手柄状态，并屏蔽宿主真实外设（复用 `GTA6_AUTO_ISOLATE_INPUT=1`）。
5. **不可消除的非确定性边界**：DirectStorage 异步读盘延迟、多线程物理/AI 作业调度顺序、以及任务中途未序列化的临时脚本栈，都会引入渐进漂移；因此第 2 轮应以“存档点 + 15 秒输入轨迹 + `teleport.txt` 兜底”的组合验收，而非要求字节级全状态比特一致。

### 5.2 录制端风险与兜底措施
| 风险 | 兜底设计 |
|---|---|
| 滚动快照导致主线程偶发卡顿 | 全部压缩/加密/序列化由 RAGE 原生异步 worker 跨帧执行；日志记录每次快照耗时与期间最大帧时，支持 `GTA6_F9_ROLLING_SAVE=0` 一键切回仅按 F9 时抓拍 |
| 覆盖玩家真实存档 `SARC0000..SARC0015` | `pc_xgameruntime.rs` 在 `F9_RAM_CAPTURE` 武装且容器名为 `"SARC0000"` 时把 `GsUpdate` 标记为 `in_memory_f9 = true`，`gs_commit_update` 仅移动字节至内存通道，**物理上零磁盘 API 调用**；且 `F9SaveSnapshotOp` 持有 `CSavegameQueue` 队头互斥，不可能与玩家保存并发 |
| 玩家在读档、切角、过场或菜单按 F9 | 状态检查不满足时优雅跳过，不卡死、不崩溃，`save.status` 与 `missing` 诚实记录，不阻断 `frame.png` / `clip.mp4` / `telemetry_30s.tsv` / `input_trace.bin` 写盘 |
| 连续快速按 F9 | 保持 `1.2 s` 冷却防抖；后台 `gta6-mark-writer` 顺序落盘；`F9SaveSnapshotOp` 正在运行中再按 F9 时复用/等待已完成槽位，绝不重复入队破坏 `CSavegameDataBuffer(2)` |
| 进程关闭时快照尚在队列中 | `F9SaveSnapshotOp::Cancel`（vtable `+0x10`）立即解除 `F9_RAM_CAPTURE` 武装并释放状态，确保干净退出 |


---

## 6. 第 2 轮设计：`--replay` 重放器与分歧报告

### 6.1 入口与开关（默认关闭，零开销）
支持命令行与环境变量两种等价入口（在 `gta6_pc_early_init` 阶段早于存档/D3D12 初始化前解析；已静态验证原版 EXE `0x022107b0` 仅检索已知参数名，安全忽略 `--replay`）：

```powershell
# 推荐用法（无人工操作，自动读档、落位、回放并落盘报告与画面后退出）
snap.exe --replay D:\path\to\mark_003_t94.6s_f27104

# 可选参数 / 等价环境变量
#   --replay-out <dir>                    / GTA6_REPLAY_OUT=<dir>              (默认 <mark_dir>\replay_out)
#   --replay-dt recorded|fixed60|fixed30|wall / GTA6_REPLAY_DT_MODE=...        (默认 recorded)
#   --replay-slot auto|pre_window|at_mark / GTA6_REPLAY_SLOT=...               (默认 auto: 优先 slot.sav)
#   --replay-allow-mismatch               / GTA6_REPLAY_ALLOW_MISMATCH=1       (默认关：哈希不一致直接拒放报错)
#   --replay-no-exit                      / GTA6_REPLAY_NO_EXIT=1              (默认关：回放完毕干净退出)
#   GTA6_REPLAY_DUMP_PNG_EVERY=<N>        (默认 0=仅关键帧 PNG + replay.mp4；设为 1 可逐帧 PNG)
```

- 未启用时，`diag_f9_replay::is_active()` 仅做单次 `Relaxed` 原子加载，0 线程、0 分配、0 I/O。
- 启用重放时自动暂停 F9 录制（避免递归自录）。

### 6.2 启动前校验与存档隔离（Preflight Gate）
在 RAGE 启动前完成：
1. 解析并校验 `replay.json`（`schema_version == 1`）、`input_trace.bin`（`G6IT` v1 魔数/尺寸/QPC 单调性/BLAKE3）、`telemetry_30s.tsv`（可选参考轨迹）与 `save/slot.sav` + `save/slot.hdr`（`ASAV` 魔数、v6 296 B 头、长度与 BLAKE3）。
2. **严格构建与资产哈希门禁**：计算当前 `snap.exe` 的 `exe_blake3`、`<assets>/pc_rpf9_signatures.tsv` SHA-256、`<assets>/pc_rt_geom_signatures.tsv` SHA-256，与 `replay.json["build"]` 逐项比对。任一不一致且未显式加 `--replay-allow-mismatch` 时，**直接拒绝强放**，立即写出 `replay_report.json`（`"verdict": "build_or_asset_mismatch"`，附 `expected`/`actual` 哈希明细）并以退出码 `3` 退出。（`native_dll_size` / `platform_dll_size` 仅记录为提示信息，不误杀同 EXE 资产的升级诊断 DLL）。
3. **零污染存档与配置隔离**：
   - 创建 `<build>/temp/f9_replay_save_<pid>/SARC0000/`，仅复制 `SettingsProfileSettings` / `Player`（若有）及目标 `slot.sav` -> `Save Game Data`、`slot.hdr` -> `Save Game Header`；`pc_xgameruntime::gs_root_dir()` 优先指向该隔离目录，绝不碰玩家 `SARC0000..SARC0015`。
   - 将 `replay.json["settings"]["pc_settings_v2"]` 写出至临时 `replay_settings_v2.json` 并通过既有 `GTA6_SETTINGS_PATH` 生效；将 `settings.kbm_config` 经 `pc_kbm_config::parse_config_json` 仅在内存载入，不改用户配置。
   - **网络禁用**：`snap.exe` 构建期已静态禁用全部 40 处 Xbox/HTTP 网络入口（`hc_*=38`、`xgr_net_p_*=2`，均返回 `0x800704CF NET_UNREACHABLE`），重放期零外联、零运行时网络 hook。

### 6.3 为什么不直接修改 `slot.sav` 出生点 & 原生读档落位链路
- **不可直接改 `slot.sav` 出生点的实证原因**：
  1. `slot.sav` 负载区（`+0x170..`）经 RAGE 私有加密（`[0x79f7530]`）+ 压缩 + 双 CRC 校验（`0x4dd1900` / `0x28d1930`）；
  2. 更根本的是，RAGE 单人存档在读档后会由唤醒脚本将主角置于最近安全屋检查点（如第 1 轮 RX 9070 实测 `f9_v3` `mark_003` 在 `(-2114.296, -5490.250, 5.244)` 存档，原生读档后时钟/天气正确推进至 `14:23:28`/`59->58:0.56`，但主角仍复活于 `(-2111.677, -5490.269, 5.360)`）。
- **原生落位状态机（复用 `diag_teleport` 同路径）**：
  1. `BootMenuAutoAdvance`：`wf == 0` 时自动周期性输出 Pad `A` 跳过启动菜单（全程隔离宿主物理键鼠/手柄）。
  2. `WaitWorldReady`：等待读档进 3D 且安全屋相机拉近完成（`t_anc >= 16.5s`、`cam_dist <= 15m`、`switch_active == 0`、`warp_state == 0`、`load_scene_active == 0`）。
  3. `IssuePlacementWarp -> WaitWarpDone -> WaitStreamingSettle`：
     - 调用 RAGE 原生 `CWarpManager::SetWarp`（`0x01c0f870`），按 `teleport_presets.tsv` 实测公式 `warp_z = save_ped_pos[2] - 1.027`、`snap_to_ground = 0`（使 `CPed.z = warp_z + 1.027 == save_ped_pos[2]`，室内外均无 1 米悬空误差），传入 `save_ped_heading_deg`。
     - 设置精确相机角 `apply_gameplay_camera_angles`（`0x0422ccb0`：`save_cam_heading_deg`、`save_cam_pitch_deg`）。
     - 精确写回世界时钟 `CClock`（`0x0ab5cdd0/d4/d8` `HH:MM:SS`，沉降期间暂挂 `[0x08004560]=1`，开始回放第 0 步瞬间解冻 `=0`）与天气（`ForceTypeNow` `0x02371e60` + 若录制了精确插值则同步写回 `0x0ab46190/94/98`）。
     - 等待 DirectStorage 静默沉降（复用 `diag_teleport` 判据：`ds_inflight <= 2`、`reqs/s <= 2000`、`MiB/s <= 68` 连续 2.0 s）。
  4. **落位对齐校验（`placement_alignment`）**：沉降后立即实测落位残差并记入 `replay_report.json`（阈值：`ped_pos_err_m <= 0.50 m`、`ped_heading_err_deg <= 5.0°`、`cam_heading_err_deg <= 5.0°`、`cam_pitch_err_deg <= 5.0°`、`clock_err_sec == 0 s`、`weather_match == true`）。若录制时主角位于载具内（`save_in_vehicle == true`）而安全屋读档未恢复载具，诚实记入 `missing += ["vehicle_not_restored_after_safehouse_spawn"]`。
  5. **Step 0 启动瞬间**：最后一次精确回写 `CClock`（`HH:MM:SS`, `paused=0`）及 3 个全局 64-bit `mthRandom` 种子（`0x06df5b88`、`0x0ab7ef38`、`0x0ab4e7c0` -> `rng_seeds.at_save`），拍下 `frame_start.png`，进入 `Replaying`。

### 6.4 原始输入注入与零补丁 `fwTimer` 逐帧 `dt` 驱动
1. **宿主输入完全隔离**：重放期间 `pc_input.rs` 跳过 `XInputGetState` 与 `GTA6_AUTO_SCRIPT`；`pc_kbm.rs` 忽略宿主真机 `WM_KEYDOWN/UP/SYSKEY*`、`WM_INPUT`、`WM_MOUSEMOVE`、焦点切换与热插拔消息（避免桌面焦点变动干扰回放）。
2. **按唯一 `rage_game_frame` 索引的因果步进表**：
   - 将 `replay.json["dt_frames"]` 按唯一 `rage_game_frame` 去重映射为步进序列 `step = 0..total_steps`（解决淡入期间 Present 高于逻辑帧频率的问题，实测 28.38 s 稳态累积误差仅 `0.001 s`）。
   - 将 `input_trace.bin` 每条事件按 `delta_gf = event.rage_game_frame - start_rage_game_frame` 挂载到对应步进并保持帧内原序，逐类回灌：
     - `KEY_WND` -> `KbmCollector::push_wnd_key_message`
     - `KEY_RAW` -> `KbmCollector::push_keyboard_packet`
     - `MOUSE_RAW` -> `KbmCollector::push_mouse_packet`
     - `MOUSE_MAP_POS` -> `store_client_cursor` + `MAP_CURSOR_ACTIVE`
     - `PAD_STATE` -> 16-bit 反量化回写 `PcGamepadState` 并保持至下一次状态变更
     - `FOCUS_DEVICE` -> `on_focus_lost` / `on_focus_gained` / `on_device_removed`
3. **`fwTimer::Update` 逐帧 `dt` 注入（零新增 EXE 补丁，兼容现网 `snap.exe`）**：
   - 反汇编 `CApp::RunUpdate`（`0x00812620`）与 `fwTimer::Update`（`0x022264d0`）确认：既有导出 `gta6_native_diag_main_sync`（`0x008126a2`）返回后约 100 ns 即执行 `0x008126c6: call 0x022264d0`；后者通过 `(QPC() - [0x07446270]) * [0x09e4f5c0]` 计算原始 `xmm7 (raw_dt_sec)` 并经 `0x02226040` 同步推进全部 8 个 `fwTimer::Clock`。
   - 重放步进时，在 `gta6_native_diag_main_sync` 返回前将 `sm_LastQpc`（`[exe + 0x07446270]`）设为 `cur_qpc - round(desired_dt_sec / qpc_to_sec)`，即可将误差 `< 0.001 ms` 的精确 `dt` 注入全部 8 个 RAGE 时钟，同时将同帧 `dt` 喂给 `pc_kbm` 的键盘渐进转向斜坡。
   - **`dt` 模式取舍**：默认 `recorded`（按录制逐帧 `unpaused_dt_sec` 喂入，与 `input_trace.bin` 的 `rage_game_frame` 及物理子步数严格对齐）；同时提供 `fixed60`（16.667 ms）、`fixed30`（33.333 ms）与 `wall`（不覆写，便于消融对比）。

### 6.5 轨迹采集、分歧判定与画面落盘（`replay_out/`）
每次 `--replay` 在 `<replay_out>`（默认 `<mark_dir>/replay_out`，不覆盖源 F9 包）产出：
- **`replay_report.json`**：
  - `schema_version`: `1`
  - `verdict`: `"reproduced"` | `"diverged"` | `"checkpoint_only_diverged"` | `"placement_failed"` | `"build_or_asset_mismatch"` | `"invalid_bundle"`
  - `mark_dir`, `slot_used`, `dt_mode`, `network_offline_enforced` (`true`, 40 处构建期离线禁用)
  - `build_check`: `{ matched, allow_mismatch, expected_exe_blake3, actual_exe_blake3, expected_rpf9_sha256, actual_rpf9_sha256, expected_rt_geom_sha256, actual_rt_geom_sha256, dll_size_changed }`
  - `placement_alignment`: `{ aligned, ped_pos_err_m, ped_heading_err_deg, cam_heading_err_deg, cam_pitch_err_deg, clock_err_sec, weather_match, recorded_pos, replay_pos, ... }`
  - `summary`: `{ total_steps, completed_steps, compared_steps, max_ped_pos_err_m, rms_ped_pos_err_m, end_ped_pos_err_m, max_ped_heading_err_deg, max_cam_heading_err_deg, max_cam_pitch_err_deg, max_clock_err_sec, recorded_dt_sum_sec, replay_dt_sum_sec, events_injected_total, events_kbm, events_pad }`
  - `tolerances`: `{ ped_pos_m: 0.50, ped_heading_deg: 10.0, cam_heading_deg: 10.0, cam_pitch_deg: 8.0, clock_sec: 2, min_consecutive_steps: 3 }`
  - `first_divergence`: `null` 或 `{ step_idx, recorded_native_frame, recorded_rage_game_frame, replay_native_frame, replay_rage_game_frame, t_since_start_sec, metric, recorded_value, replay_value, delta, probable_cause }`
  - `artifacts`: `{ trajectory_tsv, video_mp4, frame_start_png, frame_mark_png, frame_diverge_png, extra_png_count }`
  - `missing`: 诚实列出未恢复/非确定性项（如 `mission_transient_script_stack`、`vehicle_not_restored_after_safehouse_spawn`、`thread_local_mth_random_and_crt_rand`、`async_streaming_and_worker_schedule`）。
- **`replay_trajectory.tsv`**：逐帧记录 `step_idx`、`replay_nf`、`replay_gf`、`anim_sim_ms`（相对 `g_GameTimer.time_ms` 动画模拟时钟）、`ped_x/y/z/h`、`cam_x/y/z/h/p/fov`、`clock`、`weather`、`in_veh`、`veh_type`、`autosave_dis`、`scene_id`、`cutscene`、`pause_flags`、`rec_ped_x/y/z/h`、`rec_cam_h/p`、`pos_err_m`、`cam_h_err_deg`。
- **回放画面**：复用 `user_mark.rs` 既有 D3D12 硬件 H.264 编码器与无损 PNG 回读，输出 `replay.mp4` + `replay_frames_pts.tsv` + `frame_start.png` + `frame_mark.png` + `frame_diverge.png`（可选 `GTA6_REPLAY_DUMP_PNG_EVERY=N` 额外抽帧/逐帧 PNG）。
