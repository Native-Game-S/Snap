# R 星 Logo 开场加速 / 音频撕裂根治 / `MEM_PRESSURE` 高频震荡修复报告（2026-12-24）

> **目标与边界**：基于 `doomsday 0.0.11`（`83b1c12`）实机手玩归档 `build/playtests/session_20261224_223231`（27.5 分钟）中用户确认的 3 项问题（① 开场 R 星 Logo 5.75× 加速；② 44.1 kHz / 48 kHz 音频撕裂；③ `MEM_PRESSURE` `NORMAL ↔ MODERATE` 高频震荡），实施纯 Windows / D3D12 原生修复。坚持**零新增运行时桥、零伪造音频/静音补帧、零画质/采样率/混响降级、不要求用户修改系统音频采样率**。本轮**仅提交本地 `master`、未推 GitHub、未发版**。

---

## 1. 基线、回滚标签与提交链

- **回滚标签**：`pre-0.0.12-fixes` = `83b1c12`（`doomsday 0.0.11` 洁净基线）
- **提交链（小步分类提交，全部在 `<repo>` `master`）**：
  1. **`8612b82`**（`平台服务 / 测试`）：修复 `BinkHandle +0x11c` 越界读与 `gta6_pc_video_pause(bink, 0)` 无条件清零帧时钟导致的开场 Logo 5.75× 加速，改用无漂移单调截止时钟 `BinkPacing`，补 2 项单测。
  2. **`fa2a08e`**（`平台服务 / EXE 改写 / 诊断 / 测试`）：`pe_relinker` 空间音频环由 4 块扩至 12 块（`4,096 → 12,288 B`，`21.33 → 64.00 ms`）并挂接第二路径 `audSpatialFill` P2 诊断探针（`0x043ae49d`）；`pc_audio.rs` 补齐 P1/P2/合计数/混音 CPU%/`retire_async` 诊断、将 Opus 槽退役改为非阻塞异步释放、使多核工作池亲和掩码避开音频 `TIME_CRITICAL` 独占核（16 线程下排除 CPU 13 `0x2000` → `0xdfff`）；同步 `gta6_platform.def` 与 `bridge_inventory_items.md`，补 3 项单测。
  3. **`45def8a`**（`原生后端 / 测试`）：修正 `mem_pressure.rs::classify_pressure` 的 `NonLocal` 阈值与宽滞回，按本地显存占比或系统可用内存门控，保留 4/5 GiB 硬兜底与 8/12 GB 显卡、16 GB 内存保护，扩充阈值与滞回边界单测。
  4. **`cd5c2ff`**（`文档`）：同步 `docs/native/bridge_inventory_items.md` 导出与补丁行号台账（`4B 358 / 5B 1399`）。
  5. **`87df76d`**（`诊断 / 平台服务`）：① `pc_bink.rs` 补录实播视频 `first_decode_time` 与真实播放 `BinkClose(<fp> WxH, last_frame=N/M, decoded=D, dur=X.XXXs)` 日志（防止早期 512×512 探测日志配额用完后吞掉 Logo 关流耗时）；② `safety.rs` 在 `handle_platform_blackbox_capture(kind == 1)`（未处理 SEH 崩溃转储）写 `MiniDumpWriteDump` 前标记 `WATCHDOG_EXITING` + `SUBMISSION_FROZEN`，改走 8 秒退场兜底，避免 ~4 s 写转储挂起全部线程时误触发 3 秒 `gpu_wd_thread_blocked (0xDEAD6902)` 假熔断；同步 `bridge_inventory_items.md` 行号。

---

## 2. 三项问题的根因确认与修复细节

### 2.1 开场 R 星 Logo 5.75× 加速（`8612b82` + `87df76d`）

- **实锤根因（双 bug 叠加）**：
  1. **结构体 `+0x11c` 越界读**：反汇编确认 EXE `0x0442f412..0x0442f42a` 读取 `[rcx+0x11c]`（原生 `BINK.Paused`），而修复前 `runtime/platform/src/pc_bink.rs` 中 `BinkHandle` 仅 `0x118` 字节，导致游戏越界读到相邻堆脏数据，只要非零就会每渲染帧重复调用 `gta6_pc_video_pause(bink, 0)`；
  2. **重复 `pause==0` 无条件重置限速时钟**：修复前 `gta6_pc_video_pause` 只要收到 `pause==0`（无论句柄此前是否真的处于暂停态）就把帧节拍时钟清空为 `None`，紧接着 `0x002ef198 → 0x0442f9f1` 调用的 `gta6_pc_video_wait` 见 `None` 立即返回 `0`（不等待），致使 3840×2160、450 帧 @ 30.00 fps 的开场 Logo（`3759b798a55e.mp4`，应播 ~15.0 s）按 ~172 fps 在 `2.61 s` 内播完（5.75× 加速），同类 30 fps 过场视频一并受波及。
