# RAGE (`sga`) 图形平台层完整反汇编盘点与桥 Bug 语义映射

> **分析对象**：`<xbox-1.0.2.1-original-dir>\game_scarlett_master.exe.bak`（PE32+，`ImageBase=0x140000000`，`.text` 99.2 MB，`.pdata` 共 299,257 个函数）
> **分析方式**：纯静态反汇编（`pefile` + `capstone`），未修改代码，未运行游戏。
> **核心结论**：RAGE 的图形平台层（`sga`）高度内聚——全二进制 299,257 个函数中，访问 D3D12 Device 全局变量的仅 **60 个**，创建 D3D12 资源的仅 **5 个**，包含 `d3d12_xs.h` 内联命令列表快速路径（inline PM4/token）的仅 **9 个**（且全部位于 `sga::GraphicsContext` / `sga::ComputeContext`，未因 LTCG 内联扩散到玩法或高层渲染 Pass）。

---

## 0. 全局静态边界总览

| 维度 | 静态扫描范围 | 命中函数数 | 关键发现 |
|---|---|---:|---|
| D3D12 Device 全局变量（`0x75defe8..0x75df048`, `0x8759d00`） | 全 `.text` | **60** | 全部位于 `sga` 与 1 个 FFX 包装函数（`0x28ef1d0`） |
| D3D12 资源创建（`CreatePlacedResourceX` / `CreateCommittedResource*`） | 全 `.text` | **5** | `sga::Buffer::Init`、`sga::Image::Init`、`EnsureD3DResource`、`BIG0`、`QueryHeap` |
| `d3d12_xs.h` 内联命令列表快速路径（`[cl+0x18]` vs `[cl+0x28/0x30]`） | 全 `.text` | **9** | **全部**在 `sga::GraphicsContext` / `ComputeContext` 内，无 LTCG 泄漏 |
| `EnhancedBarrier`（`ID3D12GraphicsCommandList::Barrier`, `+0x490`） | 全 `.text` | **2** | 仅 `0x000320e0`（Graphics）与 `0x04da61b0`（Compute），其余 23 处为无关类虚表碰撞 |
| `sga` 命令列表录制函数（直接访问 `+0x127c8` / `+0x12348` / `sga::CommandList+0x48`） | 全 `.text` | **~37** | 含全部 Draw/Dispatch/ExecuteIndirect/Copy/Clear/Barrier/Sync/BVH/FFX 入口 |
| `sga_Pool1_Base` (`0x9e1dac0`) / `sga_Pool2_Base` (`0x9e1dad0`) 引用 | 全 `.text` | **41** | 集中于虚拟内存池、资源创建、PlacedSRV、`Map` 与内存回收 |
| Xbox `clwb` 缓存行刷出函数 | 全 `.text` | **3** (+ `0x4ecc830`) | 共 61 个静态调用点（`0x4e4b670`×29、`0x50f75c0`×31、`0x532f140`×1）+ 描述符创建后刷出 `0x4ecc830` |

> **调用次数统计口径**：下表中 `E8` 为直接 `call rel32` 次数，`E9/Thunk` 为经 MSVC `this`-adjuster 或尾调用跳转进入的外部调用总计，`Ptr` 为 `.rdata`/`.data` 虚表或函数指针引用次数。

---

## 1. 子系统一：设备初始化、管线状态与关闭

### 1.1 设备与核心对象初始化 / 关闭

| RVA 地址（含入口 Thunk） | 静态调用次数 (`E8` / `E9` / `Ptr`) | 职责与反汇编事实 | 依赖的 UMA / Xbox 语义假设 | 静态替换评估 |
|---|---:|---|---|---|
| `0x02478440` | `E8=1` | **`sga::Device::Init`**（4674 B）：调用 `D3D12XboxCreateDevice`，查 `GetCustomHeapProperties`×3，创建 Direct Queue（`0x8759ff8` → `0x75e0e98`）、4 条 Async Compute/Copy Queue（`0x75e7038..0x75e7050` 经 `CreateCommandQueueX` slot 48 → `0x68929d8..0x68929f0`）、5 个 `CommandSignature`（`0x75e75d8..0x75e75f8`）、全部描述符堆（`0x75e7360..0x75e7498`）、Null 描述符（`0x75e7540..0x75e75c8`）、`BIG0`（`0x5c5ff00`）、`XboxBvhBuilder` 与帧节奏（`0x247ab10`） | `D3D12XboxCreateDevice`；`GetCustomHeapProperties` Xbox sret/this 反转 ABI；`CreateCommandQueueX`；Placement 描述符堆；`BIG0` 单资源 UMA 布局 | **可直接整函数替换** |
| `0x0248b570` (`th: 0x2497a90`) | `E8=0 / E9=1` | **`sga::Device::Shutdown`**（2262 B）：先调用 `0x5eb2a00` 等待所有队列，依次释放描述符堆、`BIG0`（`0x2473090`）、命令队列、Device | 同上（销毁 `BIG0` 物理页映射与 Xbox 队列） | **可直接整函数替换** |
| `0x02474500` | `E8=1` | 设备扩展属性查询（vtable `+0x190`, `+0x420`） | Xbox `ID3D12DeviceX` 私有扩展槽位 | **可直接整函数替换** |
| `0x02474630` | `E8=0` | 设备扩展查询（vtable `+0x3b8`） | Xbox `ID3D12DeviceX` 私有扩展槽位 | **可直接整函数替换** |
| `0x024774c0` | `E8=0` | `ID3D12Device` 命令列表/扩展能力初始化（`+0x1c8`） | Xbox 扩展槽位 | **可直接整函数替换** |
| `0x02481ca0` | `E8=1` | 渲染目标/DSV 辅助设备初始化（`GetNodeCount` + `CreateDSV`） | DSV 格式可能含 `D16_UNORM_S8` | **可直接整函数替换** |
| `0x02481aa0` | `E8=1` (from `0x19f48e0`) | **QueryHeap + 回读解析缓冲创建**：`CreateQueryHeap` + `GetCopyableFootprints` + `CreateCommittedResource` | `CommittedResource` 用 Xbox 自定义堆属性（CPU 可读 GPU 可写） | **可直接整函数替换**（改用原生 `READBACK` 堆） |
| `0x017f6ba0` / `0x01f75d10` | `E8=1` / `E8=1` | 命令分配器池初始化（`CreateCommandAllocator`） | 标准 D3D12 语义（仅受 Xbox Device 指针耦合） | **可直接整函数替换** |

### 1.2 根签名、PSO 与格式查询

| RVA 地址 | 静态调用次数 | 职责与反汇编事实 | 依赖的 UMA / Xbox 语义假设 | 静态替换评估 |
|---|---:|---|---|---|
| `0x0247fc40` | `E8=2` (from `0xf9f650`) | **空/默认根签名序列化与创建**：调用 `D3D12SerializeVersionedRootSignature` + `0xfa09f0` | 依赖 Xbox 版本化根签名标志 `0x80` | **可直接整函数替换**（对接离线 `shaders.dxil.pak` SM 6.6 根签名） |
| `0x055ac630` | `E8=1` | **动态根签名构建**：解析 RAGE 内部根参数表并调用 `D3D12SerializeVersionedRootSignature` | Xbox 根签名槽位布局与内联 32-bit 常量/Root SRV 语义 | **可直接整函数替换**（配合 `shader_compiler` 离线布局） |
| `0x00fa09f0` | `E8=4` | **`CreateRootSignature` 包装**：调用 `Device->CreateRootSignature` (`+0x80`) | Xbox 根签名对象 | **可直接整函数替换** |
| `0x02479760` | `E8=2` (`0xb5a5d0`, `0x2479f10`) | **Graphics / Mesh Stream PSO 创建**：组装流式 PSO 描述并调 `CreatePipelineState` (`+0x2b0` `CreateStreamPSO`) | 传入 Xbox GFX10 着色器字节码、Xbox `D16_UNORM_S8` DSV 格式、Xbox `RECT_LIST` (`19`) 拓扑 | **可直接整函数替换**（读离线 `shaders.dxil.pak` + `ID3D12PipelineLibrary1`） |
| `0x0247fd30` | `E8=2` (`0xf9f650`, `0x247fd00`) | **Compute PSO 创建**：查缓存 `0x2480050` 后调 `CreateComputePipelineState` (`+0x1f0`) | 传入 Xbox GFX10 CS 字节码 | **可直接整函数替换**（读离线 `shaders.dxil.pak`） |
| `0x024801b0` / `0x02479f40` / `0x02480050` | `E8=1` / `1` / `1` | PSO 管线库（PipelineLibrary）加载/查询与流子对象解析 | Xbox 管线缓存格式 | **可直接整函数替换**（改用 PC 原生 `ID3D12PipelineLibrary1`） |
| `0x00343e80` / `0x00abfae0` / `0x01a0dc40` | `E8=0` / `0` / `1` | `GetResourceAllocationInfo` / `GetResourceAllocationInfo2` 包装 | **Xbox ABI 反转**：`RCX=sret`, `RDX=this`；并计算 Xbox 平铺布局大小 | **可直接整函数替换**（改用标准 PC `GetResourceAllocationInfo`） |

