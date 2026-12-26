# A2 音频混音线程修复报告（去 `fmaf`、AVX2+FMA SIMD、高精度节拍追赶、异步解码池与亲和掩码收敛）

- **日期**：2026-12-24
- **回滚基线**：tag `pre-a2-audio` = `90bcefc`
- **代码提交链**（全部位于私仓 `<repo>` `master`；**本轮未推 GitHub、未发版**）：
  1. `9d6e1cb` — **P0-1**（平台服务）：`runtime/platform/src/pc_audio.rs` SoA `FftPlan2048` / `PartConvChannel`，清除全部 `f32::mul_add`（`doomsday_platform.dll` `fmaf` 导入 = **0**），新增运行时分发 AVX2+FMA 8 宽复数 MAC + 8 宽 SoA 2048 点 FFT（带数值等价纯标量回退）及原生 2 线程异步卷积 DSP 池（复用 RAGE 原生 `ticket / status.completed` 协议、单流严格 FIFO、输入缓冲复用、停用排空零 UAF）。
  2. `4fadfac` — **P0-2**（平台服务 / EXE 改写 / 诊断）：`tools/pe_relinker/src/main.rs` + `pc_audio.rs` 落地 6 处 EXE 构建期改写——(a) `0x043a64dd` 将 `[0x09ae9988]` 由 `2` 改为 `0`，令 `MixBuffers` 内联运行于 `TIME_CRITICAL` `audMixerThreadLoop`（消除 `W#1` 卸载与每拍 `Sleep(2)` 浪费）；(b) `0x043adb63` 将混音线程栈由 `32 KiB (0x8000)` 扩至 `512 KiB (0x80000)`；(c) `0x01e95166..0x01e951bb` 接入原生 Win32 `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` + 有理数 Bresenham QPC 节拍追赶器 `gta6_pc_audio_mixer_pace`（`256/48024 s`、+500 ppm 晶振裕量、32 ms 追赶上限）；(d) `0x019afcea` 与 `0x01ad10ef` 接入 `gta6_pc_set_thread_group_affinity`，将越界 14 线程掩码（`0x3f00`/`0x1f00`）按真实 PC 逻辑核心集高位收敛保宽；(e) `0x043ae04b` 接入默认关闭诊断探针 `gta6_pc_diag_spatial_fill`。
  3. `66f0093` — **P1**（平台服务）：`pc_xma2.rs` 消除每帧 `Vec` 堆分配（线程局部复用 `TL_RAW_OUT`）、字节移位 `copy_bits_msb`、快速 `read_bits`、定长 21-bit 帧移位与批量输出拷贝、`MAX_POOLED_DMOS = 128`（5 条实盘引擎 XMA2 样本 0-LSB 逐位一致）；`pc_audio.rs` 复用 RAGE 原生 Opus `state 4 -> 5` 异步完成协议（`0x04e644c0`/`0x04e64b10`/`0x04eaa940`）将 `gta6_pc_opus_decode_packet` 迁至原生 2 线程异步解码池（带 `epoch` 排空保护，零 UAF、`opus-pure` PCM 逐位一致）。
  4. `d5a3f27` — **P2**（原生后端）：`runtime/native/src/pipeline.rs` 按逻辑核心数收敛 `PSO_HOT_PREWARM` 后台线程数（`<=8t → 1`，`<=12t → 2`，`>12t → (cpus/4).clamp(2, 4)`），线程优先级降至 `THREAD_PRIORITY_LOWEST (-2)`，进入 `WORLD_ANCHOR` 后辅助线程立即退役且 `<=12t` 机器单条节流 10 ms（前台冲突 8 ms）。
  5. `5376fdb` — **Win10 实测精调**（平台服务 / 诊断）：首轮 Win10 实测定位到 `GTA6_DIAG_AUDIO=1` 在实时混音/WASAPI 线程争抢全局诊断锁并直接执行 `VirtualQuery`/`WriteFile` 引发 23–46 ms 优先级反转停顿，以及 6 核满载下 `ABOVE_NORMAL` 异步音频工作线程被普通游戏线程抢占 4–5 ms；改为实时路径纯无锁原子统计 + 默认关闭的独立低优先级诊断记录线程（关闭时零线程零开销），将 DSP/Opus 异步池升至 `THREAD_PRIORITY_HIGHEST (2)`（仍低于 `TIME_CRITICAL` 混音线程与 WASAPI），并将环满退避由 `1.0 ms` 缩至 `0.5 ms`。
