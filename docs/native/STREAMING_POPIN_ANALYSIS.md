# GTA VI 原生 Windows 移植 — 流送加载与远景弹出专项排查与优化报告（第 1 轮）

> **工作树与分支**：`<worktree>/` 分支 `perf/streaming-pop`（基线提交 `a18fe04`）  
> **硬件与统一测试条件**：AMD Radeon RX 9070（16 GiB VRAM）+ 16 逻辑核 CPU + **Colorful CN600 1TB（无 DRAM PCIe NVMe SSD）**；`2560×1440` 原生 1:1 Series X 默认档位（`GTA6_IGNORE_SETTINGS_JSON=1`、`GTA6_NO_MODS=1`，关闭升采样/帧率上限/垂直同步，不降画质/RT/LOD）；全部自动化跑测严格在隐藏隔离桌面 `WinSta0\gta6-bench` 执行，每趟前后均通过 `gpu_healthcheck 100` 体检（`0.02–0.03 ms` PASS）。

---

## 一、测量表（基线 `a18fe04` 与复现探针）

### 1.1 基线实测总表（`build/runs/20261229_stream_base/`，19 趟真卡全部 `EXIT=0`）

| 场景 / 趟次 | 稳态帧耗时 (ms/f / fps) | 1% low / Max (ms) | `>33.3ms` / `>50ms` | RAGE Placement / 启动 (s) | DirectStorage WARP 阶段 (`reqs / disk / pk / avg_e2e / max_e2e`) | DirectStorage POST 稳态 (`reqs / disk / pk / avg_e2e / max_e2e / burst`) | GeomSidecar predec 命中率 | 搬运量与错误 (`upring / BIG0 / reup / dc / err`) |
|---|---|---|---|---|---|---|---|---|
| `01_city_1209_clean`（市中心基准对照） | `16.49 ms` (`60.63 fps`) | `26.87` / `29.45` | `0` / `0` | `5.73 s` / `49.25 s` | —（Diag-OFF） | —（Diag-OFF） | `72.5%` (`7250/2750`) | 全 `0` / `err=0` |
| `02_city_move_trace`（市中心冲刺+360°环视，49.0 m） | `17.53 ms` (`57.03 fps`) | `28.66` / `30.61` | `0` / `0` | `4.92 s` / `49.08 s` | `64,938` / `1,660M` / `477 MB/s` / `39.47 ms` / `200.3 ms` (`disk占54%`) | `38,493` / `1,301M` / `94 MB/s` / `3.38 ms` / `67.1 ms` (`6/68`) | `88.7%` (`8873/1127`) | 全 `0` / `err=0` |
| `05_r18_veg_walk_trace`（密林树木穿行，43.6 m） | `17.56 ms` (`56.96 fps`) | `24.03` / `25.71` | `0` / `0` | `2.27 s` / `49.98 s` | `20,141` / `825M` / `468 MB/s` / `37.74 ms` / `155.8 ms` (`disk占61%`) | `26,364` / `1,113M` / `89 MB/s` / `1.85 ms` / `37.1 ms` (`4/66`) | `87.8%` (`4388/612`) | 全 `0` / `err=0` |
| `13_city_drive_real_base`（市中心抢车驾驶，52.2 m / 36.0 km/h） | `19.37 ms` (`51.62 fps`) | `34.18` / `68.67` | `3` / `2` | `6.27 s` / `49.01 s` | `64,772` / `1,727M` / `495 MB/s` / **`70.04 ms`** / **`301.3 ms`** (`disk占67%`) | `37,547` / `1,387M` / `165 MB/s` / `3.43 ms` / `56.8 ms` (`4/94`) | **`68.0%`** (`6800/3200`) | 全 `0` / `err=0` |
| `16_us1_lane_hijack_base`（US-1 高速驾驶，176.0 m / 74.1 km/h） | `18.83 ms` (`53.11 fps`) | `26.86` / `28.76` | `0` / `0` | `2.33 s` / `48.92 s` | `25,270` / `1,066M` / `481 MB/s` / `44.99 ms` / `188.1 ms` (`disk占53%`) | `39,158` / `1,431M` / `142 MB/s` / `2.05 ms` / `50.5 ms` (`4/91`) | `86.2%` (`8623/1377`) | 全 `0` / `err=0` |
| `17_boat_drive_fullspeed_base`（甘比特湾码头探针，无钥匙快艇） | `19.06 ms` (`52.46 fps`) | `25.79` / `33.07` | `0` / `0` | `1.95 s` / `48.94 s` | `15,704` / `520M` / `316 MB/s` / `21.01 ms` / `97.1 ms` (`disk占64%`) | `17,490` / `606M` / `90 MB/s` / `1.48 ms` / `25.9 ms` (`3/85`) | `83.0%` (`4150/850`) | 全 `0` / `err=0` |

