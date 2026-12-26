# GTA VI Windows 原生 D3D12 图形后端设计文档（已审定并经静态审计修订）

> **前置盘点依据**：[rage_graphics_inventory.md](docs/native/rage_graphics_inventory.md)
> **架构铁律**：严格遵守 [AGENTS.md](AGENTS.md) —— 独立内存（RAM）+ 独立显存（VRAM），**构建期**用 `tools/pe_relinker` 整函数替换 RAGE (`sga`) 图形平台层，**运行时零 Xbox COM 接口/vtable、零 GPU VA 翻译表、零 `MEM_WRITE_WATCH`/影子拷贝、零内联 PM4**。
> **状态**：**已审定并完成 8 项修订与静态审计（2026-12-06）**，按 `Phase 0 → 1 → 2 → 3 → 4` 自主推进。

---

## 0. 总体架构、模块边界与迁移共存方案（修订 #1）

```mermaid
flowchart TD
    EXE["gta6pc.exe (pe_relinker 表驱动整函数替换)"] -->|"IAT 尾跳替换 ~115 个 sga 函数"| NAT["runtime/native/ (gta6_native.dll)"]
    EXE -->|"平台服务导入 (最终不含图形)"| PLAT["runtime/gta6_win/ (仅留音频/输入/文件/存档/视频)"]
    PLAT -.->|"仅迁移期单向临时衔接 (记入 BRIDGE_DEBT.md，Phase 3 删到 0)"| NAT
    NAT -->|"直接调用 Windows 原生 API"| D3D["d3d12.dll + dxgi.dll (PC D3D12 / ReBAR / DXR 1.1)"]
    NAT -->|"离线烘焙只读资产"| ASSETS["shaders.dxil.pak + rpf_textures_pc.pak + cooked .ttpf"]
```

### 0.1 模块边界
1. **新目录 `runtime/native/`（独立 crate：`gta6_native`，产出 `gta6_native.dll`）**：
   - 所有原生 D3D12 图形后端代码与夜间安全设施（WARP 开关、GPU 看门狗、Job Object、熔断器、安全诊断构建支持）均写在 `runtime/native/`。
   - `runtime/native/` **零依赖 `runtime/gta6_win/`**，绝不定义任何 `XboxDevice` / `XboxCommandList` / `XboxResource` / `XboxDescriptorHeap` COM 包装对象；引擎结构体字段中直接存放原生 `ID3D12Device10*`、`ID3D12GraphicsCommandList7*`、`ID3D12Resource*`、`ID3D12Fence*`、原生 `D3D12_CPU/GPU_DESCRIPTOR_HANDLE` 与真实 PC GPU VA。
2. **`tools/pe_relinker` 表驱动整函数替换 + 原始字节校验**：
   - 将 `pe_relinker` 泛化为声明式替换表 `FnPatchSpec`，支持将任意 RVA 替换为：
     - 目标 DLL（`gta6_native.dll` 或 `gta6_win.dll`）导出函数（在 `.gta6pc` 节生成独立 IAT 槽 + `FF 25 [rip+disp32]` 间接尾跳跳板，函数入口写 5 字节 `E9 rel32`）；
     - 或内联 `ret` (`0xC3`) / 常量返回（如彻底消除 `clwb`）。
   - 每条替换项均绑定精确的 `expected_bytes` 校验与所属阶段注释，并严格遵守 **HC-1**（0 处触碰 RPF9 RSA-2048 `0x28ce530`、TFIT2 解密或 TOC 校验 `0x6bd040`/`0x8ec350`）。

### 0.2 迁移过渡期共存方案（修订 #1 拍板：采用方案 (a)）
选用 **方案 (a)：极简、单向、记入 `docs/native/BRIDGE_DEBT.md` 的临时衔接代码**，而不采用“开关后整体搭完再一次性切换”的方案 (b)。理由与约束如下：
1. **每一步可运行验证 + 桥行数持续下降**：Phase 1 每拆出一个子步（Device/Queue → `BIG0` → `sga::Buffer` → `sga::Image` → 稀疏纹理），游戏即可立即在 WARP 与安全诊断真卡上运行验证，并**同步删除** `runtime/gta6_win/` 中对应数百至数千行桥代码（净桥行数严格单调下降）。
2. **原生对象与遗留桥 O(1) 零查表衔接机制**：
   - Phase 1 之后，`sga::Buffer + 0x20` 与 `sga::Image + 0x20` 中存放真实 PC 原生 `ID3D12Resource*`，`+0x18` 存真实 CPU 指针，`+0x38` 存真实 PC GPU VA。
   - 未替换的 Phase 2/3 RAGE 代码直接对 `[obj+0x20]` 调用的 `IUnknown::Release` (`+0x10`)、`SetName` (`+0x30`)、`Map` (`+0x40`)、`Unmap` (`+0x48`)、`GetGPUVirtualAddress` (`+0x58`) 在原生 `ID3D12Resource` 上虚表槽位**完全一致**。
   - 当未替换的 Phase 2/3 RAGE 代码将 `[obj+0x20]` 传入尚未退场的 `gta6_win` 录制/描述符方法时，`gta6_win` 只需 1 次 O(1) 指针比较（`*(p as *const usize) == &RESOURCE_VTABLE as *const _ as usize`）即可区分遗留 `XboxResource*` 与真实原生 `ID3D12Resource*`，零哈希表、零锁。
   - Phase 0–2 期间，`gta6_win` 的 `pc_vram::init_gpu` 通过 `gta6_native.dll` 导出的临时 C 接口复用同一个原生 `ID3D12Device` / 队列 / GPU 看门狗，杜绝双设备。