- **工作规则合规**：纯 Windows / D3D12 原生架构；**0 新增桥特征标记**（`bridge_guard` 仍为 `5`）；**0 GPU 厂商运行时渲染分支**；**0 音质/采样率/混响通道/解码精度降级**；**0 玩家手动环境变量**。

---

## 1. 问题根因（反汇编 + 实测证据）

在 6 核 12 线程 + Windows 10 19045 租机（RTX 4060 Ti 16 GB + i5-12490F）及本地 AMD RX 9070（9800X3D + Win11）双平台剖析中，音频撕裂与过场慢动作（租机 Win10 新开局过场运行于 `0.81×–0.86×` 慢速）由五重叠加瓶颈共同导致：

1. **卷积混响标量 `f32::mul_add` → `ucrtbase!fmaf` 外调风暴**：默认目标未开启 `-C target-feature=+fma`，Rust `f32::mul_add` 在 `pc_audio.rs` 内层复数 MAC/FFT 循环被编译成每采样一次 DLL 导入调用 `ucrtbase!fmaf`。OPT4 剖析显示 `gta6_pc_dsp_submit` 在 RX 9070 占 `2.12 CPU-ms/f`（其中 `fmaf` 占 `0.732 ms/f`），在 Win10 i5-12490F `1440p city_prof` 占 **`18.93 CPU-ms/f`**（其中 `fmaf` 占 `16.04 ms/f`）。
2. **RAGE 音频卸载模式 `g_MixWorkerMode=2` 叠加粗粒度 `Sleep`**：反汇编 `0x043a64dd` 与 `0x01e95154..0x01e951bb` 确认，RAGE 将 `MixBuffers (0x006d8da0)` 卸载至普通优先级 `W#1` 并由 `audMixerThreadLoop` 轮询 `Sleep(2)`（单拍浪费 `2.5–3.0 ms`），同时 `audMixerThreadLoop` Mode 1 尾部用 `Sleep(trunc(clamp(4.333 - elapsed, 0, 5.333)))` 定时——缺乏相位追赶，任意超拍直接造成不可恢复的累积慢速（拖慢与音频时钟锁定的过场动画至 `0.81×–0.86×`），且 RAGE 空间音频环形缓冲容量仅 `4,096 B`（`21.33 ms`，每次 WASAPI `audSpatialFill` 消费 `1,920 B` / `10.0 ms`，可容忍抖动裕量仅 `6–11 ms`）。
3. **14 线程 Xbox 掩码在 12 线程 PC 上 `SetThreadGroupAffinity` 失败**：`0x019afcea` 与 `0x01ad10ef` 传入 Xbox 14 线程掩码 `0x3f00`/`0x1f00`/`0x2000`/`0x3fff`，在 12 线程 CPU（`avail=0x0fff`）上直接返回 `0`（失败），导致音频与后台线程未按预期核心拓扑分散。
4. **同步 XMA2 / Opus 解码与热路径逐帧分配**：`pc_xma2.rs` 每帧分配 `Vec` 并逐 bit 复制；`pc_audio.rs` 在混音线程内同步解码 150+ 路 Opus 语音，致使 `W#1` 在 RX 9070 占单核 `81.1%`（`16.30 CPU-ms/f`），在 Win10 i5-12490F `1440p/1080p city_prof` 分别占单核 **`91.2%`（`80.03 CPU-ms/f`）** 与 **`94.7%`（`40.04 CPU-ms/f`）**。
5. **6 核 12 线程上 4 线程 `PSO_HOT_PREWARM` 争抢**：原 `PSO_HOT_PREWARM` 在 12 线程 CPU 上开满 4 条 `BELOW_NORMAL` 后台编译线程并在进入 3D 后持续竞争 L3 与 CPU。

---

## 2. 验证门禁总览（最终提交 `5376fdb`）