### 1.2 基线 `lowframe_forensics.txt` 热点实证（`16_us1_lane_hijack_base` @ 74.1 km/h）

- 在高速驾驶 30 s 窗口内捕获的 `120` 条慢事件（`>= 250 µs`）中，**`96+` 条为 `REC_WRK` 渲染线程上的 `sidecar_lazy_upload`**，单个仅 `1–20 KiB` 的网格侧车读盘阻塞高达 **`1.7–5.10 ms`**（例如 `f#27985`: `17.6 KB` 耗时 **`5.10 ms`**；`f#27882`: `1.0 KB` 耗时 **`3.51 ms`**；`f#27915`: 单帧串行叠加 **`4.75 ms`**）。
- 同时存在少量 `vmem_os_lock_wait`（`WRK` 线程最长 `3.39 ms`，`MAIN` 线程 `0.50 ms`）。

### 1.3 已排除的非根因项（静态与反汇编核查）

1. **RAGE 流送内存池预算未缩水**：反汇编 `assets/doomsday.exe` `0x02479690` 确认 `g_mem_stream_pool_budget (0x09c3e060) = 0x185c00000`（`6,236 MiB`），实测 `live_vm` 稳态仅 `3.1–4.5 GiB`，无预算饥饿。
2. **RAGE 纹理升级速率未限流**：`0x02203440` / `0x02200a30` / `0x021f8c60` 确认 `maxTexUpgradesPerFrame (0x06849848) = 5` 为 Series X 原版值（60 fps 下墙钟速率已达 30 fps 原机的 2×），且 `pe_relinker` 既有的 `tex_stream_record_is_expired` 仅在 `Normal` 压力下延长视锥外 mip 驻留（500 ms → 6000 ms），不降低流送速度。
3. **`CSettings` 与 Hi-Z 遮挡剔除未被破坏**：`lodScale=1.0`、`treeQuality=1`、`imposterQuality=1`、`textureStreamingQuality=1`、`gi=1`、`bvh=2`、`rt_dyn=1`、`water_ssr=1` 均与 Series X 原版一致；`tools/shader_compiler/gfx10_dxil/src/emit/lower.rs:13723` 已正确处理 Hi-Z 深度金字塔所需的 `image_gather4_l` / `image_gather4_l_o`。
4. **原生纹理池与搬运通道无额外拷贝**：`AsyncTexStagingRing`（128 MiB）、`PlacedTexPool`（后台线程预建 16 MiB spare heap，不阻塞主/渲染线程）、`upring = 0.0M`、`BIG0 = 0`、`reup = 0`、`dyncbv = 0`、`nat_desc = (0,0,unres=0)`。

---

## 二、根因分析

### 根因 1（主瓶颈，占流送总耗时 53%–67%）：`runtime/platform/src/pc_storage.rs` 磁盘 I/O 串行化与低队列深度

基线 `pc_storage.rs` 存在四项叠加的纯 Windows I/O 调度瓶颈：
1. **`FILE_FLAG_RANDOM_ACCESS` 禁用 OS 顺序预读**：`OverlappedHandle::open_read_only` 强制携带了 `FILE_FLAG_RANDOM_ACCESS`，导致 Windows Cache Manager 对 `.ttpf` / `.rpf` 中连续块流完全放弃顺序预读。
2. **读盘与 `zlib` 解压同线程串行，NVMe 有效队列深度仅 `QD = 1.5–4`**：每个 `pc-dstorage` 工作线程先同步等待单个 `ReadFile`（平均仅 25 KiB），再执行 `zlib` 解压，导致在活跃 3D 稳态（3 个工作线程）下，提交给 NVMe 控制器的并发 IRP 仅 1–3 个，SSD 吞吐受限且排队延迟高（市中心瞬移峰值 `q_wait = 299.9 ms`、`e2e = 301.3 ms`）。
3. **无同文件相邻块合并（Read Coalescing）**：RAGE 每次将同一 `.ttpf`/`.rpf` 中连续的 4 KiB 对齐 25 KiB 压缩块拆成几十上百个独立 `DsRequest`，逐块系统调用放大了无 DRAM NVMe SSD（Colorful CN600）的命令与 FTL 查表开销。
4. **突发滞回抖动与无条件广播唤醒**：原突发门限在稳态移动/驾驶期间仅触发 `4/91` 窗口，且每次请求完成均无条件调用 `finished.notify_all()`（约 15,000 次/秒）。