3. **债务清零承诺**：全部临时衔接条目逐条登记于 [BRIDGE_DEBT.md](docs/native/BRIDGE_DEBT.md)，明确标注引入阶段与删除阶段，Phase 3 结束时清零为 0。

---

## 1. 夜间安全与 Phase 0 脚手架设计

在任何真卡运行之前，先在 Phase 0 落地以下安全硬约束：

1. **WARP 软件渲染器优先验证（`GTA6_ADAPTER=warp`，默认关闭）**：
   - `GTA6_ADAPTER=warp`（同时兼容旧开关 `GTA6_WARP=1`）走 `IDXGIFactory4::EnumWarpAdapter()`。
   - 设备初始化时主动探测并日志输出适配器能力矩阵：`ResourceBindingTier`、最大 Shader-Visible 描述符堆容量、`MeshShaderTier`、`EnhancedBarriersSupported`、`GPUUploadHeapSupported`（ReBAR）、`RaytracingTier`、4 类描述符句柄增量（`CBV_SRV_UAV` / `SAMPLER` / `RTV` / `DSV`）。
   - 若 WARP 不支持某项特性（如 `GPUUploadHeapSupported == false` → 自动回退原生 `UPLOAD` 堆；若 WARP 描述符堆上限受限 → 仅 WARP 路径缩减 Region 0 环形容量并明确日志记录；若不支持 DXR/MeshShader → 明确日志记录回退/跳过），**绝不改变原生真卡后端设计**。
   - 任何新写或改动的 GPU 代码，必须先在 WARP + Debug Layer 零错误跑通，才允许进入真卡测试。
2. **GPU 看门狗 + 熔断器 + Job Object（默认开启，独立于 D3D12 桥）**：
   - 40 GiB Windows Job Object（`JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`）在入口最早阶段挂接。
   - 250 ms 熔断线程：检查 `GTA6_MAX_SECONDS`（真卡诊断运行强制 ≤ 120 秒）、主机可用物理内存下限（≥ 5 GiB）、本地 VRAM 硬上限、`GetDeviceRemovedReason()`（遇到 `0x887A0005` / `0x887A0006` / `0x887A0007` 立刻 `TerminateProcess`）。
   - **独立 GPU 队列 Fence 看门狗线程（`GTA6_GPU_WATCHDOG_MS`，真卡诊断默认 1000 ms；WARP 下自动放宽或关闭以避免软件渲染误杀）**：每 100 ms 轮询全部已注册原生队列的 `(submitted_fence, fence->GetCompletedValue())`；一旦存在未完成提交且**连续超过 1000 ms 无任何队列 fence 前进**，立刻置全局 `SUBMISSION_FROZEN = true` 阻断全部后续 `ExecuteCommandLists`/`Present`，落盘最后提交摘要日志后立即 `TerminateProcess(GetCurrentProcess(), 0xDEAD_6900)`。
3. **严禁 DRED + 异步计算串行化诊断开关**：
   - **彻底关闭 DRED**：`runtime/native/` 永不启用 DRED；同时清理旧桥 `pc_vram.rs:1034` 与 `pc_cmdlist.rs:487` 中 `GTA6_D3D12_DEBUG=1` 隐式开启 DRED 的隐患（仅 `GTA6_DRED=1` 显式要求才允许，夜间真卡一律关闭）。
   - **异步计算串行化诊断开关（`GTA6_DIAG_SERIALIZE_COMPUTE=1`，默认关闭）**：开启时将所有 `COMPUTE` 队列提交串行化至主 `DIRECT` 队列顺序执行，规避“异步计算挂起”风险。
4. **安全诊断构建开关（默认关闭，不进入正式产物）**：
   - **离线着色器安全诊断包（`tools/shader_compiler --safe-diag`）**：
     - 静态审计确认 `gfx10_dxil` 已有主 CFG 循环计数器（`lower.rs:11770-11804`，`VICTORY_SHADER_LOOP_LIMIT`）及 View 堆索引上限（`shader.rs:413-420`，`VIEW_LIMIT`），而 `lds_float_min_max()`（`lower.rs:5021-5036`）尚缺上限。
     - 在 `tools/shader_compiler` 新增 `--safe-diag`（默认关闭；正式构建保持 `loop_limit=0, view_heap_limit=0` 零额外指令）：开启时输出独立 `assets/shaders_diag.dxil.pak`，启用保守循环上限（主 CFG + `lds_float_min_max` CAS 上限）与 View 堆边界截断（豁免 `memory()` 或截断到堆尾安全 NULL 槽）。运行时仅当 `GTA6_DIAG_SHADERS=1` 时优先加载 `shaders_diag.dxil.pak`。
   - **间接派发参数上限（`GTA6_DIAG_SAFE_INDIRECT=1`，默认关闭）**：诊断构建下限制直接/间接 `Dispatch`/`DispatchMesh`/`Draw*` 参数上限并防止畸形 GPU 参数引发长时间挂起。