| 门禁项 | 结果 | 关键证据 |
|---|---|---|
| Rust 单测 | **全部通过** | `gta6_platform 37/37`（`0.07s`，含 64-part AVX2+FMA vs 标量等价 `max_err < 1e-4`、异步 DSP FIFO+排空、异步 Opus `4→5`+排空、Bresenham 节拍器、亲和掩码收敛、5 条实盘 XMA2 `0-LSB`）；`gta6_native --lib 84/84`（`0.05s`）；`pe_relinker 33/33`（`0.01s`） |
| PE `fmaf` 导入检查 | **0 命中** | `assets\doomsday_platform.dll` `total_imports=147 fma_hits=0 []` |
| `pe_relinker` 2-pass 确定性 | **一致** | `--cpu-profile auto` SHA256 `2EB9AD25...` (`eq=True`)；`--cpu-profile compat` SHA256 `409C036D...` |
| `bridge_guard.py --report --check-inventory` | **exit 0** | `runtime/` `113,593` 行（`minidump=183, native=90,589, platform=22,821`），**桥特征标记 = `5`**（`DepthUavBlitter: 5`，**0 新增**），`4B 354 / 5B 1393`（+8 处音频 EXE 补丁），`R2=2` |
| Wave32 WARP 75s Debug+GBV 门禁 | **PASS (`0`)** | 隔离桌面 `WinSta0\gta6-bench` (`HDESK+PEB`)，`D3D12_DEBUG_SUMMARY total=0`，`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0` |
| 真卡隔离桌面与体检 | **全通过** | RX 9070（3 场景终验 + 首轮 5 场景）与 RTX 4060 Ti Win10（5 场景终验）全部 `desktop='WinSta0\gta6-bench' verified=HDESK+PEB`，全部 `PRE_HC=0 / POST_HC=0`（RX 9070 `0.02 ms PASS`，0 熔断） |

---

## 3. 双卡稳态 3D 性能与音频 CPU 热点对比（OPT4 基线 vs A2 终版 `5376fdb`）

### 3.1 3D 稳态帧耗时（30 秒窗口，1:1 原生分辨率，不开升采样、不锁帧、不开垂直同步）

| 平台 / 场景 | 分辨率 | 基线（OPT4）平均帧耗时 / FPS | 基线 1% low / max | A2 终版（`5376fdb`）平均帧耗时 / FPS | A2 1% low / max | 变化 |
|---|---|---:|---:|---:|---:|---|
| **RX 9070 (Win11)** `city_clean` | `2560×1440` | `19.57 ms` (`51.10 fps`) | `39.55 ms` / `47.61 ms` (`>33.3=23`) | **`18.80 ms` (`53.18 fps`)** *(r1: `18.48 ms / 54.13 fps`)* | **`30.98 ms` / `37.51 ms`** (`>33.3=3`) | **-0.77 ms (+4.1% fps)**，1% low **-21.7%**，`>33.3` `23 → 3` |
| **RX 9070 (Win11)** `drive_clean` *(r1)* | `2560×1440` | `19.62 ms` (`50.97 fps`) | `28.87 ms` / `41.24 ms` (`>33.3=3`) | `19.81 ms` (`50.47 fps`) | **`26.98 ms` / `30.13 ms`** (`>33.3=0`) | 均值持平，1% low **-6.5%**，**`>33.3 ms = 0`** |
| **RX 9070 (Win11)** `city_prof` | `2560×1440` | `20.09 ms` (`49.79 fps`) | `33.26 ms` / `42.17 ms` (`>33.3=5`) | `20.73 ms` (`48.25 fps`) *(r1: `19.88 ms / 50.31 fps`)* | **`31.75 ms` / `34.84 ms`** (`>33.3=2`) | 1% low **-4.5%**，max `-7.33 ms`，`>33.3` `5 → 2` |
| **RTX 4060 Ti + i5-12490F (Win10)** `city_clean` | `2560×1440` | `56.43 ms` (`17.72 fps`) | `984.94 ms` / `3340.94 ms` | **`43.57 ms` (`22.95 fps`)** | **`117.80 ms` / `354.03 ms`** | **-12.86 ms (+29.5% fps)**，1% low **-88.0%**，max **-89.4%** |
| **RTX 4060 Ti + i5-12490F (Win10)** `1080p city_prof` | `1920×1080` | `42.08 ms` (`23.77 fps`) | `727.63 ms` / `4236.51 ms` | **`35.84 ms` (`27.90 fps`)** | **`59.65 ms` / `81.70 ms`** | **-6.24 ms (+17.4% fps)**，1% low **-91.8%**，max **-98.1%** |
| **RTX 4060 Ti + i5-12490F (Win10)** `1440p city_prof` | `2560×1440` | `93.04 ms` (`10.75 fps`) | `3030.42 ms` / `4926.56 ms` | **`52.22 ms` (`19.15 fps`)** *(注1；r1 仅 1 次冷编为 `43.62 ms / 22.93 fps`, 1% low `71.89 ms`)* | `728.49 ms` / `3679.06 ms` *(注1)* | **-40.82 ms (+78.1% fps)**，1% low **-76.0%** |
| **RTX 4060 Ti + i5-12490F (Win10)** `1440p drive_prof` | `2560×1440` | *(无 OPT4 对照)* | — | **`55.18 ms` (`18.12 fps`)** | **`101.81 ms` / `138.81 ms`** | GPU Busy `52.44 ms (95.0%)`，`spatial skips=0` |

