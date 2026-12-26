# 遗留桥、转发层与 UMA 旁路机制清单（`REMAINING_BRIDGE.md`）

## 第 8 轮当前边界（仅更新 R2-02 及共用路径）

`e01e902` 恢复候选；历史性能阈值撤销。现行分类及按频率统计见 [台账 §0](BRIDGE_INVENTORY.md)。`526fbbb` 已删两条 RS 导出和补丁；深度写回由 `gfx_ctx+12520` bit 27 请求引擎重设 RS。`0x33311` 通过 EXE 直接调用 PC OM，时间戳记录只读目标数量、深度是否存在和视口，不提交 OM 命令。

1. R2-02 已原生化（`a17b947`、`44928ee`、`3c955fc`）。离线 DXIL 固定全阶段 b0 和 DXR 寄存器，材质与程序创建时确定 PC 槽、空视图类型和根位置；资源更新时写 CPU 描述符，组变化时只复制这些描述符到可见堆新范围，保护在飞命令。第 8 轮 #10 诊断窗口 897 帧，原 Xbox 布局解码和绘制期懒建均为 0，PC 表版本 13786.8 次/帧，CopyDescriptors 13722.68 调用/帧。R2-05 仍有视图创建端改写及持久双写。
2. `c402ff3` 的四处绘制和一处网格派发由 EXE 直调。`flush_bindings` 只提交已写好的 PC 根值和原生视图；`NativePso` 对象解析仍属 R2-10。R2-03/04/07/09/10 及 OI-009/011/017 仍在。#10 每帧 EI guard 10 次、深度写回 2 次。
3. 平台服务与固定返回：38 个 hc 入口的 72 处直接引用和另两个 xgr 固定错误仍归离线禁用。`73ce8b6` 删去 3 条输入假返回，88 条重判项中仍有 85 条伪造结果。要沿初始化及状态机处理，不能逐个返回网络错误代替离线状态。

## 第 6 轮交接（2026-12-12）

**以下旧章节均为历史快照。** 现以 [逐项台账](BRIDGE_INVENTORY.md) §1、§2、§4B、§5B 为准。候选 `12e4371` 的 1% low 未过线，交接部署为 `2169cee` 对应的运行时代码。本轮正式纳入的运行时删项为 0。`bridge-r6-candidate` 保留 9 个实现提交及候选台账，不能把候选热身当正式成绩。

| 口径 | 每次绘制 | 每帧 | 每次创建 | 启动一次 | 合计 |
|---|---:|---:|---:|---:|---:|
| 交接 DLL 桥+伪造 | 20 | 25 | 76 | 32 | 153 |
| 候选 DLL 桥+伪造 | 17 | 21 | 76 | 32 | 146 |
| 交接 EXE 桥+伪造 | 42 | 64 | 110 | 153 | 369 |
| 候选 EXE 桥+伪造 | 40 | 57 | 110 | 153 | 360 |
| 离线禁用，另计 | 0 | 0 | 37 | 3 | 40 |

第 6 轮历史数据（R2-02 现状见首节）：候选 #11 仍约 13678 表/帧、86449 个描述符拷贝/帧。`CopyDescriptors` 的源需 CPU 可读，删镜像要让资源创建阶段直接写入持久 CPU 源或改为直接索引，不是从 shader-visible 堆反读。其后为 R2-03/04/07、R2-09/10 和平台边界。`0x3258a` 只是在构建期插入运行时比较，仍算桥。网络 38 个 HC 入口及 2 个固定网络错误均不算原生。第二阶段未进入。

## 历史记录

> **目的**：严格对照 [AGENTS.md](AGENTS.md) §1（终态必须为零的转发 / 翻译 / 模拟 / 伪造结果）与设计修订第 2、5、6 条，如实盘点当前 `runtime/native/`（28,000 行）与 `runtime/platform/`（5,707 行，合计 33,707 行）中**尚未消除**的全部 Xbox API 导出、Xbox COM 虚表、运行时地址翻译、UMA 旁路表/影子拷贝及桩实现。
>
> **状态说明**：此前将 `runtime/gta6_win/` 迁至 `runtime/native/` 与 `runtime/platform/` 仅使旧目录路径清空，**并未消除下述运行时转发与翻译机制**。本文档作为后续逐项清零的唯一事实基准。

---

## 一、Xbox 图形 API 导出与 COM 虚表转发（违反 AGENTS.md §1.1）

### 1.1 `gta6_native.dll` 仍导出的 Xbox 图形 DLL 接口

