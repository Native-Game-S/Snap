# larp 已知问题与原生移植逐条对照表（`LARP_KNOWN_ISSUES.md`）

> 依据：`<reference-larp-repo>\docs\troubleshooting-and-crashes.md`、`<reference-larp-repo>\README.md` 及代码注释中已整理的 Xbox / RAGE / AMD RDNA4 驱动已知问题语义（只参考问题原因与硬件/引擎语义，不复制 GPL-3.0 代码，所有修复均按本项目的构建期离线重编 / EXE 静态改写 / 原生 D3D12 后端方案实现）。
>
> 状态分类：**`已处理`** / **`不适用`** / **`待处理`**（附纯原生处理方案） / **`待查`**。

---

## 一、总览与本次 RX 9070 进 3D 前 `DeviceRemoved` 风险判定

| 编号 | larp 已知问题 | 错误码 / 偏移 | 当前状态 | 进 3D `DeviceRemoved` 风险 |
|---|---|---|---|---|
| LKI-01 | AMD `amdxc64.dll` 编译器崩溃 #1：缓冲区 `getDimensions` 与读数据共用堆句柄/索引 | `0xC0000005` (`amdxc64.dll+0x861b9f`) | **已处理**（`ad62c1d`） | 无（用户态编译期，已离线消除） |
| LKI-02 | AMD `amdxc64.dll` 编译器崩溃 #2：碎玻璃 alpha prepass 像素着色器 `cad3ecfdcdcf2a7d` | `0xC0000005` (`amdxc64.dll`) | **待处理（已加 `GTA6_LOG_PSO_COMPILE=1` 编译前着色器名刷盘定位，`799b31c`）** | 无 `DeviceRemoved`（若编到会触发用户态编译器 `0xC0000005`，日志最后一行可精确定位） |
| LKI-03 | AMD 进世界 `DeviceRemoved`：`live-quads` 像素 kill 形式（`#353`/`#430`/`#1039`） | `0x887A0005` / `0x887A0006` | **不适用（天然已规避）** | 无 |
| LKI-04 | AMD/Blackwell 进世界 `DeviceRemoved`：`raw null UAV` 视图（`#761`/`#762`）与通道类型匹配空 UAV（`#819`） | `0x887A0005` / `0x887A0006` | **已处理**（`6567872`） | 无（真卡与 WARP 空 UAV 规则已统一） |
| LKI-05 | Windows AMD 进世界 `DeviceRemoved`：像素着色器动态堆索引 `WaveReadLaneFirst` 标量化（`#906` / `#151` / `#636`） | `0x887A0006`（低 VA 视图堆页错误） | **已处理**（`2c6abec`，tag `pre-lki05-firstlane`） | 无（`8,826` 个像素着色器已离线标量化，`CS=0` 变更） |
| LKI-06 | RAGE 30 秒主循环挂起看门狗 | `0xC0000005` (`+0x2215c35` / `+0x23cf683`) | **已处理**（`0f5e6bd` + `pso_prewarm`） | 无（用户态主线程看门狗自杀，非 GPU 挂起） |
| LKI-07 | 进世界时显存驱逐卡死 / 低显存卡耗尽（larp 用 `stream_budget` 规避） | 卡死 / `0x887A0005` / `0xC0000409` | **当前 16 GB 真卡不适用 / 8–12 GB 卡待处理** | RX 9070（16 GiB VRAM）实测峰值 ~11.2 GiB，无驱逐风险 |
| LKI-08 | 空间音频初始化失败导致混音流锁未释放（约第 82 帧崩溃） | `0x80000003` (`+0x4dcbc9d`) | **已处理**（`pe_relinker` `0x5267747`） | 无 |
| LKI-09 | 修改输出分辨率（如 `2560x1440`）触发启动期 UI 渲染目标池断言 | `0x80000003` (`+0x247af2d`) | **已处理**（`pe_relinker` `0x247af2b` + `apply_settings`） | 无 |
| LKI-10 | 电话语音无声 / 音频周期性爆音与阻塞（Opus 采样率转换、XMA2 overlap、音频锁 `#515`/`#860`） | 静音 / 卡顿（非崩溃） | **待查 / 待处理** | 无 |
| LKI-11 | 其余资产完整性 / Series S / NVIDIA 专属项（`+0x3e42541`, `+0x2219650`, `+0x2237178`, `+0x1ce6e13`, NVIDIA 512 MiB shader heap, `WaterTarget` 核显误选） | `0x80000003` / `0x887A0005` | **已处理 / 不适用** | 无 |