---

## 2. 子系统二：缓冲与纹理的创建、映射与销毁

> **关键发现**：全二进制创建 D3D12 缓冲/纹理的入口只有 **4 个**（除 `BIG0` 与 `QueryHeap` 之外，几乎所有游戏缓冲与纹理全部汇聚到 `0x0006dc20` 和 `0x0193de10`）。

### 2.1 `sga::Buffer` 与 `sga::Image` 关键内存布局（已反汇编确认）

- **`sga::Buffer`**（`0x0006dc20`、`0x01b78860`、`0x05121690`）：
  - `+0x08` (`u32`)：元素个数 `count`
  - `+0x0c` (`u16`)：`stride`（低 12 位 `& 0xfff`）
  - `+0x0e` (`u16`)：绑定/用途标志（CBV / SRV / UAV / VB / IB / Indirect 等）
  - `+0x10` (`u16`)：内存池与所有权标志（`bits[1:0]` = 堆类别：`<=1` 走 GPU 堆 `0x221ad20`，`>1` 走引擎堆 `0x24746d0`；`bit 2 (0x4)` = 对象拥有底层分配；`bit 6 (0x40)` = CPU 映射/属性位）
  - `+0x14` (`u32`)：子偏移（用于流送/子分配缓冲）
  - `+0x18` (`u64`)：CPU/Pool 虚拟地址指针（非 `sga` 代码直接解引用读写！）
  - `+0x20` (`ID3D12Resource*`)：底层 D3D12 资源指针
  - `+0x30` (`u64`)：延迟追踪链表头节点指针
  - `+0x38` (`u64`)：GPU VA（当 `+0x20 == NULL` 时由 `0x5121690` 使用）
- **`sga::Image`**（`0x0193de10`、`0x056f7fc0`、`0x0047c8a0`、`0x04fb0380`、`0x04fb0460`）：
  - `+0x0e` (`u16`)：资源绑定标志（`0x40` = 稀疏/保留虚拟内存页纹理）
  - `+0x10` (`u16`)：内存标志（`bits[1:0]` 堆类别，`bit 2` 拥有底层内存，`bit 6` 属性）
  - `+0x14` (`u32`)：大小/偏移元数据
  - `+0x18` (`u64`)：CPU/GPU 虚拟地址指针
  - `+0x20` (`ID3D12Resource*`)：底层 D3D12 资源指针
  - `+0x30` (`u64`)：追踪链表头
  - `+0x38`：纹理描述符（宽/高/格式/Mip/Array）
  - `+0x44` (`u8`)：`bit 3 (0x08)` = `ALLOW_DISPLAY`（SwapChain 显示表面）；`bit 6 (0x40)` = 外部别名视图
  - `+0x45` (`u8`)：`bit 2 (0x04)` = 独立 `XMemVirtualAlloc` 保留纹理
  - `+0x46` (`u16`)：原子引用计数（`lock xadd` in `0x4fb0380`）

### 2.2 缓冲与纹理函数清单

| RVA 地址（含入口 Thunk） | 静态调用次数 | 职责与反汇编事实 | 依赖的 UMA / Xbox 语义假设 | 静态替换评估 |
|---|---:|---|---|---|
| `0x0006dc20` (`th: 0x4ec54f0`) | `E8=7`（经 thunk） | **`sga::Buffer::Init`**（574 B）：调 `0x2474690` 分配内存，若有初始数据则 `memcpy` (`0x5f40560`)，内联把 Pool 1 地址转 Pool 2，调 `CreatePlacedResourceX` (`+0x428`) → `[rcx+0x20]`，若为 CBV 则调 `CreateConstantBufferView` (`+0x88`) | **强 UMA**：认为 `0x2474690` 返回的 CPU 指针直接是 GPU 物理内存，CPU 初始化 `memcpy` 及**后续帧的就地写**无需上传，Pool1→Pool2 仅加常量偏移 | **可直接整函数替换**（按 `+0x0e`/`+0x10` 决定建在 `GPU_UPLOAD`/`DEFAULT`/`READBACK`） |
| `0x0193de10` | `E8=3` (`0x325090`, `0x34beb0`, `0x131a270`) | **`sga::Image::Init`**（1481 B）：调 `XGSuggestSwizzleMode` (`0x4ecc940`)、`GetResourceAllocationInfo/2`、`0x2474690`（或 `+0x45&4` 走 `XMemVirtualAlloc`）、`XGCreateTextureComputer` (`0x16f7100`)，然后走 `CreatePlacedResourceX` (`+0x428`) 或 `CreateCommittedResource3` (`+0x3f8`，当 `+0x44&8` 显示表面) | **强 UMA + Xbox 平铺**：假设纹理在 UMA 中按 Xbox 硬件 Swizzle 排布，且 CPU/DStorage 可直接向该 VA 写入；`D16_UNORM_S8` 格式；`ALLOW_DISPLAY` 走 `CreateCommittedResource3` | **可直接整函数替换**（`DEFAULT` 原生纹理 + 离线线性烘焙资产上传 + 显示表面直连 SwapChain） |
| `0x056f7fc0` (`caller: 0x56f7f50`) | `E8=1` (from `0x25e4b00`) | **`sga::Image::EnsureD3DResource`**（139 B）：当 `[rcx+0x20]==0` 时惰性调用 `CreatePlacedResourceX` (`+0x428`) 补建 `ID3D12Resource*` | UMA：假设底层物理内存早已就绪，随时可在同一 GPU VA 上补包 D3D 资源 | **可直接整函数替换** |
| `0x05121690` | `E8=21` | **`sga::Buffer::Map`**（739 B）：若 `[r10+0x20]` 非空则调 `ID3D12Resource::Map` (`+0x40`)；若为空则直接把 `[r10+0x38]` 从 Pool 2 转回 Pool 1 CPU 指针返回 | **强 UMA**：允许对 GPU 写的缓冲直接 `Map` 或按 Pool2→Pool1 偏移直接读回，且不区分只读回读与 CPU 写 | **可直接整函数替换**（按资源堆类别返回持久映射指针或触发 `READBACK` 镜像） |
| `0x01b78860` (`th: 0x291ffd0`) | `E8=1040+1` | **`sga::Buffer::Release`**（103 B）：检查所有权与追踪链表 `[0x75eaea8]`，若需延迟/解链则转 `0x2473240`，否则调 `0x1b788d0` + `0x6b9a90` | 依赖 `sga` 延迟追踪链表与 Pool 指针回收 | **可直接整函数替换** |
| `0x01b788d0` / `0x02473240` | `E8=9` / `E9=1` | **`sga::Buffer` 视图/链表清理**：从 `[0x75eaea8]` 摘链，调 `0x108670` → `0x4fb0580` 归还描述符槽位 | 描述符无锁空闲链表按 Xbox 句柄编码 | **可直接整函数替换** |
| `0x0047c8a0` / `0x0047c920` / `0x0047c950` | `E8=53` / `5` / `1` | **`sga::Image::Release`（外层视图）**：归还 RTV/DSV 描述符槽（`0x75e7520`），递减引用 `0x4fb0380`，回收视图结构 `0x6b9a90` | 同上 | **可直接整函数替换** |
| `0x04fb0380` / `0x04fb03f0` | `E8=152` / `1` | **`sga::Image` 引用计数归零销毁**：`lock xadd [rcx+0x46], -1`，归零后调 `0x4fb0460` 释放 GPU 资源与内存，再调 `0x4fb03f0` 释放对象 | 支持延迟释放队列 `0x56a6940` | **可直接整函数替换** |
| `0x04fb0460` / `0x04fb0540` | `E8=5` / `3` | **`sga::Image::FreeResourceAndMemory`**：收集 `[rsi+0x20]` (`ID3D12Resource*`) 与底层 VA，送入 `0x4fb0540` → `0x108660` (`e8=24`，GPU 延迟释放 COM) + `0x1086b0`（释放内存池 / 稀疏页 `VirtualFree`） | **重要**：`0x108660` 本身就是 RAGE 的延迟 GPU 资源销毁入口！ | **可直接整函数替换**（接入原生 Fence 延迟销毁环） |
| `0x02476a30` / `0x0248bf00` / `0x0248c010` | `E8=1` / `1` / `1` | 各类管线/描述符/着色器缓存表在 Shutdown 时的批量 `IUnknown::Release` (`+0x10`) | 仅释放 COM 指针 | **可直接整函数替换** |

