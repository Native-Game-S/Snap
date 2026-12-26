# 第 18 轮：多场景、多分辨率性能与内存测量数据表

- **基线与工具链**：基线 tag `pre-measure-r18`（`87db24d`）；本轮**零性能优化提交**，仅包含默认关闭的测量/遥测/看门狗同步环/PSO 现编日志诊断（`19fa817`、`6433022`、`35f49ee`、`fbc4423`、`b8147c3`）、5 条基准路线与聚合工具（`e730330` 及最终更新）、离线 PSO 清单补齐与可重放收集脚本（`61b9b37`）。
- **测试平台**：`AMD Radeon RX 9070`（`Vendor=0x1002, Device=0x7550`，驱动 `32.0.32029.2010`，15.81 GiB 显存，`GPUUploadHeap(ReBAR)=true`，`Wave64`），Windows 11 `26H2 (26300)`。两块显示器原生最高均为 `2560×1440 @ 200 Hz`（不支持原生 4K），因此固定测 `720p / 1080p / 1440p` 三档，全部 **1:1 渲染**（`0x028f1e78 = 1.0`）、不锁帧、不开垂直同步，画质 / 光追 / GI / LOD / 阴影档位保持原样。
- **数据完整性说明**：帧时间（表 A）一律取自 `ProfileOn=0` 诊断全关趟，**不剔除慢帧**；`lite` 与 `full` 趟仅用于分摊开销与热点定位，不混入表 A 帧时间。全部跑测使用 `GTA6_SAVE_DIR` 临时副本，`build/saves` 原件与原盘只读未改；固定白天晴天 `13:45`、天气 `58`；每趟末尾截屏校验位置，跑偏/撞车/卡住趟作废不进表。原始数据位于 `build/runs/r18/`。

---

## 一、基准路线、每格有效趟数与省去的重复趟数

### 1.1 路线清单（全部 `^秒` 墙钟格式，已提交进 `tools/routes/`）

| 场景 ID | 类型 | 路线文件 | 起点传送串 | 稳态窗口 | 末尾位置校验拼图 |
|---|---|---|---|---|---|
| `city_walk` | 市区高楼密集区 | [r18_city_walk.txt](../../tools/routes/r18_city_walk.txt) | `@raw:r18_city_walk:-661.0:-195.0:2.38:178.0:0.0:1:13_45:58:178.0` | `t_settle 2.0..32.0 s` | `r18_valid_so_far.png` / `r18_batch5a.png` / `r18_batch_r6a.png` |
| `veg_walk` | 植被茂密密林 | [r18_veg_walk.txt](../../tools/routes/r18_veg_walk.txt) | `@raw:r18_veg_walk:-1901.7:-5285.3:5.58:-28.5:0.0:1:13_45:58:-28.5` | `t_settle 2.0..32.0 s` | `r18_batch_r3.png` / `r18_batch5a.png` / `r18_batch_r6a.png` |
| `coast_walk` | 海边 / 水岸 | [r18_coast_walk.txt](../../tools/routes/r18_coast_walk.txt) | `@raw:r18_coast_walk:-1930.4:-4240.5:2.01:89.0:-2.0:1:13_45:58:89.0` | `t_settle 2.0..32.0 s` | `r18_batch_r4a.png` / `r18_batch5a.png` |
| `suburb_walk` | 郊区住宅大道 | [r18_suburb_walk.txt](../../tools/routes/r18_suburb_walk.txt) | `@raw:r18_suburb_walk:-2295.3:-5555.2:2.53:-123.5:0.0:1:13_45:58:-123.5` | `t_settle 2.0..32.0 s` | `r18_batch_r4b.png` / `r18_batch_r6a.png` |
| `drive` | 跨海公路高速开车 | [r18_drive.txt](../../tools/routes/r18_drive.txt) | `@raw:r18_drive_lot:-2428.05:-5882.99:3.38:-20.0:0.0:1:13_45:58:-20.0` | `t_settle 15.0..45.0 s` | `drive_50_71.png`（`#55` 全程无撞；`#71` 过弯驶上 US-1，窗末 `45.4 s` 被捕） |
| `city_center_move` | 旧市区基线衔接 | [city_center_move.txt](../../tools/routes/city_center_move.txt) | `city_center` | `t_settle 2.0..32.0 s` | 与 R17 `17.52 ms / 57.09 fps` 衔接对照 |

> 步行 4 场景采用统一防偏离动作：落地直冲 `4.6 s` → 边跑边持续转镜头 `11.5 s` → 停下原地转一整圈 `360°`（`2.8 s`）→ 继续边跑边转镜头 `12.5 s`。开车场景使用自由漫游副本 `SARC0015` 商店旁杰森蓝色 Vapid 皮卡，倒车入四车道 US-1 跨海主干道高速行驶 30 s（含左看/右看/回头看镜头）。

### 1.2 每格有效趟数与插队（二）"每格一趟"省去的重复趟数

插队（二）将剩余格改为“每格 1 趟有效 clean + 必要 lite/full”，并在 `#69` 后将最后 6 趟预算（`#70..#75`）全部优先投入 **PSO 冷缓存预热与 5 路线冷缓存验收**：

| 场景 | 1440p（clean / lite / full） | 1080p（clean / lite / full） | 720p（clean / lite / full） | 冷缓存验收（`#71..#75`） | 省去的重复 clean 趟 |
|---|---|---|---|---|---|
| `city_walk` | **3** (`#09/#21/#22`) / **1** (`#58`) / **1** (`#65`) | **2** (`#23/#24`) / **1** (`#57`) / **1** (`#66`) | **2** (`#26/#27`) / **1** (`#56`) / 0 | 1 (`#72`) | 0（此前已采齐） |
| `city_center_move` | **3** (`#28/#29/#30`) / — / — | — | — | — | 0（此前已采齐） |
| `veg_walk` | **3** (`#14/#33/#34`) / **1** (`#61`) / **1** (`#67`) | **2** (`#35/#36`) / **1** (`#60`) / **1** (`#68`) | **2** (`#37/#38`) / **1** (`#59`) / 0 | 1 (`#73`) | 0（此前已采齐） |
| `coast_walk` | **3** (`#11/#40/#41`) / **1** (`#63`) / — | **2** (`#42/#43`) / 0 / — | **1** (`#44`) / **1** (`#62`) / — | 1 (`#74`) | **1**（`720p c2`） |
| `suburb_walk` | **3** (`#12/#45/#47`) / **1** (`#69`) / — | **1** (`#48`) / 0 / — | **1** (`#49`) / 1* (`#64` 熔断前稳态) / — | 1 (`#75`) | **2**（`1080p c2`, `720p c2`） |
| `drive` | **1** (`#71`) / **1** (`#55`) / — | 0 / 0 / — | 0 / 0 / — | 1 (`#71` 兼 clean) | **4**（`1440p c2/c3`, `1080p c2`, `720p c2`） |

- **“每格一趟”直接省去的重复 clean 趟**：合计 **7 趟**（`coast 720p c2`×1、`suburb 1080p/720p c2`×2、`drive 1440p c2/c3`×2、`drive 1080p/720p c2`×2）。
- **为优先保障 PSO 冷缓存验收（`#70..#75`）而在 `#69` 后收口的非重复缺格**：`drive 1080p/720p` clean（2 趟）、`coast/suburb 1080p` 与 `drive 1080p/720p` lite（4 趟）、`city/veg 720p` full（2 趟；已有 `720p lite` 总 GPU 忙时与 1080p/1440p 逐 pass 对照）。

---

## 二、表 A：总览（场景 × 分辨率）

> - **帧时间列**：全部取自 `ProfileOn=0` 诊断全关、未剔除慢帧的 `frame_times_3d.tsv`；标有 `†` 的趟次发生在 `61b9b37` 补齐 PSO 清单前、窗口内触发过旧缓存冷现编（详表 E）。
> - **`lite` 开销**：R16 单场景测得约 `+0.71 ms`；本轮多场景实测在 GPU 受限场景为 **`+0.09 ~ +0.54 ms`**（`suburb +0.09`、`coast +0.10..+0.54`、`veg +0.38..+0.54`），但在 CPU 重载的 `city_walk`（84 活跃线程）因栈采样竞争放大至 **`+1.40 ~ +3.09 ms`**。
> - **外部 GPU 遥测**：来自 `tools/bench/gpu_telemetry_monitor.py`（5 Hz Windows PDH 3D/Compute 引擎占用 + 外部只读 ADL RX 9070 核心/显存频率、硬件活跃度与整板功耗；运行时无任何厂商分支）。

