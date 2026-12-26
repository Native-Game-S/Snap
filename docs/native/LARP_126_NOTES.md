# `larp` `v1.2.6-rc.2`（对比 `8a84753`）三主题语义调研清单（`LARP_126_NOTES.md`）

## 0. 获取版本与合规边界

- **基线版本（保留未动）**：`<reference-larp-repo>` — commit `8a84753`（2026-12-07）。
- **拉取目标版本**：**`v1.2.6-rc.2`**（tag `v1.2.6-rc.2` = `06c7b8573e2062678a3f8ee3e463ee9abffc2d48`，内含 `v1.2.6-rc.1` = `6e1c82a249eb1ccbfc7827e426aa54cdb86d12d6` 及 `v1.2.5` = `cb5d7f63daea6511946979887c7ffceb70fa6669`），存放于独立目录 `<reference-larp-repo>-1.2.6-rc.2\`（未覆盖 `<reference-larp-repo>`）。
- **范围统计**：`8a84753..v1.2.6-rc.2` 共 **436 个提交**（368 个非合并提交 + 68 个合并提交）；同时核查了 `v1.2.6-rc.1` / `v1.2.6-rc.2` 发布说明与社区提及的开放 PR `#2214`。
- **合规准则（`AGENTS.md §3`）**：`larp` 为 GPL-3.0 运行时兼容翻译层；本文档仅提炼其查清的 **Xbox / RAGE 引擎语义与问题根因**，绝不复制任何代码，也不照搬运行时兼容层架构。

---

## 一、贴图与纹理流送（Textures & Texture Streaming）

### T-01：Scarlett RDNA2 宏块与 Mip 尾列段（Mip-Tail Column Runs）平铺布局（`bc0ba8d` `#1716`、`e108d24` `#1436`）
1. **`larp` 改了什么**：在 `larp-formats` 中重构 RDNA2 2D/3D 宏块（Macro-Tile）与小尺寸 Mip 尾（Mip Tail）的静态 Swizzle 查找表和按列连续段解块校验，用差分测试锁定所有 `swizzle_mode`、元素尺寸、非 2 幂边缘、完整 Mip 链与 3D 体积纹理的字节级解块一致性。
2. **解决的是什么症状**：`larp` 在运行时 CPU 解块流送纹理时耗时高，且小 Mip / 3D 厚块在边界情形下若按简单行线性假设处理会出现方块马赛克或 Mip 尾错位。
3. **我们这边对应的代码/机制**：离线转换工具 `tools/texture_cooker` 与运行时纹理接收层 [tex_cooked.rs](runtime/native/src/tex_cooked.rs)（当前未命中离线 `textures_pc.pak` 的流送纹理落入 `stage_linear_fallback`，直接把 Xbox 原始分块字节按线性布局上传进 `DEFAULT` / 稀疏瓦片，在用户 24 分钟手玩日志中 `471,557` 次上传仅命中 `89,333` 次，高达 `382,224` 次走 `stage_linear_fallback`）。
4. **我们的原生做法**：**严禁运行时解块**。在离线/安装期（`tools/texture_cooker`）把全包所有 `.rpf` / `.ttpf` 纹理（含全部 `swizzle_mode` 与 Mip Tail）100% 离线解块转换为原生 PC 线性子资源归档，并在构建期改写引擎文件/纹理流送读取层直接读取 PC 纹理解压上传，使 `stage_linear_fallback` 降至 `0` 并删除运行时 `compute_xbox_tex_fast_key` 指纹查找桥（`OI-013`）。