---

## 3. 子系统三：内存池、分配器、`BIG0`、`STATIC_BUF` 与缓存一致性

### 3.1 虚拟内存双别名池（Pool 1 / Pool 2）与物理页池（PagePool）

| RVA 地址 | 静态调用次数 | 职责与反汇编事实 | 依赖的 UMA / Xbox 语义假设 | 静态替换评估 |
|---|---:|---|---|---|
| `0x01e1cf60` (`th: 0x5c356e0`) | `E9=1` | **虚拟内存空间初始化**：调 `D3D12ConfigureVirtualMemoryX` + `XMemVirtualAlloc`×6，保留两段等大（4 GiB / 6 GiB）的虚拟地址别名：`[0x71bf970]`→`[0x9e1dac0]`（Pool 1 CPU WB 别名）与 `[0x71bf978]`→`[0x9e1dad0]`（Pool 2 GPU WC/一致别名），大小存于 `[0x9e1dac8]` | **核心 UMA 假设**：同一批物理内存页通过两个 VA 视图分别以 WB（CPU）和 WC/GPU（GPU）映射，地址转换仅为 `va - Pool1 + Pool2` | **可静态替换**（原生 PC 不需要双别名；设 `Pool1=Pool2=0, Size=0` 可使残余内联转换分支自动短路） |
| `0x01e6c110` (`th: 0x5c4ceb0`) | `E8=1` | **物理页池初始化**：`XMemAllocatePhysicalPages` 分配 64 KiB 物理页池 → `[0x71bfaa8]`，调 `RegisterPagePoolX` (slot 74)，创建专用 VM 映射队列 (`CreateCommandQueue`) | **纯 Xbox 机制**：物理页池 + 稀疏页映射队列 | **可直接整函数替换**（原生 PC 稀疏纹理改用 `CreateReservedResource` + `ID3D12Heap`） |
| `0x00f2c470` | `E8=0` (由流送线程/虚表调用) | **`UpdateVirtualMemoryMappingsX` 稀疏纹理页提交**（2216 B）：从 `[0x71bfaa8]` 物理页池分配 64 KiB 页并调 `Queue->UpdateVirtualMemoryMappingsX` (`+0xf8`) 映射到 Pool 2 稀疏纹理区域 | **强 Xbox 稀疏内存模型**：假设物理页可同时用 `XMemMapPhysicalPagesScatter` 供 CPU/DStorage 写、并直接映射进 GPU 纹理 VA | **需整子系统原生替换**（改用原生 `ID3D12CommandQueue::UpdateTileMappings` + 离线线性 `.ttpf`/`rpf_textures_pc.pak` `CopyTextureRegion`） |

### 3.2 `BIG0` 及其 5 个子池（核心痛点）

`0x05c5ff00` → `0x01e86440` 一次性申请 174 MiB 物理页并用 `VirtualFree(MEM_PRESERVE_PLACEHOLDER)` 拆成 5 个连续子区，赋予不同 Xbox 缓存属性，却把其中 3 个子区包进**同一个 `CreatePlacedResourceX` (`[0x75df0e8]`)**：

| `BIG0` 子区 | 全局指针 / 大小 | Xbox 缓存属性 | 实际用途 | 依赖的 UMA 假设 | 原生 PC 堆拆分目标 |
|---|---|---|---|---|---|
| **Sub-0a / 0b** | `[0x75df188]`, 大小 `[0x75df190]` | `0x1004` / `0x1404` | Shader-visible 描述符堆 0 & 1 的物理后备 | 描述符堆建在游戏自管物理 VA 上，允许 CPU `vmovups` 32B 直写 | **拆出**：原生 `ID3D12DescriptorHeap`（不再占用 `BIG0`） |
| **BIG0 R0** | `[0x75df138]`/`[0x75df140]`, 大小 `[0x75df168]`；环管理 `[0x75df1b8]` | `0x8404` (WC) | 每帧瞬态动态环（三缓冲）：动态 CBV、`t1` 绑定表、动态 VB/IB、临时 SRV | CPU 写完后 GPU 同帧直接读，无显式上传；按 `ptr - [0x75df1b8]` 算偏移 | **独立资源 1**：原生 `D3D12_HEAP_TYPE_GPU_UPLOAD`（或 `UPLOAD`）持久映射缓冲 |
| **BIG0 R1** | `[0x75df148]`, 大小 `[0x75df170]` | `0x2404` | GPU/混合暂存区 | 与 R0/R2 共享同一 `ID3D12Resource` 与单 VA 空间 | **独立资源 2**：按实际读写方拆为原生 `DEFAULT`（含 UAV） |
| **BIG0 R2** | `[0x75df150]`, 大小 `[0x75df178]` | `0x2004` | GPU UAV 写入的 `ExecuteIndirect` 参数与 `cs_211` 剔除缓冲（双缓冲） | 与 R0 共享同一 `ID3D12Resource`，导致 PC 桥在异步 CopyQueue 写 R0 时产生跨队列 WAR/WAW 撕裂 | **独立资源 3**：原生 `D3D12_HEAP_TYPE_DEFAULT + ALLOW_UNORDERED_ACCESS`（彻底隔离于 CPU 写！） |

| RVA 地址 | 静态调用次数 | 职责与反汇编事实 | 依赖的 UMA / Xbox 语义假设 | 静态替换评估 |
|---|---:|---|---|---|
| `0x05c5ff00` → `0x01e86440` | `E8=1` → `E8=1` | **`BIG0` 初始化**：分 5 区并调用 1 次 `CreatePlacedResourceX` | 5 子区合为 1 个 UMA 资源 | **可直接整函数替换**（拆为 3 个原生资源 + 原生描述符堆） |
| `0x0247ac20` | `E8=1` (from `0x2478440`) | **`BIG0` 瞬态环分配器初始化**：按块大小 `[0x75df1cc]` 初始化 `0x58` 字节环节点链表 `[0x75df1c0]` | 以 `[0x75df1b8]` 为统一线性 CPU/GPU VA 基址 | **可直接整函数替换**（基址指向原生 `BIG0_R0` 持久映射 CPU 指针） |
| `0x04d9f3e0` / `0x04d9f400` / `0x04d9f420` | `E8=8` / `4` / `5` | **Graphics 上下文 `BIG0` R0 瞬态分配与计数**：从 R0 切块并递增节点引用 `[node+0x20]` | 返回的指针同时被 CPU `memcpy` 与 GPU 读取 | **保留环逻辑或轻替换**（因 `BIG0_R0` 为持久映射 `GPU_UPLOAD`，CPU 写直接生效，GPU 用 `r0_gpu_va + (ptr - r0_cpu_base)`！） |
| `0x04e32420` / `0x04e32440` | `E8=5` / `4` | **Compute 上下文 `BIG0` R0 瞬态分配** | 同上 | **同上** |
| `0x0248d6d0` / `0x0248d780` | `E8=1` / `1` | 动态 CBV 分配 + 回调填充 + `0x4da8e70` 建 CBV（计算 `offset = ptr - [0x75df1b8]`） | 依赖 `BIG0` 线性偏移即 GPU VA 偏移 | **可直接整函数替换** |
| `0x02472e80` | `E8=1` (from `0x1086b0`) | 判断指针是否属于 `BIG0` 环并归还给上下文（`0x4da9f50`） | 依赖 `[0x75df1b8 .. +0x75df1d0]` 范围判断 | **与 `0x247ac20` 保持兼容即可** |
| `0x02473090` / `0x024731c0` / `0x02481c30` | `E8=2` / `1` / `1` | **`BIG0` 销毁**：`XMemMapPhysicalPages(0)` + `XMemFreePhysicalPages` + `VirtualFree` + 释放 `[0x75df0e8]` | Xbox 物理页解映射 | **可直接整函数替换**（直接释放 3 个原生 `ID3D12Resource`） |