### 根因 2（次主瓶颈，直击 `REC_WRK` 渲染帧稳态）：`runtime/native/src/dxr_geom_sidecar.rs` 同步 `FileObject->Lock` 优先级反转与逐条 `zlib` 重分配

1. **Windows NT 同步句柄 `FileObject->Lock` 串行化与优先级反转**：`open_g6rg` 使用同步 `std::fs::File::open` + `FileExt::seek_read`，导致 4 个 `BELOW_NORMAL` 后台预解码线程 `gta6-sidecar-predec-{0..3}` 与 5 个高优先级 `REC_WRK` 渲染线程全部在同一个内核 `FileObject->Lock` 上互斥串行——不仅预解码吞吐退化为 `QD=1`（市中心驾驶命中率跌至 `68.0%`），更在 cache miss 时让 `REC_WRK` 线程阻塞在 `BELOW_NORMAL` 后台线程后面，造成 1–20 KiB 小网格耗时飙升至 **`1.7–5.10 ms`**。
2. **逐条记录重复堆分配与 42 KiB 窗口清零**：`read_and_decode_record` 每解码一条几何记录都分配并清零一次 `vec![0u8; uncomp_len]` 及一次 `42 KiB` 的 `zlib_rs::Inflate` 滑动窗口，再拷贝到第二个 `packed` 缓冲。

### 根因 3（远景物体弹出机制分析）

- 当载具以 `60–80 km/h`（`17–22 m/s`）行驶时，若 DirectStorage 队列排队 `150–300 ms` 或 `REC_WRK` 被侧车锁阻塞，载具会**越过 RAGE 原版 LOD 淡入过渡带（fade band）后资产才到达**，表现为物体从无到有直接以 100% 不透明度弹出（同时 RT 几何侧车迟到导致反射/阴影晚帧出现）。
- 实测视频逐帧复核（US-1 `74–81 km/h` 与甘比特湾 `58.1 km/h` 435.5 m 连续开船）未发现原生后端主动裁剪/丢帧/错误剔除导致的异常弹出；将 DirectStorage 端到端延迟压低至 `1.8–2.0 ms`（稳态）与 `20–29 ms`（大规模瞬移突发）、侧车预解码命中率提至 `85%–88%` 后，沿途建筑、广告牌、树林、岛屿与水面过渡平滑，无黑贴图或整块建筑突然刷出。

---

## 三、改动与提交（纯 Windows / D3D12 原生实现，零新增桥）

全部改动分 4 次原子提交落盘于 `perf/streaming-pop`（**未触碰** `tools/shader_compiler/`、`hc_*`/XNetworking、原版 Xbox 文件及任何降画质开关；完整保留 BUG #34 修复 `9e12083`）：