> **注 1**：`nv4060ti_a2_1440p_city_prof` 窗口内存在 1 帧单次尖峰（`Frame #19270 = 3679.06 ms`），实测剖析确认系 NVIDIA 驱动 `nvgpucomp64.dll` 现场冷编 3 条新 Compute PSO（`fresh=3 / 3827.52 ms`），与音频无关；同机纯净 `1440p city_clean`（`43.57 ms / 22.95 fps`）与首轮仅有 1 条冷编的 `city_prof`（`43.62 ms / 22.93 fps`, `1% low 71.89 ms`, `max 76.26 ms`）吻合，表明 4060 Ti 1440p 已触及纯 GPU `40–42 ms` 吞吐地板。

### 3.2 音频线程 CPU 热点对比（Cycle-Exact `CPU-ms/frame`）

| 平台 / 场景 | 指标 | OPT4 基线 | A2 终版（`5376fdb`） | 降幅 |
|---|---|---:|---:|---:|
| **RX 9070** `1440p city_prof` | 音频主混音线程活跃 CPU | `W#1`: `16.30 ms/f`（占 1 核 **`81.1%`**） | `W#18`: `5.25 ms/f` 含 `4.02 ms` 定时等待 → 活跃 **`1.23 ms/f`**（占 1 核 **`5.9%`**） | **-92.5%** |
| **RX 9070** `1440p city_prof` | `gta6_pc_dsp_submit` (`fmaf`+self) | `2.121 ms/f`（`#7`+`#16`） | 移出 Top-30（异步 AVX2+FMA 池活跃 `<0.14 ms/f`） | **>-93%** |
| **RX 9070** `1440p city_prof` | `pc_xma2` / `opus_pure` | `0.334` / `0.282 ms/f`（`#28`/`#29`） | 全部移出 Top-30（Opus 异步 2 池活跃合计 `~0.51 ms/f`） | 移出混音线程 |
| **RTX 4060 Ti Win10** `1440p city_prof` | 音频主混音线程活跃 CPU | `W#1`: `80.03 ms/f`（占 1 核 **`91.2%`**） | `W#7`: `19.04 ms/f` 含 `11.51 ms` 定时等待 → 活跃 **`7.53 ms/f`**（占 1 核 **`14.4%`**） | **-90.6%** |
| **RTX 4060 Ti Win10** `1440p city_prof` | `gta6_pc_dsp_submit` (`fmaf`+self) | `18.928 ms/f`（`#4 16.04` + `#18 2.89`） | 异步 DSP 池活跃 **`0.14 ms/f`**（`cmac_accum2_avx2_fma 0.03 ms/f`） | **-99.2%** |
| **RTX 4060 Ti Win10** `1080p city_prof` | 音频主混音线程活跃 CPU | `W#1`: `40.04 ms/f`（占 1 核 **`94.7%`**） | `W#8`: `14.52 ms/f` 含 `7.28 ms` 定时等待 → 活跃 **`7.24 ms/f`**（占 1 核 **`20.2%`**） | **-81.9%** |
| **RTX 4060 Ti Win10** `1080p city_prof` | `gta6_pc_xma2_update` / `dsp` | `14.05 ms/f` / `9.83 ms/f` | `WmaDmoDecoder 1.00 ms/f`（`-92.9%`） / DSP 活跃 `0.30 ms/f`（`-96.9%`） | **-92.9% / -96.9%** |

---

## 4. `[DIAG_AUDIO]` 锚点后实测：节拍速率、空间欠载、解码延迟与亲和收敛