### 3.3 `STATIC_BUF` 引擎堆分配器、`clwb` 与 41 个 Pool1/Pool2 转换点

| RVA 地址 | 静态调用次数 | 职责与反汇编事实 | 依赖的 UMA / Xbox 语义假设 | 静态替换评估 |
|---|---:|---|---|---|
| `0x02474690` | `E8=3` (`0x6dc20`, `0x193de10`×2) | **`sga::AllocMemory`**：按 `dl = mem_flags & 3` 分流：`dl <= 1` → `0x221ad20`（GPU 堆 `0x4fc99c0(0,2)`）；`dl > 1` → `0x24746d0`（通用引擎堆 `0x4fc99c0(0,0)`，即 **`STATIC_BUF` 来源**！） | **UMA 核心根源**：所有 `sga::Buffer` / `sga::Image` 把内存分配交给 CPU 堆分配器，认为分配出的任意 RAM 地址都可直接被 GPU 读/写 | **可直接整函数替换**（改为原生 D3D12 `ID3D12Heap` / `GPU_UPLOAD` / `DEFAULT` 子分配器！） |
| `0x0221ad20` / `0x024746d0` | `E8=2` / `2` | 分别取 `[0xaad45b0]` 分配器表 `(0,2)`（GPU 堆）与 `(0,0)`（通用堆）并调 `0x4fac3c0` (`e8=278`) | 同上（注意 `0x24746d0` 另有 2 处调用位于 `0xbfb0b0`） | **随 `0x2474690` 与资源创建整块替换** |
| `0x04e4b670` / `0x050f75c0` / `0x0532f140` | `E8=29` / `31` / `1` | **全部 3 个 Xbox `clwb` 缓存行刷出函数**：`0x4e4b670(ptr, size)` 刷出指定范围；`0x50f75c0(list)` 仅当 `Pool1==Pool2` 时刷出列表；`0x532f140` 刷出 3 个视频/纹理平面（Bink） | Xbox 非一致 WB→GPU 缓存刷出；在 PC 原生 `GPU_UPLOAD` (ReBAR) 下，CPU 写直达显存无需 `clwb`；若存在极少数 `DEFAULT` 缓冲被 CPU 修改，则这 61 个点恰好提供了精确脏范围 | **已可静态改写**（`GPU_UPLOAD` 路径直接 `ret`；仅对显式声明的 `DEFAULT` 回写目标走精确 `CopyBufferRegion`） |
| `0x04ecc8f0` / `0x04fd2940` / `0x04fd2980` | `E8=9` / `17` / `1` | Pool 1 ↔ Pool 2 GPU VA 转换辅助函数（调用 `GetGPUVirtualAddress` `+0x58` 或加减 `Pool2 - Pool1`） | UMA 别名 VA 偏移 | **可直接整函数替换**（直接读原生 `sga::Buffer` / `Image` 中存储的真实 PC GPU VA） |
| 其余 38 个引用 `0x9e1dac0`/`0x9e1dad0` 的函数 | 分布于 `sga` 与流送/内存回收（如 `0xbc0e0`×211、`0x4f80240`×12、`0x5121690`×21、`0x4d9dce0` 等） | 绝大部分做 `if (va in [Pool1..Pool1+Size]) va = va - Pool1 + Pool2` 内联判断（见第 5 节边界分析） | UMA 双别名判断 | **当 `Pool1=Pool2=0, Size=0` 时，纯判断分支自动恒假短路；`sga` 内核心函数整函数替换** |

---

## 4. 子系统四：描述符堆、视图创建与拷贝

| RVA 地址（含入口 Thunk） | 静态调用次数 | 职责与反汇编事实 | 依赖的 UMA / Xbox 语义假设 | 静态替换评估 |
|---|---:|---|---|---|
| `0x01c744f0` / `0x01cf3280` / `0x01f75f60` | `E8=1` / `2` / `1` | **描述符堆创建**（RTV/DSV/CPU-CBV/CPU-Sampler/Shader-Visible Ring）：调 `CreateDescriptorHeap` (`+0x70`) 与 `GetDescriptorHandleIncrementSize` (`+0x78`) | **Xbox ABI 差异**：`CreateDescriptorHeap` 在 Desc 后附带 16B `XboxDescriptorPlacement{addr, size}`，且 `GetCPU/GPUDescriptorHandleForHeapStart` 直接在 `RAX` 返回 `u64`（而非 sret 指针） | **可直接整函数替换**（直接建原生 `ID3D12DescriptorHeap`） |
| `0x00164ee0` / `0x016475f0` / `0x012b9800` | `E8=12` / `9` / `1` | **`CreateSRV` / `CreateUAV` / `CreateSamplerX`** 包装，结束后尾调 `0x4ecc830` | `CreateSamplerX` 为 Xbox 扩展槽 `+0x1e8`；尾调 `0x4ecc830` 做 `clwb` | **可直接整函数替换** |
| `0x00cc2960` / `0x014a6940` | `E8=3` / `3` | **`CreateRTV` / `CreateDSV`** 包装（`+0xa0` / `+0xa8`） | `D16_UNORM_S8` 需映射到 PC 原生深度格式 | **可直接整函数替换** |
| `0x04ecc800` | `E8=6` | **`CreatePlacedShaderResourceViewX` 统一包装**（`+0x230`），尾调 `0x4ecc830` | **核心 Xbox 扩展**：不传 `ID3D12Resource*`，仅传 `D3D12_RESOURCE_DESC + GPU VA` 就地造 SRV | **可直接整函数替换**（从原生 `sga::Buffer`/`Image` 取得真实 `ID3D12Resource*` 调原生 `CreateSRV`） |
| `0x04d9dce0` / `0x04e32500` | `E8=1` (`0x4e51a90`) / `E8=1` (`0x4e32330`) | **Graphics / Compute 瞬态原始 VA `CreatePlacedSRV_X`**：在上下文槽位上对给定 `(va, byteSize, stride, fmt)` 建 SRV（含 Pool1→Pool2 转换） | **强 UMA（边界点！）**：调用方传入任意 GPU/CPU VA，若该 VA 来自通用引擎堆而非 `BIG0`/`sga::Buffer` 则是 `STATIC_BUF` 源头 | **可直接整函数替换**（若是 `BIG0`/`sga` 资源直取原生 `ID3D12Resource*`；若为瞬态 CPU RAM 则内联拷贝入本帧 `UPLOAD` 环） |
| `0x04d9f200` (`th: 0x4d9f1f0`) / `0x04eecb40` (`th: 0x4eecb20`) | `E8=2` / `1` | **瞬态内联缓冲 SRV**（由 `0x4d9efd0`/`0x4eec8e0` 惰性触发）：从 `BIG0` R0 分配 (`0x4d9f3e0`/`0x4e32420`) + `memcpy` + `CreatePlacedSRV_X` | 在 `BIG0` R0 上建 Placed SRV | **可直接整函数替换**（直接在原生 `BIG0_R0` 上 `memcpy` + 原生 `CreateSRV`） |
| `0x04e31bb0` (`th: 0x4e31ba0`) | `E8=0` | 固定 `0x7fc` 字节 Placed SRV + `CopyDescriptorsSimple` | 同 `0x4d9dce0` | **可直接整函数替换** |
| `0x00a71de0` (`th: 0xa71dd0`) / `0x0511f160` (`th: 0x511f150`) | `E8=13` / `10` | **Graphics / Compute 瞬态 `CreatePlacedUAV_X`** (`+0x238`)：对原始 VA 建 Buffer UAV | 需目标资源在 `DEFAULT + ALLOW_UNORDERED_ACCESS` 堆 | **可直接整函数替换**（从原生 `sga::Buffer`/`BIG0_R2` 查真实 `ID3D12Resource*` + offset 建原生 UAV） |
| `0x04da8e70` / `0x04e6d0a0` / `0x04d9f510` (`th: 0x4d9f500`) / `0x04eeccb0` (`th: 0x4eecb30`) | `E8=3` / `3` / `2` / `1` | **内联 / 瞬态 CBV 创建**：检查 `[Device+0x18]`，未设时**直接往描述符内存写 16B RDNA2 硬件 Buffer Descriptor (`0x2403c00000000`)**，否则调 `CreateCBV` (`+0x88`) | **RDNA2 硬件描述符内联写入 + UMA VA**；`0x4d9f510`/`0x4eeccb0` 从 `BIG0` R0 切块 | **可直接整函数替换**（直接调原生 `ID3D12Device::CreateConstantBufferView`，绝不写硬件位域） |
| `0x04d9efc0` / `0x04eec8d0` | `E8=2` / `1` | **Graphics / Compute 绑定表打包拷贝**（原 `G6DESC` 桥源头）：循环用 `vmovups ymm` 拷贝 32B 原始描述符到 Shader-visible 环堆（`0x75e73b0`），空槽填 `[0x75e7540]` Null 描述符 | **核心 Xbox 假设**：假设 GPU 描述符是 CPU 可直读直拷的 32B 结构体 | **已在 `pe_relinker` 证明可 100% 整函数替换**（原生后端改为直调批量 `ID3D12Device::CopyDescriptors`） |
| `0x04fd2b50` (`th: 0x4fd2b30`) / `0x04fd2bf0` (`th: 0x4fd2b40`) / `0x04fd2c60` (`th: 0x4fd2be0`) / `0x0555eb70` | `E8=1` / `1` / `1` / `2` | 单槽描述符拷贝：检查 `[Device+0x18]`，为 0 时直接 `vmovups xmm`×2 拷 32B，否则调 `CopyDescriptorsSimple` (`+0xc0`) | 同上（内联 32B `vmovups` 描述符拷贝） | **可直接整函数替换**（直调原生 `CopyDescriptorsSimple`） |
| `0x04ecc830` | `E9=6` (31 calls) | 描述符创建后刷出：`edx==0` 执行 `clwb`；`edx!=0` 调 `CopyDescriptorsSimple` 拷到镜像堆 | Xbox 描述符缓存一致性 | **可直接整函数替换**（原生 CPU-staging 堆下 `edx==0` 为空操作） |