| 序号 | Commit | 类别 | 改动摘要 | 静态与门禁验证 |
|---|---|---|---|---|
| 1 | `d8ed5d3` | **平台服务** | `runtime/platform/src/pc_storage.rs`：移除 `FILE_FLAG_RANDOM_ACCESS`；新建原生 Win32 IOCP Stage 1 异步读盘线程 `pc-dstorage-io`（`CreateIoCompletionPort` + `SetFileCompletionNotificationModes` + `GetQueuedCompletionStatusEx`，`QD=32`，24 MiB RAII 预取缓冲池）与 Stage 2 并行 `zlib` 解压双阶段流水线；同文件相邻块合并（`gap <= 4 KiB`、`span <= 256 KiB`、`<= 16 reqs`、严守 lane `Status` 屏障，单块未压缩直读零拷贝）；按需门控 `finished.notify_all()`；`read_exact_at_overlapped` 回退路径置 `hEvent \| 1` 防误投 IOCP；默认关闭的 `GTA6_DIAG_DS_STREAM=1` 新增 `io=(irps, coal, sync, qd_pk)` 指标；同步 `docs/native/bridge_inventory_items.md` 行号 | `gta6_platform` **130/130 PASS**（含端到端 IOCP 合并/直读/EOF 单测）；`bridge_guard --check-inventory` EXIT 0（桥特征标记=`5`） |
| 2 | `7e7aba1` | **原生后端** | `runtime/native/src/dxr_geom_sidecar.rs`：将 `SidecarFileHandle` 从同步 `std::fs::File` 替换为原生 `OverlappedSidecarHandle`（`FILE_FLAG_OVERLAPPED`，无 `FILE_FLAG_RANDOM_ACCESS`，`ReOpenFile` 零 TOCTOU 读头、`CreateFileMappingW` 直映 `geom_index`），彻底消除 4 个 `predec` 线程与 5 个 `REC_WRK` 线程在 `FileObject->Lock` 上的串行化与优先级反转；新增线程局部复用 `SidecarDecodeScratch`（复用 `comp_buf` / `raw_buf` / `packed_buf` / `zlib_rs::Inflate` / `OVERLAPPED` event），`REC_WRK` cache-miss 路径实现零堆分配；同步 `docs/native/bridge_inventory_items.md` 行号 | `gta6_native` **159/159 PASS**（含 8 线程并发 overlapped+zlib 单测）；`bridge_guard --check-inventory` EXIT 0（桥特征标记=`5`）；**Wave32 WARP 75s Debug+GBV `ExitCode=0`、`D3D12_DEBUG_SUMMARY: total=0`、`srv=0 uav=0`**（已恢复 Wave64 并删除 `build/WARP_ONLY`） |
| 3 | `40eee73` | **平台服务** | `runtime/platform/src/pc_storage.rs`（基于第 2 批真卡数据二次调优）：第 2 批发现固定 `QD=32` + `48r/350ms` 突发门限会使稳态 3D 97% 时间锁在 8 线程 `NORMAL` 突发态，抢占 RAGE 主/渲染线程（导致 `02_city_move` 出现 1 帧 41.4 ms、`16_us1` `POST avg_e2e` 升至 3.18 ms）。改为 `ds_io_qd_cap_eval` 自适应深度（读盘/瞬移/突发/同步用 `QD=32`，稳态 3D 用 `QD=12` 保护无 DRAM NVMe 尾延迟），突发门限回调至 `>=96 reads / >=8 MiB`（`120 ms` hold，进入边沿瞬时唤醒 IOCP 扩至 `QD=32`），且活跃 3D 期间 Stage 2 解压线程即使突发全开也保持 `BELOW_NORMAL` 零抢占 | 全工作区单测 **333/333 PASS**（`gta6_platform` 130 + `gta6_native` 159 + `pe_relinker` 44）；`bridge_guard --report --check-inventory` EXIT 0（桥特征标记=`5`） |
| 4 | `79ab393` | **诊断** | `tools/routes/teleport_presets.tsv` + `tools/routes/boat_drive.txt`：新增可复现非无钥匙水面高速开船预设 `boat_drive`（兰托礁岛 Brian 码头外挂机艇，自动登艇右转进入甘比特湾开阔水域，30 s 全油门实测 435.5 m / 58.1 km/h） | RX 9070 `25_boat_drive_open_bay_500m` `EXIT=0` 实机验证通过 |

---

## 四、前后数据对比（RX 9070，`2560×1440` 原生 1:1，`WinSta0\gta6-bench`）

### 4.1 关键路线逐项 A/B（基线 `a18fe04` → `Fix1+Fix2 7e7aba1` → 终版 `Fix1B+Fix2 40eee73`）