### T-02：稀疏纹理取消映射（Sparse Tile Unmap）必须排在拷贝队列写入完成之后（`0cf2a35` `#2378`、`f9fca02` `#3215`）
1. **`larp` 改了什么**：确保对保留/稀疏资源执行 `ID3D12CommandQueue::UpdateTileMappings` 解除瓦片映射（Unmap）时，严格排在正在向这些瓦片写入纹理数据的 Copy 队列批次围栏完成之后。
2. **解决的是什么症状**：流送换出或重绑定稀疏 Mip 瓦片时，若 CPU 提前在队列上把瓦片 Unmap 或复用到新纹理，而异步 Copy/Upload 队列仍在向旧物理瓦片 DMA 写入，会导致新纹理瓦片被旧 DMA 覆写（贴图花块/跳变）或触发 GPU 页错误。
3. **我们这边对应的代码/机制**：[tex_cooked.rs](runtime/native/src/tex_cooked.rs) 的 `SparseTilePool` / `AsyncTexPipe`（`Q_UPLOAD` / `Q_COPY_0`）与 [vmem.rs](runtime/native/src/vmem.rs) 的虚拟流送页释放队列（`vmem_flush_unmap_queue`）。
4. **我们的原生做法**：核查 `tex_cooked.rs` 稀疏纹理销毁/瓦片回收与 `AsyncTexPipe` 上传批次 fence 的先后顺序——物理瓦片回收到空闲池前必须绑定 `Q_UPLOAD` 最新提交的原生 `ID3D12Fence` 值，待 DMA fence 完成后才允许重映射给新纹理。

### T-03：DirectStorage 丢弃/取消未执行 Mip 读取时必须回报失败完成状态（`21c1c03` `#2231`）
1. **`larp` 改了什么**：当 DirectStorage 请求队列在流送取消或替换时丢弃尚未执行的 Mip 读取请求时，显式通知流送状态机该 Mip 未落盘（`landed(false)`）并推进完成计数。
2. **解决的是什么症状**：快速移动或旋转镜头导致部分纹理的流送状态机永远等待已取消的高清 Mip 请求，贴图**一直停留在低精度模糊状态**不再升级。
3. **我们这边对应的代码/机制**：[pc_storage.rs](runtime/platform/src/pc_storage.rs) 的原生多线程 DirectStorage 队列实现（提交、取消、状态数组与 fence/event 信号）。
4. **我们的原生做法**：核查 `pc_storage.rs` 中所有请求队列清理/错误分支，确保每一条入队请求无论成功或取消都推进原生 DirectStorage 完成槽位与信号，绝不遗漏挂起状态。

### T-04：整型纹理 `image_load` 必须发射 `dx.op.textureLoad.i32`（`0a53b79` `#471/#138`、`8f45a5c`、`1903165`、`eae4837`）
1. **`larp` 改了什么**：当 GFX10 `image_load` / `image_load_mip` 加载结果的所有消费指令均为整数/位运算时，离线着色器翻译器声明 `ElementType::U32` 并发射 `textureLoad.i32`（而非默认 `F32` `textureLoad.f32`），同时保留阴影/光栅分类器的 `R32_UINT` 视图类型。
2. **解决的是什么症状**：把 `R32_UINT` / `R16_UINT` / `R8_UINT` 局部光阴影掩码与分块光照网格按浮点纹理读取会导致位模式被误转换或驱动类型失配，引发车辆/路缘/草地霓虹红伪影、水面异常发光或高光闪烁。
3. **我们这边对应的代码/机制**：离线着色器编译器 [lower.rs](tools/shader_compiler/gfx10_dxil/src/emit/lower.rs) 的 `image_load` 降级逻辑。
4. **我们的原生做法**：在第 1 阶段贴图普查中若发现颜色错乱、法线/高光或局部光照色块异常，直接对照核查 `gfx10_dxil` 离线编译器的整型 `textureLoad` 元素类型推导并离线重编 `shaders.dxil.pak`（0 运行时开销）。