---

## 5. 子系统五：命令列表录制、屏障与绘制/计算分发

> **关键发现**：全二进制仅 **9 个函数** 含 `d3d12_xs.h` 内联命令列表快速路径（`cmp [cl+0x18], [cl+0x28/0x30]` 写入 `0x4002xxxx` 令牌），且**全部在 `sga` 内部**。整函数替换以下 ~37 个 `sga` 函数后，运行期可直接在 `[ctx+0x127c8]` / `[ctx+0x12348]` 存放真实 PC `ID3D12GraphicsCommandList7*`，**彻底消除 `XboxCommandList` 包装对象和所有内联 PM4**。

### 5.1 命令列表打开、复位与池管理

| RVA 地址 | 静态调用次数 | 职责与反汇编事实 | 依赖的 UMA / Xbox 语义假设 | 静态替换评估 |
|---|---:|---|---|---|
| `0x00188430` | `E8=51` | **`sga::GraphicsCommandList::LazyOpen`**：从池 `0x2474be0` 取 CL，绑定 Shader-Visible 描述符堆 (`[0x75e7360]`) 与 `BIG0` 环节点 (`[0x75df1b8/1c0]`)，写入 `[ctx+0x127c8]` | Xbox `ResetX`、Xbox Placement 描述符堆 | **可直接整函数替换**（直接存原生 `ID3D12GraphicsCommandList7*`） |
| `0x02474a90` | `E8=19` | **`sga::ComputeCommandList::LazyOpen`**：同上，用于 Async Compute 上下文，写入 `[ctx+0x12348]` | 同上 | **可直接整函数替换** |
| `0x02474be0` / `0x02474c50` | `E8=2` / `2` | 无锁 CAS 从 CL 池取出空闲 CL，调用 `0x2474cc0` 复位 | 依赖 `0x2474cc0` 的 `ResetX` | **可直接整函数替换**（保留池逻辑，复位改原生 `Reset`） |
| `0x02474cc0` | `E8=2` | **`CL::ResetX`**（40 B）：调 `cl->ResetX` (`+0x458`) | Xbox 扩展槽 `+0x458` | **可直接整函数替换**（调原生 `ID3D12GraphicsCommandList::Reset`） |

### 5.2 全部 9 个含内联 D3D12X 快速路径的核心录制函数

| RVA 地址（含入口 Thunk） | 静态调用次数 | 内联快速路径数 | 职责与反汇编事实 | 依赖的 UMA / Xbox 语义假设 | 静态替换评估 |
|---|---:|---:|---|---|---|
| `0x00032130` | `E8=13` | 5 | **`GfxCtx::FlushGraphicsRootArgs`**（1005 B）：从 `DescHeap_RingMgr` (`0x75e73b0`) 分配表槽、调用 `0x4d9efc0` 打包描述符、内联或 vtable 调用 `SetGfxRootDescTbl`/`RootSRV`/`RootUAV`/`Root32Consts` | 内联 `[cl+0x18]` PM4；Xbox 根参数索引；裸 `RootSRV` (`t2`) 无界访问风险 | **可直接整函数替换**（原生 `ID3D12GraphicsCommandList7` + SM 6.6 根签名 + 有界 `t2`） |
| `0x00032520` | `E8=12` | 6 | **`GfxCtx::FlushGraphicsPipelineState`**（6037 B）：刷新 PSO、RootSig、Topology（含 Xbox `17` RectList）、VB/IB（裸 GPU VA）、OMRT/DSV、Viewport/Scissor、BlendFactor、StencilRef、DepthBounds | 内联 `[cl+0x18]` PM4；Xbox 私有扩展槽 `+0x258`/`+0x3f0`/`+0x470`；RectList 拓扑；裸 Pool2 VB/IB VA | **可直接整函数替换**（原生 D3D12 状态设置 + RectList→TriangleList） |
| `0x0248c2a0` | `E8=3` | 6 | **`GfxCtx::FlushComputeState`**（1027 B）：Graphics 队列上的 Compute PSO/RootSig/RootArgs 刷新 | 内联 `[cl+0x18]` PM4；Xbox 根参数槽 | **可直接整函数替换** |
| `0x0248c6b0` | `E8=3` | 6 | **`CompCtx::FlushComputeState`**（935 B）：Async Compute 队列上的 Compute PSO/RootSig/RootArgs 刷新 | 同上 | **可直接整函数替换** |
| `0x00056a20` | `E8=352` | 1 | **`GfxCtx::Dispatch`**（373 B）：惰性开 CL、刷 Compute 状态 (`0x248c2a0`)、写内联 `0x4002c400/e800` Dispatch 包或调 `Dispatch` (`+0x70`) | 内联 PM4；**Xbox 允许 `ThreadGroupCountX > 65535`**（如 `cs_255`） | **可直接整函数替换**（原生 `Dispatch` + `X > 65535` 2D 折叠） |
| `0x0013e340` | `E8=12` | 1 | **`CompCtx::Dispatch`**（296 B）：Async Compute 版本 `Dispatch` | 同上 | **可直接整函数替换** |
| `0x000bfa70` (`th: 0x4f54050`, `0x517acc0`) | `E8=185` (58+127) | 2 | **`GfxCtx::DrawInstanced` / `DrawIndexedInstanced`**（1369 B） | 内联 PM4 | **可直接整函数替换** |
| `0x00274750` | `E8=18` | 1 | **`GfxCtx::DrawIndexedInstanced`（单实例变体）**（504 B）：刷状态 (`0x32520`/`0x32130`)、刷屏障 (`0x4e34010`)、内联 PM4 或调 `+0x68` | 内联 PM4 | **可直接整函数替换** |
| `0x0248ce00` | `E8=17` | 1 | **`GfxCtx::DrawIndexedInstanced`（多实例变体）**（509 B） | 内联 PM4 | **可直接整函数替换** |