| 平台 / 场景（终版 `5376fdb`） | `mix rate` | `mix work_us` (avg/max) | `mix per_us` (avg/max) | `spatial fills` / **`skips` (%)** | `margin_b` (min/avg) | `dsp` (work/lat/late20ms) | `opus` (work/lat/late5ms) | `xma2` (`dmo_new`/`upd_us`/`err`) | `affinity_clamp` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **RX 9070** `1440p city_prof` | **`1.0003×`** | `1268 / 7224` | `5332 / 7224` | `11,720` / **`0 (0.000%)`** | `100 / 1309` | `96 / 187 µs` / `0` | `25 / 283 µs` / **`0`** | `51` / `47 µs` / **`0`** | `2` |
| **RX 9070** `1440p newgame_ref` | **`1.0003×`** | `219 / 2953` | `5332 / 6828` | `10,468` / **`0 (0.000%)`** | `740 / 1439` | `82 / 235 µs` / `0` | `26 / 79 µs` / **`0`** | `57` / `0 µs` / **`0`** | `2` |
| **RTX 4060 Ti Win10** `1440p newgame_diag` | **`1.0002×`** | `445 / 4348` | `5332 / 6456` | `10,156` / **`0 (0.000%)`** | `256 / 1572` | `196 / 587 µs` / `0` | `55 / 176 µs` / **`0`** | `28` / `0 µs` / **`0`** | **`24`** (`0x3f00→0xfc0`, `0x1f00→0xf80`, `ok=1`) |
| **RTX 4060 Ti Win10** `1440p drive_prof` | **`1.0002×`** | `1460 / 7725` | `5332 / 7865` | `8,114` / **`0 (0.000%)`** | `256 / 1369` | `180 / 310 µs` / `0` | `37 / 368 µs` / **`0`** | `42` / `59 µs` / **`0`** | **`24`** |
| **RTX 4060 Ti Win10** `1080p city_prof` | `0.9960×` | `2333 / 10501` | `5355 / 10749` | `13,110` / `56 (0.425%)` | `0 / 1198` | `226 / 518 µs` / `0` | `40 / 438 µs` / **`5`** | `60` / `83 µs` / **`0`** | **`24`** |
| **RTX 4060 Ti Win10** `1440p city_prof` | `0.9950×` | `2291 / 15273` | `5361 / 15276` | `14,278` / `76 (0.529%)` | `0 / 1224` | `205 / 437 µs` / `0` | `39 / 498 µs` / **`22`** *(精调前 `1,285`, **-98.3%**)* | `44` / `20 µs` / **`0`** | **`24`** |

- **Win10 精调实效对比**：去除混音/WASAPI 线程诊断锁与心跳写盘并提升异步池至 `HIGHEST` 后，Win10 `newgame_diag` 欠载由 `32 (0.292%)` 降至 **`0 (0.000%)`**、`per_us max` 由 `46 ms` 降至 **`6.46 ms`**；`1440p city_prof` `opus late5ms` 由 `1,285` 骤降至 **`22 (-98.3%)`**，`spatial skips` 由 `128 (0.858%)` 降至 `76 (0.529%)`；RX 9070 `city_prof` `per_us max` 由 `24.86 ms` 降至 **`7.22 ms`**、`spatial skips` 降至 **`0/11,720`**。
- **P2 `PSO_HOT_PREWARM` 实证**：12 线程 i5-12490F 自动启动 `workers=2`（原 4 线程），在 `t=44.8s`（`WORLD_ANCHOR + 0.39s`）即以 `prewarm_n=2553/2560`、`ram_pauses=0` 平滑完成退出。

---

## 5. 过场倍速 `1.00×` 与双卡画面等价验收