### T-05：帧复用描述符槽中残留的 Sampler 记录进入 CBV/SRV/UAV 视图堆时必须置为 Null View（`c5afd02` `#3196`）
1. **`larp` 改了什么**：RAGE 的瞬态描述符表分配在帧复用内存中，槽位可能残留上一帧写入的 Sampler 描述符；在填充 CBV/SRV/UAV 视图堆时若误对其调用 `CreateSampler` 会在 RX 9070 XT（`amdxc64.dll`）上覆写视图描述符并崩溃或产生坏贴图，故将其写成类型匹配的空视图。
2. **解决的是什么症状**：AMD RX 9070 系列上瞬态描述符槽污染引发视图损坏或驱动异常。
3. **我们这边对应的代码/机制**：[descriptors.rs](runtime/native/src/descriptors.rs)（我们已在构建期将 `CreateSampler`、`CreateShaderResourceView`、`CreateUnorderedAccessView` 各自直连原生 PC D3D12 描述符入口，堆内直接存放原生 64B PC 句柄，无运行时 Xbox 32B 描述符解码；但手玩日志中观察到 `unres=470` 空槽回退，可在贴图与描述符审计时一并核查这些未命中槽位是否影响贴图采样）。
4. **我们的原生做法**：保持构建期原生 PC 描述符直写；在贴图普查阶段顺带核查 `unres=470` 的来源，确保未绑定槽指向合法原生 Null SRV/UAV 描述符。

### T-06：引擎启动约 40 秒后内部重置世界 LOD 缩放全局变量 `+0xa15e200`（`58a733c` `#1937`、`d1c9460` `#2309`）
1. **`larp` 改了什么**：查明引擎在进入世界约 40 秒的初始化收尾阶段会向 `+0xa15e200` 写入 `1.0`（另一子系统初始化写 `0.0`），覆盖启动前设置的自定义 `lod_scale`（而距离米数全局变量 `+0x6b520b0` 仅由游戏自身 `CSettings::Apply` 写入）。
2. **解决的是什么症状**：玩家自定义的远景 LOD 倍率在进大世界后失效回退。
3. **我们这边对应的代码/机制**：原生画质设置注入层 `settings.rs` / `gta6_native_apply_settings`。
4. **我们的原生做法**：使用引擎原生的 Series X 标准 LOD 配置（`1.0`），不篡改每帧变量；若后续开放 PC 超远视距画质滑块，可在构建期直接接入引擎自身的 `CSettings::Apply` 入口。

---

## 二、卡顿、帧间隔与内存（Stutters, Frame Pacing & Memory）

> **关于 `v1.2.6-rc.1` 发布说明中“最长卡顿 2.65s → 1.33s”与社区提及的 PR `#2214` 核查结论**：
> - `v1.2.6-rc.1` 发布基准（RTX 3070 Ti 8 GB，3 分钟脚本驾驶 A/B 交替测试）实测中位数帧率 `19.1~19.5 fps`，最长单次卡顿从 `v1.2.5` 的 `2.65 s` 降至 `1.33 s`（`v1.2.6-rc.2` 第二轮为 `0.64 s`，但首轮仍出现一次 `8.68 s` 驱动加载 PSO blob 阻塞）；该收益主要来自 **`#2007` Warm PSO Manifest + RootSignature 缓存 + 后台编译线程低优先级（`#2072`）**、**`#1549` DirectStorage 队头阻塞（HoL）消除与工作线程数封顶**、**`#1717` 小资源共享 16 MiB `ID3D12Heap` `CreatePlacedResource` 替代主线程 `CreateCommittedResource`**。
> - **PR `#2214`**（`perf: combine range checks and insertion in clustered GPU copy planning`，当前状态 `open`、**未合入 `v1.2.6-rc.2`**）：仅优化 `larp` 运行时 UMA 缓冲区影子拷贝规划器 `copy_runs_core` 的 CPU 区间合并（每 1,024 次拷贝从 `51~119 µs` 微调至 `51~114 µs`）。**我们不需要**：我们的原生后端已在分配处将缓冲区拆入 `GPU_UPLOAD`（ReBAR）与 `DEFAULT` 堆，`big0_cp = 0.00 MiB/帧`，根本不存在运行时缓冲区影子拷贝规划器。