### 5.3 其余命令列表录制函数（`ExecuteIndirect` / 屏障 / 拷贝 / 清除 / 查询 / BVH / FFX）

| RVA 地址（含入口 Thunk） | 静态调用次数 | 职责与反汇编事实 | 依赖的 UMA / Xbox 语义假设 | 静态替换评估 |
|---|---:|---|---|---|
| `0x0248ca90`, `0x0248cbe0`, `0x0248cd20`, `0x0248d000`, `0x0248d1b0`, `0x0248d350`, `0x0248d500`, `0x00094360`, `0x04e33e10`, `0x0555e800` | 共 `E8=166`（最高 `0x248ca90` ×111） | **全部 10 个 `ExecuteIndirect` 包装**（Draw/DrawIndexed/Dispatch/DispatchMesh Indirect）：其中 `0x248cbe0`/`0x248cd20`/`0x248d1b0`/`0x248d500`/`0x555e800` 引用 `BIG0_R0_BaseB` (`0x75df140`) 计算间接参数偏移 | 使用 Xbox `CommandSignature`（`0x75e75d8..0x75e75f8`）；`BIG0` R2 作为间接参数缓冲 | **可直接整函数替换**（原生 `ExecuteIndirect` + 原生 `CommandSignature` + `BIG0_R2` 资源） |
| `0x000320e0` (`caller: 0x4e34010`) & `0x04da61b0` (`caller: 0x4da6190`) | `E8=25` / `E8=6` | **全部 2 个 `EnhancedBarrier` 刷出点**：从 `[cl_wrap+0xa0]` 取出 `[cl_wrap+0x1b1a0]` 个屏障调 `cl->Barrier` (`+0x490`) | **Xbox 枚举差异**：`D3D12XBOX_BARRIER_LAYOUT` 比 PC 偏移 `+2`；`UNORDERED_ACCESS` 访问位为 `0x10`（非 PC 位）；含 `D16_UNORM_S8` 模板 UAV 状态 | **可直接整函数替换**（在入口处将 RAGE 内部屏障结构直接编码为 PC 原生 `D3D12_BARRIER_GROUP` 并调 `ID3D12GraphicsCommandList7::Barrier`） |
| `0x004f4210` (`th: 0x52dd400`) | `E8=77` | **统一资源拷贝中心**（2372 B）：调用 `CopyTextureRegionX` (`+0x2a8`)、`CopyBufferRegion` (`+0x78`)、`CopyResourceX` (`+0x2b0`)；部分路径从 `BIG0` R0 分配暂存 (`0x4d9f3e0`) | Xbox `*X` 拷贝方法；部分调用方假设纹理为 Xbox 平铺格式 | **可直接整函数替换**（全部改为原生 `CopyBufferRegion` / `CopyTextureRegion` / `CopyResource`） |
| `0x00979650` | `E8=5` | **`CL::CopyMemory` (`+0x1f0`)**：基于裸 GPU VA 的 GPU 内存拷贝 | **纯 Xbox 扩展**（无 `ID3D12Resource*`，仅 `(dst_va, src_va, size)`） | **可直接整函数替换**（解析两个原生资源的 `(ID3D12Resource*, offset)` 调 `CopyBufferRegion`） |
| `0x050a5eb0` | `E8=3` | **`ClearRTV` / `ClearDSV` / `Discard` (`+0x328`)**（2808 B） | Xbox `+0x328` 扩展清除/丢弃槽位 | **可直接整函数替换**（原生 `ClearRenderTargetView` / `ClearDepthStencilView` / `DiscardResource`） |
| `0x02484330` | `E8=2` | **`ResolveQueryData`**（314 B） | 回读目标需为原生 `READBACK` 缓冲 | **可直接整函数替换** |
| `0x00056f60`, `0x000570c0`, `0x00057130`, `0x000575f0`, `0x01560960`, `0x0248c140`, `0x0248c1b0`, `0x0248c230`, `0x04f55040`, `0x0555e640` | 各 `E8=1..4` | 小型上下文辅助录制（Predication `+0x3f8`/`+0x400`、VRS/ShadingRate `+0x418`、RT/Marker 刷新等） | 部分使用 Xbox 扩展槽 `+0x3f8`/`+0x400`/`+0x418` | **可直接整函数替换**（映射为标准 D3D12 `SetPredication` / `RSSetShadingRate` 等） |
| `0x00bd96a0` (`th: 0xbd9690`), `0x00ea6c60` (`th: 0x3b3c40`), `0x00fe4e50` (`th: 0x2a1ae0`), `0x02490110` (`th: 0x2490100`), `0x024908f0` (`th: 0x24908e0`), `0x02490a20` | 虚表/直接调用 | **全部 6 个 `XboxBvhBuilder` 光追加速结构构建/复制/重水合封装**（`ResourceBarrier` `+0xd0` + `CopyBufferRegion` + `XboxBvhBuilder.dll`） | **强硬件耦合（边界点！）**：原版用 `XboxBvhBuilder.dll` 生成 RDNA2 BVH4 节点供 `image_bvh64_intersect_ray` 读取 | **可整函数替换，需用户拍板方案 A（原生 DXR 1.1 + `RayQuery`）或方案 B**（见设计文档 §5） |
| `0x028ef1d0` / `0x028ef700` | `Ptr=1` / `Ptr=1` | **AMD FidelityFX / FSR 2 初始化与分发**（3850 B）：`0x28ef700` 刷屏障后取 `[r12+0x127c8]` 塞进 `FfxFsr2DispatchDescription` 调 `ffxDispatch` | 绑定 `amd_fidelityfx_loader_xbox.dll` ABI | **可直接整函数替换**（传入真实 PC `ID3D12GraphicsCommandList7*` 给原生 PC FidelityFX SDK） |

---

## 6. 子系统六：队列提交、帧同步与跨队列同步

