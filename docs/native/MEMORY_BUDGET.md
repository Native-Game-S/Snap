# GTA VI Windows 原生版：进程内存账本与降内存记录（`MEMORY_BUDGET.md`）

## 1. 手玩闪退（`0xC0000409`）根因确认

- **证据副本**：`<local-workspace>/证据_手玩闪退_1208/`（`Report.wer`、`gta6_native.log`、`gta6pc.log`）。
- **异常与符号解析**：
  - `Report.wer`：`EventType=BEX64`，模块 `gta6_platform.dll`（`TimeDateStamp=0x6b177805`，与 `target/release/gta6_platform.dll` 及 `assets/gta6_platform.dll` SHA256 一致：`E8156BF844B82375BB633FCA1A9C0B879B17F1FA628C32680FE62CA93E4746AF`），故障偏移 `+0x7eee1`，异常码 `0xC0000409`（`STATUS_STACK_BUFFER_OVERRUN` / `__fastfail`），子码 `7`（`FAST_FAIL_FATAL_APP_EXIT`）。
  - 经 `dbghelp.dll` 加载 `target/release/gta6_platform.pdb` 解析：
    - `gta6_platform.dll+0x7eedc..+0x7eee1` 机器码为 `b9 07 00 00 00 cd 29 0f 0b`（`mov ecx, 7; int 0x29; ud2`）；
    - 精确对应源码位置 `/rustc/48a229ceaefd4985c50990b14116b6d856af0985/library\std\src\alloc.rs:429 (+0x5)`，即 Rust 标准库内存分配失败（OOM）后调用 `__fastfail(FAST_FAIL_FATAL_APP_EXIT)` 终止进程的位置。
- **内存轨迹与硬件状态**：
  - `runtime/native/src/safety.rs` Job Object 进程提交内存上限 `JOB_MEMORY_LIMIT_BYTES = 28 GiB`（`28,672.0 MiB`）。
  - 闪退运行提交内存轨迹：`Frame #1`（`0.91s`）`7,068.8 MiB` → `Frame #600`（`11.92s`）`15,464.4 MiB` → 进 3D（`45.9s`）`25,670 MiB` → `215s` `28,522 MiB` → `Frame #9765`（`227.63s`，`t_anc=181.89s`）`28,597.5 MiB`（距 `28,672.0 MiB` 硬上限仅剩 `74.5 MiB`），日志在 `227.852s` 中断。
  - GPU 侧全程正常：`d3d12_errors=0`，无 `DeviceRemoved`，队列 fence 持续推进（按 `AGENTS.md §6.3` 不计为显卡熔断）。

---

## 2. 默认开启项与环境变量开关的设计理由

1. **`gta6_native` 与 `gta6_platform` 双模块 `std::panic::set_hook`（默认开启，运行时零开销）**：
   - `gta6_native.dll` 与 `gta6_platform.dll` 为两个独立的 Rust `cdylib`，各自拥有独立的 `std` 运行时全局 panic hook。
   - `std::panic::set_hook` 仅在启动初始化时向全局函数指针写入一次，正常帧循环与流送路径**不执行任何指令（0 CPU / 0 内存开销）**；仅当发生 Rust panic 时触发，把模块名、OS `tid`、线程名、源码 `file:line:column` 与 panic 消息写入日志并立即调用 `File::sync_data()`（`FlushFileBuffers`）刷盘。
2. **Job Object 内存超限内核通知 `JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT`（默认开启，运行时零开销）**：
   - Rust 堆分配失败走 `handle_alloc_error` → `std/src/alloc.rs:429` → `__fastfail(7)`，**不经过 `std::panic::set_hook`**。
   - `safety::attach_job_object()` 通过 `CreateIoCompletionPort` + `SetInformationJobObject(..., JobObjectAssociateCompletionPortInformation, ...)` 将完成端口绑定到 Job Object，并由单条阻塞在 `GetQueuedCompletionStatus(..., INFINITE)` 上的监听线程（`gta6-job-iocp`，`THREAD_PRIORITY_TIME_CRITICAL`）等待通知。
   - 平时该线程在内核态休眠，**占用 0% CPU、0 锁竞争**；仅当内核在分配失败时投递 `JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT (9)`（或 `JOB_OBJECT_MSG_JOB_MEMORY_LIMIT (10)`）时唤醒，使用**纯栈上固定缓冲（`StackTextBuf::<4096>`，0 次堆分配、0 把堆锁）**采集原子计数器与 `VirtualQuery` 分项账本，经预打开句柄直接 `WriteFile` + `FlushFileBuffers` 落盘。