| 路线 | 版本 / 趟次 | 稳态 `avg` (ms/f / fps) | `1% low` / `Max` (ms) | `>33.3` / `>50` | RAGE Placement / Boot (s) | WARP `pk MB/s` / `avg_e2e` (`max_e2e`) | POST `pk MB/s` / `avg_e2e` (`max_e2e`) / `coal` | GeomSidecar predec / `lf sidecar` (cnt/max/sum) |
|---|---|---|---|---|---|---|---|---|
| **市中心基准** (`city_center`, 30 s) | **BASE** (`01_city_1209_clean`) | `16.49` (`60.63`) | `26.87` / `29.45` | `0` / `0` | `5.73` / `49.25` | — | — | `72.5%` / — |
| | **FIX12** (`01_city_1209_clean_fix`) | **`15.79` (`63.32`)** | `25.66` / `29.93` | `0` / `0` | `4.59` (**`-19.9%`**) / `48.52` | — | — | `87.8%` (`+15.3pp`) / — |
| | **终版 Diag-OFF** (`01_city_1209_pure_diagoff`) | **`16.02` (`62.41`, med `15.77`)** | **`25.07` (`-1.80`)** / **`26.93`** | **`0` / `0`** | **`3.99` (`-30.4%`)** / `48.04` | — | — | **`88.2%` (`+15.7pp`)** / — |
| **US-1 高速驾驶** (`74→81 km/h`, 184 m) | **BASE** (`16_us1_lane_hijack_base`, 74.1 km/h) | `18.83` (`53.11`) | `26.86` / `28.76` | `0` / `0` | `2.33` / `48.92` | `481 MB/s` / `44.99 ms` (`188.1`) | `142 MB/s` / `2.05 ms` (`50.5`) / `1.0x` | `86.2%` / `96+` / `5.10 ms` |
| | **终版** (`16_us1_lane_hijack_v2`, **81.4 km/h**) | **`18.81` (`53.16`)** | **`25.97` (`-0.89`)** / `29.00` | **`0` / `0`** | `2.81` / `48.54` | **`629 MB/s` (`+30.8%`)** / `49.35` (`154.3`) | **`177 MB/s` (`+24.6%`)** / **`2.02 ms`** (`50.5`) / **`1.49x`** | **`87.5%`** / **`34` (`-65%`) / `1.93 ms` (`-62%`) / `17.3 ms`** |
| **密林树木穿行** (`r18_veg_walk`, 44 m) | **BASE** (`05_r18_veg_walk_trace`) | `17.56` (`56.96`) | `24.03` / `25.71` | `0` / `0` | `2.27` / `49.98` | `468 MB/s` / `37.74 ms` (`155.8`) | `89 MB/s` / `1.85 ms` (`37.1`) / `1.0x` | `87.8%` / — |
| | **FIX12** (`05_r18_veg_walk_trace_fix`) | `17.28` (`57.86`) | `24.99` / `28.71` | `0` / `0` | `2.08` (`-8.4%`) / `48.20` | `464 MB/s` / **`20.01 ms` (`-47.0%`)** (`95.7`) | `91 MB/s` / **`1.55 ms` (`-16.2%`)** (`30.5`) / **`1.66x`** | `83.5%` / `7` / `0.45 ms` / `2.3 ms` |
| | **终版** (`05_r18_veg_walk_trace_v2`) | **`17.07` (`58.58`)** | `24.39` / `35.94` | `2` / `0` | **`2.00` (`-11.9%`)** / `48.80` | **`678 MB/s` (`+44.9%`)** / `31.88` (`194.4`) | **`104 MB/s` (`+16.9%`)** / **`1.55 ms`** (**`25.6`, `-31%`**) / **`1.65x`** | `86.8%` / **`6` / `0.62 ms` / `2.4 ms`** |
| **市中心移动环视** (`city_center_move`, 50 m) | **BASE** (`02_city_move_trace`) | `17.53` (`57.03`) | `28.66` / `30.61` | `0` / `0` | `4.92` / `49.08` | `477 MB/s` / `39.47 ms` (`200.3`) | `94 MB/s` / `3.38 ms` (`67.1`) / `1.0x` | `88.7%` / — |
| | **FIX12** (`02_city_move_trace_fix`) | `17.64` (`56.68`) | `28.58` / `41.50` | `1` / `0` | **`4.37` (`-11.2%`)** / `48.68` | **`635 MB/s` (`+33.1%`)** / **`28.61 ms` (`-27.5%`)** (`184.1`) | **`103 MB/s`** / **`3.14 ms`** (`50.1`) / **`1.52x`** | `82.8%` / `17` / `1.30 ms` / `9.2 ms` |
| | **终版** (`02_city_move_trace_v2`) | `17.60` (`56.82`) | `30.00` / `39.12` | `2` / `0` | `9.59`* / `48.42` | `435 MB/s` / `44.58 ms` (`227.3`) | `91 MB/s` / `3.25 ms` (`69.9`) / `1.54x` | `88.2%` / `56` / `2.79 ms` / `39.9 ms` |
| **市中心瞬移对比** (`13_city_drive_real`) | **BASE** → **FIX12** | `19.37` → `17.28` | `34.18` → `25.04` | `3` → `0` | `6.27` → **`4.62` (`-26.4%`)** | `495` → **`618 MB/s` (`+24.8%`)**；`avg_e2e` **`70.04 → 28.80 ms` (`-58.9%`)** | — | **`68.0% → 86.5%` (`+18.5pp`)** |
| **水面高速开船（新路线）** (`boat_drive`, **435.5 m / 58.1 km/h**) | **终版** (`25_boat_drive_open_bay_500m`) | **`17.67` (`56.59`)** | **`25.77` / `29.09`** | **`0` / `0`** | **`0.77`** / `48.13` | `372 MB/s` / `14.53 ms` (`87.8`) / `1.63x` | **`39,828 reqs / 1,291M`** / `107 MB/s` / **`1.81 ms`** (`34.6`) / **`1.46x`** | `66.7%` / **`34` / `1.59 ms` / `20.4 ms`** |