| RVA 地址（含入口 Thunk） | 静态调用次数 | 职责与反汇编事实 | 依赖的 UMA / Xbox 语义假设 | 静态替换评估 |
|---|---:|---|---|---|
| `0x05a86180` | `E8=5` | **`sga::QueueWrapper::Init`**：初始化 1 条 Direct + 4 条 Async 队列包装（`+0x00` Queue、`+0x10` Fence 经 `0x1d0b2b0`、`+0x20/+0x30` Fence 计数、`+0x38` 256 槽 CL 环） | 标准队列 + Fence 模型（结构本身极干净！） | **可直接整函数替换**（直接持有原生 `ID3D12CommandQueue` 与 `ID3D12Fence`） |
| `0x01d0b2b0` | `E8=1` | **`CreateFence` 唯一入口**（180 B） | 仅受 Xbox Device 指针耦合 | **可直接整函数替换** |
| `0x050bb280` | `E8=22` | **`sga::QueueWrapper::Flush`**：将队列环中录制好的 CL 打包推送至提交环 `0x1f6330` 并推进 Fence 值 | 依赖 `0x1f6330` 提交线程协议 | **可直接整函数替换** |
| `0x001f6330` | `E8=5` (`0x50bb280`×2, `0x24844d0`, `0x2472ff0`, `0xcd7320`) | **中央提交/Present 队列入队**（608 B）：向 96 槽环形队列 `[0x75df298]` 写入提交/信号/Present 任务并唤醒提交线程 `0x2481e90` | Xbox 帧令牌 (`[0x75e0e88]`) | **可保留队列或与 `0x2481e90` 一并原生替换** |
| `0x02481e90` | 线程入口 (`0x2478440`) | **独立提交与 Present 工作线程**（1987 B）：消费 96 槽队列，批量调用 `Queue->ExecuteCommandListsX` (`+0x118`)、执行完成回调、`WaitFrameEventX` (`+0x280`)、`PresentX` (`+0x100`) | `ExecuteCommandListsX` (`+0x118`)；Xbox `FramePipelineToken`；`PresentX` | **可直接整函数替换**（原生 `ExecuteCommandLists` + `ID3D12Fence::Signal`/`Wait` + `q=2` 切分 + `IDXGISwapChain4::Present`） |
| `0x02482660` | `E8=2` (from `0x2481e90`) | 帧令牌队列提交辅助（调 `+0x118`） | Xbox `ExecuteCommandListsX` | **随 `0x2481e90` 整体替换** |
| `0x006c6630` (`caller: 0x5378bf0`) & `0x007d2150` (`caller: 0x53d5ea0`) | `E8=1` / `E8=1` | **跨队列同步点 Signal（Graphics / Compute）**：刷屏障 → 惰性开 CL → 取帧值 `[0xa9437ac]` 与同步对象 VA `[rdi+0x50]` → 调 **`CL::WriteValue64` (`+0x240`, `BOTTOM_OF_PIPE=0x800`)** | **核心 Xbox 跨队列原语（Bug A 根源！）**：Xbox 用 GPU 写 UMA 内存地址 (`0xd0417f...`) 实现跨队列同步，PC D3D12 必须使用 `ID3D12Fence` 队列间 Signal/Wait | **可直接整函数替换**（同步对象 `[rdi+0x50]` 直接绑定原生 `ID3D12Fence` + 提交端 `Signal`！） |
| `0x02484ad0` (`th: 0x35d60`) & `0x0248ff40` (`th: 0x34f940`) | `E8=1` / `E8=1` | **跨队列同步点 Wait（Graphics / Compute）**：取帧值 `[0xa9437ac]` 调 **`CL::WaitValue64` (`+0x250`)** | 同上；且实测 `q=2`（Async Compute）会在同一 CL 中段出现 `WaitValue64` 等 Direct 队列！ | **可直接整函数替换**（记录待等待 `(fence, val)`，提交前在 `Queue->Wait` 执行；若 CL 已录命令则原生拆 CL！） |
| `0x0248ffd0` (`th: 0x2490060`) | 虚表/内部 | **`CL::WriteValue32` (`+0x238`)** 包装 | Xbox 内存写入同步 | **可直接整函数替换**（原生 `WriteBufferImmediate` 或 Fence） |
| `0x02482ae0` | `E8=6` (`0xa1c290`×2, `0xc9e350`, `0xce03d0`, `0x32597f0`×2) | **时间戳/查询结束 + `WriteValue64`**：调 `EndQuery` + `WriteValue64` (`+0x240`) | Xbox 写 64 位进度值供 CPU 轮询 | **可直接整函数替换**（原生 `EndQuery` + GPU Fence `Signal`，杜绝录制期偷写 CPU RAM） |
| `0x04fb0a50` / `0x04fb0910` | `E8=12` / `1` | **CPU 等待 GPU Fence**：高 8 位解出队列索引 `[0x68929d0 + idx*8]`，低 56 位为 Fence 值，阻塞等待队列 Fence 完成 | 调用 Xbox Fence 内部槽 `+0x60` | **可直接整函数替换**（直调原生 `ID3D12Fence::GetCompletedValue` + `SetEventOnCompletion`） |
| `0x05eb2a00` | `E8=3` | **Flush & Wait 全部队列**：遍历 `[0x68929d0..0x68929f8]` 全部队列执行 `0x50bb280` + `0x4fb0a50` | 无额外 UMA 假设 | **随 `0x50bb280`/`0x4fb0a50` 自动原生化** |
| `0x0248d810` | `E8=1` | 渲染器重置/分辨率切换全量 Flush 与资源回收 | 调 `DirectQueueRaw` (`0x8759ff8`) | **可直接整函数替换** |

---

## 7. 子系统七：Present 与帧节奏控制

| RVA 地址 | 静态调用次数 | 职责与反汇编事实 | 依赖的 UMA / Xbox 语义假设 | 静态替换评估 |
|---|---:|---|---|---|
| `0x024846d0` | `E8=1` | **`sga::Present`**（922 B）：对后备缓冲 `[0xa9439a8]`（与可选 Overlay `[0xa9439b8]`）发屏障、调 `0x4e34010` 刷屏障、泵 Win32 消息、刷 Direct 队列（`0x4da9e70` → `0x2a42d0` → `0x50bb280`），调度 Present | 依赖 Xbox Backbuffer (`ALLOW_DISPLAY` CommittedResource3) 与 `PresentX` | **可直接整函数替换**（原生 Backbuffer 屏障 `RENDER_TARGET -> PRESENT` + `IDXGISwapChain4::Present`） |
| `0x024844d0` | `E8=1` (from `0x2484180`) | **`PresentSched`**：构造 `type=3` 帧令牌任务并送入 `0x1f6330` | Xbox `FramePipelineToken` | **可直接整函数替换** |
| `0x0247ab10` | `E8=4` | **帧间隔与调度初始化**：调 `SetFrameIntervalX` (`+0x270`) + `ScheduleFrameEventX` (`+0x278`) | **纯 Xbox 帧节奏 API** | **可直接整函数替换**（原生 DXGI SwapChain `SetMaximumFrameLatency` + Waitable Object） |
| `0x02484180` | `E8=1` (from `0x2483f40`) | **帧首同步与 GPU 频率查询**：调 `DirectQueue->GetTimestampFrequency` (`+0x90`)、翻页帧索引 `[0xa9437ac]`、推进描述符/上下文帧态、调 `0x24844d0` | 依赖 `WaitFrameEventX` 槽表 `[0x75de4b0]` | **可直接整函数替换**（原生 `GetTimestampFrequency` + `WaitForSingleObjectEx(swapchain_waitable)`） |
| `0x024826a0` / `0x02482780` / `0x024845b0` / `0x02490080` | `E8=2` / `1` / `1` / `0` | `GetFrameStatisticsX` (`+0x288`) / `WaitFrameEventX` (`+0x280`) / `ScheduleFrameEventX` (`+0x278`) | 纯 Xbox 帧统计与垂直同步 API | **可直接整函数替换**（改用 `IDXGISwapChain4::GetFrameStatistics` / QPC） |

---

## 8. 遗留桥已查明 Bug → RAGE 函数 → 原生后端必须正确处理的语义对照表

> 下表把遗留桥（截至 `bridge-reference` `872e5de`）上暴露并定位根因的全部 **14 类图形 Bug** 逐一映射到对应的 RAGE 函数 RVA，作为原生后端设计文档的**硬性语义需求清单**。