5. **单次真卡熔断红线**：只要当晚真卡上触发过一次看门狗或熔断器，立即停止全部后续真卡运行，全部改用 WARP 验证并在 [PROGRESS.md](docs/native/PROGRESS.md) 记录根因。全部构建/运行/测量均通过 `<gpu-queue>/queue.ps1 -Run -Owner native-port` 排队。

---

## 2. 内存模型（离散 RAM + 离散 VRAM，修订 #4、#5、#7、#8）

### 2.1 四类资源堆分配决策矩阵（含 CPU 读缓冲隔离，修订 #4）

静态审计 `Buffer::Map` (`0x5121690`) 的全部 24 个调用点及 `build/staging_audit.txt`（200 帧全量 439 个活跃映射对象）表明：
- `Buffer::Map` 的所有调用方均通过 `[map_ctx + 0x3c]` 显式传入访问位：`bit 0 (0x1) = READ`，`bit 1 (0x2) = WRITE`，`bit 2 (0x4) = NO_WAIT/DISCARD`（例如 `0x51aab0`、`0x13a0840`、`0xb96f50`、`0x524dab0` 传入 `1`；`0x7063a0`、`0x3a01190` 传入 `5`；`0x4f4210`、`0xa05ce0`、`0x13363b0`、`0x329a300`、`0x329a8b0`、`0x33a6160`、`0x442f760`、`0x53e6370`、`0x5121550` 传入 `2`）。
- 实测全量 439 个活跃 `Map` 对象中：**406 个（92.5%）是 GPU→CPU 只读回读资源**（346 个 8B 非 UAV `CopyBufferRegion` 回读缓冲 + 56 个 GPU UAV 写/CPU 只读缓冲 + 4 个 GPU 写回读纹理），仅 33 个为 CPU→GPU 写入对象（19 个 UAV 标志环缓冲 + 2 个 1.5 MB 非 UAV 缓冲 + 12 个 Bink YUV 平面）。
- **修订 #4 硬规则**：**绝不将任何会被 CPU 读取的缓冲放进写合并（Write-Combined）的 `GPU_UPLOAD` 堆！**

| 资源类别 | 判断条件（创建期一次性决定） | 目标 PC D3D12 堆 | 访问与同步语义 |
|---|---|---|---|
| **Class A：CPU 只写 / GPU 读缓冲**（持久 CBV、动态 VB/IB、`BIG0_R0` 瞬态环、骨骼/蒙皮/粒子/材质动态缓冲） | `sga::Buffer` 且非 UAV（`+0x0e` 无 UAV 标志）、非回读目标（排除 346 个 8B 回读等 CPU-read 缓冲），满足 `mem_flags & 3 > 1` 或动态/CPU 写标志或属于 `BIG0_R0` | **`D3D12_HEAP_TYPE_GPU_UPLOAD`**（ReBAR 显存持久映射；无 ReBAR / WARP 自动回退原生 **`UPLOAD`**） | 创建即持久 `Map()`，`sga::Buffer+0x18` 存真实 CPU 指针，`+0x38` 存真实 PC GPU VA；CPU 顺序写直达显存，**零拷贝、零 `MEM_WRITE_WATCH`、零 `clwb`**。若某类 Class A 缓冲在静态/诊断审计中发现存在 CPU 读（例如读改写），则改分入 **Class A-Cached**（WB CPU 缓冲 + 显式上传，绝不 WC 读）。 |
| **Class B：GPU 独占 / GPU 写资源**（全部 RenderTarget、DepthStencil、纹理、`BIG0_R1`/`BIG0_R2`、`cs_211` 剔除与 `ExecuteIndirect` 缓冲、纯静态烘焙网格、BVH 缓冲） | 所有 `sga::Image`；含 UAV/RT/DSV 标志且无 CPU 读的 `sga::Buffer`；`BIG0_R1`/`R2`；纯静态只读初始化缓冲（`mem_flags & 3 <= 1` 且无动态写标志） | **`D3D12_HEAP_TYPE_DEFAULT`**（按需加 `ALLOW_UNORDERED_ACCESS` / `ALLOW_RENDER_TARGET` / `ALLOW_DEPTH_STENCIL`） | 纯显存最高带宽；初始化带 CPU 数据时**一次性**经原生 `UPLOAD` 暂存环 `CopyBufferRegion` / `CopyTextureRegion` 上传。对 19 个含 UAV 标志但由 CPU `Map(mode=2)` 写入的环缓冲，使用 `DEFAULT + UAV` 配对持久映射 `UPLOAD` 暂存，仅在 `Unmap(WRITE)` 时发单次 `CopyBufferRegion`。 |
| **Class C：GPU 写 / CPU 回读资源**（346 个 8B 回读缓冲、56 个 UAV 写回读缓冲、4 个回读纹理、`QueryHeap` `0x02481aa0`） | `QueryHeap` 解析缓冲；创建期标记 CPU 回读或首次 `Map(mode & 1)`（READ）的 `DEFAULT` 缓冲/纹理 | **GPU 侧 `DEFAULT`（按需 `+ UAV`）+ 配对 WB 缓存 `D3D12_HEAP_TYPE_READBACK`**（纯 `CopyBufferRegion` 终点的 8B 缓冲与 `QueryHeap` 可直建于 `READBACK`） | GPU 写入 `DEFAULT` 后经 `CopyBufferRegion(DEFAULT -> READBACK)` + Fence 完成；CPU `Map(READ)` 读 WB 缓存的 `READBACK` 指针（高速 L1 命中），**`Unmap(READ)` 恒为空操作，绝不回写覆盖 GPU 输出**。 |
| **Class D：显示表面（SwapChain Backbuffer）** | `sga::Image` 且 `[img+0x44] & 0x08` (`ALLOW_DISPLAY`) | **`IDXGISwapChain4::GetBuffer(i)` 原生后备缓冲** | 不再走 `CreateCommittedResource3` 伪造显示面；`sga::Image` 直接持有 SwapChain 第 `i` 帧真实 `ID3D12Resource*`。 |