### S-01：DirectStorage 队头阻塞（HoL Blocking）与后台解压线程争抢（`a9a94f5` `#1549`）—— **直接命中我们手玩第 3 大热点**
1. **`larp` 改了什么**：修复 DirectStorage 暂存与工作队列的队头阻塞（Head-of-Line Blocking），加公平性上界，按物理内存/核心数限制后台解压工作线程并复用解压缓冲。
2. **解决的是什么症状**：大世界高速移动时，数千个大体积纹理流送解压任务塞满 DirectStorage 队列，导致渲染/主线程发出的少量几 KB 紧急同步配置/脚本/元数据读取被堵在队列末尾等待数百毫秒，同时过多解压线程抢占主线程与内存带宽。
3. **我们这边对应的代码/机制**：[pc_storage.rs](runtime/platform/src/pc_storage.rs)！**在用户刚才 24 分钟手玩日志中得到 100% 实证**：例如 `Frame #37388`（单帧 `1,014.25 ms`），后台同时涌入 `bg_read = 6,373 (312.03 MiB)` / `bg_decomp = 6,373 (578.38 MiB / 964.42 ms)`，而渲染线程仅发起 `30` 次合计 `< 0.01 MiB` 的微小读取，却在 `rt_read_ds_wait` 上被阻塞了 **`289.95 ms`**（全 24 分钟 `>2x avg` 帧累计阻塞 **`23,210.3 ms`**，高居子项第 2）！
4. **我们的原生做法（Phase 二重点实施）**：在原生 Windows DirectStorage 服务层（`pc_storage.rs`）按请求体量/队列优先级隔离**快速小请求通道（高优先级直通）**与**大批量纹理解压通道（`THREAD_PRIORITY_BELOW_NORMAL` 限并发线程池 + 零重复分配常驻工作缓冲）**，消除渲染线程在 `ds_wait` 上的队头排队等待，并防止后台 zlib 解压抢占主渲染线程时间片。

### S-02：避免在渲染线程逐个调用 `CreateCommittedResource`，改用预分配共享 `ID3D12Heap` + `CreatePlacedResource`（`45ea36c` `#1717`）—— **直接命中我们手玩第 2 大热点**
1. **`larp` 改了什么**：查明在 Windows WDDM 下，渲染线程每次调用 `ID3D12Device::CreateCommittedResource` 都要进内核 `VidMm` 分配独立虚拟显存块（单次 `1~3 ms`），将其改为在 16 MiB 共享堆上做 `CreatePlacedResource` 子分配。
2. **解决的是什么症状**：单帧成批新建百张/千张资源时，渲染线程卡死在 D3D12 资源创建 API 上达数百毫秒。
3. **我们这边对应的代码/机制**：[tex_cooked.rs](runtime/native/src/tex_cooked.rs) 与 [image.rs](runtime/native/src/image.rs)！**用户 24 分钟手玩日志第 2 大热点正是 `new_tex`（累计 `35,113.0 ms`，单帧峰值 `Frame #48019` `842.87 ms` / `Frame #7782` 单帧新建 `7,244` 张纹理耗时 `717.73 ms`）**：其中引擎在单帧流送回调期突发触发数千张纹理的 `ID3D12Resource` 创建、文件打开读取（`OI-013` 旁路包读取）与 `AsyncTexPipe` 提交。
4. **我们的原生做法（Phase 一 + Phase 二联合根治）**：
   - Phase 一删除 `OI-013` 旁路重复解压与运行时指纹计算，直接走预映射/顺序块原生 PC 纹理数据；
   - Phase 二将纹理 `ID3D12Resource` 创建（全部复用 64 MiB 预分配 `PlacedPool` `ID3D12Heap`）与 DMA 上传准备工作移至后台流送完成时刻或按引擎异步流送语义在非渲染线程就绪，消除渲染线程单帧数千次创建尖峰。