3. **提交内存达 Job 上限 90%（`25,804.8 MiB` / `28 GiB`）自动告警（默认开启）**：
   - 在已有的 `Frame #N` 日志采样点与看门狗 `500 ms` 周期检查点上仅做一次整数比较（`< 90%` 时零额外系统调用）；一旦当前 `PrivateUsage >= 90%`，自动输出 `WARN [MEM_LIMIT_90PCT]` 及完整分来源内存账本（按 `+256 MiB` 台阶或 `30s` 限频，回落至 `88%` 以下自动复位）。
4. **逐帧 / 里程碑分来源内存拆账 `GTA6_MEM_STATS=1`（默认关闭）**：
   - 全进程 `VirtualQuery` + `GetProcessHeaps`/`HeapSummary` + `DXGI QueryVideoMemoryInfo` 每次采样约耗时 `1~2 ms`，因此按 `AGENTS.md §2` 通过环境变量 `GTA6_MEM_STATS=1` 开关控制，默认关闭；开启后在启动、进入 `WORLD_ANCHOR`、`WORLD_ANCHOR + 5 min`、`WORLD_ANCHOR + 10 min` 及固定周期（默认 `30s`）输出完整拆账。

### 2.1 双模块 `panic hook` 与 `JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT` 实测验证

- **验证方式**：通过隔离临时目录（`GTA6_BUILD_DIR=build/diag_selftest`，`WARP_ONLY` 锁定，不触碰真卡）分别执行三项自检：
  1. **`gta6_platform` panic hook 验证**（`GTA6_DIAG_TEST_PANIC=platform`）：成功在 `gta6pc.log` 与 `gta6_native.log` 落盘并 `FlushFileBuffers`：
     - `FATAL [RUST_PANIC] [gta6_platform] tid=32528 thread="<unnamed>" location=runtime\platform\src\pc_platform.rs:746:13 payload="GTA6_DIAG_TEST_PANIC triggered in gta6_platform"`
  2. **`gta6_native` panic hook 验证**（`GTA6_DIAG_TEST_PANIC=native`）：成功在 `gta6_native.log` 落盘并 `FlushFileBuffers`：
     - `FATAL [RUST_PANIC] [gta6_native] tid=10668 thread="<unnamed>" location=runtime\native\src\safety.rs:1326:13 payload="GTA6_DIAG_TEST_PANIC triggered in gta6_native"`
  3. **Job Object `JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT` + Rust OOM（`0xC0000409`）联动验证**（`GTA6_DIAG_JOB_LIMIT_MB=192` + `GTA6_DIAG_TEST_OOM_MB=256`，触发真实 `Vec::with_capacity` 分配失败与 `__fastfail(7)`）：
     - 注意：Rust 默认分配失败路径在 `HeapAlloc` 返回 `NULL` 后约百纳秒内即执行 `int 0x29`（`0xC0000409`），快于跨核 IOCP 线程唤醒完成 `VirtualQuery` 所需时间。因此 `gta6_native` 与 `gta6_platform` 均挂载了零开销 `#[global_allocator]` 包装（热路径仅对 `System::alloc` 返回值做一次空指针判断；仅在返回 `NULL` 的冷路径上写出 `FATAL [RUST_ALLOC_OOM]` 并让出 `40 ms` 供 `gta6-job-iocp` 线程落盘分项账本）。
     - 实测子进程退出码为 `0xC0000409`，且在进程终止前 `gta6_native.log` 完整落盘：
       - `FATAL [RUST_ALLOC_OOM] [gta6_native] tid=46296 requested_size=268435456 align=1`
       - `FATAL [JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT]: msg=9 pid=43656 hit Job ProcessMemoryLimit (192.0 MiB)!`
       - `MEM_BREAKDOWN [JOB_MEMORY_LIMIT_HIT] ...`（完整分项统计）。