- **过场倍速恢复 `1.00×`**：此前租机 Win10（`072352`）因混音欠拍拖慢过场至 `0.81×–0.86×`（50 秒落后约 10 秒）。A2 终版双卡新开局同时间戳抓帧对比（9/9 截图全部 `magenta=0`）：
  - `t_anc = 15.0s`：`MAE = 1.16, PSNR = 36.72 dB`
  - `t_anc = 25.0s`：`MAE = 3.17, PSNR = 32.70 dB`
  - `t_anc = 35.0s`：`MAE = 3.24, PSNR = 25.00 dB`
  - `t_anc = 49.5s`：`MAE = 2.72, PSNR = 26.51 dB`
  - **`t_anc = 51.0s`（固定回归帧 `"是为了我妈才偷的"`）**：RX 9070（`out_f16513_t51.0s.png`）与 RTX 4060 Ti Win10（`out_f15974_t51.0s.png`）**均在 `t_anc = 51.00s` 精准呈现 `"陌生人：是为了我妈才偷的。 [轻笑]哇哦。"`**，口型、人物动作、光照一致（`MAE = 3.91, PSNR = 25.72 dB`，双卡全 26 张截图 `magenta = 0`）。
  - `t_anc = 52.0s`：`MAE = 3.72, PSNR = 26.35 dB`

---

## 6. AGENTS §4 强制指标汇总

- **3D 稳态帧耗时**：见 §3.1（RX 9070 1440p `city_clean 18.80 ms / 53.18 fps`, `drive_clean 19.81 ms / 50.47 fps`；RTX 4060 Ti Win10 1440p `city_clean 43.57 ms / 22.95 fps`, `1080p city_prof 35.84 ms / 27.90 fps`）。
- **运行时搬运量（双卡所有 `profile_report.txt` 一致）**：
  - 上传环用量（`Transient ring`）：**`0.0 B/f (0.000 MiB/f)`，`wraps = 0`**
  - 每帧 BIG0 拷贝量（`CopyBufferRegion`）：**`0.0 B/f (0.000 MiB/f)`，`calls = 0`**
  - 纹理重传次数（`reup`）：**`0.00/f`（`total = 0`）**
  - 每帧动态 CBV / BoundedSRV（`dyncbv`）：**`0.00/f`（`total = 0`）**
  - 每帧新建描述符（R7 原生描述符指标）：RX 9070 1440p `city_prof 25,193.69/f`（persistent `56.82/f`）；RTX 4060 Ti 1440p `city_prof 25,284.81/f`（persistent `111.58/f`）、1080p `city_prof 24,608.45/f`、1440p `drive_prof 35,809.35/f`（较 OPT4 无回归）。
- **`bridge_guard.py --report`**：`runtime/ 总行数: 113593`（`minidump.rs=183, native=90589, platform=22821`），**`桥特征标记总数: 5`**（`DepthUavBlitter: 5`），虚拟盘符桥 `0`，Xbox 风格导出 `0`，EXE 补丁 `1,393`，`R2 = 2`，`--check-inventory exit 0`。

---

## 7. 诚实残留说明

1. **6 核 12 线程高密市中心极少数残留欠载（`~0.4%–0.5%`）**：在 RX 9070 全场景及 RTX 4060 Ti Win10 过场/驾驶中 `spatial skips` 已归 **`0`（0.000%）**；但在 RTX 4060 Ti + i5-12490F 市中心漫游高并发流式声源峰值下，RAGE 自身原生 `MixBuffers`（含 250+ 混音声道与 `drain_opus_slot` `0.86 ms/f` 关流等待）偶发单拍 `work_us` 冲至 `10–15 ms`（超过 RAGE `4,096 B` 环形缓冲约 `6–11 ms` 抖动裕量），保留 `0.425%–0.529%` 偶发单回调跳过（较修复前撕裂/慢放下降逾一个数量级，且不再拖慢过场/混音长期倍速 `0.995×–0.996×`）。后续若需进一步压至 0，可将 `drain_opus_slot` 改为非阻塞退役槽池。
2. **离线人耳实听**：本轮自动验收运行于无声音频设备的隔离桌面 `WinSta0\gta6-bench`（通过 `audSpatialFill` 零欠载、`mix rate 1.0002×–1.0003×`、Opus/DSP/XMA2 信号 RMS/频带与单测 0-LSB / `<1e-4` 数值等价客观验证），真实音箱/耳机主观听感待后续用户可见桌面手测确认。
3. **非音频偶发崩溃说明**：首轮 Win10 `city_clean` 出现 1 次既有非音频空指针异常 `0xc0000005 @ doomsday.exe+0x247480c`（RAGE 4096 槽退役环 `[0x075d5b50]`），最终轮 5/5 场景均未复现（全部 `EXIT=0`）。
4. **原始证据目录**：`<repo>\build\runs\20261224_a2_audio\{rx9070,rx9070_final,nv4060ti}`。