### S-03：Warm PSO Manifest、RootSignature 缓存与后台编译线程低优先级（`ecbd66e` `#2007`、`111bb0d` `#1997`、`86c3550` `#2072`、`1cfbb4d` `#2219`）—— **直接命中我们最长单帧 `1,534.7 ms`**
1. **`larp` 改了什么**：启动期直接由 `warm-manifest-v1.bin` 加载已编译 PSO blob（不重走反射与 RootSignature 构造），并将后台 PSO 编译线程优先级固定为 `BelowNormal`（`#2072`）。
2. **解决的是什么症状**：进入大世界新区域时首次绑定某个 PSO 触发渲染线程前台同步编译或前台读盘锁等待（单帧 `0.3~1.5 s` 顿卡）。
3. **我们这边对应的代码/机制**：[pipeline.rs](runtime/native/src/pipeline.rs)！用户手玩日志中**全场最长单帧 `Frame #33878`（`1,534.73 ms`）100% 来自 `pso=(fresh=4/1083.61ms)`**（大世界新遇到的 119 个 Mesh PSO + 16 个 Gfx PSO 在首次绘制时前台同步编译，外加 `fg_disk_hit = 3,160 次 / 1,977.3 ms` 前台从 `ID3D12PipelineLibrary1` 反序列化加载）！
4. **我们的原生做法（Phase 二重点实施）**：
   - 将引擎在 `pso_create_stream_rage` / `pso_create_compute_rage` 创建期（加载线程/后台流送线程，远早于渲染线程首次 `SetPipelineState` 绘制！）的 PSO 在后台工作线程池直接完成 `LoadPipeline` / `CreatePipelineState` 预热（我们此前为省启动内存做的“懒加载到首次绑定才在渲染线程 `LoadPipeline`”把 `3,160` 次 `LoadPipeline` 推到了渲染线程帧内！改为在引擎调用 `CreatePipelineState` 的后台线程或异步预热队列当场完成并只释放 `RootSignature` 临时缓冲，即可使**渲染线程帧内 PSO 读盘 `fg_disk_hit` 降至 `0`**，同时把新大世界 PSO 收录进离线预热清单）。

### S-04：延迟队列 `Wait`/`Signal` 的 Fence 引用保活与 `SetEventOnCompletion(NULL)` 阻塞语义（`6e1c82a` `#3033`、`1a28577` `#2201/#2215`）
1. **`larp` 改了什么**：延迟下发的跨队列 `Wait`/`Signal` 必须持有 `ID3D12Fence` 的 COM 引用直至提交完成；当游戏调用 `ID3D12Fence::SetEventOnCompletion(val, NULL)` 时按 D3D12 原生规范同步阻塞等待围栏到达 `val`。
2. **解决的是什么症状**：极少数场景销毁临时同步对象时的悬垂 Fence 崩溃，以及 `hEvent == NULL` 时提前返回导致的同步竞态。
3. **我们这边对应的代码/机制**：[queue.rs](runtime/native/src/queue.rs) 与 [cmdlist.rs](runtime/native/src/cmdlist.rs)。
4. **我们的原生做法**：核查 `queue::fence_wait_rage` 与 `split_compute_cl_for_wait` 的 `ID3D12Fence` 克隆保活（Rust `ID3D12Fence` `Clone` 自动 `AddRef`），确认无裸指针悬垂风险。