### 2.2 `BIG0` 彻底解耦设计（替换 `0x05c5ff00` / `0x01e86440` / `0x0247ac20` / `0x02473090`）
1. **原 Sub-0a / 0b（`[0x75df188]`，11 MiB）**：移出 `BIG0`，由原生 `ID3D12DescriptorHeap` 独立管理（见 §3.1）。
2. **原生 `BIG0_R0`（动态 CPU 瞬态环，27 MiB 三缓冲）**：独立 `D3D12_HEAP_TYPE_GPU_UPLOAD`（无 ReBAR/WARP 回退 `UPLOAD`）缓冲，持久 `Map()` 得到 `r0_cpu_base` 和真实 `r0_gpu_va`；填入 `[0x75df138]`/`[0x75df140]`/`[0x75df1b8]` = `r0_cpu_base`，完整复用 RAGE 环节点 `[0x75df1c0]`，任意 `BIG0_R0` 指针的 GPU VA 均为 O(1) 加减 `r0_gpu_va + (p - r0_cpu_base)`。
3. **原生 `BIG0_R1`（47 MiB GPU 暂存）**：独立 `D3D12_HEAP_TYPE_DEFAULT + ALLOW_UNORDERED_ACCESS` 缓冲，真实 PC GPU VA。
4. **原生 `BIG0_R2`（100 MiB `cs_211` 剔除与 `ExecuteIndirect` 间接参数，双缓冲）**：独立 `D3D12_HEAP_TYPE_DEFAULT + ALLOW_UNORDERED_ACCESS` 缓冲，与 `BIG0_R0` 物理隔离，彻底根除跨队列撕裂（Bug #3）。

### 2.3 边界 A 静态审计结论（修订 #5：全部从分配源头原生化，零运行时区间判断）
已对边界 A 全部 9 个入口完成完整静态反汇编追踪：
1. **持久 `0x04ecc800` 的全部 6 个调用者**（`0x15e6c70`、`0x4ec5a70`、`0x4ec5bb0`、`0x4ecc510`、`0x501f530`、`0x5bdb950`）：
   - **100% 已经持有 `sga::Buffer*`（`rsi`）或 `sga::Image*`（`rdi`）**；原版只在 `0x55ac2b0` 返回 `false`（跳过 `CreatePlacedResourceX` 导致 `[obj+0x20]==NULL`）时才进入 `0x04ecc800`。
   - **原生方案**：原生 `sga::Buffer::Init` (`0x6dc20`) 与 `sga::Image::Init` (`0x193de10`) **始终**为每个对象创建原生 `ID3D12Resource*` 存入 `[obj+0x20]`，并替换上述 6 个视图创建函数（废除 `0x04ecc800`），直调原生 `ID3D12Device::CreateShaderResourceView(obj->d3d_res, &desc, cpu_handle)`。
2. **瞬态 3 个入口**：
   - `0x04d9dce0`：唯一活跃调用者 `0x4e51a90` **始终**通过 `0x4d9f3e0` 从 `BIG0_R0` 分配（闲置跳板 `0x4d9dcc7→0x4d9dcd0` 全二进制 0 调用、0 指针引用）。
   - `0x04e32500`：唯一活跃调用者 `0x4e32330` **始终**通过 `0x4e32420` 从 `BIG0_R0` 分配（闲置跳板 `0x4ff02c7→0x4ff02d0` 全二进制 0 调用、0 指针引用）。
   - `0x04e31bb0`（固定 `0x7fc` B）：唯一调用链 `0x4e310f0 → 0x4e31b30 → 0x4e31ba0 → 0x4e31bb0` **始终**通过 `0x4e319c0 → 0x31e30` 从帧环池分配。
   - **原生方案**：`0x04d9dce0` / `0x04e32500` 静态已知来源即 `BIG0_R0`，直接 O(1) 算偏移建原生 SRV；将 `0x4e310f0` 的 `0x4e319c0` 分配（或 `0x31e30` 池 1）直接改由 `BIG0_R0` (`GPU_UPLOAD`) 承载。**全路径零运行时地址区间判断、零 `MEM_WRITE_WATCH`！**