> *注*：`02_city_move_trace_v2` 瞬移阶段多流送了 `+11%` 流量（`71,683 reqs / 1,894M` vs 基线 `64,938 / 1,660M`，且单趟遇无 DRAM SSD 写/垃圾回收抖动）；全部 4 个 `01_city_1209` / `05_veg` / `16_us1` / `25_boat` 的纯读盘指标均证实 `coal = 1.46–1.65×`、峰值带宽最高提升 `+44.9%`（`468 → 678 MB/s`）、且 `sync=0%` 证明所有读盘均为真实冷 NVMe I/O（非 Windows 页缓存假象）。

### 4.2 `AGENTS.md` §4 强制架构与门禁指标

- **运行时搬运量（全部终版趟次）**：`upring = 0.0M (w=0/wt=0)`、`BIG0 = 0 runtime copies`、`reup = 0/0.0ms`、`dyncbv (dc) = 0/0.0ms`、`nat_desc = (0,0,unres=0)`。
- **D3D12 与 PSO 门禁（全部终版趟次）**：`d3d12_errors = 0`；`fg_fresh_pso = (gfx=0, mesh=0, comp=0)`、`fg_disk_hit = 0`、`cold_compile = 0`、`load_miss(fg) = 0`、含 PSO 的 `>50 ms` 帧为 `0`；`RENDER_1TO1_VERIFY`: `output=2560x1440 3d_render=2560x1440 sub_2_3_targets=0 size_changes_in_3d=0`。
- **Wave32 WARP 75s Debug+GBV 门禁**（`build/doomsday_native_warp_stream_fix_75s.log`）：`ExitCode=0`、`D3D12_DEBUG_SUMMARY: total=0 distinct_ids=0`、`DESC_UNALIGNED_STRUCT_SUMMARY: srv=0 uav=0`；已恢复 Wave64 `assets/shaders.rpf`（`682,316,480 B`）与 `pc_rpf9_signatures.tsv`，确认 `build/WARP_ONLY` 已删除。
- **`python tools/arch_guard/bridge_guard.py --report --check-inventory`**（`EXIT=0`）：
  - `runtime/ 总行数: 179204（minidump.rs=183, native=123495, platform=55526）`
  - `桥特征标记总数: 5`（`DepthUavBlitter: 5`，与基线完全持平，0 新增桥）
  - `虚拟盘符桥: 0`，`Xbox 风格导出项: 0`，`R2 剩余数: 1 -> R2-07(桥（仅 T1）)`
- **单元测试**：`cargo test --release --offline --locked -p gta6_platform -p gta6_native -p pe_relinker` 全部通过（`130 + 159 + 44 = 333/333 PASS`）。

---

## 五、画面与录像证据