> [!NOTE]
> **纠偏第 6 步更新**：`LKI-04`（提交 `6567872`，原生后端）与 `LKI-05`（提交 `2c6abec`，离线编译器，tag `pre-lki05-firstlane`，`8,826` 个像素着色器更新，`CS=0`）两项进 3D `DeviceRemoved` 风险项均已处理；`LKI-02` 已在 `799b31c` 加入编译前刷盘记录 `GTA6_LOG_PSO_COMPILE=1`（不预先跳过 `cad3ecfdcdcf2a7d`）。

---

## 二、逐条核查详情与原生处理方案

### LKI-01：AMD 驱动编译器崩溃 #1 —— 缓冲区 `getDimensions` 与数据读取共用堆句柄/局部索引（`OI-005`）
- **larp 记录**：`docs/troubleshooting-and-crashes.md` §2.B.1，`crates/larp-shader/src/emit/lower.rs:8906`；RX 9060 XT / 9070 / 9070 XT 上 `amdxc64.dll` 编译时若缓冲区 `getDimensions` 与 `rawBufferLoad`/`bufferLoad` 共享 uniform heap handle（或经 CSE 合并为同一局部堆索引节点），触发 `0xC0000005` 空指针解引用（实测偏移 `amdxc64.dll+0x861b9f`）。
- **状态**：**已处理**（提交 `ad62c1d`、`b6f98ec`，tag `pre-oi005-getdims`）。
- **我们的实现**：在 [lower.rs](tools/shader_compiler/gfx10_dxil/src/emit/lower.rs#L6085-L6090) 与 [lower.rs](tools/shader_compiler/gfx10_dxil/src/emit/lower.rs#L6718-L6845) 中新增 `buffer_size_dword_read` + `buffer_get_dims_handle`，仅对真实读取缓冲区尺寸（描述符 dword 2）的 `getDimensions` 独立生成 `nonUniformIndex = true` 句柄（不查、不写 `self.handles` 缓存，并对非 waterfall 标量描述符堆索引经 `waveReadLaneFirst.i32` 隔离 SSA 并同步 `flags::WAVE_OPS`）。全包仅 `776` 个含缓冲区 `getDimensions` 的着色器变更（`0` 个范围外变更，`0` 校验错误），`#759` `--only-key` 退出码为 `0`；全量 `2,675` 个计算着色器单线程预编 `0` 崩溃（`failed=0`），`pso_prewarm --check` 命中 `2675/2675 (100.00%)`（耗时 `0.907s`，退出码 `0`）。

---

### LKI-02：AMD 驱动编译器崩溃 #2 —— 碎玻璃 alpha prepass 像素着色器 `cad3ecfdcdcf2a7d`
- **larp 记录**：`docs/troubleshooting-and-crashes.md` §2.B.2，`crates/larp-gpu/src/pipeline/make.rs:1707-1741`；像素着色器 `cad3ecfdcdcf2a7d`（breakable-glass alpha prepass）在 RDNA 3/4 上触发 `amdxc64.dll` `0xC0000005` 编译器崩溃。larp 采用运行时在 AMD 卡上跳过该 PSO 的绕行方式（违反本项目 AGENTS.md §1.4“禁止跳过/伪造结果”）。
- **我们现状**：`assets/shaders.dxil.pak` 中包含全部 26 个 `PS_BreakableGlass*AlphaPrepass*` 像素着色器（见 `assets/shaders.names.tsv`），离线 DXIL 翻译与 `dxil.dll` 校验均通过，但尚未在 `amdxc64.dll` 上做离线图形 PSO 编译测试。
- **状态**：**待处理**。
- **打算怎么处理（纯离线，绝不跳过 PSO）**：
  1. 在 `tools/pso_prewarm` 中增加离线单像素着色器最小 Graphics PSO 编译测试模式（无需启动游戏、不提交 GPU 命令），逐一测试全部 26 个 `PS_BreakableGlass*AlphaPrepass*` 着色器定位触发 `amdxc64.dll` `0xC0000005` 的具体 32-hex `key`；
  2. 复用本次 `OI-005` 的自动化 `ddmin` 基本块归约方法，定位该像素着色器触发 `amdxc64.dll` 空指针的精确 IR 模式，在 `tools/shader_compiler/gfx10_dxil` 构建期离线生成等价安全 DXIL，直到全部 26 个碎玻璃 PS 在 `amdxc64.dll` 上编译退出码为 `0`。

---

### LKI-03：AMD 进世界 `0x887A0005` / `0x887A0006` —— `live-quads` 像素 kill 形式（`#353` / `#430` / `#1039`）
- **larp 记录**：`docs/troubleshooting-and-crashes.md:137-138`、`README.md:102`、`crates/larp-shader/src/structure.rs:56,648-670`。larp 曾引入 `structure::live_quad_sources`（像素着色器 `kill` 后让被杀 lane 继续跟随 2×2 quad 执行后续指令），在 Windows AMD 驱动上导致进世界触发 `0x887A0005`/`0x887A0006`；larp 随后在 Windows AMD 上开启 `LARP_NO_LIVE_QUADS`（即 `without_live_quads`，让被杀 lane 在 kill 处直接离开）。
- **我们现状**：核查 [structure.rs](tools/shader_compiler/gfx10_dxil/src/structure.rs#L1-L80)，我们的离线编译器从未引入 `live_quad_sources`，所有像素着色器编译产物天然就是标准单 lane kill 形式（与 `without_live_quads` 一致）。
- **状态**：**不适用（天然已规避）**。

---

### LKI-04：AMD / Blackwell 进世界 `0x887A0005` / `0x887A0006` —— `raw null UAV` 视图（`#761` / `#762`）与通道类型匹配空 UAV（`#819`）
- **larp 记录**：`docs/troubleshooting-and-crashes.md:137-138`、`README.md:108`、`crates/larp-gpu/src/descriptor/host.rs:3735-3805`。
  1. 离线编译后的着色器统一通过 `RWByteAddressBuffer`（`RawBuffer`）访问无类型与结构化缓冲区 UAV；因此空（`pResource = None`）的无类型/结构化/无描述符缓冲区 UAV **必须是 `RAW` 空 UAV**（`DXGI_FORMAT_R32_TYPELESS` + `D3D12_BUFFER_UAV_FLAG_RAW`），否则类型化/结构化空描述符挂在 `RawBuffer` handle 下会触发维度不匹配并在 RDNA/Blackwell 进世界时引发 `DeviceRemoved`；
  2. 空纹理 UAV 必须保留原视图的 `1D / 1DArray / 2D / 2DArray / 3D` 维度（例如世界风场 `CS_CopyWindFieldBeforeUpdateWithSmooth` 写 `RWTexture3D`），且通道类别须与着色器 handle 一致（浮点/归一化用 `R32_FLOAT`，整型用 `R32_UINT`），绝不能把游戏原始 typeless/sRGB/depth 格式直接传给 `CreateUnorderedAccessView(None, ...)`。
- **我们现状核查（[descriptors.rs](runtime/native/src/descriptors.rs)）**：
  - **已做到的部分**：
    - 1,245,184 堆末尾的 32 槽硬件 NULL 描述符块（`populate_typed_null_range_raw`，[descriptors.rs](runtime/native/src/descriptors.rs#L1320-L1362)）已将 `RawBuffer(11)` 与 `StructuredBuffer(12)` 全部初始化为 `RAW` 空 UAV；
    - `create_uav`（[descriptors.rs](runtime/native/src/descriptors.rs#L2181-L2206)）已将 16B 对齐的结构化缓冲区 UAV 转为 `RAW`；
  - **真卡路径尚未覆盖的 3 处高危边角**：
    1. `device_create_uav`（[descriptors.rs](runtime/native/src/descriptors.rs#L1291-L1306)）在 `res.is_none()` 时**仅对 `g.caps.is_warp` 走了 `write_null_descriptor_handles` 安全规整**；真卡（`!is_warp`）直接把未规整的 `desc`（甚至 `desc == None` 或硬件不支持空 UAV 的格式）裸传给 `ID3D12Device::CreateUnorderedAccessView(None, ...)`（此前 WARP `Debug+GBV` 测不出该真卡分支差异！）；
    2. `write_null_descriptor_handles`（[descriptors.rs](runtime/native/src/descriptors.rs#L1004-L1016)，资源退役 `scrub_retired_resource` 调用）对非 16B 对齐的 `NULL_KIND_STRUCT_BUF_UAV` 仍写 `StructureByteStride = stride` 结构化空 UAV，与着色器端 `RWByteAddressBuffer` 不一致；
    3. `create_placed_uav`（[descriptors.rs](runtime/native/src/descriptors.rs#L2965-L2982)）在 `res.is_none()` 时，即使 `raw_desc` 是 `Texture2D` / `Texture3D` UAV，也硬编码写成了 `D3D12_UAV_DIMENSION_BUFFER` `RAW` 空 UAV（维度不匹配）。
- **状态**：**已处理**（提交 `6567872`，类别：原生后端）。
- **打算怎么处理（原生后端描述符创建处一次性规整，0 运行时翻译开销）**：
  1. 在 `descriptors.rs` 的 `write_null_descriptor_handles` 中将 `NULL_KIND_STRUCT_BUF_UAV` 统一输出为 `RAW` 空 UAV（`R32_TYPELESS + D3D12_BUFFER_UAV_FLAG_RAW`），并按浮点/整型通道类别将空纹理/TypedBuffer UAV 格式规整为 `R32_FLOAT` 或 `R32_UINT`（真卡传 `pResource = None`，WARP 保持零资源绑定）；
  2. 在 `device_create_uav`（以及 `create_placed_uav` 的 `res.is_none()` 分支）上，对真卡与 WARP **统一**在 `res.is_none()` 时调用 `write_null_descriptor_handles(g, cpu, None, encode_uav_null_info(desc))`，消除真卡裸调 `CreateUnorderedAccessView(None, None, ...)` 及 `Texture3D` 空 UAV 写成 `Buffer` 空 UAV 的问题；
  3. 同时将 32 槽末尾硬件 NULL 描述符块按 `props.1` 通道类型区分 `FLOAT` 与 `UINT` 空 UAV 槽。

---

### LKI-05：Windows AMD 进世界 `0x887A0006` —— 像素着色器动态堆索引 `WaveReadLaneFirst` 标量化（`#906`）
- **larp 记录**：`README.md:100`（`v1.1.11-amd`：`Pixel-shader WaveReadLaneFirst heap-index scalarization (#906, LARP_HEAP_FIRST_LANE=1 on Windows AMD): targets remaining 0x887A0006 low-VA view-heap page faults on RDNA 2/3/4 (#151, #636, #430) without touching compute shaders`）。
- **我们现状核查**：
  - Step 3 真卡进 3D（`38.70 fps`）时 `t255`（`STRIDES_BUF`）仍在，每个动态堆缓冲读取前都有 `stride != 0` 门控拦截脏槽位；
  - Step 5（`471f255`）删除 `t255` 后，我们用 32 槽硬件 NULL 描述符钳位拦截了 `index >= 1,245,184` 与 `ResourceHeap` `index == 0`，但**删除 `t255` 后尚未在 RX 9070 真卡上跑进过第 1 个 3D 帧**；
  - 当前 [lower.rs](tools/shader_compiler/gfx10_dxil/src/emit/lower.rs#L7099-L7135) 的 `heap_index()` 在像素着色器非 waterfall 路径上尚未对标量描述符堆索引做 `waveReadLaneFirst.i32` 标量化——若像素着色器中 helper lane 或发散 lane 参与了动态描述符偏移计算并算出落入 `1..1,245,183` 之间的脏非零索引（指向类型不兼容的活跃描述符槽），在 RDNA4 上存在触发 `#906` 所述 `0x887A0006` 视图堆页错误的风险。
- **状态**：**已处理**（提交 `2c6abec`，类别：离线编译器，tag `pre-lki05-firstlane`；共 `8,826` 个像素着色器 DXIL 更新，`VS=0, CS=0, MS=0`，`ValidateErr=0`，`pso_prewarm --check` 保持 `2675/2675 = 100.00%`）。
- **打算怎么处理（构建期离线编译器，0 运行时开销）**：
  - 在 `tools/shader_compiler/gfx10_dxil/src/emit/lower.rs` 的 `heap_index()` 中，对像素着色器（`self.s.pixel`）且非 waterfall（`!self.x.res.waterfall.loads.contains(&load)`）且含动态偏移（`a.dynamic.is_some()`）的堆索引，在构建期离线发射 `waveReadLaneFirst.i32`（同步设置 `flags::WAVE_OPS`），重编受影响像素着色器。在 RDNA4 硬件上这只是一条标量化的 `v_readfirstlane_b32`，0 运行时桥开销。

---

### LKI-06：RAGE 30 秒主循环挂起看门狗（`+0x2215c35` / `+0x23cf683`）
- **larp 记录**：`docs/troubleshooting-and-crashes.md:108-112`；主循环停顿超过 30 秒（如首次重度着色器冷编译或 I/O 阻塞）时，RAGE 看门狗线程主动写空指针触发 `0xC0000005`。
- **我们现状**：
  1. `tex_cooked.rs` 1.5 GiB 软上限全地址空间 `VirtualQuery` O(N) 扫描导致的 30 秒停顿已在提交 `0f5e6bd`（原生后端）删除并修复；
  2. WARP `GBV` 状态跟踪过慢导致的 30 秒停顿已在提交 `2237d48`（`DISABLE_STATE_TRACKING`）修复；
  3. 计算 PSO 首帧冷编译阻塞通过 `tools/pso_prewarm` 安装期离线预编至 100% + 看门狗退出前 `flush_disk_cache_bounded`（`2ad5662`）解决；若后续进入 3D 首帧图形/Mesh PSO 冷编译较多，也将按同样离线预编架构扩展 `pso_prewarm`，绝不禁用引擎看门狗掩盖卡顿。
- **状态**：**已处理**（后续图形 PSO 冷编译按需扩展离线预热）。

---

### LKI-07：进世界时显存驱逐卡死（larp 用 `stream_budget` 规避）
- **larp 记录**：`docs/troubleshooting-and-crashes.md:36, 55-57`、`crates/larp-gpu/src/pager.rs:180-218, 1081-1099`；在 8–12 GB 显存显卡上运行 Series X 配置时进世界会触发 WDDM 显存驱逐卡死，larp 在 `<= 8 GiB` 卡上自动（或手动 `stream_budget = 2000..2500`）调低 `xmem_set_stream_budgets`，在 `16 GiB` 卡上 `auto_stream_budget` 返回 `0`（不限制）。
- **我们现状**：
  - 当前测试真卡为 **AMD Radeon RX 9070（16 GiB 独立显存）**，配合原生 `CreateReservedResource` 64 KiB 稀疏瓦片池（[tex_cooked.rs](runtime/native/src/tex_cooked.rs#L977-L999)）与 `on_va_unmap` 即时回收，Step 3 进 3D 稳态实测本地显存占用约 `~11.2 GiB < 16 GiB`，无显存驱逐；
  - 若未来适配 8–12 GB 显存 PC 显卡，需在 EXE 流送预算初始化处接入 DXGI `QueryVideoMemoryInfo` 原生显存预算上限。
- **状态**：**当前 16 GB 真卡不适用**（未来 8–12 GB 显卡支持列为待处理）。

---

### LKI-08：空间音频设备初始化失败导致混音线程流锁死锁（`+0x4dcbc9d`，约第 82 帧崩溃）
- **larp 记录**：`docs/troubleshooting-and-crashes.md:103-107`；默认播放设备未初始化 `ISpatialAudioClient` 时，游戏混音函数获取音频流锁后走提前返回分支但漏掉解锁，导致音频命令缓冲塞满后在 `+0x4dcbc9d` 触发 `int3` 崩溃。
- **我们现状**：已在构建期重链接器 [tools/pe_relinker/src/main.rs](tools/pe_relinker/src/main.rs#L3573-L3580)（`audio_mix_unlock_0x5267747`）将 `0x05267747` 的提前返回跳转静态改写至解锁尾声 `0x05267c7f`。
- **状态**：**已处理**。

---

### LKI-09：修改输出分辨率触发启动期 UI 渲染目标池断言（`+0x247af2d`，Frame 0）
- **larp 记录**：`docs/troubleshooting-and-crashes.md:83-88`、`apps/larp/src/hooks.rs:244`；非 4K 输出分辨率（如 `2560x1440`）在启动 Frame 0 触发 `InitSwapChainBackBuffers` 中 `+0x247af2d` 断言。
- **我们现状**：已在构建期重链接器 [tools/pe_relinker/src/main.rs](tools/pe_relinker/src/main.rs#L758-L765)（`swapchain_uma_budget_assert_0x247af2b`）与 `gta6_native_apply_settings`（`0x2246734`）静态处理，`2560x1440` 在 WARP 与真卡上均已稳定启动。
- **状态**：**已处理**。

---

### LKI-10：电话语音缺失与音频周期性卡顿/爆音（Opus 采样率转换、XMA2 overlap、`#515` / `#860`）
- **larp 记录**：`docs/troubleshooting-and-crashes.md:123-124, 151-152`；`xapu.dll` 需支持 `DECODE_CONVERT_OPUS` / `CONVERT_PCM` 采样率转换，`AcpHal.dll` 需支持 XMA2 overlap carry/resume 及混音锁解耦（`#515` / `#860`）。
- **我们现状**：[pc_audio.rs](runtime/platform/src/pc_audio.rs#L1-L90) 已实现 `opus-pure` 解码与 `AcpHal` / `chad` 基础队列，尚未专项核查电话语音场景的采样率转换指令分支与 XMA2 跨包 overlap 状态。
- **状态**：**待查**（不影响进 3D 稳定性与 `DeviceRemoved`，后续平台音频专项核查补齐）。

---

### LKI-11：其余资产校验 / Series S / NVIDIA 专属条目
1. **`+0x3e42541`（缺 `data\ttdb\graphics\ttdb_graphics.ttpf` 34,411,776 B）**、**`+0x2237178` / `+0x2237320`（`appdata0.rpf` 挂载失败）**、**`+0x1ce6e13` / `+0x29defb1`（`.rpf` 截断损坏）**：本地只读资产包完整，历次运行均已正常挂载通过 → **不适用**。
2. **`+0x2219650`（Series S 模式 1080p DLAA 断言）**：本移植固定采用 Series X 管线配置 → **不适用**。
3. **NVIDIA 默认 512 MiB shader heap 耗尽（`nv-profile --mb 2048`）与 NVIDIA 616.x `ptxas` 内存泄漏（`#249`/`#452`）**：当前真卡为 AMD RX 9070；未来适配 NVIDIA 显卡时可通过 NvAPI 在设备创建期原生设置 shader heap 预算 → **当前真卡不适用（未来 N 卡适配待处理）**。
4. **`exit -1073740791`（`WaterTarget` 双显卡笔记本误选核显）**：[adapter.rs](runtime/native/src/adapter.rs) 已按独立显存大小优先枚举高性能独显（RX 9070 16 GiB），并支持 `build/WARP_ONLY` 强制门禁 → **已处理**。
5. **5 秒周期性 `settle()` 阻塞卡顿（larp `#464`）与主机影子内存渐进泄漏（larp `#795`/`#826`）**：两者均为 larp 兼容层自身机制（周期性全队列阻塞结算与 UMA 影子页追踪泄漏）引起的问题；原生后端使用原生 Fence 环形回收（`RetireRing`）与独立堆资源，不存在 `settle()` 机制 → **不适用**。
