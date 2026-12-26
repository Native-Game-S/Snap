# 通用性能优化 R2：CPU 主线程/渲染录制与 GPU 热点（非 ReBAR `StagedDefaultUav` + Wave32 `lane_pairs`）双卡实测报告

> **日期**：2026-12-24  
> **基线标签**：`pre-generic-perf-r2`（`dc7b802`，基于 `doomsday 0.0.8` / `v0.0.8`）  
> **提交范围**：`96e97f0..018d804`（共 11 个原子提交，均位于私仓 `<repo>` `master`；**本轮未发版 `0.0.9`、未改动 `doomsday-public`、`<internal-notes>` 或 `hc_*`**）  
> **硬红线**：纯 Windows / D3D12 原生架构（**0 新增桥特征标记**、**0 GPU 厂商运行时渲染分支**、**0 画质/分辨率/RT/XSS/着色器/特效降级**、**0 强制升采样**）；本地跑测全部经 `<gpu-queue>/queue.ps1` + 隔离桌面 `WinSta0\gta6-bench` (`HDESK+PEB`) + 前后 `gpu_healthcheck 100`。  
> **证据目录**：
> - RX 9070 终验：`<repo>\build\runs\20261224_r2_final\rx9070\`（另 `saves_test_openworld_1209` 对照见 `build\runs\20261224_r2_a2_real\rx9070\`）
> - RTX 4060 Ti 16 GB 终验：`<repo>\build\runs\20261224_r2_final\nv4060ti\`（含 8 趟主套 + 2 趟暖缓存 `city_clean_warm`）
> - WARP 门禁：`<repo>\build\doomsday_native_warp_r2_hangfix_norebar_75s.log`、`build\doomsday_native_warp_r2_c2_fix_norebar_75s.log`

---

## 1. R2 剖析证据与方向取舍（先测量再动手）

启用 `96e97f0` / `a0e193f` 新增的默认关闭 `GTA6_PROFILE=1` 探针（`[5D]` 主线程调用栈、`[2E]` `DED_KIND_UP_UAV` 普查、`[3F]` 动态 BLAS 压实后读、`[DIAG_AFFINITY]` 线程亲和掩码），锁定三项高收益原生优化路径，并按实测证据否决了两项不成立的候选方向：

1. **Track A（CPU 主线程 + 渲染录制线程）**：
   - `[5C]`/`[5D]` 显示 `city_center_move` 主线程更新在 9800X3D 上占 `17.27 ms/f`、在 i5-12490F 上占 `28.06 ms/f`；`[DIAG_AFFINITY]` 证实 RAGE 将多工作池（`0x1f00` / `0x00ff` / `0x3f00` / `0x3fff`）限制在 Xbox 7 核子集上，PC 上反而造成核心争抢与主线程同步等待。
   - 渲染录制线程每帧执行 `~14,600–18,000` 次 `descriptors::snapshot` 与瞬态槽申请，存在全局原子争抢、`1 KiB` 栈清零与非剖析窗口计时开销。
2. **Track C1（Wave32 `lane_pairs` 离线着色器编译）**：
   - `CS_ShadowRenderTiledCascades`、`CS_GenerateMaterialMasks`、`CS_Prop_BatchCull*`、`CS_IrradianceCache_Shade` 等高耗时 CS 在 Wave32 模拟 Wave64 时仍有大量可折叠的 `mask_bits` / `waveAnyTrue`、原生 SM 6.6 `wave_section` 与可下沉守卫 `phi`/局部使用。
3. **Track C2（非 ReBAR 平台 `DED_KIND_UP_UAV` 原生 VRAM 化）**：
   - `[2E]` 普查证实全场景共 31 个 `DED_KIND_UP_UAV` 缓冲（总分配 `18.25 MiB`）：其中 **8 个从未被 CPU `Map`**（如 `0x05d1595e`/`0x05d1598d`），其余 **23 个**每帧仅 `~9.2–9.5` 次 `Unmap`（合计 `~7.7 MiB/f`）。在未开 Resizable BAR（`GPUUploadHeap(ReBAR)=false`）的 PC 上，这些缓冲此前回退到系统内存 `UPLOAD` 堆，导致 GPU 计算着色器经 PCIe 读写 UAV——`CS_InstanceRotationFixup` 慢达 `0.359 ms`（RX 9070 为 `0.002 ms`，`180×` 差距），`CS_Tree_BatchCull_ImposterOnly`、`CS_Slod_BatchCull`、`CS_Grass_BatchCull`、`CS_GpuSorting_Sort`、`CS_DrawBatch` 同步受损。
4. **按实测证据否决/回撤的候选项（如实记录）**：
   - **Track B（剥离动态 BLAS `ALLOW_COMPACTION`）已关闭**：`[3F]` 实测 `DynBLAS Full Build` 窗口内 `4,341 / 4,341`（`100%`）均附带 `postbuild` 压实信息回读（前期探测 `3,765 / 3,765`），剥离 `ALLOW_COMPACTION` 将破坏 RAGE 后续压实逻辑，故按实证关闭。
   - **`pe_relinker` `CallGpuOnlyUavBufHelper` 实验已回撤**：试图在 EXE 调用点静态切分零映射 UAV 缓冲的实验破坏了原有语义，已当场回撤并以原生 `buffer.rs::BufClass::StagedDefaultUav` 的惰性 `UPLOAD` 暂存分配（零映射缓冲自动 `0 B` 暂存、零拷贝）实现完全等价且零 EXE 风险的方案。

---

## 2. 本轮完整提交链（`pre-generic-perf-r2..018d804`）

| # | 提交号 | 类别 | 改动摘要 |
|---:|---|---|---|
| 1 | `96e97f0` | 诊断 | 新增默认关闭 R2 探针：`[5D]` 主线程阻塞调用栈、`[2E]` `DED_KIND_UP_UAV` 普查、`[3F]` 动态 BLAS 统计 |
| 2 | `10ab7fe` | 原生后端 / 离线着色器 | **Track C1**：`gfx10_dxil` Wave32 `lane_pairs` 深度优化（`mask_bits`/`waveAnyTrue`、原生 SM 6.6 `wave_section`、支配树 `phi` 与局部守卫下沉 `sink_guarded_selects`）；双波 `25,905/25,905` `dxil.dll` 0 错（Wave32 **`-995,323`** 指令、Wave64 `-57,197` 指令，`shaders.w32.rpf` `698,326,496 B` SHA-256 `fe6d6fcab83a9620c999007ef34ea8f9628a904ec303f5d2ab7473eb81d461ad`） |
| 3 | `922a6d3` | 离线转换 | 同步更新 R2 双波 `shaders.rpf` / `shaders.w32.rpf` 的 `assets/pc_rpf9_signatures.tsv` |
| 4 | `3ee7948` | 原生后端 | **Track A1**：渲染录制热路径优化（瞬态描述符环 TLS 分块申请、`cmdlist` / 间接缓冲 TLS 缓存、计数按 CL 批刷） |
| 5 | `722884e` | 原生后端 | **Track A1 修复**：修复瞬态描述符环 TLS 256 槽分块回绕竞态（`TRANSIENT_R0_STATE` packed `AtomicU64` `wrap_epoch + cursor`） |
| 6 | `a0e193f` | 诊断 | 补齐 `[2E]` `unmap` 范围、`[3F]` DynBLAS `postbuild`、看门狗 `up_ep`、`[DIAG_AFFINITY]` 探针与 `trim_idle_pools` 缓冲代际递增；回撤 `CallGpuOnlyUavBufHelper` 实验并重链接洁净 `doomsday.exe` |
| 7 | `c8d7c73` | 原生后端 | **Track A2a**：`descriptors::snapshot` 门控非剖析窗口计时、`MaybeUninit<u32>` 消除每调用 `1 KiB` 栈清零、`n == 1` 启用 `CopyDescriptorsSimple` 快速路径 |
| 8 | `d04eadd` | 平台服务 | **Track A2b**：`runtime/platform/src/pc_audio.rs::clamp_affinity_mask` 对多核工作池掩码（`requested.count_ones() >= 2`：`0x1f00`/`0x00ff`/`0x3f00`/`0x3fff`）解锁至全 PC 可用逻辑核心，同时严格保留单核绑定（如 `0x2000` `TIME_CRITICAL` 音频混音线程）；留默认关闭回退开关 `GTA6_XBOX_AFFINITY=1` |
| 9 | `63f91fa` | 原生后端 | **Track C2**：`runtime/native/src/buffer.rs::BufClass::StagedDefaultUav`——严格按 `!g.caps.gpu_upload_heap_supported`（`ReBAR=false`，另含默认关闭诊断开关 `GTA6_TEST_NO_REBAR=1`，**0 厂商分支**）将 `DED_KIND_UP_UAV` 主缓冲分配于原生 `DEFAULT | ALLOW_UNORDERED_ACCESS` 显存，首次 `res_map` 惰性分配持久映射 `UPLOAD` 暂存（8 个未映射缓冲占 `0 B`），`res_unmap` 经 `UploadDmaRing`（`Q_COPY_0`）批量排队 `CopyBufferRegion` 并于 `ExecuteCommandLists` 前经 `pending_upload_fence` 一次性同步；同步更新 `bridge_inventory_items.md` 51 处行号 |
| 10 | `4889462` | 原生后端 | **Track C2 修复**：收窄 `res_map`/`res_unmap` 内 `registry().read()` `RwLockReadGuard` 作用域，根治首次惰性分配暂存缓冲时的同线程读→写自死锁（审计全 `buffer.rs` 剩余 `0` 处） |
| 11 | `018d804` | 原生后端 | **PC 看门狗接管修复**：`runtime/native/src/lib.rs::gta6_native_rage_hang_thread_create` 在全部 PC 适配器（硬件与 WARP）默认跳过 Xbox 30s 硬编码心跳线程 `0x02215a60`（曾因 NVIDIA 更换 R2 着色器首跑 102 条冷编耗墙钟 `30.26 s` 触发 `0x023cf683: mov dword ptr [0], 0x4d8bd421` 崩溃），统一交由原生 PC 看门狗（`safety.rs`：3s GPU/Present、15s 非编译停滞、180s 活跃 PSO 编译）接管，保留默认关闭诊断开关 `GTA6_RAGE_HANG_THREAD=1` 且零行号漂移 |

---

## 3. 全量验证门禁总览（`HEAD = 018d804`）

| 门禁项 | 结果 | 实测证据 |
|---|---|---|
| Rust 单元测试 | **全通过** | `gta6_native --lib` **86/86**、`gta6_platform --lib` **37/37**、`pe_relinker` **33/33**、`gfx10_dxil::emit::bitcode::opt::tests` **36/36**、`gfx10_dxil --lib wave32_equiv` **5/5** |
| 着色器双波校验 | **全通过** | Wave64 + Wave32 `25,905/25,905` `dxil.dll` 校验 `0` 错、`verify-shaders` `0` 错；Wave32 指令净减 **`-995,323`**、Wave64 `-57,197` |
| `bridge_guard.py --check-inventory --report` | **EXIT 0** | `runtime/` **`114,811`** 行（`minidump.rs=183, native=91,769, platform=22,859`），**桥特征标记总数 = `5`**（`DepthUavBlitter: 5`，**0 新增**），虚拟盘符桥 `0`，Xbox 导出 `0`，EXE 补丁 `1,393`（`4B 354 / 5B 1393`），`R2 = 2` |
| Wave32 WARP 75s Debug+GBV 门禁（`GTA6_TEST_NO_REBAR=1`） | **PASS (`0`)** | `doomsday_native_warp_r2_hangfix_norebar_75s.log`：`ExitCode=0`、`D3D12_DEBUG_SUMMARY total=0`、`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`、`WinSta0\gta6-bench (HDESK+PEB)` |
| 真卡隔离桌面与体检 | **全通过** | RX 9070（6 趟）与 RTX 4060 Ti（8 趟主套 + 2 趟暖缓存 = 10 趟）全部 `ExitCode=0`、全部 `desktop='WinSta0\gta6-bench' verified=HDESK+PEB`、全部 `PRE_HC=0 / POST_HC=0`（RX 9070 `0.02–0.03 ms PASS`）、`d3d12_errors=0` |

---

## 4. 双卡性能与热点实测对比

### 4.1 AMD RX 9070 16 GB（9800X3D + Win11，2560×1440 原生 1:1，Wave64，`cold_compile=0`，搬运全 0）

| 场景 | 基线（`0.0.7` / `R1` / `0.0.8`） | R2 终态（`4889462` / `018d804`） | 变化 | AGENTS §4 三线对照（≤16.67 ms / ≤1.25× / >33.3=0） |
|---|---:|---:|---:|---|
| **`1440p city_clean`（`PROF=0`，主存档 `2148`）** | `0.0.8`: `18.80 ms` (`53.18 fps`) / 1% low `30.98 ms` / `>33.3=3` | **`17.79 ms` (`56.22 fps`)** / p50 `17.51` / 1% low **`28.14 ms` (`1.58×`)** / max `33.33` / `>33.3=1`, `>50=0` | **`-1.01 ms` (`+5.7% fps`)**，1% low **`-2.84 ms`**，`>33.3: 3→1` | 未达标（距 16.67 ms 差 `1.12 ms`） |
| **`1440p city_clean`（`PROF=0`，对照存档 `1209`）** | — | **`17.40 ms` (`57.46 fps`)** / p50 `17.23` / 1% low **`27.07 ms` (`1.56×`)** / max `31.62` / **`>33.3=0`** | — | `>33.3=0` 达标，均值距 16.67 ms 差 `0.73 ms` |
| **`1440p drive_clean`（`PROF=0`）** | `0.0.7`: `20.71 ms` (`48.29 fps`)；`R1`: `19.62 ms` (`50.97 fps`, 1% low `28.87`, `>33.3=3`)；`0.0.8`: `19.81 ms` (`>33.3=0`) | **`19.01 ms` (`52.61 fps`)** / p50 `19.07` / 1% low **`26.63 ms` (`1.40×`)** / max `30.14` / **`>33.3=0`**, `>50=0` | 对比 `R1` **`-0.61 ms`**（对比 `0.0.7` **`-1.70 ms`, `+8.9% fps`**），**`>33.3=0`** | `>33.3=0` 达标，均值距 16.67 ms 差 `2.34 ms` |
| **`1440p city_prof`（`PROF=1`）** | `R1`: `20.09 ms` / GPU `17.857 ms` / MT `17.27 ms` | **`19.76 ms` (`50.61 fps`)** / GPU `18.048 ms` / **MT `15.70 ms`** / RT `17.99 ms` | 墙钟 `-0.33 ms`，**Main Thread `-1.57 ms` (`-9.1%`)** | — |
| **`1440p drive_prof`（`PROF=1`）** | `R1`: `21.14 ms` / GPU `19.520 ms` / MT `12.72 ms` / `pc_snapshots 9.046 ms` | **`20.54 ms` (`48.69 fps`)** / **GPU `19.256 ms`** / **MT `11.51 ms`** / **`pc_snapshots 7.795 ms`** | 墙钟 **`-0.60 ms`**，GPU **`-0.264 ms`**，**Main Thread `-1.21 ms` (`-9.5%`)**，`pc_snapshots -1.251 ms` | — |
| **`1440p city_norebar_prof`（`GTA6_TEST_NO_REBAR=1` 3D 验证）** | — | **`19.39 ms` (`51.57 fps`)** / **GPU `17.410 ms`** / `Q_COMP 3.100 ms` / `[2E]` `staged_vram=true, dma_win=9.45 ops/f (7.72 MiB/f), map_waits=5` | `ExitCode=0`、`d3d12_errors=0`，全 3D 零异常验证 Track C2 路径 | — |
| **`1440p newgame_ref`（`"是为了我妈才偷的"`）** | `R1`: `15.49 ms` (`64.58 fps`) | **`14.53 ms` (`68.83 fps`)**（`t_anc=15..52s`） | **`-0.96 ms` (`+6.6% fps`)** | 该过场均值达标（开放世界未达标） |

---

### 4.2 NVIDIA RTX 4060 Ti 16 GB（i5-12490F + Win10 19045，`ReBAR=false`，Wave32，1:1 原生无升采样）

#### A. 3D 稳态帧耗时（30 s 窗口，如实并行披露未过滤原始值与排除 `>100 ms` 零星冷编译帧后的稳态值）

> 注：远端更换 R2 Wave32 着色器后仅执行了 `--hot-only`（2,339 条热集）而非全量 96,376 条预热，因此市中心随机行人/载具组合会偶发个位数首次冷编译；下表同时给出 **原始未过滤均值/1% low** 与 **去除 `>100 ms` 冷编译帧后的真实稳态值**。

| 场景 | 基线（`0.0.7` 全量缓存 `cold=0` / `R1` / `0.0.8`） | R2 终态（`018d804`）原始未过滤 | R2 去 `>100 ms` 冷编帧稳态 | 变化摘要 |
|---|---:|---:|---:|---|
| **`1440p drive_clean`** | `0.0.7`: `52.09 ms` (`19.20 fps`, p50 `52.16`)；`R1`: `52.28 ms` (`19.13 fps`, p50 `52.26`) | **`50.82 ms` (`19.68 fps`)** / p50 **`50.92`** / 1% low **`73.42 ms`** (`cold=2/204.7ms`) | **`50.82 ms` (`19.68 fps`)** / 1% low **`73.42 ms`**（**0 帧 >100 ms**） | 对比 `R1` **`-1.46 ms` (`+2.9% fps`)**，对比 `0.0.7` **`-1.27 ms`** |
| **`1080p drive_clean`** | `0.0.7`: `40.72 ms` (`24.56 fps`, p50 `40.55`)；`R1`: `43.34 ms` (p50 `41.08`) | **`39.51 ms` (`25.31 fps`)** / p50 **`39.13`** / 1% low **`62.27 ms`** (`cold=2/73.0ms`) | **`39.51 ms` (`25.31 fps`)** / 1% low **`62.27 ms`**（**0 帧 >100 ms**） | 对比 `0.0.7` **`-1.21 ms` (`+3.1% fps`, p50 `-1.42 ms`)** |
| **`1440p city_clean_warm`** | `0.0.7`: `43.46 ms` (`23.01 fps`, p50 `43.09`)；`0.0.8`: `43.57 ms` (`22.95 fps`, 1% low `117.80`) | **`42.28 ms` (`23.65 fps`)** / p50 **`41.38`** / 1% low `130.25 ms` (`cold=3/767.2ms`) | **`41.43 ms` (`24.13 fps`)** / 1% low **`58.33 ms`**（去 2 帧冷编 `[134.2, 548.8]`） | 原始即快于 `0.0.7`/`0.0.8` **`-1.18~-1.29 ms`**；稳态 **`-2.03~-2.14 ms` (`+5.1% fps`)** |
| **`1440p city_clean`（首跑）** | — | `55.65 ms` / p50 `42.11` (`cold=23/11824.8ms`) | `42.22 ms` (`23.69 fps`) / 1% low `67.16 ms`（去 8 帧冷编） | 首跑冷编完成后暖跑收敛至 `42.28 ms` |
| **`1080p city_clean`** | `0.0.7`: `31.30 ms` (`31.95 fps`, p50 `30.88`)；`R1`: `33.56 ms` (去冷编 `32.81 ms`, p50 `32.63`) | `39.99 ms` / p50 **`32.59`** (`cold=15/5346.7ms`) *(warm 跑撞 3 帧新冷编 `[9354, 1198, 481]`，p50 `36.17`)* | **`32.99 ms` (`30.31 fps`)** / 1% low **`48.20 ms`**（去 5 帧冷编） | GPU Busy 降至 `29.867 ms`（见下表），`1080p city` 全套冷编需全量预热方可彻底归零 |
| **`1440p newgame_ref`** | `0.0.8`: `1.00×` 对齐 `t_anc=51.0s` | **`35.98 ms` (`27.80 fps`)** / p50 `31.23` (`cold=16/1721.6ms`) | — | 精确 `1.00×` 对齐 `"是为了我妈才偷的"`，`spatial skips=0/10,566` |

#### B. RTX 4060 Ti 逐队列 GPU 时间、CPU 主线程与关键 Pass 实测收益（`PROF=1`，`R1` vs `R2`）

| 场景 / 指标 | `0.0.7` 基线 | `R1` (OPT1–OPT4) | **`R2` (`018d804`)** | `R2` vs `R1` 变化 |
|---|---:|---:|---:|---:|
| **`1440p drive_prof` Global GPU Busy** | `52.361 ms` | `52.869 ms` *(+0.508 遗留项)* | **`49.103 ms`** | **`-3.766 ms (-7.1%)`**（对比 `0.0.7` **`-3.258 ms`**，彻底消灭 R1 遗留项） |
| `1440p drive_prof` `Q_DIRECT_0` / `Q_COMPUTE` | `50.398` / `6.544 ms` | `50.185` / `8.557 ms` | **`47.459`** / **`6.367 ms`** | **`-2.726 ms`** / **`-2.190 ms (-25.6%)`** |
| `1440p drive_prof` `Main Thread Update` | — | `18.96 ms` (p95 `22.28`) | **`18.04 ms`** (p95 `20.27`) | **`-0.92 ms (-4.9%)`** |
| **`1080p city_prof` Global GPU Busy** | `31.384 ms` | `30.238 ms` | **`29.867 ms`** | **`-0.371 ms`**（对比 `0.0.7` **`-1.517 ms (-4.8%)`**） |
| `1080p city_prof` `Q_COMPUTE` | `4.710 ms` | `5.709 ms` | **`4.369 ms`** | **`-1.340 ms (-23.5%)`** |
| `1080p city_prof` `Main Thread Update` | — | `28.24 ms` (p95 `31.96`) | **`25.93 ms`** (p95 `28.55`) | **`-2.31 ms (-8.2%)`** |
| **`1440p city_prof` `Q_COMPUTE`** | `5.319 ms` | `6.929 ms` | **`5.291 ms`** | **`-1.638 ms (-23.6%)`** |
| `1440p city_prof` `Main Thread Update` | — | `28.06 ms` (p95 `32.79`) | **`25.86 ms`** (p95 `29.24`) | **`-2.20 ms (-7.8%)`** |

**核心 CS / 几何 Pass 单项降幅（RTX 4060 Ti `ReBAR=false`，`StagedDefaultUav` + Wave32 `lane_pairs`）**：
- `CS_InstanceRotationFixup`（`1440p city`）：基线 `0.359 ms` → **`0.017 ms`（`-95.3%`，提速 `21×`）**；`1080p city` **`0.015 ms`**
- `CS_Tree_BatchCull_ImposterOnly`：`1080p city` `0.476 → 0.007 ms`（**`-98.5%`**）、`1440p city` `0.149 → 0.011 ms`（**`-92.6%`**）、`1440p drive` `0.247 → 0.063 ms`（**`-74.5%`**）
- `CS_Prop_BatchCullReflect`：`1440p drive` `0.324 → 0.015 ms`（**`-95.4%`**）、`1080p city` `0.563 → 0.280 ms`（**`-50.3%`**）、`1440p city` 基线 `0.448 → 0.282 ms`（**`-37.1%`**）
- `CS_GpuSorting_Sort`：`1440p drive` `0.156 → 0.047 ms`（**`-69.9%`**）、`1440p city` `0.115 → 0.050 ms`（**`-56.5%`**）
- `CS_Slod_BatchCull`：`1440p drive` `0.351 → 0.114 ms`（**`-67.5%`**）、`1080p city` `0.205 → 0.121 ms`（**`-41.0%`**）
- `CS_Grass_BatchCull`：`1440p drive` `0.316 → 0.134 ms`（**`-57.6%`**）、`1080p city` `0.034 → 0.019 ms`（**`-44.1%`**）
- `CS_DrawBatch`：`1440p drive` `0.110 → 0.036 ms`（**`-67.3%`**）
- `CS_DepthProcessingHBO`：`1080p city` `0.233 → 0.146 ms`（**`-37.3%`**）、`1440p drive` `0.452 → 0.312 ms`（**`-31.0%`**）
- `CS_IrradianceCache_Shade`：`1440p drive` `0.428 → 0.323 ms`（**`-24.5%`**）、`1080p city` `0.399 → 0.322 ms`（**`-19.3%`**）
- `CS_ShadowRenderTiledCascadesCB`（`1440p drive`）：`1.221 → 1.046 ms`（**`-14.3%`**）；`CS_GenerateMaterialMasks`：`1080p city` `-9.6%` / `1440p drive` `-7.4%`
- `GBuffer 6RTV` & `3RTV`（`1440p drive`）：因 `Q_COMPUTE` 释放显存/PCIe 争抢，连带下降 `9.272 → 8.839 ms (-4.7%)` 与 `5.502 → 5.238 ms (-4.8%)`

#### C. `[2E]` `StagedDefaultUav` 遥测与 `[DIAG_AUDIO]` 音频完好性

- **`[2E]` `StagedDefaultUav` 实测**（RTX 4060 Ti `ReBAR=false, staged_vram=true`；RX 9070 `ReBAR=true` 默认 `staged_vram=false, dma=0`，`GTA6_TEST_NO_REBAR=1` 可强启同路径验证）：
  - 全场景 `total_created=31, live=31, live_alloc=18.25 MiB`（8 个零映射缓冲 `0 B` 暂存）；
  - 每帧仅 `9.15–9.53 ops/f`、`7.65–7.75 MiB/f` 经 `Q_COPY_0` 单批合并 DMA，全趟 30 s 窗口仅 `3–11` 次 `map_waits`，`0` 死锁、`0` D3D12 报错。
- **`[DIAG_AUDIO]` 锚点后累积指标（对比 `0.0.8` 零退化且 6 核市中心欠载减半）**：

| 平台 / 场景 | `mix rate` | `spatial fills` / `skips` (%) | `max_work` / `max_per` | `opus late5ms` / `dsp late20ms` / `xma_err` |
|---|---:|---:|---:|---:|
| **RX 9070** `1440p newgame_ref` | **`1.0002×`** | `10,474` / **`0 (0.000%)`** | `1.04` / `7.21 ms` | `0 / 0 / 0` |
| **RX 9070** `1440p city_prof` | **`1.0002×`** | `12,158` / `2 (0.016%)` | `10.10` / `10.11 ms` | `0 / 0 / 0` |
| **RTX 4060 Ti** `1440p newgame_ref` | **`1.0002×`** | `10,566` / **`0 (0.000%)`** | `4.65` / `6.49 ms` | `0 / 0 / 0` |
| **RTX 4060 Ti** `1440p city_prof` | **`0.9977×`** *(0.0.8: `0.9950×`)* | `19,912` / **`52 (0.261%)`** *(0.0.8: `0.529%`, **减半**)* | `12.77` / `12.77 ms` | `74 / 0 / 0` |
| **RTX 4060 Ti** `1080p city_prof` | **`0.9970×`** *(0.0.8: `0.9960×`)* | `14,528` / **`48 (0.330%)`** *(0.0.8: `0.425%`)* | `17.67` / `17.67 ms` | `21 / 0 / 0` |

---

## 5. 画面等价验证

- **全量自动像素检查**：双卡共 **28 / 28 张 `2560×1440` PNG**（RX 9070 15 张 + RTX 4060 Ti 13 张）全部 **`magenta = 0`**。
- **固定回归帧 `"是为了我妈才偷的"`（`t_anc = 51.0s`）**：RX 9070（`rx9070_r2_1440p_newgame_ref/captures/out_f19569_t51.0s.png`）与 RTX 4060 Ti（`nv4060ti_r2_1440p_newgame_ref/captures/out_f16368_t51.0s.png`）均在 `t_anc = 51.0s` 精确对齐 `"陌生人：是为了我妈才偷的。 [轻笑]哇哦。"`，逐张目检光照、发丝、肤质、服装、手势、车窗反射与 Xbox 实机等价，无任何人物黑块或色偏。
- **开放世界双卡目检**：逐张目检 RTX 4060 Ti `city_prof`（`out_f18546_t74.0s.png`、`out_f18844_t92.0s.png`）、`drive_prof`（`out_f17804_t20.4s.png`、`out_f18148_t38.3s.png`）以及 RX 9070 `city_clean`、`city_norebar_prof`、`drive_clean` 截图，市中心建筑/车辆/行人、海岸植被/草叶/海面反射/远景大桥与毛巾布料均完好无缺、零剔除异常。

---

## 6. AGENTS.md §4 强制指标汇总与距终态诚实差距

- **3D 稳态帧耗时（真卡，1:1 原生 2560×1440，不开升采样/锁帧/垂直同步）**：
  - **RX 9070**：`city_clean` **`17.79 ms/f` (`56.22 fps`)**, `1% low = 28.14 ms (1.58×)`, `>33.3 ms = 1`（对照存档 `1209`: **`17.40 ms/f` (`57.46 fps`)**, `1% low = 27.07 ms`, **`>33.3 ms = 0`**）；`drive_clean` **`19.01 ms/f` (`52.61 fps`)**, `1% low = 26.63 ms (1.40×)`, **`>33.3 ms = 0`**；`newgame_ref` **`14.53 ms/f` (`68.83 fps`)**。
  - **RTX 4060 Ti 16 GB (`ReBAR=false`)**：`1440p city_clean_warm` **`42.28 ms/f` (`23.65 fps`)**（去 2 帧冷编 `41.43 ms / 24.13 fps`, `1% low = 58.33 ms`）；`1440p drive_clean` **`50.82 ms/f` (`19.68 fps`)**, `1% low = 73.42 ms`；`1080p drive_clean` **`39.51 ms/f` (`25.31 fps`)**, `1% low = 62.27 ms`；`1440p drive_prof` GPU Busy **`49.103 ms`**。
- **运行时搬运量（稳态，双卡全部运行一致）**：
  - 上传环用量（`upring`）：**`0.0M (w=0/wt=0)`**
  - 每帧 BIG0 拷贝量（`big0_cp`）：**`0.00M/f (0fl)`**
  - 纹理重传次数（`reup`）：**`0 / 0.0ms`**
  - 每帧动态 CBV（`dc`）：**`0 / 0.0ms`**
  - 每帧新建原生描述符（R7 指标，`PROF=1`）：RX 9070 `city 25,149.55/f`（persistent `55.15/f`）、`drive 35,494.46/f`（persistent `122.73/f`）；RTX 4060 Ti `1440p city 23,765.98/f`（persistent `102.93/f`）、`1080p city 24,938.37/f`（persistent `90.90/f`）、`1440p drive 35,827.71/f`（persistent `176.82/f`）；纯净运行 `nat_desc=(0,0,unres=0)`。
- **`python -B -X utf8 tools/arch_guard/bridge_guard.py --report` 实测输出**：
  ```text
  runtime/ 总行数: 114811（按 crate: minidump.rs=183, native=91769, platform=22859）
  桥特征标记总数: 5
    DepthUavBlitter: 5
  虚拟盘符桥（scripts/tools 中 subst G:/T:）: 0（文件数=0）
  Xbox 风格导出项（.def 中含 Xbox/X/_x 后缀 API）: 0
  EXE 补丁（main.rs=951, r2_03_patches.rs=67, r2_04_patches.rs=21, r2_08_patches.rs=332, r2_10_patches.rs=22, 合计=1393）: 改调导出数=468, 返回常量数=160, RawBytes/EmitStub=765
  离线禁用（计入返回常量，不计原生）: 40（hc_*=38, xgr_net_p_*=2）（0x800704CF=37, NULL=1, InlineRet=2）
  R2 剩余数（BRIDGE_INVENTORY.md §1 R2-01..R2-11 非原生项）: 2 -> R2-07(桥（仅 T1）), R2-09(桥)
  ```
- **距终态目标（2560×1440 最高画质 1:1 全路线 `≤16.67 ms` / `1% low ≤1.25×` / `>33.3 ms = 0`）的诚实差距**：
  1. **RX 9070 尚未达到 60 fps 三线**：`city_clean` 已收窄至 `17.40–17.79 ms`（距 `16.67 ms` 差 `0.73–1.12 ms`）、`drive_clean` 达 `19.01 ms`（距 `16.67 ms` 差 `2.34 ms`，`>33.3=0` 已达标），两场景 `1% low` 倍率 `1.40×–1.58×` 仍高于 `1.25×`；当前剩余时间已高度集中于 RAGE 自身 GPU 渲染（`18.0–19.3 ms`）与 RAGE CPU 游戏主逻辑（`11.5–15.7 ms`，运行时拷贝/翻译 CPU 采样已为 `0.0%`）。
  2. **RTX 4060 Ti 16 GB（128-bit `288 GB/s` 物理显存带宽）**：虽通过 R2 实现了 `1440p drive` GPU Busy `-3.77 ms` 与关键 CS `10%–98%` 大幅降耗，但在 1440p 原生 1:1 最高画质下受硬件带宽地板限制仍位于 `41–51 ms`（`20–24 fps`）档位；同时远端仅做 `--hot-only` 预热时市中心仍有少量零星冷编，后续随新版全量 Step 8 预热即可消除。