### 2.4 41 个 `Pool1/Pool2/Size` 引用函数的逐个审计结论（修订 #7）
静态扫描确认全二进制共 **41 个**函数引用 `0x9e1dac0` (`Pool1_Base`)、`0x9e1dac8` (`Pool_Size`)、`0x9e1dad0` (`Pool2_Base`)，分为 3 类：
1. **已纳入 `sga` 替换列表（11 个）**：`0x0006dc20`、`0x0193de10`、`0x04d9dce0`、`0x04d9f200`、`0x04e31bb0`、`0x04e32500`、`0x04ecc8f0`、`0x04eecb40`、`0x05121690`、`0x00ea6c60`（Phase 4）、`0x02490a20`（Phase 4）。
2. **纯范围判断/VA 转换（12 个，置零后安全短路）**：
   - 纯 Pool1→Pool2 转换（8 个）：`0x00075480`、`0x00acfb80`、`0x004b21d0`、`0x04f80240`、`0x056ac000`、`0x04fd2940`、`0x04fd2980`、`0x009799e0`（贴图锁定位转换，随 `Image` 替换一并审计）。
   - 析构/释放前“是否属于 GPU 池”跳过检查（4 个）：`0x00003ab0`、`0x000bc0e0`、`0x0055dce0`、`0x04f7c3c0`——注意它们判断“若属于 Pool1/Pool2 则不走普通 CPU 堆释放”，因此凡由 `runtime/native/` 分配的 GPU 缓冲指针必须确保不会误落入这 4 个普通 CPU 释放入口（或将原生 GPU 释放入口 `0x1086b0` 与之解耦，Phase 1.3/1.5 逐一验证）。
3. **绝对不能在替换前直接置零的 18 个 RAGE 虚拟/物理页池函数（审计重大发现！）**：
   - `0x000f7c20` 与 `0x04f8ef80` 含有**硬性 `int3` 断言**（地址不在 `[Pool1..Pool1+Size]` 直接崩溃！）；
   - `0x01e6c110`、`0x00f2c470`、`0x0221b9e0`、`0x0221bad0`、`0x04f8ed40`、`0x04f8f330`、`0x052384c0`、`0x00121c70`、`0x0034bc70`、`0x003716a0`、`0x043c4830`、`0x043c4850`、`0x043c4fc0`、`0x04fd2620`、`0x04fd2870`、`0x04ffd920` 均以 `Pool1_Base`/`Pool2_Base` 为基址按 `<< 16` / `>> 16` 做 64 KiB 页号换算。
   - **原生实施策略**：Phase 1.1–1.4 期间保持 `Pool1/Pool2`（或 RAGE 自身在 `0x01e6c456` 已支持的单池 `Pool1 == Pool2` 模式）完整工作；**仅在 Phase 1.5 将整套稀疏页池/流送分配器（上述 18 个函数所在子系统）整体替换为原生 `CreateReservedResource` + `ID3D12Heap` + `UpdateTileMappings` 之后，才将 `Pool1=Pool2=Size=0`**。

---

## 3. 描述符、视图、PSO 与根签名模型（修订 #2、#3、#6）

### 3.1 原生描述符堆与步长（修订 #3）
1. **容量覆盖游戏完整索引空间（`1,245,184` 槽）**：
   - 实测游戏在 `0x2478440` 请求 **1,245,184** 个 Shader-Visible CBV/SRV/UAV 槽（Heap 0 持久槽 `0..360,448` + Region 0 每帧瞬态环槽 `360,448..1,245,184`）；1,000,000 上限会导致 Region 0 越界全黑。
   - **原生真卡堆**：创建 **1,245,184** 槽（Tier 3）原生 Shader-Visible `CBV_SRV_UAV` 堆 + **2,048** 槽原生 Shader-Visible `SAMPLER` 堆 + 仅 **360,448** 槽的 CPU-only 镜像堆（仅镜像 Heap 0 持久区供 `CopyDescriptors` 作为源；Region 0 不需要 CPU 镜像，节省 74% 内存）。
   - **WARP 回退（仅 WARP）**：Phase 0 实测 WARP 最大描述符堆容量；若 WARP 仅支持 ≤ 1,000,000 槽，仅在 `GTA6_ADAPTER=warp` 下收缩 Region 0 环大小并打日志。