### S-05：`mimalloc` 全局分配器与兼容层影子缓冲池限额（`feb3edc` `#2100`、`ed3d31d` `#1434`、`fdb35be` `#2338`、`3e6c00c` `#2226`）
1. **`larp` 改了什么**：替换 Rust 默认 Windows `HeapAlloc` 为 `mimalloc`，并将 UMA 影子快照池上限锁在 `64 MiB`（从而把 `larp` 进程内存压到 `8.6~8.9 GB`）。
2. **解决的是什么症状**：`larp` 每帧大量 `Vec` 临时分配与无限增长的 UMA 影子快照池导致内存膨胀和 Windows 页文件抖动。
3. **我们这边对应的代码/机制**：我们已彻底删除 UMA 影子快照池；内存大头主要是引擎自身的 `NativeVmem` 虚拟流送池、`cooked` CPU 侧驻留以及 `OI-013` 旁路包缓存（24 分钟手玩全程提交内存稳定在 `22.4 GiB / 28.0 GiB`，峰值 `23.2 GiB`，零泄漏、零超限警告）。
4. **我们的原生做法**：无需影子快照池；Phase 一删除 `OI-013` 运行时旁路索引与重复缓冲后，CPU 侧提交内存还将进一步自然下降。

---

## 三、光追、加速结构与 GI（Raytracing, BVH & Global Illumination）

### R-01：RAGE 压缩索引缓冲（Packed Index Buffer）超过 4,096 块记录时的真实长度计算（`e94d3ce` `#2282`）
1. **`larp` 改了什么**：RAGE 构建 BLAS 时的压缩三角形索引缓冲头部带有 17 位块计数（上限 `131,071` 块），此前 `bvh::packed_indices` 只扫描前 `4,096` 条块记录导致大型网格（`> 4,096` 块，如 `251,342 B` vs 截断的 `120,272 B`）索引区长度算小，解码/构建 BLAS 时越界读取。
2. **解决的是什么症状**：大世界大型建筑/地形 BLAS 几何破损或越界崩溃。
3. **我们这边对应的代码/机制**：[dxr.rs](runtime/native/src/dxr.rs) 的原生 BLAS 几何输入解析。
4. **我们的原生做法（Phase 三直接采用该语义）**：在 `dxr.rs` 解析引擎传入的 BLAS 几何与压缩索引描述时，完整读取 17 位块计数对应的全部块记录（因为引擎缓冲在原生 `GPU_UPLOAD` / `DEFAULT` 堆上已有真实 GPU VA，解码或直绑时绝不硬编码 `4,096` 截断上限）。

### R-02：离线翻译 `RayQuery` 统一附加 `RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES`（`7e0a7f0`）与 `Proceed()` 候选上限（`shaders/replace/README.md` §Ray tracing）
1. **`larp` 改了什么**：RAGE 的全部光线追踪加速结构均为纯三角形几何（无 AABB 程序化图元），离线发射 DXIL `RayQuery` 时固定附加 `RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES (0x200)` 以便硬件 RT Core 跳过程序化叶节点状态机；同时保留原着色器对非不透明（Alpha Test）候选遍历次数的计数器上限比较与 `q.Abort()`。
2. **解决的是什么症状**：开启 `RayQuery` 后在半透明植被/铁丝网密集区域遍历耗时偏高或死循环。
3. **我们这边对应的代码/机制**：[RT_NATIVE.md](docs/native/RT_NATIVE.md) 与 `tools/shader_compiler/gfx10_dxil` 的离线 `RayQuery` 降级设计。
4. **我们的原生做法（Phase 三直接采用）**：在 `gfx10_dxil` 离线将 RDNA2 BVH 遍历循环翻译为 SM 6.5+ `dx.op.allocateRayQuery` / `traceRayInline` / `rayQuery_Proceed` 时，静态编译期注入 `RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES` 并忠实保留原循环的迭代上限退出条件。