- **反汇编全量核查**：逐一复核 EXE 访问 `BinkHandle` 的全部偏移（`+0x00` width、`+0x04` height、`+0x08` frames、`+0x0c` frame_num、`+0x10` last_frame_num、`+0x14` frame_rate、`+0x18` frame_rate_div、`+0x1c` read_error、`+0x11c` paused），确认无其他越界字段，且原生 `BINK` 头部边界之外从 `+0x220` 起完全安全。
- **修复位置**：
  - [pc_bink.rs](runtime/platform/src/pc_bink.rs#L90-L115)：扩充 `BinkHandle`，在 `+0x11c` 显式布局 `pub paused: u32`、保留 `_pad2: [u8; 0x100]` 并将内部 `state` 指针迁至 `+0x220`（加编译期 `offset_of!` 静态断言）；
  - [pc_bink.rs](runtime/platform/src/pc_bink.rs#L422-L460)、[pc_bink.rs](runtime/platform/src/pc_bink.rs#L907-L985)：新增无累计漂移单调截止时钟 `BinkPacing`；`gta6_pc_video_pause` 同步更新 `h.paused` 且**仅在真实 `paused: true → false` 切换时重置节拍时钟**，重复 `pause == 0` 保持原截止时间；
  - [pc_bink.rs](runtime/platform/src/pc_bink.rs#L715-L745)：为 `decoded_count > 0` 的实播视频输出精确 `BinkClose(<fp> WxH, last_frame=N/M, decoded=D, dur=X.XXXs)` 日志。

### 2.2 音频撕裂根治（`fa2a08e`，44.1 kHz 与 48 kHz 端点通用）

- **44.1 kHz 端点实机 COM 探测结论**：
  - 在本机真实默认端点 `Line (Steinberg UR22mkII)`（系统共享混音格式 `44,100 Hz`）上直接探测 Windows `ISpatialAudioClient::IsAudioObjectFormatSupported`：Windows Spatial Audio 架构级拒绝 `44,100 Hz`（返回 `AUDCLNT_E_UNSUPPORTED_FORMAT = 0x88890008`），仅支持 `48,000 Hz`（`GetMaxFrameCount = 480`，即每回调 `10 ms = 1,920 B`），下游 `48 kHz → 44.1 kHz` 由 Windows `audiodg.exe` 音频引擎原生重采样完成（本侧零运行时格式/采样率翻译，零桥）。
  - 在此架构下，先前 A2 仍偶发撕裂的三大物理瓶颈是：
    1. **空间音频环太浅**：`0x01e7f5bd` 处 `m_NumRingBlocks = 4`（`4 × 1,024 = 4,096 B` = `21.33 ms`，减去 WASAPI 单次 10 ms `1,920 B` 抽走后仅余 ~11 ms，实测最小裕量贴底至 `100 B / 0.52 ms`），遇 USB/44.1 kHz 回调抖动即触发 `audSpatialFill` 整块跳写（`0x043ae04b` 路径 1 与 `0x043ae49d` 路径 2）；
    2. **Opus 关流/重置同步阻塞混音线程**：`pc_audio.rs` 原 `drain_opus_slot` 在 `TIME_CRITICAL` 混音线程中自旋/条件变量等待后台 Opus 解码线程结束；
    3. **多核工作池争抢音频独占核**：R2 `d04eadd` 将工作池掩码放宽至 `0xffff` 时未避开音频 `TIME_CRITICAL` 线程绑定的 CPU 13（`0x2000`）。
- **RAGE 空间环扩容静态全量验证**：反汇编 `InitStreams`、`AllocateRings`、`Ring::Init`、`RingWrite`、`RingRead`、`HasSpace` 全部 6 个相关函数，确认环字节大小与取模 100% 由运行时字段 `[rsi+0xc]`（`m_NumRingBlocks * 1024`，通过 `div dword ptr [rsi+0xc]` 取模，无 2 的幂次硬编码假设）动态驱动。将 `m_NumRingBlocks` 从 `4` 扩至 **`12`**（`12,288 B = 64.00 ms`，增加 `42.67 ms` 缓冲深度，仍落在 EBU/ITU `45 ms` 唇音同步容忍阈值内，且只增单条流 `+8 KiB`）。
- **修复位置**：
  - [tools/pe_relinker/src/main.rs](tools/pe_relinker/src/main.rs#L8633-L8660)（补丁 `audio_spatial_ring_12blk_01e7f5bd`，`0x01e7f5bd`）：将空间音频环块数由 `4` 改为 `12`（`4,096 B → 12,288 B`）；
  - [tools/pe_relinker/src/main.rs](tools/pe_relinker/src/main.rs#L8738-L8785)（补丁 `audio_diag_spatial_fill_p2_043ae49d`，`0x043ae49d`）+ [gta6_platform.def](runtime/platform/gta6_platform.def#L177) + [pc_audio.rs](runtime/platform/src/pc_audio.rs#L2656-L2700)：补齐第二条 `audSpatialFill` 路径（P2）的默认关闭诊断埋点（`GTA6_DIAG_AUDIO=1`），并在 `[DIAG_AUDIO]` 中同时上报 `p1=(fills/skips/min_b)`、`p2=(fills/skips/min_b)`、合计数、`mix cpu%`、`retire_async`；
  - [pc_audio.rs](runtime/platform/src/pc_audio.rs#L1707-L1850)：将 Opus 槽改为 `Arc<OpusStreamInst>` + `(sidx, epoch)` 队列 + **`retire_opus_slot` 非阻塞退役**（工作线程在锁外解码到线程局部 `TL_PCM`，仅在 `job.epoch == ctrl.epoch && !inst.cancelled` 下写回 `out_ptr` 并置 `4 → 5`，退役槽由最后一个持有者锁外自动释放，绝不阻塞 `TIME_CRITICAL` 混音线程；仅进程 `init`/`shutdown` 保留 `drain_opus_slot_blocking`）；
  - [pc_audio.rs](runtime/platform/src/pc_audio.rs#L2494-L2545)：新增 `audio_reserved_affinity_bit(available)`（`>=14` 逻辑核保留 `0x2000` [CPU 13]，`4..13` 逻辑核保留最高可用位），`clamp_affinity_mask_impl` 在放宽多核工作池掩码（`count_ones >= 2`）时自动扣除此位（16 线程下映射为 **`0xdfff`**），同时完整保留单核音频亲和绑定与工作池多核并行度。

### 2.3 `MEM_PRESSURE` 高频震荡（`45def8a`）

- **实锤根因**：`runtime/native/src/mem_pressure.rs` 原 `classify_pressure` 将 `nonlocal_usage >= 2200 * MIB` 作为无条件 `Moderate` 入口（滞回 `1760 MiB`）。在 16 GB 显存 + 48 GB 内存机器上，本地显存仅 `8.5 / 15.4 GiB (55%)`、可用物理内存 `15.5 / 47.1 GiB` 时，正常稳态 `UPLOAD`/命令分配器 `NonLocal` 在 `2.0–2.2 GiB` 附近波动，导致每 3–7 秒在 `NORMAL ↔ MODERATE` 之间横跳（手玩归档 151 次），反复触发缓存清退与重建抖动。
- **修复位置**：
  - [mem_pressure.rs](runtime/native/src/mem_pressure.rs#L97-L175)：将常规 `NonLocal` 溢出区间与本地显存占比及系统可用物理内存联动，并保留宽滞回带与绝对上限硬兜底：
    - **`Moderate` 入口**：`(vram_pct >= 75 && nl >= 1,600 MiB) || (avail_phys < 6,144 MiB && nl >= 2,200 MiB) || nl >= 4,096 MiB`；
    - **`Moderate` 保持（滞回）**：`(vram_pct >= 71 && nl >= 1,344 MiB) || (avail_phys < 6,656 MiB && nl >= 1,944 MiB) || nl >= 3,584 MiB`；
    - **`High` 入口**：`(vram_pct >= 82 && nl >= 2,048 MiB) || (avail_phys < 4,096 MiB && nl >= 2,816 MiB) || nl >= 5,120 MiB`；
    - **`High` 保持（滞回）**：`(vram_pct >= 78 && nl >= 1,792 MiB) || (avail_phys < 4,608 MiB && nl >= 2,560 MiB) || nl >= 4,608 MiB`；
    - 8 GB / 12 GB 显卡在高显存占比（`≥75%/≥82%`）或 16 GB 系统内存吃紧（`<6 GiB/<4 GiB`）时仍照常进入 `Moderate`/`High` 保护，且 `NonLocal ≥ 4/5 GiB` 仍无条件兜底。

### 2.4 顺带修复：SEH 写转储期间看门狗误报 `0xDEAD6902`（`87df76d`）

- 首次 RX 9070 Run 1 在 `t=72.2s` 偶遇既有间歇性 RAGE 崩溃（`0xc0000005 @ doomsday.exe+0x247480c`，RAGE 4096 槽延迟退役环 `[0x075d5b50]` 空虚表，已记录于 [`A2_AUDIO_MIXER_FIX_20261224.md`](A2_AUDIO_MIXER_FIX_20261224.md) §7）。`MiniDumpWriteDump` 挂起游戏全部线程约 4 秒写转储时，`gpu_watchdog` 按常规 3 秒阈误报为 `gpu_wd_thread_blocked (0xDEAD6902)` 熔断（POST `gpu_healthcheck 0.05 ms PASS`，GPU 本身未卡死）。
- 按 `AGENTS.md §6.4` 先修代码再复测：[safety.rs](runtime/native/src/safety.rs#L1724-L1740) 在 `handle_platform_blackbox_capture(kind == 1)` 进入转储前设置 `WATCHDOG_EXITING = true` 与 `SUBMISSION_FROZEN = true`，让 `MiniDumpWriteDump` 走已有的 8 秒退场兜底（正常运行时 3 秒 GPU/Present/`DeviceRemoved` 熔断规则零改动），随后先过 Wave32 WARP 75s Debug+GBV 与全量单测，再完成 8/8 趟 RX 9070 实测（0 崩溃、0 熔断）。

---

## 3. 静态门禁、单测、2-pass 确定性与 WARP 门禁（基于终态 `87df76d`）

| 门禁项 | 结果 | 关键证据 |
|---|---|---|
| Rust 5-crate 单测 | **225 / 225 PASS** | `gta6_native --lib` **91/91**、`gta6_platform` **47/47**（含 2 项新 `pc_bink` + 3 项新/改 `pc_audio` 单测）、`pe_relinker` **33/33**、`rpf9_cooker --release` **46/46**、`bink_cooker` **8/8** |
| `pe_relinker` 2-pass 确定性 | **逐字节一致** | `--cpu-profile auto`: `83C74B0719F4F91FE17119170FAC5DC5F2B81C43565F63B46C0F76A15262DCCE`（与 `assets/doomsday.exe` 一致）；`--cpu-profile compat`: `9BD9BDE2593384B5B8970CC271AD0E147D8D5C8CA7CE70A5D79BE275070407C4` |
| `doomsday_platform.dll` `fmaf` 审计 | **0 命中** | `total_imports=148, fma_hits=0 []` |
| `bridge_guard.py --report --check-inventory` | **PASS (`exit 0`)** | `runtime/` 总行数 **`120,422`**（`minidump=183, native=95,297, platform=24,942`）；**桥特征标记总数 `5`**（`DepthUavBlitter: 5`，**0 新增**）；`虚拟盘符桥=0`；`Xbox 风格导出=0`；EXE 补丁 **`1,399`**（`4B 358 / 5B 1399`）；`R2 剩余=2 (R2-07, R2-09)` |
| Wave32 WARP 75s Debug+GBV（隐藏桌面） | **PASS (`ExitCode=0`)** | 日志 `build/doomsday_native_warp_fix_logo_audio_memp_r2_75s.log`；`WinSta0\gta6-bench (verified=HDESK+PEB)`；`DESC_UNALIGNED_STRUCT_SUMMARY: srv=0 uav=0`；`D3D12_DEBUG_SUMMARY: total=0 distinct_ids=0 warp_id622_wave32_gt4=0`；测试后已恢复 Wave64 `assets/shaders.rpf` 与 `pc_rpf9_signatures.tsv`、删除 `build/WARP_ONLY` |

---

## 4. RX 9070 1440p 真卡验证（8/8 趟全绿）

- **公共条件**：全部经 `<gpu-queue>/queue.ps1 -Owner main` 排队，在隐藏隔离桌面 `WinSta0\gta6-bench`（每趟 `verified=HDESK+PEB`）执行；全部 8 趟 PRE/POST `gpu_healthcheck 100` PASS（`0.02–0.06 ms`），`ExitCode = 0`，`d3d12_errors = 0`，`fg_fresh_pso = 0`，全部 19/19 张输出 PNG `magenta = 0`。
- **宿主音频环境**：本机真实默认音频端点 `Line (Steinberg UR22mkII)`（**`44,100 Hz` 系统混音格式，未修改任何系统设置**）。
- **证据根目录**：`<repo>\build\runs\20261224_fix_logo_audio_memp_r2\`

### 4.1 项 ①：开场 R 星 Logo（`3759b798a55e.mp4`，3840×2160，450 帧 @ 30.00 fps）

- **理想播放时长**：`449 / 30 = 14.967 s`；修复前（`0.0.11`）：`2.61–2.65 s`（5.75× 加速）。
- **修复后 8/8 趟实测**：全部稳定 **`14.947 s – 14.951 s`**（与理想 30.00 fps 偏差 `< 0.02 s`）：
  - `newgame_diag_audio`: `BinkClose(3759b798a55e 3840x2160, last_frame=450/450, decoded=450, dur=14.951s)`（同时后续过场视频 `17a4befc2912` 217/217 `7.202s`、`ab67e6de152d` 127/127 `8.156s`、`71fa6975bafa` 256/256 `12.334s` 均按原生帧率平稳播放）；
  - `city_1209_clean`: `dur=14.950s`；`city_1209_prof_audio`: `dur=14.950s`；`drive_clean`: `dur=14.948s`；`drive_long_audio_memp`: `dur=14.948s`；`drive_real_clean`: `dur=14.949s`；`drive_highway_audio`: `dur=14.947s`；`drive_real_long90_audio_memp`: `dur=14.950s`。

### 4.2 项 ②：音频（`GTA6_DIAG_AUDIO=1`，本机 44.1 kHz UR22mkII，全 5 趟统计）

| 场景（日志目录） | 全程空间填环 `fills` (`p1 / p2`) | `spatial skips` | 最小环裕量 `margin_min_b`（相对修前 `100 B`） | 平均环裕量 `margin_avg_b` | `mix cpu%`（均/峰） | `clamps` / `opus err` / `xma2 err` | `opus retire_async`（非阻塞） |
|---|---:|---:|---:|---:|---:|---:|---:|
| `newgame_diag_audio`（过场对话） | `20,606` (`20,606 / 0`) | **0** | **`6,884 B`** (`35.9 ms`, 68.8×) | `9,536 B` | `2.80% / 7.60%` | `0 / 0 / 0` | `4` |
| `city_1209_prof_audio`（市中心漫游 + PROF） | `21,868` (`21,866 / 2`, `p2_min=10,340 B`) | **0** | **`7,524 B`** (`39.2 ms`, 75.2×) | `9,483 B` | `14.48% / 35.20%` | `0 / 0 / 0`（`late5ms=2`） | `20` |
| `drive_highway_audio`（US-1 跨海高速驾驶） | `23,832` (`23,832 / 0`) | **0** | **`7,652 B`** (`39.9 ms`, 76.5×) | `9,542 B` | `12.19% / 27.80%` | `0 / 0 / 0`（`xma2 act_max=96`） | `26` |
| `drive_long_audio_memp`（90 s 室内外环境） | `29,472` (`29,470 / 2`, `p2_min=10,340 B`) | **0** | **`7,268 B`** (`37.9 ms`, 72.7×) | `9,520 B` | `9.98% / 23.70%` | `0 / 0 / 0` | `55` |
| `drive_real_long90_audio_memp`（90 s 户外驾驶） | `30,290` (`30,290 / 0`) | **0** | **`7,140 B`** (`37.2 ms`, 71.4×) | `9,576 B` | `12.84% / 24.40%` | `0 / 0 / 0`（`xma2 frames=284,542`） | `61` |
| **5 趟合计** | **`126,068` (`126,064 / 4`)** | **`0` (`0.000%`)** | **`6,884 B`（`35.9 ms`）** | **`~9,530 B`** | 稳定，零满核 | **`0 / 0 / 0`** | **`166` 次全非阻塞** |

- **亲和掩码避核实证（`[DIAG_AFFINITY]`）**：5/5 趟日志确认 RAGE 全部多核工作池请求掩码（`0xff`、`0x1f00`、`0x3f00`、`0x3fff`、`0xffff`）均被精确收敛至 **`0xdfff`（`ok=1`）**，CPU 13（`0x2000`）100% 留给音频 `TIME_CRITICAL` 线程独占。
- **P2 第二路径验证**：`city_1209_prof_audio` 与 `drive_long_audio_memp` 均真实捕获到 P2 路径填环（各 2 次，`p2_min = 10,340 B`，`skips = 0`），证实 `0x043ae49d` 埋点生效且已受益于 12 块环。

### 4.3 项 ③：`MEM_PRESSURE` 稳定性与 1440p 稳态 / AGENTS §4 指标对照

- **`MEM_PRESSURE` 切换次数**：**全部 8/8 趟（含两趟 90 s 长跑）均为 `0` 次切换**（全程稳定 `NORMAL`；`city_1209_prof_audio` 实测 `DXGI LOCAL VRAM = 7,916.9–8,091.5 MiB / 15,419.5 MiB` [`over_budget=false`]，`DXGI NON_LOCAL = 1,993.4–2,001.4 MiB / 31,131.1 MiB`，对比手玩归档 151 次震荡完全消除）。
- **固定回归帧与画面目检**：
  - `"是为了我妈才偷的"`：`newgame_diag_audio\captures\out_f27335_t51.0s.png` 目检通过（`t_anc=51.01s`，露西亚/杰森构图、光照、口型及中文字幕 `"是为了我妈才偷的。 哇哦。"` 与 Xbox 实机等价，9/9 PNG `magenta=0`）；
  - 开放世界市中心（`city_1209_clean`）及 US-1 跨海高速/户外驾驶（`drive_real_clean`、`drive_highway_audio`、`drive_real_long90_audio_memp`）全部 10/10 截图目检正常、`magenta=0`。
- **RX 9070 `2560×1440` 1:1 稳态与 `0.0.11`（`r_011_merge_verify`）对照**：

| 场景 | 统计窗口 | 均值 ms/f (fps) | 1% low ms (倍率) | `>33.3 ms` (max) | `0.0.11` 参照 / 备注 |
|---|---|---:|---:|---:|---|
| `newgame_diag_audio` | `t_anc 0..54s` / `30..54s` | `15.37` (`65.06`) / `15.29` (`65.41`) | `32.27` / `29.97` | `11` / `2` | 回归帧 `t_anc=51.0s` 等价（注：带 `DIAG_AUDIO=1`） |
| `city_1209_clean` (`PROF=0`) | `t_settle 0..30s` (`n=1,638`) | `18.32` (`54.60`) | `30.84` (`1.684×`) | `3` (`42.44 ms`) | `0.0.11`: `17.79 ms / 24.62 ms / >33.3=0`（见下方宿主机 CPU 噪声说明） |
| `city_1209_prof_audio` (`PROF=1`) | `t_anc 29.3..59.3s` (`n=1,558`) | `19.25` (`51.94`) | `32.00` (`1.662×`) | `2` (`46.21 ms`) | **`Global GPU Busy = 17.270 ms`（快于 `0.0.11` 的 `17.700 ms`）** |
| `drive_real_clean` (`PROF=0`) | 户外驾驶 `t_settle 10..35s` (`n=1,291`) | `18.76` (`53.31`) | `26.80` (`1.428×`) | **`0`** (`32.55 ms`) | `0.0.11 drive_m011`: `19.13 ms / 24.91 ms / >33.3=0`（均耗时略快，`>33.3=0`） |
| `drive_highway_audio` (`DIAG_AUDIO=1`) | US-1 高速 `t_settle 10..40s` (`n=1,560`) | `19.24` (`51.97`) | `26.88` (`1.397×`) | **`0`** (`29.87 ms`) | 全程 `>33.3=0`、`spatial skips=0/23,832` |
| `drive_real_long90_audio_memp` | 90 s 户外驾驶 `t_settle 10..95s` (`n=5,081`) | **`16.53` (`60.48`)** | `25.56` (`1.546×`) | `1` (`38.55 ms`) | 85 s 长跑 `MEM_PRESSURE=0`、`spatial skips=0/30,290` |

- **宿主机前台 CPU 噪声诚实披露**：`city_1209_*` 跑测窗口期间宿主机可见桌面 PerfCounters 实测 `LoadPercentage=29%`（`msedge 84%` 单核 + `todesk 29%` + `dwm`），叠加工作池由 16 核收窄至 15 核，造成 `city_1209` CPU 侧 1% low 波动（`+5–6 ms`），而 `Global GPU Busy` 实际由 `17.700 ms` 降至 **`17.270 ms`**（`-0.43 ms`），户外驾驶 `drive_real_clean` / `drive_highway_audio` 保持 **`>33.3 ms = 0`**。
- **AGENTS §4 运行时搬运量（`city_1209_prof_audio/profile_report.txt`）**：
  - 上传环用量：`0.0 B/f`（`wraps = 0`）
  - 每帧 BIG0 `CopyBufferRegion` 拷贝量：`0.0 B/f`（`calls = 0`）
  - 纹理重传次数：`0.00/f`（`tot = 0`）
  - 每帧动态 CBV + BoundedSRV 数量：`0.00/f`（`tot = 0`）
  - 每帧新建描述符：`23,243.69/f`（`persistent = 53.85/f`, `big0_transient = 23,189.84/f`, `inline_r0_views = 0.00/f`）
  - 前台现编 PSO：`fg_fresh_pso = (gfx=0, mesh=0, comp=0)`

---

## 5. 给用户的手测清单

1. **开场 R 星 Logo**：正常启动游戏，目测 R 星 Logo 动画完整播放 **~15 秒**（不再 2–3 秒快进播完），随后主菜单与新开局/读档过场流畅衔接；可在 `doomsday.log` 中搜索 `BinkClose(3759b798a55e` 核对 `last_frame=450/450, dur=14.9xxs`。
2. **声音撕裂复测（无需修改系统 44.1 kHz 设置）**：保持 UR22mkII 默认 44.1 kHz，分别在①新开局/对话过场、②市中心密集行人/车流步行、③高速驾车切换电台与引擎轰鸣中听感复核是否还有偶发“咔哒/撕裂”爆音；如需量化复查可临时带 `GTA6_DIAG_AUDIO=1` 启动，查 `doomsday.log` 中 `spatial=(... skips=0 margin_min_b=...)` 确认 `skips=0` 且 `margin_min_b` 保持在 `6,000+ B` 区间。
3. **长时间游玩 `MEM_PRESSURE` 无震荡**：连续游玩 15–30 分钟（跨区驾车/进出室内），打开 `doomsday_native.log` 搜索 `MEM_PRESSURE`，在 16 GB 显存 + 充裕系统内存下应为 **0 次**或仅在真实显存/内存吃紧时偶发，不再出现每 3–7 秒 `NORMAL ↔ MODERATE` 来回横跳。

---

## 6. 遗留与诚实边界

1. **1440p §4 三线性能目标尚未全面达标**：RX 9070 1440p 1:1 最高画质下，`city_1209` / `drive` 平均耗时（`18.32–19.24 ms`，GPU Busy `~17.27 ms`）与 1% low 倍率（`1.397×–1.684×`）尚未全面达到 `≤16.67 ms` 与 `≤1.25×` 目标（本轮为三项 Bug 修复轮，非性能冲刺轮）。
2. **跨环境真机复验范围**：本轮未租用 Win10 / RTX 4060 Ti 机器，也未在真实 8 GB 显存或 16 GB 物理内存低配机上实机跑 `MEM_PRESSURE` 压力触发（低显存/紧内存保护分支目前由 `mem_pressure.rs` 单元测试覆盖，8/12 GB 真机长跑保护与 48 kHz 端点真机复核待后续发版前/反馈包实证）。
3. **16 核独占 1 核对满载 CPU 场景的微小权衡**：将多核工作池从 16 逻辑核收窄至 15 核以保障音频零欠载，在宿主机后台无额外重负载时影响极小，但当宿主机同时跑高 CPU 前台程序（如本轮测试期 `msedge+todesk` 占 29%）时，`city_1209` CPU 侧 1% low 仍有波动；后续若再做低帧专项可在洁净桌面下对比 15 核与 16 核差值。
4. **既有偶发 RAGE `0x0247480c` 崩溃未在本轮根治**：首次 Run 1 偶遇一次既有的 RAGE 延迟退役环空虚表崩溃（`doomsday.exe+0x247480c`，见 `A2_AUDIO_MIXER_FIX_20261224.md` §7），本轮修复了崩溃写转储误报看门狗的问题（`87df76d`），随后 8/8 趟真卡均未复现（0 崩溃），但该 RAGE 引擎侧偶发竞态本身仍列为既有待查项。