2. **RX 9070 描述符增量核实与全部 32 字节硬编码替换清单**：
   - 在 Phase 0 能力探测中实测并记录 RX 9070 与 WARP 的 4 类 `GetDescriptorHandleIncrementSize` 值（预计 RX 9070 CBV/SRV/UAV=32 B，RTV/DSV/Sampler 按驱动实测值直接透传给 RAGE，废除旧桥 `xbox_increment` 伪造 128 B 翻译）。
   - 全 `.text` 静态扫描（27 个引用 `0x75e7360..0x75e75e0` 函数 + 9 处 `[0x75e7000]` 引用）确认：堆初始化函数 `0x1c744f0`/`0x1cf3280`/`0x1f75f60` 均已动态查询增量；所有硬编码 32B 描述符拷贝或依赖 Xbox 硬件描述符位域的函数**全部纳入 Phase 2 替换表**：
     - 批量表拷贝：`0x04d9efc0` (`0x04d9efd0`)、`0x04eec8d0` (`0x04eec8e0`)
     - 单槽 32B `vmovups` 拷贝：`0x04fd2b50`、`0x04fd2bf0`、`0x04fd2c60`、`0x0555eb70`、`0x04e31bb0`
     - 内联 16B RDNA2 CBV 位域直写：`0x0006dc20` (`0x6de23`)、`0x04da8e70`、`0x04e6d0a0`、`0x04d9f510`、`0x04eeccb0`
     - 新增审出 `[0x75e7000]` 消费者：`0x01a0e040`、`0x02484aa0`、`0x0248ca60`、`0x04ecc830`

### 3.2 `shader_compiler` 约定审计与原生根签名直连（修订 #2）
基于对 3 个 `.dxil.pak`（25,575 + 52 + 72 个着色器）及 `gfx10_dxil` 源码的完整审计：
1. **`SLOT_MEMORY (t254)`、`SLOT_FAULTS (u253)`、`USER_VIEW_ADDRESS (0x101/0x102)`、`USER_VIEW_BIAS (0x103)`**：
   - `shaders.dxil.pak` 中 `USER_VIEW_BIAS = 0` 个；`t254`/`u253` **仅 59 个 RT 计算着色器使用**，全部 25,516 个非 RT 着色器使用数为 **0**。
   - **结论**：Phase 1–3 原生路径彻底不需要 `MEMORY_DIR_BUF`、`MEMORY_FAULTS_BUF`、`SlotMemoryMgr` 与 `XMEM_UAV_CACHE`（全部在 Phase 2/3 删除）；RT 着色器留至 Phase 4 专项处理。
2. **动态 CBV（`dyn_cbv` 边带表）**：
   - 0 个着色器使用 Root CBV；全部堆 CBV 均通过 `cbufferLoadLegacy` 访问。
   - 原生后端中 Class A 缓冲与 `BIG0_R0` 持久映射在 `GPU_UPLOAD` 上并拥有固定真实 PC GPU VA，创建 CBV 时直接写入原生堆，**彻底删除 `dyn_cbv` 边带数组与每帧重传逻辑**。
3. **`STRIDES_BUF (t255)` 审计与消除路线**：
   - 实测 `shaders.dxil.pak` 中 **6,857** 个着色器（VS=872, PS=9, CS=1321, MS=4655）因 `ResourceDescriptorHeap[dyn_idx]` 的动态类型/步长发射了 `t255` 读取，且旧桥被迫将所有 `StructuredBuffer` 压扁为 RAW `R32_TYPELESS`。
   - **Phase 2 离线消除方案**：审计 `gfx10_dxil/src/emit/lower.rs:5864, 6865, 10920`：
     - 凡静态可推导资源类型/步长（或单种 StructuredBuffer 绑定）的着色器，修改 `gfx10_dxil` 离线重新编译为原生 `StructuredBuffer` / `ByteAddressBuffer` / `ConstantBuffer` 加载（去掉 `t255` 与强制 RAW 降级）；
     - 若静态分析证实存在真正同一动态索引混用异构 `CBV`/`Buffer`/`Texture` 的着色器导致 SM 6.6 DXIL 规范下无法无元数据区分，则记入 [OPEN_ISSUES.md](docs/native/OPEN_ISSUES.md) 并仅对确需着色器保留精简原生方案（绝不退回旧桥 WC 读）。
4. **Root SRV（`t0=1, t1=4, t2=718, t3=8,930`）原生大缓冲策略（修订 #6）**：
   - **首选零开销路径**：将 Class A 缓冲与 `BIG0_R0` 分配在**足够大的连续原生缓冲 Slab**（如 64–256 MiB 连续原生 `ID3D12Resource` + 尾部零填充保护区）中，令 `t2`/`t3` 着色器的所有合法及轻度 SIMD 越界偏移均安全落在同一原生缓冲范围内；在根签名中直接声明原生 **`D3D12_ROOT_PARAMETER_TYPE_SRV`**，录制期直接 **`SetGraphicsRootShaderResourceView(param_idx, real_pc_gpu_va)`**（零每绑定描述符分配、零 `root_srv_base` 环形池、零 `resolve_gpu_va_to_res_slice` 查表！）。
   - **最后手段**：仅当回归验证明确证明某个特定 `t2`/`t3` 着色器在语义上依赖“精确边界越界必须返回 0（且无法被大缓冲零尾覆盖）”时，才对该特定着色器降级为 1-descriptor 有界表并在 `OPEN_ISSUES.md` 记明原因。

---