### R-03：动态描述符堆光线追踪（局部光阴影）在世界首帧读到非 TLAS 槽位的防护（`d6fd4bf`）
1. **`larp` 改了什么**：查明 5 个局部光阴影着色器（`shadowmask:CS_TraceShadowRays_*`）从光源记录 `+0x60` 读取描述符堆槽号 `slot` 并以 `RaytracingAccelerationStructure s = ResourceDescriptorHeap[slot]` 追踪；在刚进世界的头几帧，部分光源记录中的 `slot` 尚指向普通纹理/缓冲区或空槽，在 AMD RDNA 架构上把非加速结构描述符当成 TLAS 根地址遍历会立即触发 GPU 页错误或 `0x887A0006` 挂死。
2. **解决的是什么症状**：AMD 显卡开启局部光光追阴影进大世界首帧即 `DeviceHung` / `DeviceRemoved`。
3. **我们这边对应的代码/机制**：[RT_NATIVE.md](docs/native/RT_NATIVE.md) 局部光阴影分类与 Series X 画质目标（本阶段按指令对照 Series X：**GI 中档、光追阴影关**，优先实现绑定根/表固定 TLAS 槽的漫反射 GI / ScreenProbes / IrradianceCache 路径；以后开启局部光光追阴影时必须在描述符槽或光源记录写入处确保非 TLAS 槽不进入 `TraceRayInline`）。
4. **我们的原生做法**：本阶段聚焦 Series X 标准配置（GI 开启、RT 阴影关闭），GI 着色器通过固定描述符表槽绑定主世界 TLAS，不走动态光源堆索引；同时在 `RT_NATIVE.md` 记录该 RDNA 硬件陷阱供后续光追阴影阶段防呆。

### R-04：命中三角形顶点坐标访问语义（`shaders/replace/README.md` §The hit triangle's positions）
1. **`larp` 改了什么**：整理出部分光追 GI/反射着色器在 `image_bvh*_intersect_ray` 命中后，还会通过 RDNA2 BVH 叶节点地址读取命中三角形的 3 个顶点空间坐标（经 `Transform3x4` 变换后的 BLAS 局部空间 `3 × float3 = 36 B`）用于计算几何面法线（判断正背面与命中点偏移）；而标准 D3D12 `RayQuery` 只返回 `InstanceIndex`、`GeometryIndex`、`PrimitiveIndex`、`Barycentrics`，不直接返回顶点坐标。
2. **解决的是什么症状**：若离线翻译 `RayQuery` 后对命中三角形法线/顶点读取填零，会导致 GI 反弹光法线朝向错误（暗部死黑或漏光）。
3. **我们这边对应的代码/机制**：[dxr.rs](runtime/native/src/dxr.rs) 与 `gfx10_dxil` 离线 `RayQuery` 翻译器（对应 `OI-001` 审计发现的“命中后 `global_load_*` 读取三角形元数据”）。
4. **我们的原生做法（Phase 三核心设计点）**：在 `dxr.rs` 原生 `BuildRaytracingAccelerationStructure` 构建 BLAS/TLAS 时，直接维护原生 GPU `DEFAULT` 堆上的紧凑实例表与 BLAS 几何/三角形顶点索引元数据缓冲（零运行时 Xbox BVH 树构建与翻译），供离线改写为 `RayQuery` 的 GI 着色器按 `(InstanceIndex, GeometryIndex, PrimitiveIndex)` 直接算出真实几何面法线！

### R-05：GI / IrradianceCache / Voxel 回退计算着色器的 Wave64→Wave32 跨半波归约语义（`3782be1`）
1. **`larp` 改了什么**：修复 `CS_IrradianceCache_Shade`、`CS_DeferredFallback_Fallback/_BVH/_Voxels`、`CS_Gather/_Reference`、`CS_ResolveVBuffer_Voxels`、`CS_ClusterLightsWorldSpaceIntensityBased` 在 32-lane Wave 主机上把 8×8 全波段探针归约错误拆成两个不互通的 8×4 半波导致的大块照明/反射方格伪影。
2. **解决的是什么症状**：32-lane 主机（如 NVIDIA Wave32）上探针与 GI 回退出现 8×4 棋盘格明暗块。
3. **我们这边对应的代码/机制**：我们的真卡 RX 9070（RDNA 4）与离线编译器 `gfx10_dxil` 对 Wave64 着色器原生使用 SM 6.6 `[WaveSize(64)]` 硬件 Wave64 执行！
4. **我们的原生做法**：RX 9070 原生支持硬件 Wave64，不存在 Wave32 半波分裂问题；但该提交点名的着色器家族（`CS_IrradianceCache_Shade`、`CS_DeferredFallback_*`、`CS_ResolveVBuffer_Voxels`）恰好为我们 Phase 三第一节“关光追暗部纯黑”诊断提供了完整的探针/体素 GI 管线拓扑参照。