| 场景 | 分辨率 | 有效 clean 趟 (总帧) | 平均 ms (fps) | 中位 ms | P99 ms | 1% low ms | 最大 ms | >33.3 ms | `lite` CPU 关键路径 (RT忙/等, 全线程) | `lite` GPU 忙 / 空闲 (Q_DIR / Q_CMP) | RX 9070 外部遥测 (GFX/Mem MHz, W, PDH 3D%/CMP%, 硬件%) | 瓶颈判定与依据 |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|---|---|---|
| `city_walk` | `2560×1440` | **3×** (`5,140 f`) `#09/#21/#22` (`17.42/17.62/17.50`) | **17.51 (57.10)** | 17.40 | 24.89 | 26.90 | 43.88 | 1 | `rt=1.19 / wt=17.97 ms`, `w=167.3 ms (84t)` (`lite +1.79 ms`) | `19.22 / 0.08 ms` (`99.6%`) (`19.22 / 14.66`) | `3080 / 2505 MHz`, `231 W`, `88.8% / 9.8%`, `99%` | **GPU 主导（伴轻度 CPU 抖动）**：GPU 忙占 `99.6%`、整板 `231 W`；但慢帧 `>28 ms` 中 `39/44` 为 CPU 尖峰 |
| `city_walk` | `1920×1080` | **2×** (`4,016 f`) `#23/#24` (`15.19/14.71`) | **14.94 (66.92)** | 14.74 | 22.16 | 24.53 | 42.20 | 1 | `rt=1.19 / wt=17.07 ms`, `w=164.7 ms (85t)` (`lite +3.09 ms`) | `17.78 / 0.24 ms` (`98.6%`) (`17.78 / 14.19`) | `3101 / 2505 MHz`, `186 W`, `76.8% / 9.3%`, `96%` | **固定 GPU 开销 + CPU 提交混合**：降像素 44% 仅降 `2.57 ms`，PDH 3D 跌至 `76.8%`，功耗 `-45 W` |
| `city_walk` | `1280×720` | **2×** (`3,557 f`) `#26/#27` (`16.66/17.08`) | **16.87 (59.28)** | 16.69 | 26.17 | 28.11 | 40.24 | 1 | `rt=1.21 / wt=17.20 ms`, `w=165.6 ms (84t)` (`lite +1.40 ms`) | `16.75 / 1.52 ms` (`91.7%`) (`16.75 / 13.92`) | **`3114 / 2505 MHz`**, **`145 W`**, **`60.7% / 8.6%`**, `93%` | **CPU / 跨队列气泡受限（非显卡降频！）**：GFX 稳在 `3114 MHz`，但 84 线程打满 `165.6 CPU-ms/f`，PDH 3D 塌至 `60.7%`、空闲扩大至 `1.52 ms`，反比 1080p 慢 `1.93 ms` |
| `city_center_move` | `2560×1440` | **3×** (`4,815 f`) `#28/#29/#30†` (`18.80/18.68/18.59`) | **18.69 (53.51)** | 18.57 | 29.12 | 32.34 | 68.76† | 10 | —（旧路线衔接对照） | — | — | 与 R17 `17.52 ms (57.09 fps)` 差 `+1.17 ms`（系统升级 Win11 26H2 26300 + 后台星露谷 + `#30†` 含 1 笔 `60.9 ms` 旧清单 Mesh 现编） |
| `veg_walk` | `2560×1440` | **3×** (`4,830 f`) `#14/#33/#34` (`18.03/18.92/18.99`) | **18.64 (53.66)** | 18.51 | 25.09 | 27.18 | 41.71 | 3 | `rt=1.07 / wt=18.43 ms`, `w=110.2 ms (45t)` (`lite +0.54 ms`) | `19.06 / 0.12 ms` (`99.4%`) (`19.06 / 14.44`) | `3023 / 2505 MHz`, `242 W`, `90.2% / 11.5%`, `99%` | **纯 GPU 受限**：GPU 忙 `99.4%`、整板 `242 W`、PDH 3D `90.2%` |
| `veg_walk` | `1920×1080` | **2×** (`3,981 f`) `#35/#36` (`15.17/14.97`) | **15.07 (66.36)** | 14.96 | 21.45 | 23.34 | 42.66 | 1 | `rt=1.05 / wt=14.58 ms`, `w=116.3 ms (44t)` (`lite +0.49 ms`, `#60†`) | `15.48 / 0.08 ms` (`99.5%`) (`15.48 / 11.82`) | `3085 / 2505 MHz`, `217 W`, `90.8% / 13.8%`, `100%` | **纯 GPU 受限**：GPU 忙 `99.5%`，1440p→1080p 降 `3.57 ms` |
| `veg_walk` | `1280×720` | **2×** (`4,712 f`) `#37/#38†` (`12.85/12.61`) | **12.73 (78.54)** | 12.59 | 18.94 | 21.16 | 35.41 | 1 | `rt=1.12 / wt=12.11 ms`, `w=107.9 ms (45t)` (`lite +0.38 ms`) | `12.99 / 0.11 ms` (`99.1%`) (`12.99 / 10.05`) | `3085 / 2505 MHz`, `179 W`, `84.8% / 14.6%`, `98%` | **GPU 固定开销主导**：GPU 忙仍 `99.1%`、时钟 `3085 MHz` 无降频，受固定几何/阴影/BLAS `~8.5 ms` 托底 |
| `coast_walk` | `2560×1440` | **3×** (`5,282 f`) `#11/#40/#41` (`16.58/17.22/17.34`) | **17.04 (58.68)** | 16.92 | 20.93 | 22.97 | 53.07 | 2 | `rt=1.02 / wt=16.73 ms`, `w=81.1 ms (44t)` (`lite +0.54 ms`) | `17.49 / 0.09 ms` (`99.5%`) (`17.49 / 12.78`) | `3022 / 2505 MHz`, `243 W`, `90.5% / 12.7%`, `99%` | **纯 GPU 受限**：全场景 CPU 最轻（`81.1 ms`），功耗满载 `243 W` |
| `coast_walk` | `1920×1080` | **2×** (`4,222 f`) `#42/#43†` (`13.79/14.66†`) | **14.21 (70.38)** | 13.91 | 18.56 | 42.05† | 919.09† | 2 | —（未另跑 lite） | — | — | **GPU 受限**（`#43†` 含 2 笔 `907.7 ms` 旧清单 Mesh 现编拉高 1% low；无现编 `#42` 1% low `19.62 ms`） |
| `coast_walk` | `1280×720` | **1×** (`2,657 f`) `#44` (`11.29`) | **11.29 (88.55)** | 11.19 | 15.48 | 17.92 | 33.00 | 0 | `rt=0.97 / wt=10.58 ms`, `w=73.3 ms (44t)` (`lite +0.10 ms`) | `11.32 / 0.07 ms` (`99.4%`) (`11.32 / 8.37`) | `3104 / 2505 MHz`, `184 W`, `89.7% / 16.9%`, `100%` | **纯 GPU 受限（接近 90 fps）**：CPU 仅 `73.3 ms`（不足市区一半），GPU 空闲仅 `0.07 ms` |
| `suburb_walk` | `2560×1440` | **3×** (`4,490 f`) `#12/#45/#47` (`19.10/19.97/21.16`) | **20.04 (49.90)** | 19.85 | 27.61 | 32.19 | 80.26 | 6 | `rt=0.99 / wt=18.86 ms`, `w=131.6 ms (122t)` (`lite +0.09 ms`) | `19.98 / 0.16 ms` (`99.2%`) (`19.98 / 15.40`) | `3068 / 2505 MHz`, `232 W`, `92.9% / 11.8%`, `100%` | **GPU 主导（高密度几何与描述符 `40.8k/f`）**：PDH 3D `92.9%`，慢帧 `11/16` 为 CPU 流送抖动 |
| `suburb_walk` | `1920×1080` | **1×** (`1,754 f`) `#48` (`17.10`) | **17.10 (58.46)** | 16.98 | 24.01 | 26.86 | 40.64 | 1 | — | — | — | **GPU 固定开销 + 中高 CPU**：降 44% 像素仅降 `2.94 ms` |
| `suburb_walk` | `1280×720` | **1×** (`1,904 f`) `#49†` (`15.75`) | **15.75 (63.48)** | 15.38 | 23.85 | 28.16 | 64.99 | 2 | `#64` 熔断前稳态 (`t=84.5..99.7s`): 无完整 profile | 熔断前 15f 均值 `~18.4 ms` | `3106 / 2505 MHz`, `160 W`, `73.3% / 11.9%`, `96.3%` | **CPU / 固定开销混合**：与 `city_walk 720p` 同规律——时钟稳在 `3106 MHz` 不降频，但 PDH 3D 降至 `73.3%`、功耗 `160 W` |
| `drive` | `2560×1440` | **1×** (`1,311 f`) `#71` (`22.90`, 冷缓存 `0` 现编) | **22.90 (43.68)** | 22.72 | 31.99 | 45.83 | 75.53* | 8 | `rt=1.13 / wt=20.64 ms`, `w=155.7 ms (45t)` (`#55 lite=21.85 ms`) | `21.68 / 0.18 ms` (`99.2%`) (`21.68 / 16.30`) | `3076 / 2505 MHz`, `230 W`, `89.3% / 11.3%`, `99%` | **GPU + 高速流送 CPU 双重压力**：GPU 忙 `21.68 ms (99.2%)`，同时每帧新建 `48,522` 描述符、`12.81` 贴图、`39.8` 次 Zlib 解压；慢帧 `39` GPU / `35` CPU 几乎对半 |

> **关键发现（纠正 R16 对 720p 的猜想）**：外部 ADL 遥测证实，RX 9070 在全部 720p 场景下核心频率均稳在 **`3,085 ~ 3,114 MHz`**（高于 1440p 的 `3,022 ~ 3,080 MHz`），显存稳在 `2,505 MHz`，**并未发生硬件降频**。`city_walk 720p` 之所以反比 1080p 慢（`16.87 vs 14.94 ms`）且功耗跌至 `145 W`、PDH 3D 跌至 `60.7%`，是因为市区 84 个线程的 CPU 总耗时高达 **`165.6 CPU-ms/f`**（每帧 `31.3k` 描述符 + 9 条 RAGE 模拟工作线程 + 5 条 CL 录制线程），在 8C/16T CPU 上触发跨核争抢与提交气泡（`gpu_idle` 从 `0.08 ms` 扩大到 `1.52 ms`）。反证：CPU 仅 `73.3 ms/f` 的 `coast_walk 720p` 无任何停滞，直接跑出 **`11.29 ms / 88.55 fps`**（`pdh_3d=89.7%`, `gpu_idle=0.07 ms`）。
> `*` 注：`drive` clean `#71` 在窗口末尾 `t_settle=45.0..45.4 s` 恰好触发警车“被捕”转场（单帧新建 971 张贴图 / `22.6 ms`，拉高 `max=75.53 ms`）；纯行车过程可并参 `#55 drive_1440_lite`（`21.85 ms / 45.76 fps`，全程无撞无被捕，零前台 PSO 现编）。

---

## 三、表 B：GPU 前 30 个 Pass（`city_walk` 与 `veg_walk`）

> - **说明**：逐 pass 时间戳来自全量诊断（`#65/#66` 市区、`#67/#68` 植被，GPU 硬件时间戳本身精确不受 CPU 统计开销影响）；因 `#69` 后优先把最后 6 趟预算留给 PSO 冷缓存验证，`720p` 仅保留 `lite` 总 GPU 忙时作为三档参照（`city_walk 720p = 16.75 ms`，`veg_walk 720p = 12.99 ms`）。
> - **分类标准**：1440p / 1080p 像素比 = `1.778×`；按实测耗时倍数划分为 **随分辨率变（`≥1.25×`）** 与 **固定开销（`<1.25×`）**。
> - **桥与原生后端 GPU 耗时核实**：Top-30 **全部**为游戏渲染 pass（含离线翻译着色器的额外指令开销）；**运行时拷贝/翻译均为 `0.000 ms`**（`BIG0 Copy DMA = 0.000 ms`, `Reup Texture = 0.000 ms`）；`DepthUavBlitter` 伴生写回（**桥**）仅占 **`0.053 ms`**（市区 1440p 第 66 名 / 1080p `0.034 ms` 第 87 名；植被 1440p `0.049 ms` 第 60 名 / 1080p `0.031 ms` 第 85 名）；`SwapChain Present Copy/Blit`（**原生 D3D12**）占 **`0.044 ms`**（市区 1440p 第 79 名 / 1080p `0.031 ms`）。

### 3.1 `city_walk` GPU 前 30 个 Pass（`1080p` vs `1440p`；参照 `720p lite` 总 GPU = `16.75 ms`）