## 4. 命令录制、屏障、跨队列同步、Present 与生命周期（Phase 3）

- **原生命令列表录制**：`[GfxCtx + 0x127c8]`、`[CompCtx + 0x12348]`、`[sga::CommandList + 0x48]` 直接存放原生 `ID3D12GraphicsCommandList7*`；整函数替换全部 9 个内联快速路径（`0x32130`, `0x32520`, `0x56a20`, `0xbfa70`, `0x13e340`, `0x274750`, `0x248c2a0`, `0x248c6b0`, `0x248ce00`）、10 个 `ExecuteIndirect`、拷贝/清除/查询等 ~54 个 `sga` 函数。
- **原生 Enhanced Barriers**：替换全二进制唯二屏障刷出点 `0x000320e0` / `0x04da61b0`，直接将 RAGE 内部状态枚举编码为标准 PC `D3D12_BARRIER_GROUP` 调用 `ID3D12GraphicsCommandList7::Barrier`（无遗留 `tracked_state` 翻译桥）。
- **原生跨队列 Fence 同步**：替换 `0x006c6630` / `0x007d2150` / `0x02484ad0` / `0x0248ff40` / `0x0248ffd0` / `0x02482ae0` / `0x04fb0a50`；每个 RAGE 同步对象直接绑定原生 `ID3D12Fence`；录制期遇中段 `Wait`（如 `q=2`）当场闭合当前 CL 并开下一段 CL，由提交线程 `0x02481e90` 严格按 `Queue->Wait -> ExecuteCommandLists -> Queue->Signal` 顺序执行。
- **原生 SwapChain Present & 帧延迟回收**：`0x02481e90` 独占队列提交与 `IDXGISwapChain4::Present`（Flip Discard 3 缓冲 + Frame Latency Waitable Object），帧尾按各队列真实 `fence->GetCompletedValue()` 回收 `RetireRing` 中的原生资源、描述符槽与 Slab 子块。
- **D16→D24（修订 #7）**：已实测精度一致，不再额外处理；`sga::Image::Init` 直接映射为 `R24G8_TYPELESS` / `D24_UNORM_S8_UINT`。

---

## 5. Phase 4：光追（B1 前置审计发现）、原生 FSR 与平台服务清理（修订 #7）

1. **光追（RTGI）静态审计发现与路径**：
   - 经对 `shaders.rpf` 原始 GFX10 ISA 全量扫描，**全部 59/59 个游戏 RT 计算着色器**（36 `image_bvh_intersect_ray` + 23 `image_bvh64_intersect_ray`）**均在 `image_bvh*` 之外用 `global_load_*`（每着色器 6–460 条）手动解析 TLAS/BLAS 头、128 字节 RDNA2 BVH4 Instance 节点（kind 6）与命中三角形元数据**。
   - 因此“仅将单条 `image_bvh*` 替换为 `RayQuery`”无法独立运行，详情记入 [OPEN_ISSUES.md](docs/native/OPEN_ISSUES.md)。
   - Phase 4 首选 **B1-整环提升**（在 `gfx10_dxil` 离线识别并提升这 59 个着色器的整段 RT 遍历循环为标准 SM 6.5/6.6 `RayQuery` + 原生 DXR 1.1 `BuildRaytracingAccelerationStructure`，彻底删除 `XboxBvhBuilder_pc.dll` 与 `t254`）；若部分着色器遍历结构过于复杂无法完整离线提升，则记录原因并采用 **B2-原生 Compute BVH4**（在 `runtime/native/` 用原生 D3D12 直接驱动离线 DXIL，不经 `XboxBvhBuilder_pc.dll` 回调任何 Xbox ABI）。
2. **原生 FSR**：替换 `0x028ef1d0` / `0x028ef700`，直接传入原生 `ID3D12GraphicsCommandList7*` 给 PC 原生 AMD FidelityFX SDK。
3. **平台服务**：音频、输入、文件/流送、存档、Bink 视频（HC-2）留至 Phase 4 图形完全原生达标后再按需清理 Xbox ABI 外壳。

---

## 6. 细化分阶段执行路线（修订 #8：Phase 1 拆为 5 个可独立验证与提交的小步）

每步验收流程：**① WARP + Debug Layer 0 错误通过 → ② 若涉及真卡验证，经 `queue.ps1` 运行安全诊断构建（Debug Layer + GBV + ≤2 分钟 + GPU 1s 看门狗 + 无 DRED + 串行计算开关） → ③ `bridge_guard.py --report` 核验桥行数变化 → ④ 独立 git commit**。

