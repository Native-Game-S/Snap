# 1440p 1:1 原生渲染：瓶颈定位与提升空间（静态复盘，未跑游戏）

> **本轮性质**：只读分析。没有改代码、没有提交、没有上真卡/WARP。所有数字都来自已有跑测证据（主要是 `<repo>\build\runs\lowframe_20261224\`，终态 `6394175`，RX 9070 + 9800X3D，2560×1440 1:1 最高画质），另有 4060 Ti 租机数据作对照。
> **分析脚本**：[ft_analyze.py](<local-reference-artifact>)（对 `final_forensic/*/frame_trace.tsv` 取 `t_settle∈[2,32]` 窗口，按列比较“中位 50 帧”和“最慢 1%”）。

---

## 0. 结论

1. **平均帧：GPU 是主瓶颈，但 GPU 每帧还有约 1.5 ms 在空等。** GPU 真实工作量：city 约 16.9 ms、drive 约 17.8 ms；实际帧耗时分别是 18.5 / 19.4 ms。也就是说，**只要不让 GPU 空等，city 就已经贴近 60 fps 线**，drive 还差约 1.2 ms 的 GPU 工作量。
2. **1% low：最慢的那些帧并不是 GPU 活更多。** 最慢 1% 帧的 `gpu_busy` 只比中位帧多 0.7–1.5 ms，但帧耗时多了 5.3–5.7 ms。多出来的约 4 ms 是 **CPU 侧（RT 录制、提交、纹理重建）的小卡顿让 GPU 断粮**，原因是 CPU 录制管线（`rt_rec` 17–18 ms）和 GPU 帧时几乎一样长，中间没有缓冲余量。
3. **GPU 侧可以动的大块按体量排**：① 几何 Pass（GBuffer/DepthPrepass）基本不随分辨率变化，Mesh Shader 输出 LDS 22–26 KB 把占用率压到 12.5–15.6%（双厂商都慢）；② AMD 上动态 BLAS 更新 51 次/帧完全串行，1.7 ms（NV 只要 0.17 ms）；③ `CS_ScreenProbes_ActivateRays` 在 AMD 上 VGPR 256 + scratch 溢出，0.66 ms（NV 0.12 ms）。
4. **CPU 侧的下一道地板**：RAGE 主线程 Update（9800X3D 上 city 13.7–14.3 ms，i5-12490F 上 25.3 ms）。GPU 侧压下去以后，city 会撞上这道地板；中端 CPU 现在就已经撞上了。线索是任务系统等待点 `exe+0x221c3c2` 吃掉的 CPU：9800X3D 上 62 CPU-ms/帧，12490F 上 162 CPU-ms/帧（约等于 4 个逻辑核）。

**还有没有空间：有，而且不用降画质。** 下表的估算都要真卡 A/B 验证，**不能直接相加当承诺**。

| 方向 | 证据里的体量 | 估计可回收（9070 1440p） | 主要改善哪项 |
|---|---|---|---|
| A. 消除 GPU 帧内空等 | `gpu_dir_bub` 1.76–1.83 ms/帧；GPU Idle Union 1.14–1.26 ms/帧 | 0.8–1.5 ms | 平均帧 |
| B. CPU 抖动不再让 GPU 断粮（含纹理反复重建） | 慢帧 GPU 空等约 4 ms；每 30 s 有 0.75–1.8 GiB 纹理“退役后又重建” | 1% low 倍率有望降到 ≤1.15× | 1% low |
| C. Mesh Shader 输出瘦身 | 几何 Pass 合计约 5–6 ms，占用率 12.5–15.6% | 0.7–1.5 ms（NV 上更多） | 平均帧（双厂商） |
| D. AMD 动态 BLAS 批量构建 | 1.725 ms/帧，51 次串行 | 0.3–0.7 ms（取决于关键路径） | 平均帧 |
| E. `ActivateRays` 寄存器溢出 | 0.66 ms（AMD），VGPR 49→256 | 0.4–0.5 ms | 平均帧 |
| F. 主线程 / 任务系统 | Update 14 ms（X3D）/ 25 ms（12490F） | 中端 CPU 收益最大 | 平均帧 + low 帧（CPU 受限的机器） |

---

## 1. 测量证据

### 1.1 帧分解（`final_forensic`，`GTA6_DIAG_LOWFRAME=1`，30 s 稳态）

| 列 | city_1209 平均 | 中位 50 帧 | **最慢 1%** | 与帧耗时相关系数 | drive 平均 | 中位 | **最慢 1%** | 相关 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `present_ms`（帧耗时） | 18.49 | 18.45 | **23.77** | 1.00 | 19.35 | 19.34 | **25.06** | 1.00 |
| `gpu_busy_ms` | 16.90 | 16.75 | **18.29** | +0.61 | 17.82 | 18.09 | **18.83** | +0.60 |
| `gpu_dir_bub_ms`（Q_DIR 帧内空洞） | 1.83 | 1.80 | 1.96 | +0.18 | 1.76 | 1.74 | 1.96 | +0.22 |
| `rt_rec_ms` | 17.07 | 16.99 | 18.94 | +0.68 | 18.08 | 18.35 | 20.21 | +0.65 |
| `sub_wait_ms` | 11.31 | 11.56 | 13.58 | **+0.79** | 9.12 | 9.18 | 11.42 | +0.60 |
| `main_upd_ms` | 13.69 | 13.38 | 14.89 | +0.37 | 10.20 | 10.31 | 10.14 | −0.02 |
| `new_tex_ms` | 0.20 | 0.16 | 0.57 | +0.22 | 0.21 | 0.27 | 0.59 | +0.13 |
| `dma_kb` | 397 | 111 | 1,558 | +0.11 | 1,493 | 1,840 | 5,881 | +0.10 |

- 帧耗时 >20 ms 的帧：city 255 帧，其中 **`gpu_busy`>20 ms 的为 0**；drive 623 帧，其中 `gpu_busy`>20 ms 的只有 3 帧。
- 如果 GPU 永不空等，帧耗时约等于 `max(gpu_busy, main_upd)`：**city 16.90 ms，drive 17.82 ms**。
- drive 最慢 10 帧里有 4 帧 `dma_kb=13839.1`，是同一个 13.5 MiB 的上传反复出现（基线报告里也多次出现 `tex=193/... dma=13,839 KB`）。

### 1.2 队列与 Pass（`final_prof/*/profile_report.txt`，`PROF=1`）

| 指标 | city_1209 | city_2148 | drive |
|---|---:|---:|---:|
| Global GPU Busy / Idle | 17.995 / 1.212 | 17.568 / 1.261 | 19.180 / 1.139 |
| Q_DIR / Q_COMP | 17.277 / 3.408 | 16.613 / 3.537 | 18.595 / 4.049 |
| Union − Q_DIR（只有异步队列在跑、直连队列空着） | 0.72 | 0.96 | 0.59 |
| ExecuteIndirect（每次都是 MaxCommandCount=1） | 6,777 | 6,440 | 9,357 |
| Barriers / Dispatch / DispatchMesh | 3,147 / 3,113 / 1,162 | 3,116 / 2,923 / 1,076 | 4,294 / 2,945 / 1,564 |
| CopyDescriptors / pc_snapshots CPU | 88k / — | 84k / — | 124k / 7.36 CPU-ms |
| Main upd / RT rec（ms） | 14.27 / 17.76 | 13.98 / 17.35 | 10.75 / 18.89 |

drive 的 GPU Top（ms/帧）：GBuffer 6RTV **2.959**、动态 BLAS PERFORM_UPDATE **1.725**、DepthPrepass 1024² **1.487**、Other Raster 2RTV 0.924、GBuffer 3RTV 0.866、ActivateRays 0.659、FinalGather_1 0.550……

---

## 2. 逐项分析

### A. GPU 帧内空等（平均帧，最大的单项）
- **证据**：`gpu_dir_bub` 每帧约 1.8 ms（Q_DIR 单帧跨度里的空洞）；`PROF` 下 GPU 全空闲 1.1–1.3 ms/帧，另有 0.6–1.0 ms/帧只有 Q_COMP 在跑、Q_DIR 空着。
- **两种可能来源**（现有数据分不开）：
  1. **GPU 在等 CPU 提交下一个 CL**（每帧 38–43 次 ECL，5 个 REC_WRK 并行录制，RT 必须按顺序提交，任何一个 CL 晚了 GPU 就空转）；
  2. **跨队列等待**：Q_DIR 等 Q_COMP 的 BLAS→TLAS→GI 链、剔除结果等，这部分“异步计算”实际被串行化了。
- **缺的那一项测量（建议先补）**：每个 ECL 记录 CPU 提交时刻 + GPU 开始/结束时间戳（用 `GetClockCalibration` 对齐到同一时钟），把每段 GPU 空洞标成“等 CPU 提交 / 等某个 fence / 帧边界 Present”。默认关闭的诊断开关就够，开销小，**跑一趟就能把这 1.5 ms 拆清楚**。
- **可能的修法**（等上面拆清楚再挑）：让 RT 把已录好的 CL 更早、分批提交；把 Q_COMP 上的 BLAS 链（见 D）缩短，Q_DIR 就不用干等；剔除类异步计算提前一帧发起。

### B. 1% low：CPU 抖动直接变成 GPU 断粮
- **证据**：慢帧 `gpu_busy` 只多 0.7–1.5 ms，帧耗时多 5.3–5.7 ms；和帧耗时相关性最强的是 `sub_wait`（+0.79）和 `rt_rec`（+0.68）。low 帧报告里剩余的 RT 尖峰：`stage_pc_linear_subresources` 同步写 WC 内存占 16.7%（单帧 2.35–3.52 ms），RT 等 5 个 REC_WRK 的录制尾巴占 49.2%（drive）。
- **新发现：纹理“退役后又原样重建”的反复抖动**（`[2D] Tex Evict & Reload`，指纹由规格 + 源数据 256 字节采样计算，见 [tex_cooked.rs:7679-7754](runtime/native/src/tex_cooked.rs#L7679-L7754)）：

  | 场景（30 s） | 退役 | 之后用同一指纹重建 | 按字节算重建比例 | 当时显存 / 预算 |
  |---|---:|---:|---:|---|
  | city_1209 | 13,244（1,431 MiB） | 10,143（1,406 MiB） | 98% | 7.9–8.2 / 15.4 GiB |
  | city_2148 | 8,283（768 MiB） | 5,806（747 MiB） | 97% | 7.7–7.9 / 15.4 GiB |
  | drive | 39,959（1,968 MiB） | 37,292（1,835 MiB） | 93% | 7.2–7.4 / 15.4 GiB |
  | 4060 Ti drive | 20,894（1,493 MiB） | 18,206（1,373 MiB） | 92% | — |

  drive 每帧约 26 张“新纹理”，几乎全是被退役过的纹理重建。显存还空着 7 GiB 以上，但 RAGE 仍按 Xbox 的流送预算在退役、再读盘、再解压、再建资源、再上传。这条路径正是 `new_tex` 和 13.8 MB DMA 慢帧的来源。
  - **原生修法**：在 EXE 里按 PC 显存/内存给 RAGE 流送池换成更大的预算（改分配处的数据/常量，属“EXE 改写”），让游戏自己不再退役马上要用的资源。**不要做内容哈希缓存去重**，那属于 AGENTS §1 的“哈希/快照缓存”，是桥。
  - **先核实**：指纹只采样 256 字节，可能高估。建议加一个默认关闭的统计：记录退役到重建的时间间隔分布。中位数在秒级，就说明是预算抖动。
- **结构问题：没有余量**。`rt_rec`（17–18 ms）约等于 GPU 帧时，Q_DIR 跨度也约等于帧间隔，说明 GPU 基本是边录边跑，CPU 一卡顿 GPU 就断粮。两条路：① 把 RT 关键路径上的同步工作挪走（`stage_pc_linear_subresources` 下沉到异步线程，这是 low 帧报告里已列的候选；REC_WRK 录制尾巴见 F）；② 反汇编确认 RT 在 `exe+0x56a0d`（调用方 `0x4e7f358`）等的是 N−1 还是 N−2 帧的 fence。如果只允许 1 帧在途，可以评估放宽到 2 帧（DXGI 这边已经是 `SetMaximumFrameLatency(2)`，[present.rs:2413](runtime/native/src/present.rs#L2413)），代价是大约多 1 帧输入延迟，需要权衡。
- **期望**：慢帧的 GPU 工作只比中位帧多 1.04–1.09 倍。断粮问题解决后，1% low 倍率有望从 1.29–1.42 降到 1.15 以下。

### C. 几何 Pass 与 Mesh Shader 输出 LDS（双厂商最大的 GPU 单块）
- **证据**：
  - GBuffer 6RTV 在 9070 上 720p 2.765 → 1440p 3.457 ms（像素 ×4，耗时只 +25%）；4060 Ti 上 1080p 6.94 → 1440p 7.18 ms。两边都基本不随分辨率变化，说明瓶颈在几何/前端，不在像素。
  - 9070 分辨率曲线：360p 时 GPU 仍忙 11.2 ms，可见大约 11 ms 是和分辨率无关的固定开销。
  - [SHADER_XLAT_COST.md §4.3 / §7.8](docs/native/SHADER_XLAT_COST.md#L338-L342)：17 个 MS 原版 LDS 都是 0，PC 上 3–26 KB；GBuffer 用的那些在 22–26 KB，占用率 43.8%→15.6%、62.5%→15.6%、100%→28.1%、25%→15.6%（gb3_da2a 为 12.5%）。
- **之前的判断**：文档把这一项定为“主机 ABI、不可修”。**我认为可以改**。D3D12 MS 的输出占用 = 输出元素分量数 × 对齐到 32 的 max_vertices/max_primitives（[container.rs:127-136](tools/shader_compiler/gfx10_dxil/src/emit/container.rs#L127-L136)），这两个变量都在离线编译器手里：
  1. **按 PSO 配对裁掉 PS 不读的顶点输出**（PSO 清单离线已知，可按 MS×PS 配对做特化）；
  2. **把 max_vertices/max_primitives 收紧到资产实际上限**（离线扫一遍 meshlet 资产拿到真实最大值；现在直接沿用 console 的 NGG 配置，例如 128）；
  3. **让每条 lane 只写自己行号的输出**（索引用 `flattenedThreadIdInGroup`），给驱动走直接导出、不经 LDS 中转的机会。
- **可以离线验证，不用跑游戏**：RGA gfx1201 对比 `USED_LDS_BYTES` 和占用率，再做一趟真卡 A/B。要注意之前 WaveSize(32) 的教训：静态指标不能代替真卡结果。
- **NV 上可能收益更大**：GBuffer 7–9 ms，而 NV 的 Mesh Shader 对输出体积更敏感。

### D. AMD 动态 BLAS 更新串行化
- **证据**：`[3E]` 里 `BLAS_DYNAMIC_UPDATE` 有 `items=50.44/f, batches=50.44/f`，即每帧约 50 次 PERFORM_UPDATE 各自单独一批，合计 1.709 ms；4060 Ti 同一行只要 0.168 ms（AMD 是 NV 的 10 倍）。构建路径里每次都有 `with_cl4 & global barriers`。
- **修法**：互相独立的 BLAS（目标和 scratch 都不重叠）连续录制、中间不插 UAV barrier，整批结束再插一次全局 barrier（原生 D3D12 的标准做法，和厂商无关）。scratch 要按批分开切片。
- **收益看关键路径**：它跑在 Q_COMP 上，有一部分本来就和 Q_DIR 重叠；“只有 Q_COMP 在跑”的窗口是 0.6–1.0 ms/帧，是收益的上限参考。

### E. `CS_ScreenProbes_ActivateRays`（AMD 专属病态）
- **证据**：9070 上 0.659 ms/帧，4060 Ti 上 0.116 ms（这一项 NV 反而快 5.7 倍）；RGA：VGPR 49→256、scratch 2,416 B / 4,357 条、占用率 100%→31.2%、v_readfirstlane 1,989→23,646、SALU 39,025→24,714、VALU 9,707→45,285（[SHADER_ISA_EFFICIENCY_GAP.md](docs/native/SHADER_ISA_EFFICIENCY_GAP.md#L34-L51)）。
- **判断**：原版 39k 条标量运算在 PC 上大量变成了 VALU + readfirstlane，也就是统一性信息在翻译里丢了，驱动的寄存器分配随之爆掉。这一项在 OPEN_ISSUES 里已登记（第④条）但还没有专门处理。
- **修法方向**：在离线编译器里专门针对这支着色器保留统一性（在 SGPR 定义点用一次 `WaveReadLaneFirst` 锁住，避免它在 phi/循环边界上被反复复制），或者拆分超大循环体。用 RGA 看 VGPR ≤128、没有 scratch 再上真卡。

### F. CPU：主线程与任务系统（中端 CPU 的天花板）
- **证据**：
  - 9800X3D：city 的 `main_upd` 13.7–14.3 ms，其中主线程活跃 CPU 9.7 ms，其余在 Update 内部等任务（`exe+0x509898d`、`exe+0x5df645` 等等待点）。
  - i5-12490F：city 的 `main_upd` 25.3 ms，活跃 CPU 14.8 ms。
  - 任务系统等待点 `exe+0x221c3c2`：9800X3D 上 62–64 CPU-ms/帧，12490F 上 162 CPU-ms/帧（城市场景，6 核 12 线程），占掉约 4 个逻辑核。
- **判断**：这里要么是自旋等待，要么是频繁的唤醒/睡眠来回。在 6 核机器上它会和真正干活的任务抢核，拖长主线程等待。R2-A2b 把工作池亲和性放开到全部逻辑核以后，还可能和主线程的 SMT 兄弟核互相挤。
- **建议**：先反汇编 `0x221c3c2` 附近的等待原语（自旋次数、事件类型）。如果是“长自旋后再 Wait”，在 EXE 里改成短自旋 + `WaitOnAddress` 或 SRW/条件变量（原生 Windows 语义，属“EXE 改写”）。同时评估主线程独占物理核（SMT 兄弟核不放工作线程）。
- **录制侧**：5 个 REC_WRK 各约 8.5 CPU-ms/帧；`pc_snapshots` 每帧 18k 次、7.4 CPU-ms；CopyDescriptors 每帧 88k–124k 次。在 X3D 上不在关键路径，但它是 RT 尖峰里“等 REC_WRK 尾巴”的来源，在 6 核机器上更明显。中期方向是持久描述符 + 根常量索引（着色器已经是 SM 6.6 动态堆），减少每次 draw 的描述符表快照。

---

## 3. 建议的推进顺序

每一趟真卡只回答一个问题，符合 AGENTS §6.5。

1. **加诊断，跑一趟**：ECL 提交↔GPU 时间戳对齐 + 纹理退役到重建的间隔分布（两个都默认关闭）。要回答：1.5 ms 的 GPU 空等是“等 CPU”还是“等 fence”；纹理重建是不是预算抖动。
2. **离线 + RGA**：C（MS 输出瘦身）和 E（ActivateRays）。不用上卡就能先看到 LDS、VGPR、占用率的变化，再各上一趟真卡 A/B。
3. **原生后端**：D（BLAS 批量，先过 WARP + GBV 再上真卡）。
4. **EXE 改写**：B 的流送预算，F 的等待原语。高风险，先打 tag。
5. 每一步都按 AGENTS §4 用 3 趟纯净跑测给出均值、1% low 和 >33.3 ms 帧数。

---

## 4. AGENTS §4 指标（沿用 `6394175` 终态的既有数据，本轮未重测）

- **RX 9070 1440p 1:1 稳态（3 趟均值，PROF=0）**：city_1209 17.54 ms（57.0 fps），1% low 22.72 ms（1.295×）；city_2148 17.74 ms（56.4 fps），1% low 25.24 ms（1.423×），>33.3 ms：3 趟里有 1 趟出现 1 帧；drive 19.15 ms（52.2 fps），1% low 24.64 ms（1.287×），>33.3 ms=0。**三条线都还没达标。**
- **运行时搬运量（PROF=1）**：上传环 0 B/帧、wraps=0；BIG0 拷贝 0 B/帧；纹理重传 0；动态 CBV 0；每帧新建描述符 22,971–36,917（持久 31–128，其余是 big0 瞬态）。
- **`bridge_guard --report`（本轮实跑，静态）**：`runtime/` 总行数 119,870（native=95,237，platform=24,450，minidump.rs=183）；桥特征标记总数 **5**（DepthUavBlitter: 5）；虚拟盘符桥 0；Xbox 风格导出 0；EXE 补丁合计 1,397；R2 剩余 2（R2-07、R2-09）。
- **本轮改动分类**：诊断/分析（只读），0 代码改动。