- **全 Pass 汇总**：`1080p` GPU 并集 `17.28 ms`（Pass 累加 `17.52 ms`）→ `1440p` GPU 并集 `20.66 ms`（Pass 累加 `21.16 ms`）
- **随分辨率变 vs 固定开销小计（全 Pass）**：
  - **随分辨率变（`≥1.25×`）**：`1080p = 5.42 ms` → `1440p = 8.31 ms`（**`1.53×`**，占 1440p 的 **`39.3%`**）
  - **固定开销（`<1.25×`）**：`1080p = 11.92 ms` → `1440p = 12.85 ms`（**`1.08×`**，占 1440p 的 **`60.7%`**！）

| # | 队列 | Pass 名称（分辨率已归一为 `<RES>`） | 1080p (ms) | 1440p (ms) | 倍数 | 缩放归类 | 次数/帧 | 所属类别 |
|---:|---|---|---:|---:|---:|---|---:|---|
| 1 | Q_DIR | `GFX: GBuffer Deferred Geometry (6RTV+DSV <RES>)` | 3.390 | **3.831** | 1.13× | **固定开销** | 3296.9 | 游戏自身 + 离线着色器（几何/网格着色器主导） |
| 2 | RTAS | `RTAS: BLAS Build (Dynamic Skin/Deform, PERFORM_UPDATE)` | 1.192 | **1.222** | 1.03× | **固定开销** | 35.6 | 游戏自身 / 原生 D3D12 DXR |
| 3 | Q_DIR | `GFX: Deferred Lighting / Tiled PBR (2RTV+DSV <RES>)` | 0.727 | **1.109** | 1.53× | 随分辨率变 | 180.0 | 游戏自身 + 离线着色器 |
| 4 | Q_DIR | `CS [indirect_diffuse_lighting]: CS_ScreenProbes_ActivateRays` | 0.625 | **0.902** | 1.44× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 5 | Q_DIR | `CS [indirect_diffuse_lighting]: CS_FinalGather_0_1_1_0` | 0.538 | **0.848** | 1.58× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 6 | Q_DIR | `GFX: CascadeShadows / ShadowMap (0RTV+DSV 2048x2048)` | 0.868 | **0.845** | 0.97× | **固定开销** | 1664.5 | 游戏自身 + 离线着色器 |
| 7 | Q_DIR | `GFX: DepthPrepass / Depth-Only (0RTV+DSV <RES>)` | 0.478 | **0.603** | 1.26× | 随分辨率变 | 617.0 | 游戏自身 |
| 8 | RTAS | `RTAS: TLAS Build (Full Build)` | 0.430 | **0.436** | 1.01× | **固定开销** | 5.0 | 游戏自身 / 原生 D3D12 DXR（**5×全量构建, 0×Update**） |
| 9 | RTAS | `RTAS: BLAS Build (Dynamic Skin/Deform, Full Build)` | 0.458 | **0.414** | 0.90× | **固定开销** | 2.2 | 游戏自身 / 原生 D3D12 DXR |
| 10 | Q_DIR | `CS [indirect_diffuse_lighting]: CS_ScreenProbes_TemporalResolve_ReflectiveCaustics` | 0.241 | **0.411** | 1.71× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 11 | Q_DIR | `CS [TAA2]: CS_TAA2_Resolve` | 0.233 | **0.386** | 1.66× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 12 | Q_DIR | `GFX: PS_Textured_Eight (1RTV+DSV <RES>)` | 0.316 | **0.353** | 1.12× | **固定开销** | 335.5 | 游戏自身 |
| 13 | Q_DIR | `CS [scattering_transmittance_system]: CS_Gather_Classified_3` | 0.244 | **0.295** | 1.21× | **固定开销** | 1.0 | 游戏自身 + 离线着色器 |
| 14 | Q_DIR | `GFX: GBuffer Deferred Geometry (3RTV+DSV <RES>)` | 0.276 | **0.285** | 1.03× | **固定开销** | 353.1 | 游戏自身 + 离线着色器 |
| 15 | Q_DIR | `CS [tiled_lighting]: CS_GenerateMaterialMasks` | 0.166 | **0.276** | 1.66× | 随分辨率变 | 1.0 | 游戏自身 |
| 16 | Q_DIR | `CS [cascadeshadows_rendering]: CS_ShadowRenderTiledCascades` | 0.165 | **0.276** | 1.67× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 17 | Q_DIR | `CS [indirect_diffuse_lighting]: CS_ScreenProbes_RadianceSpatialFilter` | 0.189 | **0.264** | 1.40× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 18 | Q_DIR/CP | `GFX: ClearRenderTargetView / ClearDepthStencilView` | 0.196 | **0.227** | 1.16× | **固定开销** | 38.7 | 游戏自身 / 原生 D3D12 |
| 19 | Q_DIR | `CS [indirect_diffuse_lighting]: CS_FinalGather_1_1_1_0` | 0.147 | **0.215** | 1.46× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 20 | Q_DIR | `GFX: PS_CompositeNMB (1RTV <RES>)` | 0.120 | **0.194** | 1.62× | 随分辨率变 | 1.0 | 游戏自身 |
| 21 | Q_DIR | `CS [indirect_diffuse_lighting]: CS_ScreenSpaceBentConesCheckerboard` | 0.081 | **0.168** | 2.07× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 22 | Q_DIR | `CS [BilateralGrid]: CS_ComputeLuminanceBilateralGrid` | 0.115 | **0.157** | 1.37× | 随分辨率变 | 1.0 | 游戏自身 |
| 23 | Q_DIR | `CS [scattering_transmittance_system]: CS_ReconstructRaymarchClassifiedNoAlpha` | 0.088 | **0.152** | 1.73× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 24 | Q_COMP | `CS [deferred_tiled]: CS_DepthProcessingHBO` | 0.099 | **0.142** | 1.43× | 随分辨率变 | 1.0 | 游戏自身（异步计算） |
| 25 | Q_DIR | `CS [scattering_transmittance_system]: CS_ApplyCombinedDeferred` | 0.075 | **0.132** | 1.76× | 随分辨率变 | 1.0 | 游戏自身 |
| 26 | Q_DIR | `CS [TAA_Utilities]: CS_Disocclusion` | 0.080 | **0.132** | 1.65× | 随分辨率变 | 1.0 | 游戏自身 |
| 27 | Q_DIR | `CS [scattering_transmittance_system]: CS_SkyRadianceCache` | 0.134 | **0.130** | 0.97× | **固定开销** | 1.0 | 游戏自身 |
| 28 | Q_DIR | `GI #3: CS_ScreenProbes_TraceRays_RayBinning_BVH_Mixed_ShaderBinning_WithFar` | 0.075 | **0.129** | 1.72× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器（光追 GI） |
| 29 | Q_DIR | `GI #5: CS_GatherAlphaVBuffer_WithFar` | 0.135 | **0.121** | 0.90× | **固定开销** | 1.0 | 游戏自身 + 离线着色器（光追探针） |
| 30 | Q_DIR | `CS [indirect_light_probes]: CS_IrradianceCache_Shade` | 0.105 | **0.106** | 1.01× | **固定开销** | 2.0 | 游戏自身 + 离线着色器 |

> **`city_walk` RTAS + GI 专项 `[3B]`**：RTAS 构建合计 **`2.076 ms`**（1440p）vs `2.084 ms`（1080p），完全分辨率无关（动态 BLAS Update `35.6次 = 1.222 ms` + 动态 BLAS Full `2.2次 = 0.414 ms` + TLAS Full `5.0次 = 0.436 ms` + 静态 Full/压缩 `0.004 ms`）；16 项光追 GI/反射/阴影 Trace 合计仅 `0.52 ms`（`GI #1` `0.098 ms`、`GI #3` `0.129 ms`、`GI #5` `0.121 ms`、`GI #15` `0.088 ms`）。

### 3.2 `veg_walk` GPU 前 30 个 Pass（`1080p` vs `1440p`；参照 `720p lite` 总 GPU = `12.99 ms`）

- **全 Pass 汇总**：`1080p` GPU 并集 `14.64 ms`（Pass 累加 `14.07 ms`）→ `1440p` GPU 并集 `18.46 ms`（Pass 累加 `18.05 ms`）
- **随分辨率变 vs 固定开销小计（全 Pass）**：
  - **随分辨率变（`≥1.25×`）**：`1080p = 6.21 ms` → `1440p = 9.51 ms`（**`1.53×`**，占 1440p 的 **`52.7%`**）
  - **固定开销（`<1.25×`）**：`1080p = 7.70 ms` → `1440p = 8.54 ms`（**`1.11×`**，占 1440p 的 **`47.3%`**）