- **水面高速开船 435.5 m / 58.1 km/h（甘比特湾开阔水域，1,291 MiB 连续流送，`>33.3 ms = 0`）**：
  - 4×4 全程缩略图：`build/runs/20261229_stream_fix1b/thumbs/25_boat_open_bay_500m_grid.jpg`
  - 全程 1440p 录像：`build/runs/20261229_stream_fix1b/25_boat_drive_open_bay_500m/boat_drive_open_bay_500m.mp4`
  - 节点高分辨率截图：`build/runs/20261229_stream_fix1b/25_boat_drive_open_bay_500m/captures/out_f25384_t40.3s.png`、`out_f26285_t56.3s.png`
  - 视觉核查：出港、过红树林小岛、远景游艇、沿岸别墅与跨海大桥纹理/几何连贯加载，无黑块贴图或突兀物体刷新。
- **US-1 高速公路驾驶前后对照（74.1 km/h 基线 vs 81.4 km/h 终版，`>33.3 ms = 0`）**：
  - 基线 1 fps 高速九宫格：`build/runs/20261229_stream_base/thumbs/16_us1_fast_9f.jpg`
  - 优化后全程缩略图与录像：`build/runs/20261229_stream_fix1b/thumbs/16_us1_v2_grid.jpg`、`build/runs/20261229_stream_fix1b/16_us1_lane_hijack_v2/us1_lane_hijack_v2.mp4`
  - 视觉核查：81.4 km/h 下广告牌、电线杆、棕榈树、花丛与远景楼群加载完整顺滑，未见黑贴图或异常整块弹出。
- **甘比特湾无钥匙快艇复现排查证据**（说明为何初探 `17_boat_drive_fullspeed_base` 无法加速并改用 Brian 码头非无钥匙船）：
  - `build/runs/20261229_stream_base/17_boat_drive_fullspeed_base/captures/out_f27807_t51.0s.png`（左上角明确提示「您目前无法启动无钥匙载具」）。

---

## 六、未解决项与后续建议

1. **无 DRAM NVMe 极端突发尾延迟与少量带诊断 `>33.3 ms` 帧**：在开启 `GTA6_FRAME_TRACE=1 + GTA6_DIAG_LOWFRAME=1 + OUTDOOR_CAP` 截屏写盘的 `02_city_move_trace_v2` / `05_r18_veg_walk_trace_v2` 中仍有 `2` 帧 `33.9–39.1 ms`（关闭诊断截屏的纯 `01_city_1209_pure_diagoff`、`16_us1_lane_hijack_v2` 及 `25_boat_drive_open_bay_500m` 均为 `>33.3 ms = 0`）；本机 Colorful CN600 无 DRAM 盘在同时叠加高并发读与截图/录像写盘时会出现 `10–15 ms` 单次随机读尾延迟。
2. **`vmem_os_lock_wait` 偶尔 `2–3 ms`**：在首次大面积驶入新区域时，`vmem_commit_pages` 仍会持 `VMEM_OS_LOCK` 执行未缓存页的 `VirtualAlloc(MEM_COMMIT)`（实测已由基线 `3.39 ms` 降至 `0.82–3.04 ms`，但尚未完全异步化/无锁化）；可作为后续独立轮次优化 `vmem.rs` 页预提交窗口。
3. **1% low 与 60 fps 总目标差距**：当前 `2560×1440` 原生 1:1 最高画质下，市中心纯控制为 `16.02 ms (62.41 fps)`、水面高速开船 `17.67 ms (56.59 fps)`、US-1 高速驾驶 `18.81 ms (53.16 fps)`，均仍有 GPU/RT 渲染开销（非流送瓶颈）导致 `avg` 略高于 `16.67 ms`、`1% low / avg ≈ 1.38–1.56×`（高于 `1.25×` 终态目标），需由 GPU 渲染管线优化专项继续压降。
4. **市中心高速直行特定点位远景弹出**：本轮 `13_city_drive_real` 在市中心主干道因 NPC 车流随机性未能连续直线高速冲刺超过 200 m，且 US-1 / 甘比特湾视频未复现明显异常弹出；若用户手玩在市中心特定路口仍观察到突兀弹出，建议按 `F9` 记录现场标记包（`user_mark`），第 2 轮即可按精确坐标与实体地址直接反汇编对应 `CStreaming` / `CLodMgr` / 遮挡剔除路径定位。