全部位于 [runtime/native/gta6_native.def](runtime/native/gta6_native.def#L95-L115)，由 `tools/pe_relinker` 静态重定向自原 Xbox 导入表：

| 类别 | 导出符号 | 定义位置 | 游戏调用入口（`game_scarlett_master.exe.bak` RVA） | 原生替代方案 |
|---|---|---|---|---|
| ~~`d3d12_xs.dll`~~ ✅ **已移除导入** | ~~`D3D12XboxCreateDevice`~~ ✅ **已删除** | ~~[queue.rs](runtime/native/src/queue.rs)~~ | `0x024785b7` 改为 `gta6_native_create_device`，向引擎 12 个全局槽写入真实 PC `ID3D12Device*` | ✅ 已从 `gta6_native.def` 与 PE 导入表移除 `d3d12_xs.dll` |
| ~~`d3d12_xs.dll`~~ ✅ **已移除导入** | ~~`D3D12ConfigureVirtualMemoryX`~~ ✅ **已删除** | ~~[queue.rs](runtime/native/src/queue.rs)~~ | `0x01e1cfe0` 已由 `vm_init_skip_0x1e1cfe0` 跳过 | ✅ 已从 `gta6_native.def` 与 PE 导入表移除 `d3d12_xs.dll` |
| ~~`d3d12_xs.dll`~~ ✅ **已移除导入** | ~~`D3D12SerializeVersionedRootSignature`~~ ✅ **已删除** | ~~[queue.rs](runtime/native/src/queue.rs)~~ | `0x055ac80a` 改为 `gta6_native_serialize_root_sig` 直调系统 `d3d12.dll` | ✅ 已从 `gta6_native.def` 与 PE 导入表移除 `d3d12_xs.dll` |
| ~~`xg_xs.dll`~~ ✅ **已移除导入** | ~~`XGSuggestSwizzleMode`~~ ✅ **已删除** | ~~[queue.rs](runtime/native/src/queue.rs)~~ | 2 处调用 `0x00c4b3cc` / `0x04eccc9d` 已静态改写为线性布局常量 `1` + `S_OK` | ✅ 已从 `gta6_native.def` 与 PE 导入表移除 `xg_xs.dll` |
| ~~`xg_xs.dll`~~ ✅ **已移除导入** | ~~`XGCreateTextureComputer`~~ ✅ **已删除** | ~~[queue.rs](runtime/native/src/queue.rs)~~ | 3 处残余调用方 `0x003441f0` / `0x00979c40`(+`0x055acdd0`/`0x02484b70`/`0x00979e30`) / `0x016f7100` 已整函数替换为原生布局函数 | ✅ 已删除 `XGCreateTextureComputer` 与 `XG_VTABLE`（`tex_layout.rs` 暂留供 `tex_cooked` 计算未离线化流送纹理偏移，待 P2 移除 `tex_cooked` 时一并删除） |
| ~~`XboxBvhBuilder.dll`~~ ✅ **已移除导入** | ~~7 个 C++ 修饰导出（`ctor`/`dtor`/`Set64BitMortonCodes`/`GetPrebuildInfo`/`BuildBatched2X`/`Copy`/`RehydrateBatched2X`）~~ ✅ **已移除 Xbox 导出与动态加载** | [dxr.rs:1-155](runtime/native/src/dxr.rs#L1-L155) | 全部 25 处 `FF 15` 调用与 2 处 `mov rsi, [IAT]`（`0x00fe51e9`/`0x024904a9`）已静态改写为直调 `gta6_native_rtas_*` | ✅ 已从 `gta6_native.def` 与 PE 导入表移除 `XboxBvhBuilder.dll`（`relinked 0 gfx DLLs`，**第一节全部清零**；原生 DXR 1.1 BLAS/TLAS 构建随 P1-2 离线 `RayQuery` 一并接入） |
| ~~`amd_fidelityfx_loader_xbox.dll`~~ ✅ **已移除导入** | ~~`ffxCreateContext` / `ffxDestroyContext` / `ffxDispatch` / `ffxQuery`~~ ✅ **已移除 Xbox 导出** | [fsr.rs:172-310](runtime/native/src/fsr.rs#L172-L310) | 4 处 Thunk（`0x5f3ff90..0x5f3ffc0`）已静态改写为直调 `gta6_native_fsr_*` | ✅ 已从 `gta6_native.def` 与 PE 导入表移除 `amd_fidelityfx_loader_xbox.dll`（直连原生 PC `amd_fidelityfx_dx12.dll`） |

### 1.2 `runtime/native/` 中仍实现的 Xbox COM 虚表对象

| 虚表名称 | 文件与行号 | 模拟的接口 | 游戏调用来源（EXE 全局与函数） | 原生替代方案 |
|---|---|---|---|---|
| ~~`DEVICE_VTABLE`（160 槽）~~ ✅ **已删除** | ~~[queue.rs](runtime/native/src/queue.rs)~~ | `ID3D12Device11X` | 12 个全局（`0x075deff8..0x075df048`、`0x08759d00`）全部存放真实 PC `ID3D12Device*`；全部剩余 62 处 `g_Device` 调用点与 `cmp [g_Device+0x18]` 内联分支已由 `pe_relinker` 静态替换为直接原生调用或常量返回 | ✅ 已整体删除 `DEVICE_VTABLE`、`DEVICE_SINGLETON`、`NativeDeviceObj` 及 `d3d12_xs.dll` 导入 |
| ~~`LIST_OLD_VTABLE` / `LIST_NEWER_VTABLE`（各 160 槽）~~ ✅ **已删除** | ~~[cmdlist.rs](runtime/native/src/cmdlist.rs)~~ | `ID3D12GraphicsCommandList*X` | 全部 128 处命令列表录制/内联 PM4 分支/管线影子写与杂项槽位已由 `pe_relinker` 静态替换为 30 个直接导出（`gta6_native_cl_*`）及内联跳/NOP；`[ctx+0x127c8]`/`[ctx+0x12348]`/`sga::CommandListPool` 直接持有真实 PC `ID3D12GraphicsCommandList*`（经无锁 `CL_SLOTS` 关联薄原生状态） | ✅ 已整体删除 `LIST_OLD_VTABLE`、`LIST_NEWER_VTABLE`、`ComHeader`、`ComTable` 与 1.5 KiB Xbox 内联 PM4 结构体填充（`runtime/native/` 中 7 张 Xbox COM 虚表已全部清除） |
| ~~`ALLOC_VTABLE`（12 槽）~~ ✅ **已删除** | ~~[cmdlist.rs](runtime/native/src/cmdlist.rs)~~ | `ID3D12CommandAllocator` | `create_allocator` 直接返回真实 PC `ID3D12CommandAllocator*`；`pe_relinker` NOP 掉 `0x001884f8`/`0x02474b58` Xbox slot 9 回调，将 `0x04e9b578` `Reset` 路由至围栏保护的 `gta6_native_alloc_reset` | ✅ 已删除 `ALLOC_VTABLE` 与 `NativeAllocator` |
| ~~`CMD_SIG_VTABLE`（12 槽）~~ ✅ **已删除** | ~~[cmdlist.rs](runtime/native/src/cmdlist.rs)~~ | `ID3D12CommandSignature` | `dev_create_cmd_sig` 直接返回真实 PC `ID3D12CommandSignature*`，侧表仅按指针记录 `(is_compute, stride)` | ✅ 已删除 `CMD_SIG_VTABLE` 与 `NativeCommandSignature` |
| ~~`NATIVE_HEAP_VT`（16 槽）~~ ✅ **已删除** | ~~[descriptors.rs](runtime/native/src/descriptors.rs)~~ | `ID3D12DescriptorHeap` | 整函数替换 `0x01cf3280`（`sga::DescriptorHeap::Init`）、内联替换 `0x01c74513`/`0x01f75f85`（Gfx/Comp CmdCtx 描述符堆初始化）与 `0x02478f50`/`0x02478f8a`，引擎直接持有真实 PC `ID3D12DescriptorHeap*` | ✅ 已删除 `NATIVE_HEAP_VT` 与 `NativeHeapVtable`（`HEAP_SLOTS` 仅保留待 P2 消除的 `xbox_base` 槽位映射） |
| ~~`NATIVE_PSO_VT`（12 槽）~~ ✅ **已删除** | ~~[pipeline.rs](runtime/native/src/pipeline.rs)~~ | `ID3D12PipelineState` | `pso_create_stream_rage`（`0x02479760`）/ `pso_create_compute_rage`（`0x0247fd30`）返回纯原生 `NativePso` 句柄（无 COM 虚表），经 `retire_com`（`0x00108660`）进入 `RetireRing` 围栏延迟释放 | ✅ 已删除 `NATIVE_PSO_VT`、`NativePsoVtable`、死代码 `pso_create_graphics_rage` 与 `descriptors::create_heap` |
| ~~`XG_VTABLE`（12 槽）~~ ✅ **已删除** | ~~[queue.rs](runtime/native/src/queue.rs)~~ | `XGTextureAddressComputer` | `0x003441f0`、`0x00979c40`(+3 个 `TextureMapper` 方法) 及 `image.rs` Case 4 全部已原生替换 | ✅ 已删除 `XG_VTABLE`、`XGCreateTextureComputer`、`XGSuggestSwizzleMode` 并从 PE 移除 `xg_xs.dll` 导入 |

---

## 二、运行时地址翻译表（违反 AGENTS.md §1.2）

| 机制 | 文件与函数 | 调用路径 | 原生替代方案 |
|---|---|---|---|
| ~~统一 GPU VA 链式反查 `resolve_gpu_va_to_res_slice` + `NATIVE_GPU_VA_MAP`~~ ✅ **已删除** | ~~[mem_support.rs](runtime/native/src/mem_support.rs)~~ | 全部 IA / Root CBV / SRV / UAV / `CopyBufferRegion` 均已在构建期或对象字段直接携带真实 PC `ID3D12Resource*` 与真实 PC GPU VA | ✅ 已删除（15 项 `VA_STATS` 查表与 IA dummy-zero 兜底全部降为 `0`） |
| ~~`buffer::Registry` 按地址反查（`resolve_va` / `resolve_res` / `lookup_alias` / `lookup_fast_slab_*` / `translate_pool2_to_pool1`）~~ ✅ **已删除按地址反查** | [buffer.rs](runtime/native/src/buffer.rs) | 全部 `sga::Buffer` 直接携带真实 `ID3D12Resource*`、真实 PC GPU VA 与 `mapped_cpu`；`gpu_ranges` 仅用于 `CopyBuffer` 与 `FreeMemory` 资源生命周期管理 | ✅ 已删除 `resolve_va`、`resolve_res`、`lookup_alias`、`lookup_fast_slab_va`、`lookup_fast_slab_res` |
| ~~`big0` 地址翻译与资源重定向（`resolve_va` / `va_to_cpu` / `resolve_res` / `resolve_res_aligned` / `redirect_*`）~~ ✅ **已全部删除** | [big0.rs](runtime/native/src/big0.rs) | 统一 ReBAR `BIG0`（`GPU_UPLOAD | UAV`）0 字节运行时拷贝；全部 7 处 `BIG0` 瞬态 SRV/UAV 调用点（`0x04d9f34e`、`0x04eecc5e`、`0x04d9ddde`、`0x04e31ca7`、`0x04e325fc`、`0x00a71eb3`、`0x0511f241`）均在构建期直接减去 `[0x075df140]` 传入已知字节偏移 | ✅ 已删除 `resolve_va`、`va_to_cpu`、`resolve_res`、`resolve_res_aligned`、`gta6_native_dev_create_placed_srv`、`gta6_native_dev_create_placed_uav` |
| ~~描述符句柄地址翻译（`HEAP_REGISTRY` `xbox_base -> slot -> native_cpu/gpu`）~~ ✅ **已消除伪造 `xbox_base` / `DescSpace` / `backing_ram`** | [descriptors.rs](runtime/native/src/descriptors.rs) | 替换 11 个引擎描述符子区间/空闲链表函数（`0x0156c240` 槽位对齐分配 + `0x0555e340`/`0x055ac240`/`0x04fb0580`/`0x01f76f20`/`0x01f76fb0`/`0x02474350`/`0x0047c960`/`0x01f77040`/`0x024743c0`/`0x056c2f20` 无锁侧车空闲链表），RAGE 直接持有驱动真实步长（`GetDescriptorHandleIncrementSize`）与真实 `D3D12_CPU_DESCRIPTOR_HANDLE` / `D3D12_GPU_DESCRIPTOR_HANDLE`（`RTV`/`DSV` 直传 D3D12 零查表） | ✅ 已删除 `big0.rs` 38 MiB `VirtualAlloc` `DescSpace`、`xbox_base`、`backing_ram`、`xbox_increment`、`is_range_in_descriptor_heap`、`lookup_rtv_dsv_cpu` |
| ~~`sga::Image` 合成地址（`SYNTH_IMG_ADDR_BASE`）~~ ✅ **已删除** | [image.rs](runtime/native/src/image.rs) | `0x04ecc5d9`/`0x04ecc6a9`（`0x04ecc500`）与 `0x0501f66e`/`0x0501f82a`（`0x0501f530`）全部非稀疏原生纹理均在构建期直调 `CreateShaderResourceView([rdi+0x20])`；`img_get_addr` 对纯显存纹理直接返回 `0`，延迟释放（`0x004f4ae6`/`0x05454daa` → `img_release_parts`）自动跳过 `free_mem` | ✅ 已删除 `SYNTH_IMG_ADDR_BASE`、`SYNTH_ADDR_NEXT`、`alloc_synth_addr`、`key_addr` 及 `buffer.rs` `XboxRange` 裸虚表调用 |
| ~~`vmem` PFN→VA 映射表（`pid_to_va` / `resolve_pfn_va` / `pfn_packed` / `gta6_native_vmem_resolve_pfn_va`）~~ ✅ **已全部删除** | [vmem.rs](runtime/native/src/vmem.rs)；[pc_storage.rs](runtime/platform/src/pc_storage.rs) | 全 `.text` 核查确认引擎页目标表 `[0x071bfb10]` 全程仅由 `0x0555b11e`（分配）、`0x0221b7a0`（退出释放）、`0x055aa6f6`（映射写入）与 `0x04ffd914`（取 `&([0x071bfb10][vpage])` 传给 `DStorage OPT_PAGE_DEST`）4 处访问；`vmem_commit_pages` 直接在 `[0x071bfb10][vpage]` 写入真实 64 位 PC 虚拟地址，`pc_storage.rs` 直接解引用目标虚拟地址写入 RAM | ✅ 已删除 `RVA_VM_SET_PAGE_PID`、`pfn_packed`、`VmemPool::pid_to_va`、`vmem::resolve_pfn_va`、`gta6_native_vmem_resolve_pfn_va` 与 `pc_platform::resolve_phys_page_host_ptr`（`fast_mapped_end`/`on_va_map` 仅服务零系统调用提交页位图与 `OI-001`） |

---

## 三、UMA 旁路表、影子拷贝与着色器兼容变通（违反 AGENTS.md §1.2 与设计修订 #2/#5/#6）

| 机制 | 文件与函数 | 触发来源 | 原生替代方案 |
|---|---|---|---|
| ~~**`SLOT_MEMORY (t254)` & `SLOT_FAULTS (u253)` 缺页映射器**~~ ✅ **已删除（光追关闭（用户决定），`tag: pre-rt-off`）** | ~~[mem_support.rs](runtime/native/src/mem_support.rs)；[present.rs](runtime/native/src/present.rs)~~ | 59 个 RT 着色器（[OPEN_ISSUES.md](docs/native/OPEN_ISSUES.md) `OI-001`；现通过 `config/gta6_settings.ini` `raytracing = off` + RAGE `CSettings` 非光追项 + 4 个 BVH/TLAS 根门控走引擎自带非光追路径） | 已删除 `mem_support.rs` `t254`/`u253` 页目录与缺页映射器及 `descriptors.rs` `MEMORY_COPY_SLOTS = 4,096` 预留槽位（`SLOT_MEMORY` 标记 `12 -> 0`）；完整保留 `dxr.rs`、`XboxBvhBuilder` 7 个 IAT 重定向与 `shaders.dxil.pak` 59 个光追着色器供后续原生 `RayQuery` 使用 |
| ~~**`STRIDES_BUF (t255)` 8 MiB 运行时步长/类型旁路表**~~ ✅ **已离线消除并删除** | ~~[descriptors.rs](runtime/native/src/descriptors.rs)~~ | 离线着色器编译器已消除 `t255` 动态步长旁路表并重编 `shaders.dxil.pak` | ✅ 已删除 `STRIDES_BUF` 与全部运行时步长写表代码 |
| ~~**`TransientUploadRing` / `RootSrvBufCache` / `Bounded Root-SRV` 131K 动态环 / `BIG0_R2_FLUSH` 影子拷贝**~~ ✅ **已全部删除** | ~~[mem_support.rs](runtime/native/src/mem_support.rs) / [big0.rs](runtime/native/src/big0.rs)~~ | 3D 实测 `upring=0.0 B/f`、`big0_cp=0.000 MiB/f`、`dyncbv+bounded_rsrv=0.00/f` | ✅ 已从源头改为统一 ReBAR `BIG0` 与 64 MiB 原生 Slab 缓冲，删除上述全部运行时重拷/动态环机制 |
| ~~**`tex_cooked.rs` 按 CPU 地址缓存纹理 + `DSTORAGE_GEN` 脏纹理后台重传**~~ ✅ **已消除按 CPU 地址查表与缓存**（`tex_layout.rs` 离线未覆盖流送块偏移计算暂留） | [tex_cooked.rs](runtime/native/src/tex_cooked.rs)；[image.rs](runtime/native/src/image.rs) | `0x0501f66e`（`write_view`）与 `0x04ecc5d9`/`0x04ecc6a9`（`RewriteMipRange`）全部静态改写为直传 `sga::Image*` 调用 `gta6_native_img_write_srv`；RPF 纹理（经 64 MiB `PlacedTexPool` `CreatePlacedResource2` 子分配）与 `.ttpf` 稀疏流送纹理（`CreateReservedResource2` + 64 KiB `TilePool`）均直接挂载于 `sga::Image`（`[img+0x20]` + `NativeImageMeta`），随对象销毁确定性围栏回收 | ✅ 已删除 `CreatePlacedSRV_X`（`0x04ecc800`）、`image::by_addr`、`image::lookup_placed_tex`、`translate_pool1_to_pool2`/`translate_pool2_to_pool1`、`COOKED_TEX_CACHE`、`COOKED_BY_ADDR`、`on_va_unmap` 地址桶扫描与 `sample_tail_sig` 轮询 |
| ~~`buffer.rs` `DEFAULT` 缓冲懒建 `StagingPartners`（Map/Unmap 镜像）~~ ✅ **已消除** | [buffer.rs](runtime/native/src/buffer.rs) | 已在 `buf_init` 分配期按 `cpu_access` 直接决定原生 D3D12 堆类型：CPU 写缓冲（含 `is_uav && cpu_access==1`）直建常驻映射 ReBAR `GPU_UPLOAD`（或 `GetCustomHeapProperties(UPLOAD)` `L0 | UAV`）；CPU 回读/读写缓冲（含 3D 世界 `u=0x88`/`0x188` `cpu_access==2|3` UAV 回读）直建常驻映射 Write-Back `READBACK` 或 `GetCustomHeapProperties(READBACK)`（`CUSTOM` Write-Back `L0 | UAV`）；GPU 独占 `cpu_access==0` 直建 `DEFAULT` | ✅ 已删除 `StagingPartners`、`ReadbackDma`、`sync_default_to_readback`、`NATIVE_UNMAP_MAGIC_WRITE`/`RW` |
| ~~Enhanced Barrier 转译为遗留 `ALL_SUBRESOURCES` `ResourceBarrier`~~ ✅ **已原生化（`ID3D12GraphicsCommandList7::Barrier`）**；~~深度 UAV 懒创建/屏障改写/`OMSetRenderTargets` 运行时同步~~ ✅ **已改为分配处同步创建伴生纹理 + 构建期 EXE 直绑与显式 Pass 末尾 `SV_Depth` 写入（`OI-009`）** | [cmdlist.rs](runtime/native/src/cmdlist.rs)；[image.rs](runtime/native/src/image.rs)；[mem_support.rs](runtime/native/src/mem_support.rs) | `0x000320e0` / `0x04da61b0` 屏障刷新直调 `ID3D12GraphicsCommandList7::Barrier`；`DSV|UAV` 纹理在 `img_init`/`img_ensure` 当场创建 `DepthCompanion`/`StencilCompanion`，构建期改写 `0x0164752d` 直绑伴生 UAV、`0x01edb9a9`（`T4`）直读伴生 SRV（0 Blit）、`0x035d9a03`/`0x035da54f`/`0x025f4502`/`0x0248c283` 在写入 Pass 末尾显式写 `SV_Depth` | ✅ 已删除懒创建 `get_or_create_uav_shadow`、`PlannedTexBarrier::is_shadow`、`depth_uav_sync_check` 与 `OMSetRenderTargets` 运行时检查（`shadow: 62 -> 1`） |

---

## 四、`runtime/platform/` 中的 Xbox 接口封装、运行时拦截与桩实现

> 注：按 `AGENTS.md §2`，音频/输入/文件/存档/视频解码等平台服务允许用 Windows API 实现并于构建期链接；但以下部分仍包含 Xbox COM 虚表、运行时拦截或空桩，在此如实列出：

| 文件 | 机制（属于 AGENTS.md §1 哪条） | 游戏调用来源 | 原生/清理方案 |
|---|---|---|---|
| ~~[pc_platform.rs](runtime/platform/src/pc_platform.rs)~~ ✅ **已消除** | ~~`LoadLibraryW` / `LoadLibraryExA/W` / `GetModuleHandle*` 运行时 DLL 名称重定向（§1.3）~~ | 已在构建期通过 `pe_relinker` 替换唯一调用点 `0x055e29dc` (`gta6_pc_load_xgameruntime`)，`api-ms-win-core-libraryloader-l1-2-0/1.dll` 全部直通原生 Windows OS | ✅ 已删除全部 9 个 `pc_LoadLibrary*`/`pc_GetModule*`/`pc_GetProcAddress`/`pc_FreeLibrary` 包装与导出 |
| ~~[pc_platform.rs](runtime/platform/src/pc_platform.rs)~~ ✅ **已改为默认关闭** | ~~`AddVectoredExceptionHandler`（默认启用）~~ | `gta6_pc_early_init` | ✅ 改为仅 `GTA6_CRASH_VEH=1` 时启用（默认关闭，符合 `AGENTS.md §2`） |
| ~~[pc_platform.rs](runtime/platform/src/pc_platform.rs)~~ ✅ **已移除 `xmem.dll` 导入与导出** | ~~`xmem.dll` 13 个 Xbox 内存导出~~（已改为构建期直连 `gta6_pc_virtual_alloc`/`gta6_pc_virtual_free`/`gta6_pc_heap_*`，仅保留 `vmem` PFN 跨 DLL 回调待随 `vmem` 一并收敛） | ~~`xmem.dll` 导入表~~ | ✅ 已从 PE 导入表移除 `xmem.dll` 并删除全部 `XMem*` 导出 |
| ~~[pc_platform.rs](runtime/platform/src/pc_platform.rs)~~ ✅ **已移除 `libHttpClient.GDK.dll` 导入与导出** | ~~`libHttpClient.GDK.dll` 38 个导出离线空桩~~ | ~~`libHttpClient.GDK.dll` 导入表~~ | ✅ 已由 `pe_relinker` `EmitStub` 构建期内联替换并从 PE 导入表及 `.def` 删除 |
| ~~[pc_audio.rs](runtime/platform/src/pc_audio.rs)~~ ✅ **已移除 3 个 Xbox 音频 DLL 导入与 `ACP_VTABLE`** | ~~`chad.dll`、`xapu.dll`、`AcpHal.dll` + `ACP_VTABLE` 假 COM 虚表~~ | 构建期替换 RAGE 音频后端，直连原生 Windows WASAPI 与 `opus-pure` | ✅ 已从 PE 导入表移除 `AcpHal.dll`/`chad.dll`/`xapu.dll` 并删除 `ACP_VTABLE` |
| ~~[pc_input.rs](runtime/platform/src/pc_input.rs)~~ ✅ **已移除 `GameInput.dll` 导入与 3 张假 COM 虚表** | ~~`GameInput.dll` 假 COM 虚表 `ROOT_VT` / `DEV_VT` / `READ_VT`~~ | 构建期替换 RAGE 输入轮询入口，直连原生 Windows XInput + Win32 键盘输入 | ✅ 已从 PE 导入表移除 `GameInput.dll` 并删除全部 3 张假 COM 虚表 |
| ~~[pc_storage.rs](runtime/platform/src/pc_storage.rs)~~ ✅ **已移除 `XCRDAPI.dll` 导入与 4 张假 COM 虚表** | ~~`XCRDAPI.dll` 4 张假 COM 虚表（`FACTORY_VTABLE`/`QUEUE_VTABLE`/`FILE_VTABLE`/`STATUS_VTABLE`）~~（保留原生 Win32 异步读取线程池与 PFN 写入解析） | 构建期替换 `fiDeviceDirectStorage` 调用点，直连 `gta6_pc_ds_*` 原生接口 | ✅ 已从 PE 导入表移除 `XCRDAPI.dll` 并删除全部 4 张假 COM 虚表 |
| ~~[pc_xgameruntime.rs](runtime/platform/src/pc_xgameruntime.rs)~~ ✅ **已删除全部 14 张假 COM 虚表与 `QueryApiImpl`** | ~~14 张 `XGameRuntime` 假 COM 虚表 + `QueryApiImpl` / `InitializeApiImpl*` / `UninitializeApiImpl` / `XErrorReport` / `gta6_pc_load_xgameruntime`~~（保留纯 Windows 本地存档 `build/saves/`、任务队列与本地离线用户档服务） | 构建期通过 `pe_relinker` 将全部 161 个 GDK 静态包装函数（`0x055dca58..0x055e2ebb`）及初始化/卸载入口直接替换为 `gta6_pc_*` 原生 C 函数或内联常量 | ✅ **整个 `runtime/`（`native` + `platform`）中假 COM 虚表数已降至 `0`** |
| ~~[pc_bink.rs](runtime/platform/src/pc_bink.rs)~~ ✅ **已移除 `Bink2Scarlett.dll` 导入/导出与 `gta6_native_img_flush_staging` / `by_staging_cpu` 反查表** | ~~`Bink2Scarlett.dll` 23 个 Xbox 导出 + `by_staging_cpu` CPU 地址反查推帧~~（保留纯 Windows Media Foundation H.264/IYUV 解码 `gta6_pc_video_*`） | 构建期替换全部 43 处调用与 `0x0442f760` 帧平面注册函数，直接按 `sga::Image` 持有的真实 PC `ID3D12Resource*`（`[img+0x20]`）走 `gta6_native_upload_tex2d_plane` 原生纹理上传 | ✅ 已删除 `gta6_native_img_flush_staging`、`flush_staging_to_vram` 及 `image.rs` `by_staging_cpu` 地址反查表 |
| [dxr.rs](runtime/native/src/dxr.rs) / ~~[fsr.rs](runtime/native/src/fsr.rs)~~ | `dxr.rs` 关联 `OI-001`（59 个 RT 着色器裸 64 位指针硬约束）；~~`fsr.rs` 空返 `FFX_OK`~~ ✅ **已删除 `BuiltinFsrContext` 与空操作 `ffxDispatch`（缺失 `amd_fidelityfx_dx12.dll` 时如实返回 `FFX_API_RETURN_ERROR_RUNTIME_ERROR`）** | `XboxBvhBuilder.dll` / `amd_fidelityfx_loader_xbox.dll` | `dxr.rs` 记入 `OI-001`；`fsr.rs` 已清理完毕 |

---

---

## 五、剩余桥特征标记逐行定性清单（基于第 22–27 步完成第一部分关光追 + 第二部分 `OI-009` 原生改造后 `bridge_guard.py --report`）

> **统计基准**：`runtime/ 总行数: 34,163（native=29,656, platform=4,507）`，`桥特征标记总数: 9`（`WRITE_WATCH=1`, `shadow=1`, `VTABLE=5`, `AddVectoredExceptionHandler=2`；`SLOT_MEMORY=0`, `UploadRing=0`, `upload_ring=0`），`Xbox 风格导出项: 0`。
> - **真实的运行时转换**：**0 处**（M1/`OI-009` 的 `61` 处 `shadow` 已随懒创建、屏障改写与 `OMSetRenderTargets` 同步钩子一并删除；M2/`OI-001` 的 `12` 处 `SLOT_MEMORY` 已在“光追关闭（用户决定）”下随 `t254`/`u253` 缺页映射器整体删除；M3 的 `10` 处 `UploadRing`/`upload_ring` 已在第 22 步随机制整体删除）。
> - **只是名字或注释（含默认关闭的崩溃日志器）**：**9 处**（按 `AGENTS.md §1` 严禁为降低计数改名、改注释或改 `bridge_guard.py`，原样保留）。

| # | 标记 | 文件与行号 | 所属机制 | 定性（真实的运行时转换 / 只是名字或注释） | 代码摘要 |
|---:|---|---|---|---|---|
| 1 | `VTABLE` | [native/src/big0.rs:57](runtime/native/src/big0.rs#L57) | 无（RAGE 引擎 C++ 类虚表常量） | 只是名字或注释 — 指向游戏 EXE 自身 `sga::Buffer` C++ vtable RVA (`0x061e0360`)，非运行时模拟的 Xbox COM 虚表；按规则不改名 | `const RVA_BUF_VTABLE: usize = 0x061e0360;` |
| 2 | `VTABLE` | [native/src/big0.rs:434](runtime/native/src/big0.rs#L434) | 无（RAGE 引擎 C++ 类虚表常量） | 只是名字或注释 — 指向游戏 EXE 自身 `sga::Buffer` C++ vtable RVA (`0x061e0360`)，非运行时模拟的 Xbox COM 虚表；按规则不改名 | `write_exe::<u64>(RVA_BIG0_BUF, (exe_base() + RVA_BUF_VTABLE) as u64);` |
| 3 | `WRITE_WATCH` | [native/src/cmdlist.rs:18](runtime/native/src/cmdlist.rs#L18) | 无（模块头文档注释） | 只是名字或注释 — 文档注释说明已无 `MEM_WRITE_WATCH`；按规则不改注释 | `//! ZERO 'MEM_WRITE_WATCH', and per-CL 'last_submit_fence' wait before ...` |
| 4 | `shadow` | [native/src/cmdlist.rs:452](runtime/native/src/cmdlist.rs#L452) | 无（结构体文档注释） | 只是名字或注释 — 文档注释说明 `NativeClState` 已无 Xbox PM4 shadow padding；按规则不改注释 | `/// Pure native PC command-list state (ZERO COM vtable, ZERO Xbox PM4 s...` |
| 5 | `VTABLE` | [native/src/image.rs:2767](runtime/native/src/image.rs#L2767) | 无（代码分节注释） | 只是名字或注释 — 注释说明 `XG_VTABLE` 已删除；按规则不改注释 | `// P0a-2: Native Replacements for 'xg_xs.dll' Callers (ZERO XG_VTABLE!)` |
| 6 | `VTABLE` | [native/src/queue.rs:470](runtime/native/src/queue.rs#L470) | 无（注释与启动日志文本） | 只是名字或注释 — 注释与启动日志说明 `DEVICE_VTABLE` 已删除；按规则不改文本 | `// Direct Native Device Entry & Replacement Exports (ZERO DEVICE_VTABLE...` |
| 7 | `VTABLE` | [native/src/queue.rs:543](runtime/native/src/queue.rs#L543) | 无（注释与启动日志文本） | 只是名字或注释 — 注释与启动日志说明 `DEVICE_VTABLE` 已删除；按规则不改文本 | `"Native gta6_native_create_device (real PC ID3D12Device*, ZERO DEVICE_V...` |
| 8 | `AddVectoredExceptionHandler` | [platform/src/pc_platform.rs:29](runtime/platform/src/pc_platform.rs#L29) | 无（默认关闭的诊断崩溃栈记录器） | 只是名字或注释 — 受 `GTA6_CRASH_VEH=1` 门控（默认关闭，符合 `AGENTS.md §2`），不拦截或修补执行，仅崩溃时记录栈 | `fn AddVectoredExceptionHandler(` |
| 9 | `AddVectoredExceptionHandler` | [platform/src/pc_platform.rs:590](runtime/platform/src/pc_platform.rs#L590) | 无（默认关闭的诊断崩溃栈记录器） | 只是名字或注释 — 受 `GTA6_CRASH_VEH=1` 门控（默认关闭，符合 `AGENTS.md §2`），不拦截或修补执行，仅崩溃时记录栈 | `unsafe { AddVectoredExceptionHandler(1, Some(diagnostic_crash_handler)) };` |

---

## 六、真实运行时桥机制处理结果（按依赖关系排列）

除原 92 处标记中的 83 处真实转换标记（**M1、M2、M3**）外，一并纳入无标记但违反 `AGENTS.md §1.2 / §1.4` 的 **M4（`fsr.rs` 空操作 `ffxDispatch`）** 与 **M5（`vmem.rs` PFN→VA 查表）**；现已全部完成拆桥删除：

1. ~~**M1 — Depth/Stencil UAV 懒创建影子纹理、屏障改写与 `OMSetRenderTargets` 运行时同步（61 处 `shadow`：`image.rs` 43、`mem_support.rs` 10、`cmdlist.rs` 6、`descriptors.rs` 2）**~~ → ✅ **已完成分配处同步创建伴生纹理与构建期 EXE 直绑/显式 Pass 末尾 `SV_Depth` 写入改造（`tag: pre-oi009-native`，61 处真实 `shadow` 标记全部删除，`shadow: 62 -> 1`）**：
   - **实施结果**：全 `.text` 盘点全部 44 处深度目标创建点与 4 个活跃 `DSV|UAV` 目标（`T1 [0x08d41f58]`、`T2 [0x07b97610]`、`T3 [0x076585e0]`、`T4 [0x07665bc8]`）；在 `img_init`/`img_ensure` 创建 `DSV|UAV` 纹理时当场同步创建 `DepthCompanion`（`R32/R16_TYPELESS`）与 `StencilCompanion`（`R8_TYPELESS`）挂入对象；构建期由 `pe_relinker` 改写 `0x0164752d` 直绑伴生 UAV、`0x01edb9a9` 标记纯 SRV 消费方 `T4` 直绑伴生 SRV（0 Blit）、`0x035d9a03`/`0x035da54f`/`0x025f4502`/`0x0248c283` 在写入 Pass 末尾显式写入 `SV_Depth`，删除 `get_or_create_uav_shadow`、`PlannedTexBarrier::is_shadow`、`DEPTH_UAV_COMPUTE_EPOCH`、`depth_uav_sync_check`、`DSV_HEAP_META_PTR` 与 `OMSetRenderTargets` 运行时同步钩子（详见 [OPEN_ISSUES.md](docs/native/OPEN_ISSUES.md) `OI-009`）。
2. ~~**M2 — `SLOT_MEMORY (t254)` / `SLOT_FAULTS (u253)` 缺页映射器（12 处 `SLOT_MEMORY`：`mem_support.rs` 10、`descriptors.rs` 2）**~~ → ✅ **光追关闭（用户决定）（不算修复，`tag: pre-rt-off`）：已删除 `t254`/`u253` 页目录、缺页映射器与 4,096 预留描述符槽位（`SLOT_MEMORY: 12 -> 0`）**：
   - **实施与保留结果**：新增 `config/gta6_settings.ini` `raytracing = off` 设置项，结合引擎自带 `CSettings` 非光追画质项与 4 个 BVH/TLAS 根门控让引擎走内置非光追路径，删除 `SLOT_MEMORY` / `SLOT_FAULTS` 运行时地址翻译桥；同时完整保留 `dxr.rs`、`XboxBvhBuilder` 7 个 IAT 重定向、`shaders.dxil.pak` 59 个光追着色器与 [RT_NATIVE.md](docs/native/RT_NATIVE.md) 取证文档供后续原生 `RayQuery` 使用。
3. ~~**M3 — `image.rs` `DEFAULT` 纹理 `Map/Unmap` 暂存镜像与 `TexUploadRing`（7 处 `UploadRing` + 3 处 `upload_ring`：`image.rs` 10）**~~ → ✅ **已删除 `TexUploadRing` 与逐纹理 `UPLOAD` `ImgStagingBuf`（第 22 步，`8ee5cf9` + `8c2e437`，`UploadRing=0, upload_ring=0`；水体高度场 `0x0291347b` 与 2 张启动期 `mflags=0x0989` 2D LUT 的纯 RAM `CpuTexLinearBuf` 硬件限制记入 `OI-010`）**：
   - **实施结果**：删除 `ImgStagingBuf`（逐纹理额外 `ID3D12Resource`）、稀疏裸 `res.Map` 回退，以及整套 `TexUploadSlot` / `TexUploadRing` / `TEX_UPLOAD_RING` / `pending_upload_fence`（10 处 `UploadRing`/`upload_ring` 标记全部随机制删除）；初始化期一次性子资源上传（`Case 6`）、Windows Media Foundation 视频帧平面上传（`upload_tex2d_plane`）与 `mflags=0x0989` `Unmap` 统一走 `tex_cooked::upload_linear_subresources`（`AsyncTexPipe`）。
4. ~~**M4 — `fsr.rs` 伪造 `BuiltinFsrContext` 与空操作 `ffxDispatch`（0 处标记，违反 `AGENTS.md §1.4`）**~~ → ✅ **已删除（第 23 步，`a3504ed`）**：
   - **实施结果**：删除 `BuiltinFsrContext`、假 `halton`/分辨率/版本查询以及 `gta6_native_fsr_dispatch` 空操作返回 `FFX_API_RETURN_OK` 兜底，顺带删除死辅助函数 `cmdlist::native_list_raw` 与 `device::d3d12_device_raw`；仅在安装原生 PC `amd_fidelityfx_dx12.dll` 时直通调用，未安装时如实返回 `FFX_API_RETURN_ERROR_RUNTIME_ERROR`（`output_count = 0`）。
5. ~~**M5 — `vmem.rs` Xbox 物理页框号 PFN→VA 映射表（`pid_to_va` / `resolve_pfn_va`，0 处标记，违反 `AGENTS.md §1.2`）**~~ → ✅ **已删除（第 24 步）**：
   - **实施结果**：全 `.text` 扫描与反汇编（`0x0555b0f0`、`0x055aa6a0`、`0x0221ba60`、`0x0221b780`、`0x04ffd900`）证实 `[0x071bfb10]`（`RVA_VM_VA_TABLE`）仅作为 `0x04ffd900` 返回给 `DStorage OPT_PAGE_DEST` 的 `u64*` 页目标数组；改为在 `vmem_commit_pages` 映射时直接将真实 64 位 PC 虚拟地址 `pool_base + vpage * 65536` 写入 `[0x071bfb10][vpage]`（初始化与解除映射时清零），`pc_storage.rs` 直接解引用写入目标 RAM，彻底删除 21 位打包假 PFN 表 `pfn_packed`、`RVA_VM_SET_PAGE_PID`、`VmemPool::pid_to_va`、`vmem::resolve_pfn_va`、`gta6_native_vmem_resolve_pfn_va` 导出与 `pc_platform::resolve_phys_page_host_ptr` 跨 DLL PFN 回调。

---

## 七、关键词统计不到的运行时转换与第 5 轮终态复核（按调用频率从高到低排序，同步自 `BRIDGE_INVENTORY.md` `2169cee`）

> **盘点标准**：严格对照 `AGENTS.md §1`——**“运行时收到 Xbox 的格式、对象、地址、语义，再转换成 PC 的，就是桥，不管函数叫什么名字”**。
> **2026-12-12 第 5 轮第一阶段全量复核与拆桥更新（`11ea75d` → `2169cee`）**：
> - 旧版（12-09）本节曾将多项标记为“已删”，但第 5 轮基于实码逐条核查（见 [BRIDGE_INVENTORY.md](docs/native/BRIDGE_INVENTORY.md)）发现仍有真实运行时桥或伪造结果残留，并升级 `tools/arch_guard/bridge_guard.py` 补齐 16 类真实桥模式、`_x` 导出、`r2_08_patches.rs` 与 `R2 剩余数` 统计（修前 `6` → 修后基线 `71`、`R2 剩余 = 10`）。
> - 经 Wave 1～4（提交 `33068c5`～`2169cee`）拆桥后，`bridge_guard` 标记降至 **`17`**（`run_cs211_guard: 4`、`CpuTexLinearBuf: 3`、`DepthUavBlitter: 5`、`sys_raw_srv_for_pc_buffer_va: 2`、`resolve_cbv_base_off: 3`），`Xbox 风格导出 = 0`，`R2 剩余数` 由 `10` 降至 **`7`**（`R2-01`、`R2-06`、`R2-08`、`R2-11` 已原生化；剩余 7 项与平台 GDK/Bink 边界如实列于下表与 `BRIDGE_INVENTORY.md`）。

| 序号 | 调用频率 | 当前定性（`2169cee`） | 文件与行号 | 现状与第 5 轮拆桥结果 |
|---:|---|---|---|---|
| **R2-01** | **每次绘制或屏障** | **原生**（✅ 第 5 轮清零） | [cmdlist.rs](runtime/native/src/cmdlist.rs)；[pe_relinker/src/main.rs](tools/pe_relinker/src/main.rs) | 常规增强屏障已构建期原生化；第 5 轮 `dd05f1f` 补丁 `.rdata 0x0674e3b4`（`UNDEFINED -> SYNC_ALL`）删 `cl_flush_alias_rage/gfx/comp` 无条件全局屏障，`2169cee` 证实 RAGE 自发 `UAV_NULL` 屏障并删 `emit_rtas_global_barrier` / `emit_uav_barrier_none`（全库 `grep = 0`） |
| **R2-02** | **材质/程序创建、资源更新和录制** | **原生** | [descriptors.rs](../../runtime/native/src/descriptors.rs)、[cmdlist.rs](../../runtime/native/src/cmdlist.rs)、[重链接器](../../tools/pe_relinker/src/main.rs) | `3c955fc`：固定 PC 绑定与增量；三个录制段整体替换，预建表使用原生句柄，内联更新直接建视图，TLAS VA 随视图存储。G6DX v2 取消逐阶段根重排。组快照只复制现成的 CPU 描述符，绘制时不解析旧位域、查源堆或创建视图。 |
| **R2-03** | **每次绘制** | **桥**（剩余） | [pe_relinker/src/main.rs](tools/pe_relinker/src/main.rs)；[cmdlist.rs](runtime/native/src/cmdlist.rs)；[pipeline.rs](runtime/native/src/pipeline.rs) | `RECTLIST(17)->TRIANGLELIST(4)` 已在 `0x0003258a` 构建期原生化，`OI-012` 分裂镜像已于 `c1f07aa` 删除；但 `cl_topology` 仍为 `OI-009` Blit 恢复保存 `st.topology`，`pipeline.rs` 仍保留 `OI-014` `topology_type==19` 挂载离线 GS（PC D3D12 无 `RECTLIST` 硬件原语） |
| **R2-04** | **每次绘制**（每帧数次） | **桥**（剩余） | [cmdlist.rs](runtime/native/src/cmdlist.rs)；[mem_support.rs](runtime/native/src/mem_support.rs) | `dd05f1f` 已删除 `stride==0` 假签名静默跳过；剩余 **OI-011** `run_cs211_guard`（4 处标记：PC D3D12 硬件规范 `ThreadGroupCountX <= 65535`，GPU 原子写入的间接派发参数需 1 线程 guard CS 折叠） |
| **R2-05** | **每帧 / 每次创建** | **桥**（剩余） | [descriptors.rs](runtime/native/src/descriptors.rs)；[image.rs](runtime/native/src/image.rs) | Xbox 格式编号 `118..120` 与 RTV/DSV/Sampler 已原生化；但 CBV→RAW SRV、Structured→RAW SRV/UAV、`StencilCompanion` 格式/PlaneSlice 重定向与持久区镜像双写仍在；`3c955fc` 已删 TLAS 槽旁表和绘制期懒建，内联资源更新仍创建视图，不能将本项改成原生 |
| **R2-06** | **每帧**（~`10..40` 次） | **原生**（✅ 第 5 轮清零） | [cmdlist.rs](runtime/native/src/cmdlist.rs)；[queue.rs](runtime/native/src/queue.rs)；[pe_relinker/src/main.rs](tools/pe_relinker/src/main.rs) | 第 5 轮 `c1f07aa` + `ba016fe` 彻底拆掉 `OI-012` / `BD-016`：`cl_signal_sync`/`cl_wait_sync` 改调 RAGE 原生 `CloseCL` + 追加 `NODE_TYPE_NATIVE_SIGNAL(4)`/`WAIT(5)` 节点至 `sga::SubmissionThread`（`0x02482217`），整段删除 `split_compute_cl_for_wait`、`vb_views`/`ib_view`/`split_cls` 与 `record_write64`（`-725` 行，`grep = 0`） |
| **R2-07** | **每帧** | **桥**（部分已拆，余 `OI-009`） | [cmdlist.rs](runtime/native/src/cmdlist.rs)；[mem_support.rs](runtime/native/src/mem_support.rs) | 第 5 轮 `9ea4de8` 拆全部 3 个 `_x` 帧事件导出换 DXGI Waitable SwapChain，`c1f07aa` 拆 `cl_copy_tex_x` 换 7 参 `CopyTextureRegion`，`500bb98` 拆 `do_copy_mem` CPU `memcpy`；Present 与视频上传已原生；仅余 **OI-009** `DepthUavBlitter` 全屏 `SV_Depth` 回写（5 处标记，PC D3D12 禁止 `DSV|UAV` 同体） |
| **R2-08** | **每次创建 / 流送** | **原生**（✅ 已原生化） | [r2_08_patches.rs](tools/pe_relinker/src/r2_08_patches.rs)；[image.rs](runtime/native/src/image.rs) | 328 处构建期 EXE 补丁将 Xbox `DXGI_FORMAT` 静态改写为 PC 格式，运行时 0 `pc_dxgi_format` 转换（`2169cee` 删除死补丁 `r2_08_copytex_0x555eaa5`） |
| **R2-09** | **每次创建 / 流送** | **桥**（部分已拆，余 2 处） | [tex_layout.rs](runtime/native/src/tex_layout.rs)；[image.rs](runtime/native/src/image.rs) | RPF9 离线 PC 线性化无运行时解块；第 5 轮 `500bb98` 拆 `TEX_MAPPER_META`、`2169cee` 拆 `XgLayoutOut`/`XgPlaneOut`/`XgMipOut` 与 `tex_compute_layout`（改 PC `GetCopyableFootprints`）。剩余 `query_sparse_tiling`（`0x003441f0`）与 `.ttpf` `tex_stream_alloc_info`（`0x051fbd80`）仍调 `tex_layout.rs` RDNA2 addrlib |
| **R2-10** | **每次创建 / 启动一次** | **桥**（伪造已清零，余包装） | [pipeline.rs](runtime/native/src/pipeline.rs)；[shader_compiler/src/main.rs](tools/shader_compiler/src/main.rs) | 第 5 轮 `dd05f1f`/`2169cee` 删死导出 `serialize_root_sig` 与 `shared_empty_root_sig` 改为真实 PC SM 6.6 根签名；`be0789f` 全量可重放重建 `shaders.dxil.pak`（240/240 `TL_PS_*` 修复 + 内建 7 键 `fold_1d_4x`）、删 `eff_key[1]^=0xA5` 并 100% 离线预热 PSO（`2,677/2,677` + `80,823/80,823`）。剩余 `NativePso*` 包装、`create_root_sig` DXBC 查表与 `OI-014` GS 挂接 |
| **R2-11** | **启动一次** | **原生**（✅ 第 5 轮清零） | [cmdlist.rs](runtime/native/src/cmdlist.rs)；[queue.rs](runtime/native/src/queue.rs) | 设备/队列/分配器已原生；第 5 轮 `dd05f1f` 删除 `create_command_signature` 假 `stride=0` 签名与 `queue_ts_freq_rage` 假 `100M` 回退，`query_refresh_rage` 改调真实 Win32 `EnumDisplaySettingsW` |

> **补充记录（非 R2 编号但同属第 5 轮已拆 / 剩余项）**：
> - **已拆（`grep = 0`）**：`BD-011`（`NativeRtasBuilderObj` + `RageBatchedRtasDesc2` + `morton` + `rehydrate`）、`gta6_native_big0_gpu_va`/`big0_cpu_to_gpu_va`、`Transform3x4` Pool A/B/C UMA 镜像（`DEFRAG_XFORM_MIRROR`/`FRAME_XFORM_BUMP`/`HEAP_XFORM_BLOCKS`）、`gpu_va_for_cpu_upload_ptr`、`cl_write64`/`record_write64`（改为原生 `TIMESTAMP` QueryHeap）、`image.rs` `cpu_acc==2` 假全零回退、全部 13 项 `gta6_native.def` 伪造结果、33 条 `hc_*` 假 `S_OK` 与 11 项 `pc_xgameruntime`/`pc_bink` 假磁盘/配额/OS/用户名/进度/复合队列/HRESULT 吞错。
> - **剩余**：`OI-010`（`CpuTexLinearBuf`: 3）、`OI-017`（`R-04` `sys_raw_srv_for_pc_buffer_va`: 2 + `BlasGeomMetaArena`/`InstMetaRing`）、`OI-018`（`resolve_cbv_base_off`: 3），以及 `pc_xgameruntime.rs`/`pc_bink.rs`/`pc_storage.rs` 的剩余 GDK/Bink/DStorage ABI 边界与 33 项 `platform` 假桩/常量（全量逐条见 [BRIDGE_INVENTORY.md](docs/native/BRIDGE_INVENTORY.md)）。