| # | 队列 | Pass 名称（分辨率已归一为 `<RES>`） | 1080p (ms) | 1440p (ms) | 倍数 | 缩放归类 | 次数/帧 | 所属类别 |
|---:|---|---|---:|---:|---:|---|---:|---|
| 1 | Q_DIR | `GFX: GBuffer Deferred Geometry (6RTV+DSV <RES>)` | 2.054 | **2.383** | 1.16× | **固定开销** | 2056.7 | 游戏自身 + 离线着色器 |
| 2 | Q_DIR | `GFX: GBuffer Deferred Geometry (3RTV+DSV <RES>)`（植被/半透明叶冠） | 1.274 | **1.599** | 1.26× | 随分辨率变 | 789.7 | 游戏自身 + 离线着色器 |
| 3 | Q_DIR | `GFX: CascadeShadows / ShadowMap (0RTV+DSV 1024x1024)` | 0.822 | **0.855** | 1.04× | **固定开销** | 1576.0 | 游戏自身 + 离线着色器 |
| 4 | Q_DIR | `GFX: Deferred Lighting / Tiled PBR (2RTV+DSV <RES>)` | 0.497 | **0.829** | 1.67× | 随分辨率变 | 180.0 | 游戏自身 + 离线着色器 |
| 5 | Q_DIR | `CS [indirect_diffuse_lighting]: CS_ScreenProbes_ActivateRays` | 0.543 | **0.819** | 1.51× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 6 | RTAS | `RTAS: BLAS Build (Dynamic Skin/Deform, PERFORM_UPDATE)` | 0.617 | **0.689** | 1.12× | **固定开销** | 18.3 | 游戏自身 / 原生 D3D12 DXR |
| 7 | Q_DIR | `CS [scattering_transmittance_system]: CS_Gather_Classified_18` | 0.389 | **0.499** | 1.28× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 8 | Q_DIR | `CS [indirect_diffuse_lighting]: CS_FinalGather_1_1_1_0` | 0.288 | **0.482** | 1.67× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 9 | RTAS | `RTAS: TLAS Build (Full Build)` | 0.376 | **0.416** | 1.11× | **固定开销** | 4.0 | 游戏自身 / 原生 D3D12 DXR（**4×全量构建, 0×Update**） |
| 10 | Q_DIR | `GFX: DepthPrepass / Depth-Only (0RTV+DSV <RES>)` | 0.286 | **0.384** | 1.34× | 随分辨率变 | 404.4 | 游戏自身 |
| 11 | Q_DIR | `CS [indirect_diffuse_lighting]: CS_ScreenProbes_TemporalResolve_ReflectiveCaustics` | 0.201 | **0.356** | 1.77× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 12 | Q_DIR | `CS [TAA2]: CS_TAA2_Resolve` | 0.188 | **0.332** | 1.77× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 13 | Q_DIR | `CS [indirect_diffuse_lighting]: CS_FinalGather_0_1_1_0` | 0.179 | **0.289** | 1.61× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 14 | Q_DIR/CP | `GFX: ClearRenderTargetView / ClearDepthStencilView` | 0.192 | **0.240** | 1.25× | 随分辨率变 | 62.4 | 游戏自身 / 原生 D3D12 |
| 15 | Q_DIR | `CS [tiled_lighting]: CS_GenerateMaterialMasks` | 0.124 | **0.222** | 1.79× | 随分辨率变 | 1.0 | 游戏自身 |
| 16 | Q_DIR | `CS [indirect_diffuse_lighting]: CS_ScreenProbes_RadianceSpatialFilter` | 0.127 | **0.204** | 1.61× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 17 | Q_DIR | `GFX: PS_CompositeNMB (1RTV <RES>)` | 0.102 | **0.176** | 1.73× | 随分辨率变 | 1.0 | 游戏自身 |
| 18 | Q_DIR | `CS [cascadeshadows_rendering]: CS_ShadowRenderTiledCascadesCB` | 0.097 | **0.171** | 1.76× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 19 | Q_DIR | `CS [scattering_transmittance_system]: CS_Gather_Classified_19` | 0.258 | **0.166** | 0.64× | **固定开销** | 1.0 | 游戏自身（按分类 tile 波动） |
| 20 | Q_DIR | `GI #3: CS_ScreenProbes_TraceRays_RayBinning_BVH_Mixed_ShaderBinning_WithFar` | 0.083 | **0.165** | 1.99× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 21 | Q_COMP | `CS [InstanceCulling]: CS_Tree_BatchCull` | 0.099 | **0.163** | 1.65× | 随分辨率变 | 2.0 | 游戏自身（异步计算植被剔除） |
| 22 | Q_DIR | `CS [scattering_transmittance_system]: CS_ReconstructRaymarchClassifiedNoAlpha` | 0.077 | **0.143** | 1.86× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 23 | Q_DIR | `CS [BilateralGrid]: CS_ComputeLuminanceBilateralGrid` | 0.100 | **0.143** | 1.43× | 随分辨率变 | 1.0 | 游戏自身 |
| 24 | Q_DIR | `CS [indirect_diffuse_lighting]: CS_ScreenSpaceBentConesCheckerboard` | 0.051 | **0.129** | 2.53× | 随分辨率变 | 1.0 | 游戏自身 + 离线着色器 |
| 25 | Q_DIR | `CS [scattering_transmittance_system]: CS_ApplyCombinedDeferred` | 0.068 | **0.125** | 1.84× | 随分辨率变 | 1.0 | 游戏自身 |
| 26 | Q_DIR | `GFX: PS_Textured_Eight (1RTV+DSV <RES>)` | 0.130 | **0.123** | 0.95× | **固定开销** | 143.1 | 游戏自身 |
| 27 | Q_COMP | `CS [deferred_tiled]: CS_DepthProcessingHBO` | 0.074 | **0.117** | 1.58× | 随分辨率变 | 1.0 | 游戏自身（异步计算） |
| 28 | Q_DIR | `CS [scattering_transmittance_system]: CS_SkyRadianceCache` | 0.114 | **0.114** | 1.00× | **固定开销** | 1.0 | 游戏自身 |
| 29 | Q_DIR | `GI #5: CS_GatherAlphaVBuffer_WithFar` | 0.126 | **0.114** | 0.90× | **固定开销** | 1.0 | 游戏自身 + 离线着色器 |
| 30 | Q_DIR | `CS [TAA_Utilities]: CS_Disocclusion` | 0.065 | **0.113** | 1.74× | 随分辨率变 | 1.0 | 游戏自身 |

---

## 四、表 C：CPU 热点（按线程、`[4]` 栈采样 Top-30、关键路径等待与慢帧 `>28 ms`）

> **符号注记**：`#55..#63` `lite` 趟运行时，`build/gta6_native.pdb` 为 12/14 20:15 旧版（`61b9b37` 已同步最新 PDB 到 `build/` 与 `assets/`），因此 `gta6_native.dll` 内部函数在下列采样中映射为最近导出名：`gta6_native_write_global_srv -> amdxc64/D3D12Core` 对应 R2-05 每帧新建描述符/镜像拷贝热路径，`gta6_native_grm_geometry_place` 对应 RTAS/缓冲池与描述符放置路径。

### 4.1 按线程 CPU-ms/帧与关键路径等待（`[6B]` + `[5B]`）