| # | 桥上已查明 Bug（附历史 Commit / 现象） | 根因（Xbox → PC 语义差异） | 对应的 RAGE 函数 RVA | 原生后端必须正确处理的语义 |
|---:|---|---|---|---|
| 1 | **`STATIC_BUF` 黑脸 / 皮肤无高光**（`6445d5f`, `a5f12b9`） | Xbox 上 `sga::Buffer` 分配在通用堆 (`0x2474690` `dl>1`) 或裸 CPU RAM，游戏在初始化之后**跨帧持续由 CPU 就地覆写**（蒙皮/骨骼/材质参数），无 `Map/Unmap` | `0x0006dc20`, `0x02474690`, `0x04d9dce0`, `0x04e32500`, `0x04ecc800` | CPU 写入型缓冲在**创建处**即分配于 `D3D12_HEAP_TYPE_GPU_UPLOAD`（ReBAR 显存持久映射），CPU 写直达 VRAM；绝不在 `DEFAULT` 上事后用写监控追脏页 |
| 2 | **Heap 0 持久 CBV 被覆盖 & 非 WW 复用缓冲脏数据**（`a5f12b9`） | Heap 0 中建出的 CBV 生命周期跨多帧，不能放入每帧回绕的临时上传环；缓冲对象释放再分配后需要新内容生效 | `0x0006dc20`, `0x04da8e70`, `0x04e6d0a0`, `0x04d9f510`, `0x04eeccb0` | 持久 `sga::Buffer` CBV 使用对象自身独立的 `GPU_UPLOAD` 内存（生命周期随 `sga::Buffer`）；瞬态 CBV 使用三缓冲 `BIG0_R0` 环，帧栅栏保障绝不提前回绕 |
| 3 | **巨大黑色拉伸三角形（`Z=1.0` `win_f1002` `ord=48/57`）**（`BIG0` 跨队列竞争） | Xbox 将 CPU 写的 `BIG0` R0 与 GPU UAV 写的 `BIG0` R2（`cs_211` 剔除/间接参数）打包进**同一个** `ID3D12Resource`，PC 异步拷贝写 R0 与 Direct/Compute 读 R2 发生无屏障竞争 | `0x05c5ff00`, `0x01e86440`, `0x0247ac20`, `0x0248ca90..0x248d500` | **彻底拆分 `BIG0`**：R0 放入独立 `GPU_UPLOAD`/`UPLOAD` 资源，R1/R2 放入独立 `DEFAULT + ALLOW_UNORDERED_ACCESS` 资源；彻底消除共享资源竞争与写监控 |
| 4 | **跨队列光照分块撕裂（Bug A）+ `q=2` 中段等待**（`872e5de`） | Xbox 用 `WriteValue64`/`WaitValue64` 写 UMA 内存（~48 对/帧）在 `Q_DIRECT` 与 `Q_COMPUTE` 间同步，且 `q=2` CL 中段存在 Wait；PC 仅插 UAV 屏障无法跨队列同步，录制期偷写 CPU 内存也会破坏 GPU→CPU 顺序 | `0x006c6630` (`0x5378bf0`), `0x007d2150` (`0x53d5ea0`), `0x02484ad0` (`0x35d60`), `0x0248ff40` (`0x34f940`), `0x02482ae0`, `0x02481e90` | 每个引擎同步点直接映射为原生 `ID3D12Fence`；Signal 在提交端发 `Queue->Signal`；Wait 在提交端发 `Queue->Wait`；若 CL 已录命令后遇 Wait 则在原生录制层立即闭合当前 CL 并开新 CL（天然无中段 Wait） |
| 5 | **56 个 GPU UAV 写 / CPU 只读回读缓冲被 `Unmap` 覆写**（`71f371e`, `0c87322`） | 桥把常驻映射缓冲在 `Unmap` 时从 `UPLOAD` 拷回 `DEFAULT`，覆盖了 GPU UAV 的真实计算输出 | `0x05121690` (`Buffer::Map`), `0x0006dc20`, `0x02481aa0` | 创建时即区分用途：GPU-UAV 写 + CPU 回读的资源使用 `DEFAULT + ALLOW_UNORDERED_ACCESS` 配对原生 `READBACK` 镜像；只读 `Unmap` 永不回写 `DEFAULT`，仅在 GPU Fence 完成/显式回读点执行 `CopyBufferRegion(DEFAULT -> READBACK)` |
| 6 | **`EnhancedBarrier` 布局枚举错位 (+2) 与 UAV 访问位 (`0x10`) 错误**（`68af57a`） | Xbox `D3D12XBOX_BARRIER_LAYOUT` 与 PC `D3D12_BARRIER_LAYOUT` 差值 +2，且 `UNORDERED_ACCESS = 0x10`，纹理 `GENERIC_READ` 语义不同 | `0x000320e0` (`0x4e34010`), `0x04da61b0` (`0x4da6190`) | 原生屏障刷出函数直接解析 RAGE 内部状态枚举并映射为标准 PC `D3D12_BARRIER_SYNC`/`ACCESS`/`LAYOUT` 调用 `ID3D12GraphicsCommandList7::Barrier`（不再经 Xbox 枚举中转） |
| 7 | **角色材质分类深度 `0x1024bc0000`（`D16_UNORM_S8`）与模板 UAV 阴影**（`e868c29`, 人物诊断） | Xbox 原生支持 `D16_UNORM_S8` 及模板 UAV 别名；PC 无 `D16_UNORM_S8`（需升为 `D24_UNORM_S8_UINT` 或 `D32_FLOAT_S8X24_UINT`），且 `DepthFunc=EQUAL` 依赖 16-bit 量化精度；模板 UAV 需 `R8_UINT` 视图 | `0x0193de10`, `0x014a6940`, `0x00164ee0`, `0x016475f0`, `0x02479760` | `sga::Image::Init` / `CreateDSV` / `CreateStreamPSO` 原生映射深度格式，并在离线 `shader_compiler` 或原生视图层统一处理 `D16` 精度量化与 `X24_TYPELESS_G8_UINT -> R8_UINT` 模板视图 |
| 8 | **角色/世界 `G6DESC` 32B 描述符拷贝与 WC 慢读**（`e868c29`） | Xbox 把描述符当 32B CPU 内存用 `vmovups` 搬运到 Shader-Visible 环堆 | `0x04d9efc0`, `0x04eec8d0`, `0x04fd2b50/bf0/c60`, `0x0555eb70`, `0x04ecc830` | 全部替换为原生 `ID3D12Device::CopyDescriptors` / `CopyDescriptorsSimple`；`sga` 视图对象仅保存原生 CPU `D3D12_CPU_DESCRIPTOR_HANDLE`（零 32B 原始内存读） |
| 9 | **Root SRV `t2` 越界加载触发 `0x887A0006` GPU 缺页**（`2e79a87`, `BOUNDED_ROOT_SRV=0` 实测复现） | Xbox 硬件/着色器存在对裸 Root SRV (`t2`) 的越界读取，依赖平坦地址空间不崩；PC 离散显存中裸 Root SRV 无硬件越界返回 0 保护，越过分配页边界直接 TDR | `0x00032130`, `0x0248c2a0`, `0x0248c6b0`, `0x0247fc40`, `0x055ac630` | 离线 `shader_compiler` 根签名与原生 `FlushRootArgs` 保持 `t2`/`t3` 走有界 SRV 描述符（硬件 OOB 自动返回 0，零 TDR，零运行时修补） |
| 10 | **纹理 Xbox 平铺格式 & 稀疏纹理流送**（`e868c29`, `HC-1`） | Xbox 纹理采用硬件 Swizzle 且靠 `XMemMapPhysicalPagesScatter` + `UpdateVirtualMemoryMappingsX` 流送 | `0x0193de10`, `0x00f2c470`, `0x01e6c110` | 保持构建期/安装期离线烘焙（`rpf_textures_pc.pak` + 离线线性 `.ttpf`，严守 HC-1）；原生后端用 `CreateCommittedResource`/`CreateReservedResource` + `UpdateTileMappings` + `CopyTextureRegion` 直接上传至 `DEFAULT` VRAM |
| 11 | **`cs_255` Dispatch X > 65535 超 PC 上限**（`e868c29`） | Xbox 允许 1D Dispatch 的 `ThreadGroupCountX > 65535`，PC D3D12 规范硬限单维 `<= 65535` | `0x00056a20`, `0x0013e340`, `0x0247fd30` | 离线 `shader_compiler` 已生成 2D 折叠变体（`fold_1d_4x`）；原生 `Dispatch` 函数按编译期标记直接发折叠后的 `(X/4, 4, Z)` |
| 12 | **Diffuse GI 为零 / RDNA2 BVH4 光追构建崩溃**（`e868c29`, `pc_dxr.rs`） | Xbox 用 `XboxBvhBuilder.dll` 异步计算建 RDNA2 BVH4 供 `image_bvh64_intersect_ray` 读取；此前桥上异步队列缺同步导致死机 | `0x00bd96a0`, `0x00ea6c60`, `0x00fe4e50`, `0x02490110`, `0x024908f0`, `0x02490a20` | 原生替换 6 个 BVH 入口：推荐方案 A 直接用原生 PC DXR 1.1 `BuildRaytracingAccelerationStructure` + 离线 `shader_compiler` 降级 `RayQuery`（彻底删掉 `XboxBvhBuilder_pc.dll` 与 `t254`）；串行/有 Fence 同步执行 |
| 13 | **`PresentX` / 队列并发竞争 / 抓图撕裂**（`d48fc84`） | Xbox 使用 `ALLOW_DISPLAY` + `PresentX` + `WaitFrameEventX`，无 DXGI SwapChain；多线程并发触碰 D3D12 队列引发竞态 | `0x024846d0`, `0x02481e90`, `0x0247ab10`, `0x02484180`, `0x0193de10` | 原生 `IDXGISwapChain4`（Flip Model）+ 专属提交线程 `0x2481e90` 独占队列 `ExecuteCommandLists`/`Signal`/`Wait`/`Present`（天然无跨线程队列竞争） |
| 14 | **`clwb` 138 万次/秒跨 DLL 桥开销**（`e868c29`） | Xbox 用 `clwb` 维护非一致缓存，桥期若拦截做同步开销极高 | `0x04e4b670`, `0x050f75c0`, `0x0532f140`, `0x04ecc830` | 在原生 `GPU_UPLOAD` (ReBAR) + 显式 `DEFAULT` 策略下，`clwb` 在构建期直接内联为 `ret`（对极少数确认需要 CPU→`DEFAULT` 更新的缓冲改为显式同步，而非全内存写监控） |