| 阶段 / 子步 | 核心交付（`runtime/native/` + `pe_relinker` + `shader_compiler`） | 同步删除的桥代码（`runtime/gta6_win/`） | Tag / 验收标准 |
|---|---|---|---|
| **Phase 0：脚手架与夜间安全** | 新建 `runtime/native` (`gta6_native.dll`)；`pe_relinker` 表驱动整函数替换 + 字节校验；`GTA6_ADAPTER=warp` + 能力探测；独立 1s GPU Fence 看门狗 + 熔断器 + Job Object；彻底关闭默认 DRED + `GTA6_DIAG_SERIALIZE_COMPUTE`；`shader_compiler --safe-diag` 离线诊断包 + `GTA6_DIAG_SAFE_INDIRECT` | 迁出/消除 `GTA6_D3D12_DEBUG` 隐式 DRED 及重复安全初始化（净变化 ≤ 0） | WARP 能力探测 + Debug Layer 0 错误；安全诊断真卡短跑 0 错误 |
| **Phase 1.1：原生 Device / Queue / Watchdog 单源化** | `runtime/native` 持有唯一原生 `IDXGIFactory4`/`IDXGIAdapter3`/`ID3D12Device10`/原生队列/SwapChain 骨架，接入 GPU 看门狗 | 删除 `pc_vram.rs` 中重复的 Factory/Adapter/Device/Queue 创建代码 | tag `pre-native-phase1`；WARP + 安全真卡通过；桥行数下降 |
| **Phase 1.2：`BIG0` 5 子区彻底拆分** | 替换 `0x5c5ff00`/`0x1e86440`/`0x247ac20`/`0x2473090`；拆分独立 `BIG0_R0` (`GPU_UPLOAD`)、`BIG0_R1`/`R2` (`DEFAULT+UAV`) | **删除 `pc_platform.rs`/`pc_device.rs`/`pc_vram.rs` 中全部 `BIG0_WW` 写监控、16B 差分、`Big0QueueRing` DMA 代码** | WARP + 安全真卡通过；桥行数大幅下降（-600+ 行） |
| **Phase 1.3：原生 `sga::Buffer` + `RetireRing`** | 替换 `0x6dc20`/`0x2474690`/`0x5121690`/`0x4e8abe0`/`0x1b78860`/`0x1b788d0`/`0x2473240`/`0x2481aa0`；按 Class A (`GPU_UPLOAD` 大 Slab) / B (`DEFAULT`) / C (`DEFAULT+READBACK`) 分配，始终填充真实原生 `ID3D12Resource*` 与 PC GPU VA | **删除 `STATIC_BUF_WW`、`PRIVATE_WW_ARENAS`、`StaticBufWwTracker`、`PLACED_BUF_SRV_CACHE` 与 `Buffer` 映射桥** | tag `pre-native-memory`；WARP + 安全真卡通过；无黑脸、无 56 UAV 回读覆写；桥行数大幅下降 |
| **Phase 1.4：原生 `sga::Image` 生命周期** | 替换 `0x193de10`/`0x56f7fc0`/`0x47c8a0`/`0x4fb0380`/`0x4fb0460`/`0x4fb0540`/`0x108660`；原生 `DEFAULT` 纹理、`R24G8_TYPELESS`、`ALLOW_DISPLAY` 直连 SwapChain | 删除 `pc_device.rs`/`pc_vram.rs` 中 `Image` 创建与暂存桥代码 | WARP + 安全真卡通过；桥行数持续下降 |
| **Phase 1.5：原生稀疏纹理与页池退场** | 替换 `0x1e1cf60`/`0x1e6c110`/`0xf2c470` 及全部 18 个 Group 2 页池函数为原生 `CreateReservedResource` + `ID3D12Heap` + `UpdateTileMappings`；安全置 `Pool1=Pool2=Size=0` | 删除 `XMemAllocatePhysicalPages`/`XMemMapPhysicalPagesScatter`/`UpdateVirtualMemoryMappingsX` 桥代码 | WARP + 安全真卡通过；回归帧验证 |
| **Phase 2：描述符、视图、PSO、根签名** | 原生 1,245,184 槽 Shader-Visible 堆 + 360,448 槽 CPU 镜像堆；替换全部 ~35 个视图/32B 拷贝/PSO/RootSig 函数；离线审计消除 `t255` 与落实大缓冲直绑 Root SRV | **删除 `pc_descriptors.rs` 与 `pc_pipeline.rs` 全部桥代码** | tag `pre-native-descriptors`；WARP + 安全真卡通过；回归帧对比 |
| **Phase 3：命令录制、屏障、跨队列同步、Present** | 替换全部 9 个内联快速路径 + 10 个 `ExecuteIndirect` + 2 个原生 Enhanced Barrier + 跨队列 Fence（`q=2` 拆 CL）+ 提交线程与 `IDXGISwapChain4::Present` | **删除 `pc_cmdlist.rs`、`pc_device.rs`、`pc_vram.rs`、`pc_layout.rs` 全部剩余图形桥 + 清零 `BRIDGE_DEBT.md`** | tag `pre-native-cmdlist`；图形桥为 0；回归帧"是为了我妈才偷的"对比 Xbox 实机 + 帧耗时测量 |
| **Phase 4：DXR 1.1 / 原生 FSR / 平台服务清理** | 6 个 `sga::Bvh`（B1-整环提升或 B2-原生 Compute）+ 原生 PC FidelityFX + 按需清理平台服务 Xbox ABI | 删除 `pc_dxr.rs`、`pc_fsr.rs`、`XboxBvhBuilder_pc.dll` | Diffuse GI 点亮；最终回归帧对比与帧耗时验收 |