| 场景 (`lite` 趟) | 渲染/提交线程活跃 CPU | 渲染/提交线程等待 (`[5B]` #1 `exe+0x56a0d`) | 工作线程合计 (活跃线程数) | Top 线程结构 | 慢帧 `>28 ms` 占比 (GPU受限 / CPU受限) |
|---|---:|---:|---:|---|---|
| `city_walk 1440p` (`#58`) | `1.19 ms` | **`17.97 ms` (93.1%)**；#1 `17.80 ms` | **`167.33 ms` (84t)** | 9 条 RAGE 任务线程 `8.33–12.07 ms` + 5 条 CL 录制线程 `6.29–6.58 ms` + 5 条次级任务 `4.08–5.88 ms` | `44/1558 (2.82%)`：**`5 GPU / 39 CPU`**（慢帧均 `29.98 ms`，GPU `21.67 ms`，空闲 `8.31 ms`） |
| `city_walk 720p` (`#56`) | `1.21 ms` | **`17.20 ms` (94.1%)**；#1 `17.09 ms` | **`165.64 ms` (84t)** | 与 1440p 几乎完全不随分辨率下降 | `29/1646 (1.76%)`：**`6 GPU / 23 CPU`**（慢帧均 `32.44 ms`，GPU `25.59 ms`） |
| `drive 1440p` (`#55`) | `1.13 ms` | **`20.64 ms` (94.5%)**；#1 `20.58 ms` | **`155.74 ms` (45t)** | 6 条主任务线程 `8.24–12.50 ms` + **5 条 CL 录制线程升至 `7.92–8.21 ms`**（描述符 `48.5k/f`）+ 流送解压尖峰 | `74/1377 (5.37%)`：**`39 GPU / 35 CPU`**（慢帧均 `32.11 ms`，GPU `27.96 ms`） |
| `suburb_walk 1440p` (`#69`) | `0.99 ms` | **`18.86 ms` (93.7%)**；#1 `18.70 ms` | **`131.59 ms` (122t)** | 密集住宅流送与 `40.8k/f` 描述符 | `16/1494 (1.07%)`：**`5 GPU / 11 CPU`** |
| `veg_walk 1440p` (`#61`) | `1.07 ms` | **`18.43 ms` (96.1%)**；#1 `18.38 ms` | **`110.19 ms` (45t)** | 明显轻于市区与开车 | `5/1568 (0.32%)`：**`1 GPU / 4 CPU`** |
| `coast_walk 1440p` (`#63`) | `1.02 ms` | **`16.73 ms` (95.2%)**；#1 `16.60 ms` | **`81.10 ms` (44t)** | 最轻（`720p` 更低至 `73.3 ms`） | `1/1711 (0.06%)`：**`0 GPU / 1 CPU`** |

**关键路径等待拆解（谁在等谁、等了多久）**：
1. **渲染/呈现线程**每帧 `92.2% ~ 95.8%`（`16.60 ~ 20.58 ms`）停在 `exe+0x56a0d <- exe+0x4e7f358 <- exe+0x6259 -> NtWaitForSingleObject`：这是 RAGE 主渲染线程等待**下一帧工作线程任务图（`exe+0x221c3c2` 模拟/裁剪任务 + 5 条 `exe+0x43c421e` CL 录制线程）与上一帧 GPU 栅栏放行**的同步汇合点；
2. 其余 GPU 提交等待合计仅 `0.06 ~ 0.17 ms/f`（`NtGdiDdDDIWaitForSynchronizationObjectFromGpu` 在 `exe+0xb070edb` `0.04–0.12 ms`、`exe+0x24821e2/4c0` `0.01–0.03 ms`），说明**不是提交层锁等待，而是多核工作线程 + 显卡完成节拍共同决定了帧长**；
3. **慢帧（`>28 ms`）关键路径对比**：
   - `city_walk 1440p` 慢帧 `88.6%`（`39/44`）为 **CPU 受限**（GPU 空闲高达 `8.31 ms`）：工作线程 `pc_storage::worker_loop` 由 `4.16 -> 7.10 CPU-ms/慢帧`，`zlib_rs::inflate` 暴涨 **`6.6×`**（`0.33 -> 2.17 CPU-ms/慢帧`），`NtReadFile` 暴涨 `3.7×`（`0.22 -> 0.81 ms`）；
   - `drive 1440p` 慢帧中 `pc_storage::worker_loop` 暴涨至 **`13.04 CPU-ms/慢帧`**（`3.2×`），`zlib_rs::inflate` 升至 `1.83 ms`、`NtReadFile` `1.59 ms`，同时原生后端 D3D12 描述符+RTAS/几何放置合计升至 **`~7.3 CPU-ms/慢帧`**（`write_global_srv -> amdxc64` `3.53 ms` + `grm_geometry_place` `3.76 ms`）。

### 4.2 栈采样 Top-30（`city_walk 1440p` vs `drive 1440p`）

| # | `city_walk 1440p` CPU-ms/f | `city_walk` 符号 | 类别 | `drive 1440p` CPU-ms/f | `drive` 符号 | 类别 |
|---:|---:|---|---|---:|---|---|
| 1 | 70.416 | `[NtWaitForSingleObject] gta6pc.exe+0x221c3c2`（RAGE 任务池调度/等待） | 游戏自身 | 75.082 | `[NtWaitForSingleObject] gta6pc.exe+0x221c3c2` | 游戏自身 |
| 2 | 18.665 | `[NtWaitForSingleObject] gta6pc.exe+0x43c421e`（5 条 CL 录制线程栅栏/队列） | 游戏自身 | 21.594 | `[NtWaitForSingleObject] gta6pc.exe+0x43c421e` | 游戏自身 |
| 3 | 4.157 | `[ZwWaitForAlertByThreadId] gta6_platform!pc_storage::worker_loop` | 原生平台服务 | 4.090 | `[ZwWaitForAlertByThreadId] gta6_platform!pc_storage::worker_loop` | 原生平台服务 |
| 4 | 2.342 | `[NtWaitForSingleObject] gta6pc.exe+0x56a0d`（帧管线同步点） | 游戏自身 | 2.419 | `[D3D12] gta6_native!write_global_srv -> amdxc64`（R2-05 描述符驱动写入） | **桥 (R2-05)** / 原生 D3D12 |
| 5 | 1.843 | `[D3D12] gta6_native!write_global_srv -> amdxc64`（R2-05 描述符驱动写入） | **桥 (R2-05)** / 原生 D3D12 | 1.636 | `[NtWaitForSingleObject] gta6pc.exe+0x56a0d` | 游戏自身 |
| 6 | 1.472 | `[NtWaitForSingleObject] gta6pc.exe+0x43c3d5d` | 游戏自身 | 1.590 | `[NtWaitForSingleObject] gta6pc.exe+0x43c3d5d` | 游戏自身 |
| 7 | 1.297 | `ntdll.dll!ZwWaitForMultipleObjects` | 游戏自身 | 1.335 | `[NtWaitForSingleObject] gta6pc.exe+0x221957f` | 游戏自身 |
| 8 | 1.123 | `[ZwSetEvent] gta6pc.exe+0x4da42b6` | 游戏自身 | 0.984 | `gta6_platform!pc_audio::gta6_pc_dsp_submit` | 原生平台服务 |
| 9 | 1.122 | `[NtWaitForSingleObject] gta6pc.exe+0x221957f` | 游戏自身 | 0.901 | `[D3D12] gta6_native!grm_geometry_place -> amdxc64`（RTAS/缓冲放置） | 原生 D3D12 / **桥 (RTAS)** |
| 10 | 1.102 | `[NtWaitForSingleObject] gta6pc.exe+0x22511f` | 游戏自身 | 0.746 | `[NtWaitForSingleObject] gta6_native.dll+0x64fd8` | 原生 D3D12 后端 |
| 11 | 0.997 | `gta6_platform!pc_audio::gta6_pc_dsp_submit` | 原生平台服务 | 0.676 | `[NtWaitForSingleObject] gta6pc.exe+0x22511f` | 游戏自身 |
| 12 | 0.591 | `[D3D12] gta6_native!grm_geometry_place -> amdxc64` | 原生 D3D12 / **桥 (RTAS)** | 0.644 | `[ZwSetEvent] gta6pc.exe+0x4da42b6` | 游戏自身 |
| 13 | 0.464 | `gta6_native!write_global_srv`（R2-05 元数据/改写） | **桥 (R2-05)** | 0.610 | `gta6_native!write_global_srv`（R2-05 元数据/改写） | **桥 (R2-05)** |
| 14 | 0.430 | `[D3D12] gta6_native!write_global_srv -> D3D12Core` | **桥 (R2-05)** / 原生 D3D12 | 0.597 | `gta6_native.dll+0x56aea` | 原生 D3D12 后端 |
| 15 | 0.416 | `[NtWaitForSingleObject] gta6_native.dll+0x64fd8` | 原生 D3D12 后端 | 0.576 | `[D3D12] gta6_native!write_global_srv -> D3D12Core` | **桥 (R2-05)** / 原生 D3D12 |
| 16 | 0.404 | `gta6_native.dll+0x57fa0` | 原生 D3D12 后端 | 0.566 | `gta6_platform!zlib_rs::inflate_fast_help_avx2`（资产解压） | 原生平台服务 |
| 17 | 0.392 | `[WaitForSyncObjFromCpu] gta6_native.dll+0x6fc68` | 原生 D3D12 后端 | 0.441 | `[NtReadFile] gta6_platform!Handle::synchronous_read`（读盘） | 原生平台服务 |
| 18 | 0.328 | `gta6_platform!zlib_rs::inflate_fast_help_avx2` | 原生平台服务 | 0.402 | `[D3D12] gta6_native.dll+0x5b58c -> D3D12Core` | 原生 D3D12 后端 |
| 19 | 0.319 | `gta6_native.dll+0x56aea` | 原生 D3D12 后端 | 0.331 | `gta6_native.dll+0x57fa0` | 原生 D3D12 后端 |
| 20 | 0.302 | `win32u.dll!NtGdiDdDDIWaitForSynchronizationObjectFromCpu` | 原生 D3D12 后端 | 0.319 | `[D3D12] gta6_native!cl_reset_rage -> amdxc64` | 原生 D3D12 后端 |
| 21 | 0.281 | `[D3D12] gta6_native!cl_reset_rage -> amdxc64` | 原生 D3D12 后端 | 0.314 | `gta6_native!grm_geometry_place` | 原生 D3D12 / **桥 (RTAS)** |
| 22 | 0.266 | `[ZwWaitForAlertByThreadId] gta6_native!grm_geometry_place` | 原生 D3D12 / **桥 (RTAS)** | 0.297 | `gta6_native!cl_exec_indirect` | 原生 D3D12 后端 |
| 23 | 0.250 | `[NtWaitForSingleObject] gta6pc.exe+0x509898d` | 游戏自身 | 0.288 | `gta6_native.dll+0x56b14` | 原生 D3D12 后端 |
| 24 | 0.236 | `gta6pc.exe+0x1110e1` | 游戏自身 | 0.270 | `gta6_native!gta6_native_wnd_proc` | 原生 D3D12 后端 |
| 25 | 0.223 | `gta6pc.exe+0x4da245c` | 游戏自身 | 0.258 | `[D3D12] amdxc64.dll!GetSettingsBlobsAll` | 原生 D3D12 驱动 |
| 26 | 0.220 | `[NtReadFile] gta6_platform!Handle::synchronous_read` | 原生平台服务 | 0.241 | `[WaitForSyncObjFromCpu] gta6_native.dll+0x6fc68` | 原生 D3D12 后端 |
| 27 | 0.207 | `gta6_native!gta6_native_wnd_proc` | 原生 D3D12 后端 | 0.215 | `gta6_native.dll+0x56114` | 原生 D3D12 后端 |
| 28 | 0.207 | `[NtUserGetAsyncKeyState] gta6_platform!pc_input::kb_update` | 原生平台服务 | 0.209 | `win32u.dll!NtGdiDdDDIWaitForSynchronizationObjectFromCpu` | 原生 D3D12 后端 |
| 29 | 0.184 | `[NtWaitForSingleObject] gta6pc.exe+0x3a1a200` | 游戏自身 | 0.209 | `gta6_platform!opus_pure::silk_decode_core` | 原生平台服务 |
| 30 | 0.182 | `[D3D12] amdxc64.dll!GetSettingsBlobsAll` | 原生 D3D12 驱动 | 0.201 | `[D3D12] gta6_native!grm_geometry_place -> D3D12Core` | 原生 D3D12 / **桥 (RTAS)** |

> **CL 录制线程拆解**：在 `full` 模式（`r18_65`）下，PC `CopyDescriptors` 占 `1.486 ms/f`（`13,332` 次调用、`85,206` 描述符拷贝），内联 R0 视图创建占 `2.781 ms/f`；在 `drive` 场景下，5 条 CL 录制线程合计有 `~3.6 CPU-ms/f` 花在 `write_global_srv` 路径（驱动 `amdxc64` `2.42` + Rust 元数据 `0.61` + `D3D12Core` `0.58`），是原生层排名第 1 的 CPU 热点。

---

## 五、表 D：显存与内存（场景 × 分辨率，8 GB 显存档起点）

### 5.1 显存（VRAM，单位 MiB，来自 `vram_ledger.tsv` 稳态窗口均值与峰值）

| 场景 | 分辨率 | DXGI LOCAL (峰值 / 预算) | DXGI NON_LOCAL (账本上传/L0) | 贴图 Heap (placed+tile+cmt / 实占 live) | 渲染目标/深度/UAV (`rt_uav+def`) | 深度伴生 (**桥** `img_companion`) | 缓冲 (`buf_slab` 实占 + `ded+memsup`) | BLAS/TLAS (`dxr_rtas`) | 描述符堆 | PSO/着色器 & 驱动未归因 (`unattributed`) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `city_walk` | `720p` | `8,937` (`9,074` / `11,816`) | `1,833` (`533`) | `3,344` (`2,958` live) | `1,443` | `278` | `2,522` (`slab 2176 / used 1557`) | `686` | `31` | `687` |
| `city_walk` | `1080p` | `9,540` (`9,756` / `11,824`) | `1,833` (`552`) | `3,600` (`3,120` live) | `1,675` | `295` | `2,586` (`slab 2240 / used 1591`) | `694` | `31` | `727` |
| `city_walk` | `1440p` | **`10,074`** (`10,208` / `11,990`) | `1,859` (`574`) | `3,536` (`3,116` live) | **`2,115`** | **`315`** | `2,650` (`slab 2304 / used 1535`) | `686` | `31` | `747` |
| `veg_walk` | `720p` | `8,732` (`8,793` / `11,776`) | `1,809` (`488`) | `3,280` (`2,380` live) | `1,432` | `278` | `2,521` (`slab 2176 / used 839`) | `515` | `31` | `675` |
| `veg_walk` | `1080p` | `9,278` (`9,309` / `12,082`) | `1,791` (`504`) | `3,408` (`2,482` live) | `1,664` | `295` | `2,585` (`slab 2240 / used 826`) | `577` | `31` | `718` |
| `veg_walk` | `1440p` | **`9,912`** (`9,917` / `11,874`) | `1,795` (`530`) | `3,536` (`2,535` live) | **`2,101`** | **`315`** | `2,649` (`slab 2304 / used 888`) | `576` | `31` | `704` |
| `coast_walk` | `720p` | `8,755` (`8,800` / `11,736`) | `1,864` (`464`) | `3,240` (`1,938` live) | `1,431` | `278` | `2,651` (`slab 2304 / used 494`) | `448` | `31` | `676` |
| `coast_walk` | `1440p` | **`9,717`** (`9,718` / `11,811`) | `1,791` (`507`) | `3,472` (`1,980` live) | **`2,098`** | **`315`** | `2,649` (`slab 2304 / used 494`) | `448` | `31` | `704` |
| `suburb_walk` | `720p*` | `8,943` (`8,945` / `11,687`) | `1,796` (`508`) | `3,344` (`2,887` live) | `1,447` | `278` | `2,585` (`slab 2240 / used 1312`) | `576` | `31` | `682` |
| `suburb_walk` | `1440p` | **`9,996`** (`10,016` / `13,335`) | `1,826` (`566`) | `3,600` (`3,108` live) | **`2,123`** | **`315`** | `2,586` (`slab 2240 / used 1288`) | `640` | `31` | `713` |
| `drive` | `1440p` | **`9,695`** (`9,802` / `12,006`) | `1,816` (`538`) | `3,472` (`2,672` live) | **`2,104`** | **`315`** | `2,458` (`slab 2112 / used 1060`) | `601` | `31` | `714` |

> **VRAM 随分辨率增长拆解（`720p -> 1440p` 总增长 `+962 ~ +1,180 MiB`）与 8 GB 显存档起点**：
> 1. **直接随分辨率涨的项**：`img_rt_ds_uav`（GBuffer/光照/GI/TAA 目标）从 `~1,356` 涨至 `~2,028 MiB`（**`+672 MiB`**），`img_companion`（深度伴生桥）从 `278` 涨至 `315 MiB`（**`+37 MiB`**），流送贴图堆因更高 mip 需求涨 **`+192 ~ +256 MiB`**，`buf_slab` 涨 `0 ~ +128 MiB`，驱动未归因（含 AMD 压缩元数据/PSO ISA `pso_live≈2,339`）涨 `+28 ~ +60 MiB`；
> 2. **固定显存底盘（~7.0 GiB）中的立即减重空间（面向 8 GB 显存卡，目标 ≤ 7.0 GiB LOCAL）**：
>    - **`buf_slab_local` 空置率极高**：提交了 `2,112 ~ 2,304 MiB`，实占仅 `494 MiB`（海岸）~ `1,591 MiB`（市区），**高水位不回收造成 `710 ~ 1,810 MiB` 闲置显存**（原为 16 GB 卡宽裕配置）；
>    - **`tex_placed/tile` 池空置**：`3,240 ~ 3,600 MiB` 堆中实占 `1,938 ~ 3,120 MiB`，另有 `380 ~ 1,300 MiB` 碎片/空洞；
>    - **`img_companion`（`DepthUavBlitter` 桥）**：纯桥产物，占用 **`278 ~ 315 MiB`**（1440p），拆桥后 100% 归零；
>    - 上传区说明：ReBAR 下原生 `GPU_UPLOAD` 缓冲池归入 `buf_slab/NON_LOCAL`；`ledger_nonlocal_mb = 464 ~ 574 MiB`（含 BIG0 Unified WB_L0 `238.3 MiB` + 异步暂存环），`dxgi_nonlocal` 余量（`~1.25 GiB`）为驱动/系统共享映射；运行时上传环 (`upring`) 为 `0 B`。

### 5.2 系统内存（RAM，单位 MiB：**Commit 私有提交与 WorkingSet 物理常驻严格分列**）

| 场景 | 分辨率 | **进程 Commit 私有字节** (峰值) | **物理 WorkingSet** (峰值 PeakWS) | 游戏虚拟池 `Game_VirtualArenas` | 游戏 `NativeVmem_Pool1` | 游戏小堆 `Game_HeapAlloc` | 默认堆 `DefaultHeap` (其中原生 Rust 已知) | WDDM 显存背书虚拟提交 `WddmVidMm_UMD` | 内核/WDDM | 只读文件映射 `ShadersPak/Sidecar` (`0` Commit) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `city_walk` | `720p` | `22,532.6` (`22,675.5`) | **`11,521.7`** (`11,721.4`) | `4,563` | `3,576` | `434` | `1,650` (`17`: Desc 4, PSO 12) | `10,862` | `81` | `717` |
| `city_walk` | `1080p` | `23,363.9` (`23,560.9`) | **`11,692.5`** (`11,888.3`) | `4,563` | `3,727` | `434` | `1,668` (`17`: Desc 4, PSO 12) | `11,616` | `83` | `717` |
| `city_walk` | `1440p` | **`23,774.9`** (`23,904.2`) | **`11,784.0`** (`11,882.8`) | `4,563` | `3,671` | `434` | `1,724` (`17`: Desc 4, PSO 12) | `12,084` | `83` | `717` |
| `veg_walk` | `720p` | `20,957.2` (`21,895.4`) | **`10,282.1`** (`10,995.0`) | `4,563` | `2,607` | `434` | `1,492` (`17`) | `10,553` | `76` | `717` |
| `veg_walk` | `1080p` | `21,670.2` (`22,417.1`) | **`10,445.2`** (`11,145.8`) | `4,563` | `2,693` | `434` | `1,530` (`19`) | `11,099` | `77` | `717` |
| `veg_walk` | `1440p` | `22,390.9` (`23,100.2`) | **`10,563.7`** (`11,152.5`) | `4,563` | `2,827` | `434` | `1,534` (`17`) | `11,743` | `78` | `717` |
| `coast_walk` | `720p` | `20,411.8` (`21,872.6`) | **`9,755.3`** (`10,924.5`) | `4,563` | `2,022` | `434` | `1,485` (`17`) | `10,610` | `73` | `717` |
| `coast_walk` | `1440p` | `21,379.1` (`23,270.8`) | **`9,765.5`** (`11,234.9`) | `4,563` | `2,031` | `434` | `1,516` (`17`) | `11,549` | `75` | `717` |
| `suburb_walk` | `1440p` | `23,407.2` (`23,572.7`) | **`11,410.2`** (`11,577.4`) | `4,563` | `3,410` | `434` | `1,825` (`17`) | `11,880` | `82` | `717` |
| `drive` | `1440p` | `22,298.8` (`22,876.9`) | **`10,746.2`** (`11,177.6`) | `4,563` | `2,914` | `434` | `1,570` (`17`) | `11,528` | `79` | `717` |

> **关键内存结论**：进程私有 Commit 高达 `20.4 ~ 23.8 GiB`，但**实际物理内存（WorkingSet）仅 `9.76 ~ 11.78 GiB`**（峰值 `11.89 GiB`）。二者 `~11–12 GiB` 的差额几乎完全来自 `WddmVidMm_UMD_VAlloc`（`10.6 ~ 12.1 GiB`，占 Commit 的 50%），这是 Windows WDDM 为所有已分配 VRAM 保留的页文件虚拟背书，只要资源常驻显存即**不占物理 RAM**。原生 Rust 后端自身内存占用极低（仅 **`17 ~ 19 MiB`**，其中 `DescMeta 4 MiB`、`PsoCache 12 MiB`；离线着色器包与 sidecar 走只读文件映射 `717 MiB`，零 Private Commit）。

---

## 六、表 E：运行时开销（AGENTS §4）+ 流送量 + PSO 清单补齐与冷缓存验收

### 6.1 全场景 AGENTS §4 运行时开销与流送量（全部场景，来自 `lite` `[2C]` + `[7]`）

| 场景 | 分辨率 | 上传环 / BIG0拷贝 / 纹理重传 / 动态CBV / 运行时着色器 (`桥`) | **每帧新建描述符总计** (`持久 / BIG0临时 / 内联R0`) **[桥 R2-05]** | 每帧新建贴图 (`原生后端`) | DirectStorage 读盘 (`原生平台`) | Zlib 解压 (`原生平台`) | 窗口内前台现编 PSO / 盘缓存命中 |
|---|---|---|---:|---:|---:|---:|---:|
| `city_walk` | `720p` | `0 B` / `0 B` / `0.00` / `0.00` / `0` | **`31,308.3`** (`7,366.8 / 16,369.0 / 7,572.5`) | `8.87/f` (`0.59 ms`) | `30.02/f` (`0.885 MiB/f`) | `29.82/f` (`1.871 MiB/f, 4.78 ms`) | `0` / `83` |
| `city_walk` | `1080p` | `0 B` / `0 B` / `0.00` / `0.00` / `0` | **`31,987.8`** (`7,537.9 / 16,734.4 / 7,715.6`) | `9.52/f` (`0.69 ms`) | `30.31/f` (`0.983 MiB/f`) | `30.17/f` (`2.067 MiB/f, 5.45 ms`) | `0` / `106` |
| `city_walk` | `1440p` | `0 B` / `0 B` / `0.00` / `0.00` / `0` | **`31,428.4`** (`7,483.2 / 16,308.3 / 7,636.9`) | `10.74/f` (`0.65 ms`) | `34.85/f` (`1.053 MiB/f`) | `34.60/f` (`2.211 MiB/f, 5.62 ms`) | `0` / `112` |
| `veg_walk` | `720p` | `0 B` / `0 B` / `0.00` / `0.00` / `0` | **`29,875.1`** (`6,994.3 / 16,213.4 / 6,667.4`) | `4.25/f` (`0.26 ms`) | `15.52/f` (`0.575 MiB/f`) | `15.41/f` (`1.065 MiB/f, 2.54 ms`) | `0` / `119` |
| `veg_walk` | `1080p` | `0 B` / `0 B` / `0.00` / `0.00` / `0` | **`31,050.9`** (`7,484.7 / 16,653.2 / 6,913.1`) | `5.97/f` (`0.37 ms`) | `21.08/f` (`0.853 MiB/f`) | `20.97/f` (`1.634 MiB/f, 3.57 ms`) | `0†`（载入期 1 笔 `604.7 ms`） / `158` |
| `veg_walk` | `1440p` | `0 B` / `0 B` / `0.00` / `0.00` / `0` | **`28,939.0`** (`6,808.6 / 15,724.3 / 6,406.1`) | `5.82/f` (`0.36 ms`) | `23.33/f` (`0.895 MiB/f`) | `23.21/f` (`1.651 MiB/f, 3.78 ms`) | `0` / `105` |
| `coast_walk` | `720p` | `0 B` / `0 B` / `0.00` / `0.00` / `0` | **`22,991.0`** (`6,063.1 / 12,022.9 / 4,905.1`) | `2.20/f` (`0.12 ms`) | `8.93/f` (`0.289 MiB/f`) | `8.85/f` (`0.528 MiB/f, 1.21 ms`) | `0` / `137` |
| `coast_walk` | `1440p` | `0 B` / `0 B` / `0.00` / `0.00` / `0` | **`22,964.2`** (`6,053.6 / 12,005.5 / 4,905.1`) | `3.59/f` (`0.19 ms`) | `14.35/f` (`0.521 MiB/f`) | `14.22/f` (`0.946 MiB/f, 2.09 ms`) | `0` / `151` |
| `suburb_walk` | `1440p` | `0 B` / `0 B` / `0.00` / `0.00` / `0` | **`40,830.8`** (`8,699.2 / 22,858.6 / 9,273.0`) | `8.87/f` (`0.56 ms`) | `29.57/f` (`1.082 MiB/f`) | `29.46/f` (`2.076 MiB/f, 4.47 ms`) | `0` / `147` |
| `drive` | `1440p` | `0 B` / `0 B` / `0.00` / `0.00` / `0` | **`48,521.9`** (`10,401.9 / 26,532.5 / 11,587.5`) | **`12.81/f`** (`0.58 ms`) | **`40.05/f`** (`1.243 MiB/f`) | **`39.82/f`** (`2.465 MiB/f, 5.83 ms`) | `0` / `166` |

> **关键发现**：`drive` 与 `suburb_walk` 的每帧新建描述符飙升至 **`48,522/f`** 与 **`40,831/f`**（远高于市区 `31.4k`），其中 `BIG0 临时` 占 55%、`内联 R0` 占 24%、`持久区` 占 21%，且完全不随分辨率下降。

### 6.2 PSO 现编专项：根因定位、离线整类补齐与冷缓存 5 路线验收

1. **修前 R18 窗口内触发过前台现编的趟次（全部在 `61b9b37` 补齐之前）**：
   - 作废/早测：`#06 suburb`（2 Mesh `514.2 ms`）、`#07 drive`（1 Gfx + 1 Mesh `68.4 ms`）、`#20 drive`（**8 Mesh `2,570.7 ms`**，单帧最高 `1,900 ms`）、`#31 drive`（1 Mesh `84.9 ms`）、`#32 drive`（1 Mesh `522.7 ms`）、`#39 drive`（2 Mesh `297.8 ms`）、`#46 drive`（1 Mesh `8.5 ms`）；
   - 有效趟次中受旧清单拖累：`#30 city_center_move`（1 Mesh `60.9 ms`）、`#38 veg 720p`（1 Mesh `8.5 ms`）、`#43 coast 1080p`（**2 Mesh `907.7 ms`**，致 `max=919.09 ms`）、`#49 suburb 720p`（1 Mesh `7.5 ms`）、`#60 veg 1080p lite`（1 Mesh `604.7 ms`）。
2. **磁盘缓存审计与两大漏编根因**：
   - `ID3D12PipelineLibrary1` 磁盘缓存（`build/pso_cache_w64_v5.bin`）仅含驱动不透明 ISA 与 UTF-16LE 键名 `P<32hex>`（0 份可读状态描述），因此**无法单靠二进制缓存还原清单**；但审计发现旧缓存仅含 `80,845 / 80,929` 清单行（漏 84 行），另有 `36` 条额外运行时编出的非 CS 键。
   - **根因 1（预热工具默认读取旧清单）**：`tools/pso_prewarm/src/main.rs` 默认 `--manifest` 指向 12/8 旧版 `build\gfx_pso_manifest.tsv`（80,823 行）而非从 git 解包的 `build\gfx_pso_offline.tsv`（80,929 行），直接导致 **R16–R18 中 `22 / 36` 次现编**（含 `#20` 中 6/8、`#43` 2/2、`#30` 1/1、`#60` 1/1）。已在 `61b9b37` 修正默认路径。
   - **根因 2（历史 R13–R18 483 份日志中共 87 个真实清单漏项，分属两大结构性类别）**：
     - **类别一（`71 / 87` 漏项，占全部 `mesh nrt=1 dsv=55` 漏项的 `100%`）**：延迟到单 RT 反射/代理渲染通道（`num_rtvs=1, rtv0=29 [R8G8B8A8_UNORM_SRGB], dsv=55 [D16_UNORM]`）。**`71/71`（100%）** 的 `(MS, PS)` 对均已存在于 GBuffer（`nrt=6, dsv=20`）清单中，引擎创建该通道时**精确继承 GBuffer 材质的 `(blend, rasterizer)`**（含未用槽 `RT[1..5]` 写掩码与双面剔除模式），仅覆写目标格式与 `dsv55_rtv29` 深度模板。原录制仅覆盖了 3,383 个 GBuffer 对中的 11 个。
     - **类别二（`4 / 87` 高耗时 `336–495 ms` `mesh nrt=1 dsv=20` 漏项）**：前向/反射 HDR 目标（如 `MS_VS_Transform_eb34a03f` / `MSNC_VS_TransformSkin_eb34a03f` + `PS_Textured_Eight_e0305669`）在 `rtv0=10 (RGBA16F)` 与 `rtv0=26 (R11G11B10F)` 之间缺少对称变体。
3. **现编完整日志 + 可重放收集 + 离线整类补齐（两笔独立提交）**：
   - **`b8147c3`（类别：`诊断`）**：任何前台现编在 `GTA6_LOG_PSO_COMPILE=1` 下输出完整 `PSO_MISS_META`（类型 `Gfx/Mesh/CS`、调用点 `origin@RVA->resolve_pso_view`、着色器名、耗时）与精确 14 列 `PSO_MANIFEST_ROW\t<14 cols>`（零命中开销），在 `tools/bench/run_teleport_run.ps1` 与 `scripts/play_gta6.ps1`（`Play_GTA6.bat`）默认开启；
   - **`61b9b37`（类别：`离线着色器`）**：在 `pso_prewarm` 新增纯离线 `--audit-cache-extra` / `--collect-misses` / `--expand-classes` 与可重放脚本 [collect_misses.ps1](../../tools/pso_prewarm/collect_misses.ps1)（经 `manifest.ps1 -Capture` 去重合并并同时审计 `wave64`/`wave32`）。以 128-bit BLAKE3 哈希精确找回 **`86 / 87`** 历史漏项（**`36/36`** 磁盘额外键、`80/80` Mesh 漏项；仅剩 `r13_13_manual` 一条 `0.999 ms` 的 `VS_Blit_f0d2c907` 无旧键匹配），并离线**整类扩展**两大类（类别一 **`+4,316`** 行、类别二 **`+1,549`** 行），清单 [gfx_pso_manifest.tsv.gz](../../tools/pso_prewarm/gfx_pso_manifest.tsv.gz) 从 **`80,929 → 86,880`**（`+5,951`），`wave64`/`wave32` 双包 `--audit-manifest` 均 100% 通过。
4. **冷缓存验收（删除运行时缓存，仅用 git 清单全新预热 `#70`，每路线独立恢复冷缓存基线运行 `#71..#75`）**：
   - **`#70` 全新冷预热（`pso_prewarm --fresh --threads 12 --wave 64`）**：`2,682 CS + 86,880 Gfx/Mesh = 89,562 / 89,562`（**`failed=0`**，耗时 `37.55 s`，`--check 100.00%`，缓存大小 `13,256,048 B`）；

| 验收趟次 | 路线（`2560×1440`，每次独立还原冷缓存基线） | 前台现编 (`gfx/mesh/comp`) | `PSO_MANIFEST_ROW` | 盘缓存命中 `fg_disk_hit` | 结果 |
|---|---|---:|---:|---:|---|
| `#71` | `drive` (`r18_71_drive_1440_c1_cold`，含高速追逐与被捕界面；`22.90 ms`) | **`0` (`0/0/0`, `0.0 ms`)** | `0` | `2,389` (`918.4 ms`) | **PASS** |
| `#72` | `city_walk` (`r18_72_city_1440_cold`；`18.60 ms / max 35.75`) | **`0` (`0/0/0`, `0.0 ms`)** | `0` | `2,328` (`933.6 ms`) | **PASS** |
| `#73` | `veg_walk` (`r18_73_veg_1440_cold`；`18.95 ms / max 30.04`) | **`0` (`0/0/0`, `0.0 ms`)** | `0` | `2,247` (`892.5 ms`) | **PASS** |
| `#74` | `coast_walk` (`r18_74_coast_1440_cold`；`17.13 ms / max 22.95`) | **`0` (`0/0/0`, `0.0 ms`)** | `0` | `2,218` (`850.6 ms`) | **PASS** |
| `#75` | `suburb_walk` (`r18_75_suburb_1440_cold`；`20.10 ms / max 66.80`) | **`0` (`0/0/0`, `0.0 ms`)** | `0` | `2,299` (`842.1 ms`) | **PASS** |

> 5 条路线在**纯 git 清单冷缓存**（不依赖任何历史运行时缓存）下全部 **`0` 次前台现编**（`PSO_MANIFEST_ROW = 0`、`PSO_DONE = 0`、`d3d12_errors = 0`），末尾位置经拼图 `build/runs/r18/preview/r18_batch_cold_verify.png` 与 `drive_50_71.png` 核验一致。

---

## 七、21:32（`#25`）与 23:55（`#64`）6 队列停滞排查与完整等待关系审计

### 7.1 对早先 21:32 静态分析的两项关键更正
1. **更正 `Q_UPLOAD` 队列类型**：`runtime/native/src/device.rs:191` 中 `Q_UPLOAD` 实际为 **`D3D12_COMMAND_LIST_TYPE_DIRECT`**（与 `Q_DIRECT_0` 及 4 条 `Q_COMPUTE_0..3` 共用 RX 9070 GFX/ACE 调度引擎），**不是** COPY 队列；真正独立的 SDMA Copy 引擎只有 `Q_COPY_0`（`D3D12_COMMAND_LIST_TYPE_COPY`）。
2. **更正“系统日志 0 条 TDR”**：核查 Windows WER 与 `C:\Windows\LiveKernelReports\WATCHDOG\` 发现，21:32 与 23:55 **均触发了硬件级 LiveKernelEvent 141 TDR 实时转储**（`WATCHDOG-20261214-2132.dmp` 与 `WATCHDOG-20261214-2355.dmp`）；`#25` 时 `dev_removed=0` 仅因看门狗在 TDR 移除设备前数百毫秒先杀掉了进程，而 `#64` 在 `2,430 ms` 时已直接捕获 `hr=0x887A0006 (DXGI_ERROR_DEVICE_HUNG)`。

### 7.2 完整 Wait / Signal 依赖关系审计（无环验证）

对全部 7 条队列 GPU `Wait`/`Signal` 及所有 CPU 侧 `ID3D12Fence::Signal` / `SetEventOnCompletion` / 轮询等待逐点审查（详提交 `6433022`）：
- **EXE 提交线程 `0x02482217`（`queue.rs` `queue_sync_node_rage` type 4 Signal / type 5 Wait）**：全由单一提交线程按 RAGE 命令流顺序提交；跨队列成对依赖的 `RAGE_XSYNC` 栅栏在 `#64` 现场 30 个栅栏全部满足 **`max_wait <= max_sig`**（无孤儿 Wait、无成环 Wait）；
- **`cmdlist.rs:1268` Epoch Wait（`RAGE_UPLOAD_EPOCH`）**：由工作线程在发布 CPU 写入后直接调用 CPU 侧 `fence->Signal(val)`（`upload_epoch_pub`），GPU 侧 `Q_DIRECT_0` 等待该值，不反向依赖 GPU；
- **R16 `5d30843` 与 `17fcfd2` 逐条复核**：
  - `5d30843` 将 `Q_DIRECT_0` 看门狗 fence 合并至 `g.main_fence` 并按单调值去重跨队列 Wait：每次 `ExecuteCommandLists` 后仍保证单调递增 `Signal` 且与 Wait 同锁排序，**不会丢失 Signal**；
  - `17fcfd2` 将 `Q_UPLOAD` 合并为单次 `g.upload_fence` Signal 并将纹理暂存拷出锁外：写线程 `reserve_staging` 递增 `quarter_writers`，仅在归零后才释放四分之一区复用，且 `flush_open_batch` 必发 `g.upload_fence` Signal，**无未信号化 Wait 路径**；
- **纹理暂存 / `NativeBuf UploadDMA`（`Q_COPY_0`）/ `NativeTex AsyncDMA`（`Q_UPLOAD`）/ `UpdateTileMappings` / Bink 上传 / `OUTDOOR_CAP` / `Present`**：`Q_COPY_0` 仅执行 DMA 并 Signal `BUF_UPLOAD_FENCE`，不 Wait 任何 GFX/Compute 队列；`Present` 仅在 `Q_DIRECT_0` 末尾翻转并 Signal `main_fence`；`OUTDOOR_CAP` 使用独立读回栅栏，主线程异步轮询不阻塞提交线程。

### 7.3 `#64`（23:55）现场转储实证与剩余假设
- **低开销看门狗同步环（`6433022` + `fbc4423`）**：`GTA6_DIAG_SYNC_RING=1` 采用每队列 256 槽纯原子无锁环（零堆分配、零 COM，单次约 `15–20 ns`，每帧 `< 1 µs`，对帧时间零影响），在 `#26..#75` 全程开启。
- **`#64`（`23:55:17`，`r18_64_suburb_720_lite`，`0x887A0006`）现场证据**：
  1. **`WATCHDOG_FENCE_SUMMARY`**：全部 30 个活跃栅栏均满足 `max_wait <= max_sig`，无任何未提交的 Signal；`SUBMISSION_THREAD (tid=18976)` 处于 `IDLE`，仅主线程在 `CPU_FENCE_WAIT_RAGE` 等 `Q_DIRECT_0` 推进；
  2. **独立 SDMA `Q_COPY_0` 照常完成**：在 6 条 GFX/ACE 队列齐停 `2,430 ms` 期间，`Q_COPY_0` 仍顺利完成了 `buf_dma_exec` 并推进 `val=7540`（`stall=0 ms`）；
  3. **`gpu_telemetry.tsv` 实测（挂起瞬间 2.2 s 窗口）**：`pdh_3d=0.00%`, `pdh_comp=0.00%`, **`gfx_act=100%`**, **`mem_act=0%`**, `clk=3150 MHz`, `power=92 W`, `hotspot-edge=0°C` —— 典型的 **GPU 着色器 ALU 死循环/卡死特征**（计算单元满载空转但零显存访问，直至 2 s WDDM TDR 复位引擎）。
- **结论（如实汇报：已排除与剩余假设）**：
  - **已排除**：软件层 Wait/Signal 死锁/成环/缺 Signal；`5d30843`/`17fcfd2` 同步合并缺陷；`OUTDOOR_CAP` 读回（`#64` 死在 `t_settle=17.5 s`，尚未到 `32.3 s` 抓图）；`SETTLE_AUTO_EXIT`。
  - **尚未捕获精确罪魁着色器（剩余最强假设）**：RX 9070 GFX/ACE 某着色器在 **`1280×720` 下偶发 ALU 死循环**（统计：`720p` 发生 **`2 / 11`** 趟，而 `1080p/1440p` **`0 / 64`** 趟），强指向 R16 `2a4a7b2` 去掉 `LOOP_LIMIT` 迭代上限与放宽 `legacy_mul` 后，某着色器在低分辨率极小 tile/边界条件下读到异常值陷入死循环。
  - **后续捕手已就位（`fbc4423`）**：修复了 `DeviceRemoved(u64::MAX)` 导致同步环仅打印末尾 4 条的截断 bug（改用 `eff_done = last_done` + 扩容至 256 槽），并在每笔 `OP_EXEC` 记录执行批次最后一个绑定着色器的 64-bit 哈希前缀（`last_sh`），过 75 s WARP Debug+GBV 与看门狗自测；`fbc4423` 后已连续运行 `#65..#75` 共 11 趟均 0 复现（全部为 1080p/1440p）。下次 720p 复现时即可直接锁定精确着色器哈希。

---

## 八、“还能省多少”（仅估算，按实测收益从大到小排序，本轮不动手改）

> 以下全部为基于表 A–E 实测数据的候选优化估算，**本轮未做任何代码优化**，供用户审阅后排定第 19 轮优先级。

| 排序 | 候选改动 | 类别 | 主要受益分辨率 / 场景 | 估算收益 | 量化依据（源自表 A–E） |
|---:|---|---|---|---|---|
| **1** | **离线着色器：用 SM 6.6 `NonUniformResourceIndex` 替代 20 处 `first_lane` 瀑布循环 + 无 wave64 依赖着色器交给驱动选 wave32** | 离线着色器 | **1440p / 1080p 全场景**（尤其 `city_walk`, `veg_walk`, `drive`） | **GPU `-1.5 ~ -3.0 ms/f`**（1440p 市区 `17.5 -> ~14.8–16.0 ms`，约 `+5 ~ +10 fps`） | 表 B 中 GBuffer（`3.83–3.98 ms`）、延迟光照（`1.11 ms`）、ScreenProbes/FinalGather（`2.43 ms`）、TAA2/体积雾均大量使用动态纹理索引瀑布循环；在 RDNA4（RX 9070 原生双发射 Wave32）上消除 VGPR 压力与循环串行化可同时打中固定几何与随分辨率缩放两大热区 |
| **2** | **光追构建：核对引擎语义，将每帧 4–5 次 TLAS 全量构建改为 `PERFORM_UPDATE`（及动态 BLAS 更新合批/剔除冗余 Full Build）** | 原生 D3D12 / EXE 改写 | **全分辨率（固定开销）**，`city_walk` / `drive` / `suburb_walk` 最明显 | **GPU `-0.5 ~ -1.1 ms/f`**（720p/1080p 占比更高，约 `+3 ~ +6 fps`） | 表 B `[3B]` 实测 RTAS 构建在 `city_walk` 占 **`2.076 ms`**（完全不随分辨率降）：TLAS 每帧 `5.0` 次 Full Build (`0.436 ms`) + `0` 次 Update；动态 BLAS Full Build `2.2` 次 (`0.414 ms`) + Update `35.6` 次 (`1.222 ms`) |
| **3** | **拆桥 R2-05：在创建端直接生产最终 PC 视图，彻底删掉每帧 `23k–49k` 描述符新建/RAW 改写/模板重定向与持久区镜像双写** | **删除桥代码** | **720p/1080p CPU 瓶颈与全分辨率 1% low**（`city_walk`, `drive`, `suburb_walk`） | **CPU `-2.5 ~ -4.5 CPU-ms/f`**；`city_walk 720p` 预计 **`-2.0 ~ -3.0 ms`**（破除 720p 倒挂），1440p `drive/city` **1% low `-3 ~ -6 ms`** | 表 C & 表 E：`drive` 每帧新建 **`48,522`** 个描述符（`suburb 40.8k`, `city 31.4k`），5 条 CL 线程单 `write_global_srv` 路径即烧 `2.7 ~ 3.6 CPU-ms/f`，`full` 实测 `CopyDescriptors + inline views` 达 `4.27 ms/f`；且是 `city_walk 720p` 84 线程打满 CPU 墙的首要可控原生开销 |
| **4** | **删掉 `rtas_pool` 全局锁与按 VA 查表（`#156 / OI-017`）及贴图创建前 `VirtualQuery` 探测（`#167`）** | **删除桥代码** / 原生 D3D12 | **开车/高速流送慢帧 1% low**（`drive`, `suburb_walk`） | **CPU `-0.8 ~ -1.5 CPU-ms/f`**，慢帧尖峰降 **`-2 ~ -5 ms`** | 表 C `drive` Top-30：`grm_geometry_place` 路径均占 `1.42 CPU-ms/f`，慢帧暴涨至 **`3.76 CPU-ms/慢帧`**；删掉查表与页探测直接压低流送尖峰 |
| **5** | **GPU 跨队列同步与过宽屏障精简（`6,158 ~ 7,370 Barriers/f` 与 Async Compute 重叠度提升）** | 原生 D3D12 | **1440p / 1080p 全场景** | **GPU `-0.3 ~ -0.8 ms/f`** | 表 B `full` 实测每帧高达 `6,158`（市区）~ `7,370`（植被）条屏障，且 `Q_COMPUTE_0..3` 虽忙 `3.35–3.87 ms`（`lite` 并集 `14–16 ms`），但与 `Q_DIRECT_0` 重叠窗口受宽屏障/跨队列等待压缩 |
| **6** | **流送解压并行度与缓冲策略优化（`pc_storage` + `zlib_rs` 尖峰平抑）** | 原生平台服务 | **1440p/1080p 慢帧 1% low**（`drive`, `city_walk`） | 平均帧 `~0 ms`，**慢帧 `>28 ms` 与 1% low `-2 ~ -4 ms`** | 表 C `[7B]`：`city_walk 1440p` `39/44` 慢帧为 CPU 受限，慢帧中 `zlib_rs::inflate` 暴涨 `6.6×`（`0.33 -> 2.17 ms`）、`pc_storage` 升至 `7.10 ms`（`drive` 达 `13.04 ms`） |
| **7** | **8 GB 显存档专项：缩减 `buf_slab` 闲置高水位 + 拆 `DepthUavBlitter` 伴生桥 + 动态贴图预算** | **删除桥代码** / 原生 D3D12 | **8 GB VRAM 显卡（各分辨率显存预算）** | **VRAM `-1.1 ~ -2.1 GiB`**（且消除 `0.05 ms` 伴生写回 GPU 桥开销） | 表 D：`buf_slab` 闲置 `710–1,810 MiB`、`img_companion` 纯桥占 `278–315 MiB`、`tex_placed/tile` 空洞 `380–1,300 MiB`，三项合治即可在不降画质前提下把 1080p/1440p 压近 8 GB 安全线 |

> **总提升空间预估（不砍画质、保持 1:1 渲染）**：
> - **2560×1440**：当前市区 `17.51 ms (57.1 fps)` / 开车 `21.9–22.9 ms (44–46 fps)`，完成上述第 1、2、5 项 GPU 改动后预计可省 **`2.3 ~ 4.9 ms/f`**（市区有望进 **`13 ~ 15 ms / 66 ~ 76 fps`**，开车进 **`17 ~ 20 ms / 50 ~ 58 fps`**），配合第 3、4、6 项 CPU 拆桥将明显压低 1% low 尖峰；
> - **1920×1080 / 1280×720**：由于 60% GPU 为固定开销且市区 720p 已撞 CPU 墙，**单靠降分辨率收益极小**，必须组合第 1 + 2（削固定 GPU）与第 3（拆 R2-05 削 CPU）才能在 1080p/720p 释放出 `80 ~ 100+ fps`。