---

## 四、用户 24 分钟大世界手玩日志（`证据_手玩通过水面_1209_0940`）基线摘要

- **运行概况**：总计 `53,148` 帧，其中 3D 世界帧 **`50,582` 帧**（历时 `1,421.52 s ≈ 23.7 分钟`），正常关窗口退出（`d3d12_errors = 0`，提交内存当前 `22,413.1 MiB` / 峰值 `23,217.6 MiB < 28,672 MiB`）。
- **纹理流送命中率**：累计 `471,557` 次纹理上传中，仅 `89,333` 次（`18.94%`）命中 `textures_pc.pak`，**`382,224` 次（`81.06%`）落入 `stage_linear_fallback`** —— 与 Phase 一目标完全吻合。
- **3D 全程帧率与 `1% low` 基线**：
  - 平均帧耗时：`28.10 ms`（**`35.58 fps`**）
  - `1% low`（最慢 `505` 帧平均）：`135.71 ms`（**`7.37 fps`**，占平均帧 **`20.7%`**）
  - `0.1% low`（最慢 `50` 帧平均）：`400.53 ms`（`2.50 fps`），最长单帧 **`1,534.73 ms`**（`Frame #33878`，4 个新建 PSO 前台编译 `1,083.61 ms`）
- **超过 `2×` 平均帧耗时（`> 56.21 ms`）的 `1,552` 帧（合计 `136.71 s`）7 项耗时排序预拆表**（供 Phase 二结合 B 路线精测）：
  1. `unaccounted_engine_cpu`：累计 **`74,134.4 ms`（`54.2%`）**，单帧最高 `372.14 ms`（待在 Phase 二用 CPU 栈采样拆开）；
  2. `new_tex`（新建/重传纹理）：累计 **`35,113.0 ms`（`25.7%`）**，单帧最高 `842.87 ms`（`cooked=23,136.0 ms`、`reup=6,868.7 ms`、`img=5,108.4 ms`）；
  3. `rt_io`（渲染线程同步 I/O 等待）：累计 **`24,678.3 ms`（`18.1%`）**，其中 `rt_read_ds_wait = 23,210.3 ms`（单帧最高 `289.95 ms`，受后台 `bg_decomp = 92,121.6 ms` 队头阻塞，对应上文 **S-01**）；
  4. `desc`（描述符填充与视图创建）：累计 **`9,589.0 ms`（`7.0%`）**，单帧最高 `33.47 ms`（另在 `FRAME_PERF` 15 帧窗口出现 `61.3 ms`~`114 ms` 尖峰）；
  5. `pso`（前台编译与读盘反序列化）：累计 **`4,920.4 ms`（`3.6%`）**，但贡献了全场最恶劣的极值卡顿（单帧最高 **`1,506.55 ms`**，`fg_disk_hit` 累计 `3,160` 次 / `1,977.3 ms`，对应上文 **S-03**）；
  6. `ecl`（`ExecuteCommandLists`）：累计 `1,131.3 ms`（`0.8%`），单帧最高 `12.38 ms`；
  7. `fence_wait_rt` + `present`：合计 `1,100.1 ms`（`0.8%`，`fence_rt = 0.0 ms`，仅 60Hz 帧率步进 `pace = 909.8 ms` + `present = 190.3 ms`）。