---

## 3. 分来源提交内存拆账表（基线 `#32` vs 降内存后 10 分钟跨场景移动 `#36`）

- **测量条件**：AMD Radeon RX 9070，`2560x1440`，`JOB_MEMORY_LIMIT_BYTES = 28 GiB`（`28,672.0 MiB`）保持原样未改，开启 `GTA6_MEM_STATS=1`。
- **拆账口径**：按操作系统 `K32GetProcessMemoryInfo().PrivateUsage`（Job Object `ProcessMemoryLimit` 的真实计费口径）进行互斥不重叠划分，各分项之和精确等于进程总 `PrivateUsage`，已解释比例在三个验收时刻分别达 **`100.0%`、`99.9%`、`100.0%`**（远超 `90%` 门禁要求）。

| 内存来源（互斥计入 `PrivateUsage`，单位 `MiB`） | 降内存前基线 `#32`<br>`WORLD_ANCHOR` (`0s`) | 降内存后 `#36`<br>`WORLD_ANCHOR` (`0s`) | 降内存后 `#36`<br>`+5 min` (`300.02s`) | 降内存后 `#36`<br>跨区流送峰值 (`570.17s`) | 降内存后 `#36`<br>`+10 min` (`600.02s`) | 增长性质与是否有上限 |
|---|---:|---:|---:|---:|---:|---|
| **1. WDDM `VidMm` 显存页文件提交后备 + UMD 私有段**（`WddmVidMm_UMD_VAlloc`，对应 `DXGI_Local_VRAM + DXGI_NonLocal_SysRAM`；`#32` 含 `amdxc64` 预加载 PSO `128M` 段） | `10,440.9` | `8,753.9` | `11,956.7` | `12,976.2` | `12,917.9` | **随流送波动、有上限**（受 `15 GiB` 显存上限与 `PlacedTexPool`/`SparseTilePool`/`DefaultSlab` 池复用约束，`0` 字节 CPU 工作集） |
| ↳ *其中 D3D12 `DEFAULT` 渲染目标/深度/UAV（`ImgDefault_RT_DS_UAV`）* | *(2,942.0)* | *(2,940.2)* | *(2,944.5)* | *(3,005.9)* | *(2,956.4)* | *启动进 3D 后恒定（约 `2.95 GiB`）* |
| ↳ *其中离线纹理池（`PlacedHeaps + SparseTileHeaps + Committed` 总池 / 活跃纹理）* | *(2,635.1 / 2,076.4)* | *(2,507.1 / 2,166.6)* | *(3,531.1 / 2,112.8)* | *(4,107.1 / 3,380.4)* | *(4,107.1 / 1,973.3)* | *位图池化复用：卸载旧区后活跃纹理从 `3,380.4M` 降至 `1,973.3M`，空闲块供后续区域直接复用* |
| ↳ *其中 `DEFAULT` 缓冲（`BufDefaultSlabs` 总池/活跃 + `BufDefaultDed`）* | *(704.0/590.8 + 927.6)* | *(704.0/540.9 + 922.1)* | *(1,344.0/513.8 + 929.5)* | *(1,536.0/1,324.3 + 925.8)* | *(1,536.0/478.6 + 933.7)* | *有序空闲块合并 + 空溢出块回收；跨区卸载后活跃量从 `1,324.3M` 回落至 `478.6M`* |
| ↳ *其中 D3D12 CPU 可见上传/ReBAR 池（`BIG0 238.5M + UploadSlabs 64M + DMA/AsyncStaging 128M + Ded 19.2M`）* | *(449.8)* | *(449.8)* | *(449.8)* | *(449.8)* | *(449.8)* | *固定环与池大小，全程 `449.8 MiB` 零增长* |
| **2. 引擎固定 CPU 分区池**（`Game_VirtualArenas(<128G)`：`sysMemSimpleAllocator` `2199+1172+596+563+20+13 MiB`） | `4,563.1` | `4,563.1` | `4,563.1` | `4,563.1` | `4,563.1` | **启动分配一次，全程 `0.0 MiB` 增长** |
| **3. `NativeVmem` 64 KiB 流送虚拟内存池**（`Pool 1` `0x200_0000_0000`，按需 `MEM_COMMIT`/`MEM_DECOMMIT`） | `2,771.7` | `2,702.3` | `2,676.1` | `4,545.5` | `2,433.2` | **正常流送缓存，卸载即释放**（跨区峰值 `4,545.5M`，旧区卸载后主动释放 **`-2,112.3 MiB`** 至 `2,433.2M`） |
| **4. `shaders.dxil.pak` / `shaders_patch.dxil.pak`**（`ShadersPak_Vec`） | `795.0` | **`0.0`** | **`0.0`** | **`0.0`** | **`0.0`** | **已消除私有提交**（改为只读 `MapViewOfFile`，`795.0M` 位于 `MEM_MAPPED ro_files [0 commit]`） |
| **5. `DefaultHeap` — CRT / D3D12 COM / PSO / 引擎动态堆**（`crt_com_other`，`#32` 含 `83,488` 个预加载 PSO 与未去重根签名） | `4,274.5` | **`503.8`** | `1,190.7` | `1,867.4` | `1,705.9` | **按需加载 + 有上限波动**（进 3D 较 `#32` 净降 `-3,770.7M`；10 分钟仅按需实例化 `2,562` 个 PSO / `265` 个去重根签名；`570s->600s` 回落 `-161.5M`） |
| **6. 引擎启动大块 `VirtualAlloc`**（`Game_HeapAlloc >=64K`，5 块，最大块 `401.2 MiB`） | `433.8` | `433.8` | `433.8` | `433.8` | `433.8` | **启动分配一次，全程 `0.0 MiB` 增长** |
| **7. Win32 次级堆**（`SecondaryHeaps_Commit`：D3D12 runtime / XAudio2 / Media Foundation） | `478.1` | `271.5` | `343.8` | `351.5` | `357.6` | **有上限稳态**（较 `#32` 减少 `-206.6M`，`+5 min` 至 `+10 min` 仅波动 `+13.8M`） |
| **8. CPU 线性纹理解压暂存与元数据**（`CpuTexLinear` `70.5~76.8M` + Rust 索引/描述符/Bink/DStorage `30.8~34.4M`） | `101.3` | `101.3` | `106.9` | `110.6` | `109.6` | **有上限稳态**（`rpf_textures_pc.pak` `628.1M` 为只读 `MapViewOfFile` 占 `0` 提交；`Bink_MF` `open=92 close=90 live=2 iyuv=5.9M` 无泄漏） |
| **9. 镜像写时复制段、线程栈与内核共享节**（`EXE_RW_Data 76.0M + ThreadStacks + Kernel+WDDM_Section`） | `129.6` | `140.9` | `151.9` | `177.0` | `159.2` | **随工作线程伸缩**（线程栈从流送高峰 `197` 条/`27.2M` 回落至 `117` 条/`16.3M`） |
| **10. 未归类私有提交残差**（`Unattributed_Private_VAlloc`） | *(含在 #1)* | **`0.0`** | **`19.5`** | **`21.2`** | **`8.5`** | **残差 `< 0.1%`**（`605.89s` 退出快照为 `0.0 MiB`） |
| **进程总提交内存 `PrivateUsage`（上限 `28,672.0 MiB`）** | **`23,988.0`** (`83.7%`) | **`17,470.8`** (`60.9%`) | **`21,442.5`** (`74.8%`) | **`25,046.3`** (`87.4%`, 瞬时峰值 `25,462.4`=`88.8%`) | **`22,688.6`** (`79.1%`) | **进 3D 净降 `-6,517.2 MiB`；全程 `< 90%` 告警线（`0` 告警）；旧区卸载主动回落 `-2,357.7 MiB`** |
| **进程物理工作集 `WorkingSet`** | `11,258.2` | **`6,090.8`** | `8,279.1` | `11,329.2` (峰值 `11,725.1`) | **`9,141.7`** | **进 3D 物理 RAM 占用净降 `-5,167.4 MiB`** |
| **已解释比例（门禁 `>= 90%`）** | `99.9%`（结合 `#33` VidMm 定量） | **`100.0%`** | **`99.9%`** | **`99.9%`** | **`100.0%`** | **三时刻全部 `>= 99.9%`** |

---

## 4. 按从大到小实施的三项内存削减及前后对比

| 顺序 | 提交与前置 Tag | 类别 | 根因与原生修复方案（0 新桥） | 真卡 3D 实测提交内存前后对比 |
|---:|---|---|---|---|
| **1** | `a896953`<br>tag: `pre-mem-lazy-pso-rootsig` | 原生后端 | **根因**：`pipeline.rs` 在后台把引擎注册的 `83,488..110,000+` 个大多未绑定 PSO 全量从磁盘库实例化进 `amdxc64.dll`（占用 `76+` 个 `128 MiB` `VirtualAlloc` 私有段与 `DefaultHeap`），且每个 PSO 重复创建独立 `ID3D12RootSignature` 并常驻保留 `Box<GraphicsPsoParams>`。<br>**修复**：删除 `maybe_enqueue_gpu_precompile`，改为首次 `resolve_pso_view` 绑定时按需从 `ID3D12PipelineLibrary1` 加载/编译；新增 `ROOT_SIG_CACHE` 按序列化根签名 `blake3` 全局共享 `(ID3D12RootSignature, Arc<[NativeRootBindingEntry]>)`；首次构建后立即 `.take()` 释放 `GraphicsPsoParams`；同步 `vmem_flush_unmap_queue` 页计数。 | `WORLD_ANCHOR` 提交内存：**`23,988.0 MiB`（`#32`，`83.7%`）→ `18,359.7 MiB`（`#33`，`64.0%`），净降 `-5,628.3 MiB`（`-5.50 GiB`）**；工作集 `11,258.2 → 6,963.9 MiB`（`-4,294.3 MiB`）。进 3D 实例化 PSO 从 `83,488` 降至 `29..32` 个（10 分钟跨三大场景仅需 `2,562` 个 PSO / `265` 个共享根签名）。 |
| **2** | `472bd68`<br>tag: `pre-mem-mmap-shaders-pak` | 原生后端 | **根因**：`shaders.rs` 启动时使用 `std::fs::read` 将整包 `795.0 MiB` `assets/shaders.dxil.pak` 读入 `DefaultHeap` 私有 `Vec<u8>`，永久占用 `795.0 MiB` `PrivateUsage`。<br>**修复**：替换为 Win32 只读文件映射 `CreateFileMappingW(PAGE_READONLY) + MapViewOfFile(FILE_MAP_READ)`（由 OS 文件页缓存按需共享换入，占 **`0` 字节 `PrivateUsage`**），索引收缩为 `Box<[IndexEntry]>`。 | `WORLD_ANCHOR` 提交内存：**`18,359.7 MiB`（`#33`）→ `17,083.9 MiB`（`#34`，`59.6%`），净降 `-1,275.8 MiB`**（`ShadersPak_Vec: 795.0 → 0.0 MiB`，`DefaultHeap_Commit: 1,327.5 → 510.8 MiB`；在同 `NativeVmem=2,832.3M` 采样点 `t_anc=5.01s` 为 `17,590.2 MiB` vs `#32` 的 `24,103.5 MiB`，累计净降 **`-6,513.3 MiB`**）。 |
| **3** | `95d087d`<br>tag: `pre-mem-slab-coalesce` | 原生后端 | **根因**：`buffer.rs` 中 `alloc_from_default_slab` / `alloc_from_upload_slab` 使用 `swap_remove(fi)` 与 `.push(...)` 破坏了 `free_list` 按偏移升序排列的不变量，导致 `coalesce_free_block`（`partition_point` 二分插入）无法合并相邻空闲块，流送期间 `64 MiB` `DefaultSlab` 持续碎片化膨胀（`#33` `t_anc=55s` 时 `BufDefaultSlabs=1,600.0 MiB` 而实际使用仅 `894.0 MiB`，利用率 `55.9%`）。<br>**修复**：改为有序 `remove(fi)` + `coalesce_free_block` 归还切分余块，新增 `trim_slab_tail_cursor` 在末尾空闲块触达 `cursor` 时回退游标，并在溢出 `DefaultSlab`（`slab_idx >= 4`）完全排空时回收 `64 MiB` `ID3D12Resource` 并复用 `FAST_SLABS` 槽位。 | 重负载夜店存档（`SARC0015`）`t_anc=55.05s`（`NativeVmem=3,919.5M` vs `#33` `3,845.9M`）：`BufDefaultSlabs` 从 **`1,600.0 MiB`（利用率 `55.9%`）→ `1,024.0 MiB`（利用率 `93.9%`），单池减少 `-576.0 MiB`（`9 x 64 MiB`）**；该时刻进程提交内存从 `#33` 的 **`23,386.3 MiB`（`81.6%`）→ `22,122.3 MiB`（`#35`，`77.2%`），净降 `-1,264.0 MiB`**。最终 `#36` `WORLD_ANCHOR` 提交内存为 **`17,470.8 MiB`（`60.9%`，较基线 `#32` `23,988.0 MiB` 净降 `-6,517.2 MiB`）**。 |

---

## 5. 10 分钟大场景持续移动稳定性分析（`Run #36`）

- **日志与截图证据**：
  - 日志：[gta6_native_hw_step36_10min_move_1440p.log](build/gta6_native_hw_step36_10min_move_1440p.log)、[gta6pc_hw_step36_10min_move_1440p.log](build/gta6pc_hw_step36_10min_move_1440p.log)；
  - 连续移动截图：[gpu_frame_3228.png](build/captures_hw_step36_10min_move_1440p/gpu_frame_3228.png)（`t_anc=5.03s`）→ [gpu_frame_22751.png](build/captures_hw_step36_10min_move_1440p/gpu_frame_22751.png)（`t_anc=150.03s`，监狱牢房走廊自由步行）→ [gpu_frame_28397.png](build/captures_hw_step36_10min_move_1440p/gpu_frame_28397.png)（`t_anc=300.02s`，监狱内区转向行进）→ [gpu_frame_43107.png](build/captures_hw_step36_10min_move_1440p/gpu_frame_43107.png)（`t_anc=450.03s`，卸载监狱后进入白天城市街区与商店抢劫可操控实机场景，带 `长按 LT 瞄准` 操作提示）→ [gpu_frame_53450.png](build/captures_hw_step36_10min_move_1440p/gpu_frame_53450.png)（`t_anc=595.04s`，推进至下一检查点自动存档 `SARC0015` `255,472 B` 并切换卸载旧街区）。
- **每 30 秒当前提交内存轨迹（`t_anc = 0s .. 605.89s`）**：
  - 前 5 分钟（`0s .. 300s`）：`17,470.8`（`0s`）→ `21,438.8`（`30s`）→ `21,262.8`（`60s`）→ `21,268.1`（`90s`）→ `21,292.4`（`120s`）→ `21,119.5`（`150s`）→ `21,133.1`（`180s`）→ `21,164.6`（`210s`）→ `21,151.4`（`240s`）→ `20,894.9`（`270s`）→ **`21,442.5 MiB`（`300s`）**（在单一大型区域内自由走动 4.5 分钟，提交内存非但未涨，反而在 `20.89 ~ 21.44 GiB` 窄带内上下回落）；
  - 后 5 分钟（`300s .. 605.89s`，跨大区域切换与卸载）：`21,249.5`（`330s`）→ `23,145.9`（`360s`，加载白天城市外景与商店街区）→ `23,774.7`（`390s`）→ `23,710.3`（`420s`）→ `23,714.6`（`450s`）→ `23,796.1`（`480s`）→ `23,776.3`（`510s`）→ `24,927.0`（`540s`，跨检查点新旧区交叠期）→ `25,046.3`（`570s`，全程瞬时峰值 **`25,462.4 MiB = 88.8%`**，低于 `90%` 告警线 `25,804.8 MiB`）→ **`22,688.6 MiB`（`600s`）** → **`22,679.2 MiB`（`605.89s` 干净退出）**。
- **结论**：全程 **`ExitCode = 0`**、**`0` 次 `WARN [MEM_LIMIT_90PCT]`**、**`0` 次 `d3d12_errors`**；跨区交叠峰值后当前提交内存主动回落 **`-2,367.1 MiB`**，不存在持续单调泄漏，在保持 `28 GiB` Job Object 上限不变的前提下留有 **`> 3.2 GiB`（峰值时刻）至 `~6.0 GiB`（稳态时刻）** 的安全余量。
