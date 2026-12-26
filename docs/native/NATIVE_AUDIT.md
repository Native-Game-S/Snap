# Windows 原生客户端运行时审计台账（`NATIVE_AUDIT.md`）

> **依据**：[AGENTS.md](AGENTS.md) 与零桥判定准则。
> **唯一判定法**：
> - **模拟 Xbox（违规，必须删或改为构建期消除）**：任何"为了复现主机行为而必须在运行时执行"的代码——API/ABI 转发、内存模型模拟、地址翻译/页表、数据拷贝/镜像、描述符/着色器运行时物化、运行时翻译、fixup pass、适配层。若删掉该段代码会导致游戏因依赖 Xbox 语义而在 Windows 上行为改变，则属于替 Xbox 兜底，必须消除并替换为分配期/构建期原生实现。
> - **纯系统服务 / D3D12 规范强制（合规可留）**：音频/输入/存档/文件/窗口/计时等任何原生 Windows 游戏本就要调用的系统能力，以及 PC D3D12 规范硬件强制的内容（如非 Shader-Visible CPU 源描述符堆供 `CopyDescriptors` 读取、GPU Fence 延迟释放资源环）。删掉它只是少一个 Windows/D3D12 标准系统调用，不承担任何 Xbox 内存/图形语义模拟。
> - **默认关闭诊断设施（合规可留）**：仅在显式设置环境变量（如 `GTA6_PROFILE=1`）时启用，默认零执行开销；以及 `AGENTS.md §6` 强制要求的看门狗与显卡安全熔断器。

---

## 一、全局指标台账（随每步提交更新）

| 节点 / Commit | `runtime/` 总行数（`native` + `platform`） | `bridge_guard` 标记数 | VA 查表 / `resolve_gpu_va` 帧计数 | `t254` 查表/帧 | 非加载 `CopyBufferRegion` B/帧 | 运行时 shader 编译 | 动态 CBV (`dc`)/帧 | `reup`/帧 | `upring` 回绕 | 3D 稳态帧耗时 (`1440p`) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `pre-zero-bridge` (`2194387`) | `35,150` (`29,725` + `5,425`) | `168` | 待基线实测 | 待基线实测 | 待基线实测 | `0` | 待基线实测 | 待基线实测 | 待基线实测 | 待基线实测（此前 4K `#2895` 约 `668 ms/f`） |
| Step 1 基线 (`621d15d`) | `37,046` (`31,621` + `5,425`) | `168` | `984.75` | `8.75` | `421,476,952` (`401.95 MiB/f`) | `0.00` | `1,073.75` (`+984.75 rsrv`) | `201.88` | `2.250/f` (`130.71 MiB/f`) | `1364.03 ms/f` (`0.73 fps`) |
| Step 2 (`0bd809b`) | `35,808` (`30,383` + `5,425`) | `164` | `2,478.33` | `24.00` | **`0.0` (`0.000 MiB/f`)** | **`0.00`** | **`0.00`** (`+2,478.33 rsrv`) | `262.67` | `0.167/f` (`2.35 MiB/f`) | `972.27 ms/f` (`1.03 fps`) |
| Step 3 (`2e16845`) | `36,588` (`31,163` + `5,425`) | `121`（旧标记口径） | 旧函数已删，等价查表仍在（见 B-08；原 `note_va_lookup` 未接线） | 待 Step 6 删 | **`0.0` (`0.000 MiB/f`)** | **`0.00`** | **`0.00`** (`+0.00 rsrv`) | `228.5/f`（待 Step 4 删） | **`0.000/f` (`0.00 MiB/f`)** | `323.0–365.3 ms/f` (`2.7–3.1 fps`，`t_anc=6.35..31.3s` 窗口内实测后达 3/3 熔断停卡) |
| Step 4 (`05c4658`) | `35,399` (`29,992` + `5,407`，`-1,189` 行) | `121`（旧标记口径） | 旧函数已删，等价查表仍在（见 B-08） | 待 Step 6 删 | **`0.0` (`0.000 MiB/f`)** | **`0.00`** | **`0.00`** (`+0.00 rsrv`) | **`0.00`**（WARP 95s 实测 `reup=0`，整套机制已删） | **`0.000/f` (`0.00 MiB/f`)** | 本轮真卡已停卡（`3/3`），待下次会话 RX 9070 实测 |
| Step 5 (`471f255`) | `35,257` (`29,850` + `5,407`，较 Step 1 `-1,789` 行) | `114`（旧标记口径，`STRIDES_BUF = 0`） | 旧函数已删，等价查表仍在（见 B-08） | 待 Step 6 删 | **`0.0` (`0.000 MiB/f`)** | **`0.00`** | **`0.00`** (`+0.00 rsrv`) | **`0.00`** | **`0.000/f` (`0.00 MiB/f`)** | 真卡停卡（`3/3`）；WARP `ExitCode=0` 系 95s `GTA6_MAX_SECONDS` 截断（`t_anc=-1.00s` 加载期） |
| 纠偏第 1 步 (`7a4fc8a`，诊断) | `35,411` (`30,004` + `5,407`) | `199`（子串口径，`+85`） | 旧函数已删，等价查表仍在（见 B-08；14 项分项按帧计数见加载期 WARP 日志） | 待 Step 6 删 | **`0.0` (`0.000 MiB/f`)** | **`0.00`** | **`0.00`** (`+0.00 rsrv`) | **`0.00`** | **`0.000/f` (`0.00 MiB/f`)** | 真卡停卡；WARP 停在加载期（`t_anc=-1.00s`），`11:29/11:30/11:36` `ExitCode=-1073741819 (0xC0000005)`、`11:33` `0xDEAD6903`（失败） |
| 纠偏第 2 步 Part 1 (`7af2160`，诊断) | `35,423` (`30,016` + `5,407`) | `150`（整词匹配且排除 `profile.rs`，11 项新标记共 `36`） | 旧函数已删，等价查表仍在（见 B-08；含根视图回退共 16 项分项按帧计数） | 待 Step 6 删 | **`0.0` (`0.000 MiB/f`)** | **`0.00`** | **`0.00`** (`+0.00 rsrv`) | **`0.00`** | **`0.000/f` (`0.00 MiB/f`)** | 真卡停卡；Part 2 `7cc0c5b` WARP 加载期 `ExitCode=-1073741819 (0xC0000005)`（失败） |
| 纠偏第 2 步 Part 3 (`324db38`，删除 IA 查表) | `35,470` (`30,063` + `5,407`) | **`142`**（较 `150` 净减 `-8`：`resolve_direct_ia_va=0`） | IA 路径查表已删（加载期 `buf_resolve_va=0/f`；3D 窗口待纠偏第 3 步复核）；根视图与描述符查表仍在（见 B-08） | 待 Step 6 删 | **`0.0` (`0.000 MiB/f`)** | **`0.00`** | **`0.00`** (`+0.00 rsrv`) | **`0.00`** | **`0.000/f` (`0.00 MiB/f`)** | 真卡停卡；WARP 2,178 帧停在加载期（`t_anc=-1.00s`），`ExitCode=-1073741819 (0xC0000005)`（崩溃失败） |

---

## 二、已删除的桥与模拟机制（保持删除，严禁恢复）

| 编号 | 原机制 | 原位置 | 删除提交 / 证据 | 构建期 / 原生替代方案 |
|---|---|---|---|---|
| D-01 | `DEVICE_VTABLE`（160 槽 `ID3D12Device11X`）与 `d3d12_xs.dll` 导入 | `runtime/native/src/queue.rs` | `d6d2dee`，PE 导入表 `d3d12_xs.dll = 0` | `pe_relinker` 静态改写 62 处设备调用点，引擎 12 个全局槽直接存真实 PC `ID3D12Device*` |
| D-02 | `LIST_OLD_VTABLE` / `LIST_NEWER_VTABLE`（各 160 槽 `ID3D12GraphicsCommandList*X`）与 1.5 KiB PM4 填充 | `runtime/native/src/cmdlist.rs` | `282d3bc`, `15f4cac` | `pe_relinker` 静态改写全部 128 处录制调用与内联 PM4 分支，上下文直接持有真实 PC `ID3D12GraphicsCommandList*` |
| D-03 | `ALLOC_VTABLE`、`CMD_SIG_VTABLE`、`NATIVE_HEAP_VT`、`NATIVE_PSO_VT` | `cmdlist.rs`, `descriptors.rs`, `pipeline.rs` | `8fd482e`, `213d908`, `150fd8a` | 直接返回真实 PC `ID3D12CommandAllocator*` / `ID3D12CommandSignature*` / `ID3D12DescriptorHeap*` / 原生 PSO 句柄 |
| D-04 | `XG_VTABLE`、`XGCreateTextureComputer`、`XGSuggestSwizzleMode` 与 `xg_xs.dll` 导入 | `queue.rs`, `gta6_native.def` | `bed187c`, `2caadad`, `0af5370`，PE 导入表 `xg_xs.dll = 0` | 离线线性化纹理 + 构建期替换全部 10 处布局/Swizzle 调用点 |
| D-05 | `amd_fidelityfx_loader_xbox.dll` 与 `XboxBvhBuilder.dll` 导入及 C++ 修饰导出 | `fsr.rs`, `dxr.rs`, `gta6_native.def` | `150c8f6`, `1c44675`（`relinked 0 gfx DLLs`） | 构建期直连 `gta6_native_fsr_*` / `gta6_native_rtas_*` |
| D-06 | 遗留桥整个 `runtime/gta6_win/` 图形层（`pc_device`, `pc_cmdlist`, `pc_descriptors`, `pc_pipeline`, `pc_shaders`, `pc_vram`, `pc_layout`） | `runtime/gta6_win/`（33,912 行图形桥） | `Phase 1–4.5`，目录已彻底清空 | 构建期 `pe_relinker` 替换 RAGE `sga` 层 |
| D-07 | `MEM_WRITE_WATCH` / `GetWriteWatch` / AVX2 `BIG0_SHADOW` 差分扫描 | `pc_platform.rs`, `pc_vram.rs` | `Phase 1.2–1.3`，全局 `GetWriteWatch = 0` | 分配期区分 `GPU_UPLOAD` / `DEFAULT` / `READBACK` |
| D-08 | `G6DESC` 32B 描述符 CPU `vmovups` 令牌同步 | `pc_descriptors.rs` | `Phase 2.2` | `pe_relinker` 替换 `0x04d9efc0` / `0x04eec8d0` 为原生批量 `ID3D12Device::CopyDescriptors` |
| D-09 | `LoadLibrary*` / `GetModuleHandle*` 运行时 DLL 拦截与默认开启的 `AddVectoredExceptionHandler` | `runtime/platform/src/pc_platform.rs` | `a4f2f92` | `0x055e29dc` 构建期直绑；VEH 默认关闭（仅 `GTA6_CRASH_VEH=1` 诊断开启） |
| D-10 | `BIG0` WB 影子缓冲、`flush_big0_on_queue`、`QueueCopyPool`、`R2CopyRing`、`P380_POOL`/`MAT_POOL`/`P390_POOL` 拆分与 `clwb_range` | `runtime/native/src/big0.rs`, `queue.rs`, `cmdlist.rs` | Step 2（`Runtime CopyBufferRegion = 0.0 B/f`，`big0.rs` 删减 `-1,231` 行） | 分配期单块连续 `174.25 MiB` `D3D12_HEAP_TYPE_GPU_UPLOAD \| ALLOW_UNORDERED_ACCESS` ReBAR VRAM 缓冲 + `0x003d0e20` `lcm(stride, 16)` 对齐 + 全部 11 处 `BIG0_R0` 256B 对齐 |
| D-11 | `dyn_cbv` 动态 CBV 旁路表与 `populate_desc_table` 重复现建 `CreateConstantBufferView` | `runtime/native/src/descriptors.rs` | Step 2 (`0bd809b`)（`dyncbv = 0.00/f`，`dc=0/0.0ms`） | RAGE 全部 4 处运行时 CBV 创建点已直接调 `create_cbv`；删除 `dyn_cbv` 旁路表 |
| D-12 | `TransientUploadRing`、`RootSrvBufCache`、`StaticBufCache`、`PlacedUavCache`、`Bounded Root-SRV` 131K 环、`resolve_gpu_va_to_res_slice`、`NATIVE_GPU_VA_MAP`、`flush_pending_ia` | `mem_support.rs`, `descriptors.rs`, `cmdlist.rs`, `pipeline.rs` | Step 3 (`2e16845`)（`upring = 0.0M (w=0/wt=0)`、`bounded_rsrv = 0/f`、`unres = 0` / `2,462,418` 视图；注：仅删除旧 `resolve_gpu_va_to_res_slice`，等价 VA 查表仍在，见 B-08） | 64 MiB 256B 对齐 `p380` 切片 + `{64K,128K,192K}` `ID3D12Heap` 放置别名 + 16B `RAW` CBV 视图 + 13 处 `[reg+0x18]->[reg+0x38]` Root SRV 直绑 `D3D12_ROOT_PARAMETER_TYPE_SRV` + `DefaultSlab` (`Q_COPY_0`) + `0x04ecc658` `is_mip_rewrite` 稀疏按需映射 + O(1) 销毁资源描述符清零 |
| D-13 | `REUP_WORKER`、`ReupSlabPool`、`ReupDirectRing`、`READY_REUP_BATCHES`、`DIRTY_COOKED_KEYS`、`DSTORAGE_DIRTY_RANGES`、`on_dstorage_write`、`notify_pfn_written` 脏纹理轮询重传管线 | `tex_cooked.rs`, `queue.rs`, `present.rs`, `cmdlist.rs`, `vmem.rs`, `pc_platform.rs`, `pc_storage.rs`, `pc_bink.rs` | Step 4 (`05c4658`)（`runtime/` 净减 **`-1,189` 行** `36,588 -> 35,399`；WARP 95s `story000.rpf` 流送 `29,288` 张纹理 `reup = 0/0.0ms`、`d3d12_errors = 0`） | 离线烘焙纹理仅在资源/视图创建与 `0x04ecc658` `is_mip_rewrite` 事件按需单次上传；CPU 动态纹理由显式 `Map/Unmap` 与 `Bink` `flush_staging_to_vram` 驱动，零后台脏追踪与重传 |
| D-14 | `STRIDES_BUF (t255)` 8 MiB 运行时步长旁路表、`uses_strides` 根签名槽位、`BVH_PACK` 旧加载路径 | `descriptors.rs`, `cmdlist.rs`, `pipeline.rs`, `shaders.rs`, `tools/shader_compiler` | Step 5 (`471f255`)（`STRIDES_BUF = 0` 标记；`shaders.dxil.pak` 全部 `25,646` 着色器 + `shaders_patch.dxil.pak` `ValidateErr = 0`、`uses_strides = 0`、`t255 = 0`；WARP 95s 流送 `d3d12_errors = 0`） | 堆内全部 CBV 统一创建为 16B 对齐 `RAW` `ByteAddressBuffer` SRV + 离线数学证明并消除全部 `6,910` 个着色器（含 `210` 个动态步长着色器 `678` 处指令）对 `t255` 的依赖 + 32 槽按 `ResourceKind` 分型的硬件 D3D12 NULL 钳位（`1,245,184..1,245,216`，同时拦截 `0xffff80` 越界与 bindless `slot==0`） |
| D-15 | `cmdlist.rs` 中 `resolve_direct_ia_va` IA 路径地址反查与 `gta6_native_cl_set_ib` / `gta6_native_cl_set_vbs` 的 `dummy_zero_gpu_va` 假地址回退 | `cmdlist.rs`, `profile.rs` | 纠偏第 2 步 `324db38`（`resolve_direct_ia_va = 0` 标记；注：`324db38` WARP 2,178 帧仅覆盖加载期 `t_anc=-1.00s` 且在约 115s 以 `ExitCode=-1073741819 / 0xC0000005` 崩溃，3D 世界地址复核见纠偏第 3 步） | RAGE 仅有的两处 IA 调用点 `0x000328b8` (`0x3283c: [rcx+0x38]`) 与 `0x00032960` (`0x32905: add r11, [rdx+0x38]`) 原生即读取 `sga::Buffer + 0x38`（分配期由 `buffer::buf_init` 与 `big0::big0_init` 写入真实 PC `GetGPUVirtualAddress()`），`set_ib`/`set_vbs` 直接填入 `D3D12_INDEX_BUFFER_VIEW` / `D3D12_VERTEX_BUFFER_VIEW` |

---

## 三、待删除的残留桥与模拟代码清单（本轮必须逐项清零并附删后测试）

| 编号 | 模块与代码位置 | 行数 / 标记 | 为什么判定为"模拟 Xbox" | 原生替代方案（分配期 / 离线 / 构建期） | 状态 |
|---|---|---|---|---|---|
| **B-01** | `big0.rs` `flush_big0_on_queue`、`r1r2_upload_res`、`r0_srv_blocks`、`clwb_range`、`copy_ring` | `-1,231` 行已删 | 在 WB RAM 维护 `R1/R2` 影子缓冲并在每次队列提交用 `CopyBufferRegion` 把 `R0`/`p380`/`b123`/`p370`/`lod`/`b45` 搬进 `DEFAULT`（基线 `401.95 MiB/f`） | 单块连续 `GPU_UPLOAD \| ALLOW_UNORDERED_ACCESS` ReBAR 缓冲，`0.0 B/f` `CopyBufferRegion` | **已删（Step 2）** |
| **B-02** | `descriptors.rs` `dyn_cbv` 旁路表与 `resolve_cbv_gpu_va` 未 256B 对齐上传环回退 | 已全部删除 | 对 CBV 维护 `dyn_cbv` 表重复现建，对 `p380` 16B 桶 CBV 回退上传环 | `p380` 迁入统一 `BIG0` 64 MiB 256B 对齐切片 + 16B `RAW` 缓冲视图回退，彻底删除上传环回退（`dyncbv=0`、`upring=0`） | **已删（Step 2–3）** |
| **B-03** | `mem_support.rs`、`descriptors.rs`、`cmdlist.rs`、`pipeline.rs` 中 `TransientUploadRing`、`RootSrvBufCache`、`StaticBufCache`、`PlacedUavCache`、`Bounded Root-SRV` 131K 环、`resolve_gpu_va_to_res_slice`、`NATIVE_GPU_VA_MAP`、`flush_pending_ia` | 上传环与旧表已删；等价 VA 查表整词标记 `+36` 归入 B-08 | 运行时对裸 CPU 地址做 `VirtualQuery` 建镜像缓冲、拷入 64 MiB 上传环、现建有界 Root SRV；旧 `resolve_gpu_va_to_res_slice` 删除后，同类的 `buffer::resolve_va`/`resolve_res`、`big0::resolve_va`/`resolve_res_aligned`、`descriptors::resolve_any_native_res*`、`cmdlist::resolve_direct_ia_va` 与 `dummy_zero_gpu_va` 回退仍在每帧执行 | 上传环与有界 Root SRV 已替换；剩余全部等价 VA 查表与 `dummy_zero_gpu_va` 回退见 **B-08**（已逐项接入按帧计数器与 `bridge_guard.py`） | **上传环已删；旧函数已删，等价查表仍在（见 B-08）** |
| **B-04** | `tex_cooked.rs`、`queue.rs`、`vmem.rs`、`pc_storage.rs` 中 `REUP_WORKER`、`DIRTY_COOKED_KEYS`、`READY_REUP_BATCHES`、`submit_ready_reup_batches`、`on_dstorage_write`、`notify_pfn_written` | `-1,189` 行已删 | 假设 UMA 下 DStorage 原地改写已绑定纹理像素，后台线程反复重传整张纹理（15 帧 `reup=13,590` 耗时 `1,518 ms`） | 仅在视图/资源创建与 `0x04ecc658` `is_mip_rewrite` 事件对未上传的离线烘焙 mip 单次上传；动态纹理走显式 `Map/Unmap` 与 `flush_staging_to_vram`（WARP 95s 流送 `reup=0`） | **已删（Step 4）** |
| **B-05** | `descriptors.rs`、`cmdlist.rs`、`pipeline.rs`、`shaders.rs` 中 `STRIDES_BUF (t255)` 8 MiB 运行时步长旁路表 | `-142` 行 / `-7` 标记已删（`STRIDES_BUF = 0`） | 为模拟 RDNA2 `V#` 内嵌步长与 CBV/SRV 混用，运行时维护 8 MiB `t255` 表供 6,910 个着色器查询 | 堆内 CBV 统一为 `RAW` SRV + 离线修改 `tools/shader_compiler/gfx10_dxil` 消除全部 `6,910` 个着色器（`4,523` Typed + `2,177` CBV/Raw + `210` 动态步长 `678` 点）的 `t255` 读取 + 32 槽硬件 NULL 钳位，重编 `shaders.dxil.pak`（`25,646` 全部 `dxil.dll` 通过，`uses_strides=0`）并删除 `STRIDES_BUF` | **已删（Step 5）** |
| **B-06** | [mem_support.rs:625-1019, 1414-1607](runtime/native/src/mem_support.rs#L625-L1019)；[present.rs:843](runtime/native/src/present.rs#L843) `SLOT_MEMORY (t254)` 页目录、`SLOT_FAULTS (u253)` 缺页服务、`XmemUavCache` | ~600 行 | 为 59 个直读 RDNA2 BVH4 节点的 RT 着色器模拟 128 GiB 虚拟内存页表与每帧同步缺页回读 | `dxr.rs` 实现原生 DXR 1.1 BLAS/TLAS（含 `0x56abf90`/`0xbfafb0` 原生 RTAS 内存与格式 53/16 解码），`shader_compiler` 将 59 个 RT 着色器离线提升为原生 `RayQuery` (`t248..t251`)，重编 `shaders.dxil.pak` 后删除 `SLOT_MEMORY`/`SLOT_FAULTS`/`XmemUavCache` | **待删（Step 6）** |
| **B-07** | [mem_support.rs:1700-2354](runtime/native/src/mem_support.rs#L1700-L2354)；[internal_shaders.rs](runtime/native/src/internal_shaders.rs)；[image.rs:2856-3208](runtime/native/src/image.rs#L2856-L3208) `blit_depth_uav_to_dsv_native`（Depth UAV 影子 Blit）与 `run_cs211_guard`（EI 2D 折叠/限幅 pass） | ~1,900 行 | 运行时插入内部像素/计算着色器修补 Xbox Depth+UAV 合一标志与 >65535 1D 间接派发 | 逐项核查游戏实际触发的 Pass：能通过离线着色器/构建期改写消除的直接删除；若确属 PC D3D12 硬件禁止 `ALLOW_DEPTH_STENCIL \| ALLOW_UAV` 导致的规范约束则严格证明最小化或记入 `OPEN_ISSUES.md` | **待删/审计（Step 7）** |
| **B-08** | `buffer.rs`（`resolve_va`、`resolve_res`、`lookup_alias`、`lookup_fast_slab_va`、`lookup_fast_slab_res`）、`big0.rs`（`resolve_va`、`va_to_cpu`、`resolve_res_aligned`、`resolve_res`）、`descriptors.rs`（`resolve_any_native_res`、`resolve_any_native_res_aligned`、`xbox_base` 句柄编码）、`cmdlist.rs`（根视图 `1028` 处查表及 `dummy_zero_gpu_va`/`dummy_uav_gpu_va` 回退；注：**IA `resolve_direct_ia_va` 及 `set_ib`/`set_vbs` `dummy_zero_gpu_va` 回退已在纠偏第 2 步删除，见 D-15**）、`vmem.rs` PFN 表、`runtime/platform` 中 `ACP_VTABLE`/`XCRDAPI` 虚表 | `bridge_guard` 整词匹配且排除 `profile.rs` 后，剩余查表与 `dummy_zero_gpu_va` 共 `29` 处标记（总标记 `142`，较 `150` 净减 `-8`） | 根视图与描述符创建路径仍传入 CPU/合成地址并在运行时查表翻译为原生 GPU VA / `ID3D12Resource*`，未命中时回退 `dummy_*` | 构建期/分配期让根视图与描述符调用点直接持有真实 PC GPU VA 与原生 `ID3D12Resource*` / 描述符句柄，逐项删掉剩余运行时查表与 `dummy_*` 回退 | **IA 查表已删（D-15）；根视图与描述符查表待删** |

---

## 四、纯系统服务与 D3D12 规范强制模块证明（按【定义与判定法】逐项证明）

| 模块 | 行数 | 职责 | 【定义与判定法】合规证明 |
|---|---:|---|---|
| [adapter.rs](runtime/native/src/adapter.rs) & [device.rs](runtime/native/src/device.rs) | 742 | 枚举 DXGI 适配器，创建原生 `IDXGIFactory4`、`ID3D12Device10`、4 条 `ID3D12CommandQueue` 与 `ID3D12Fence` | **纯 D3D12 系统初始化**：任何原生 Windows D3D12 游戏启动必调 `CreateDXGIFactory2` + `D3D12CreateDevice` + `CreateCommandQueue` + `CreateFence`。无任何 Xbox 对象包装或语义转换。 |
| [retire.rs](runtime/native/src/retire.rs) | 164 | 基于原生 `ID3D12Fence::GetCompletedValue()` 的异步延迟 COM 释放环 | **D3D12 规范强制**：PC D3D12 规范要求 CPU 不得在 GPU 队列完成引用前释放 `ID3D12Resource` / `ID3D12PipelineState`；任何原生 D3D12 引擎均须按 Fence 完成值回收资源。 |
| [present.rs](runtime/native/src/present.rs) *(除第 844 行 `service_slot_memory_faults` 待 Step 6 删除外)* | 939 | Win32 `CreateWindowExW` 消息泵、3 缓冲 Flip-Model `IDXGISwapChain4::Present`、InfoQueue 调试轮询与可选抓帧 | **纯 Win32/DXGI 系统服务**：Windows 桌面 D3D12 游戏必须创建 HWND 与 Flip-Model `IDXGISwapChain4` 才能向桌面合成器提交画面。 |
| [shaders.rs](runtime/native/src/shaders.rs) & [pipeline.rs](runtime/native/src/pipeline.rs) *(除 `Bounded Root-SRV` `is_table` 分支在 Step 3 删除外)* | 2,140 | 只读映射离线编译好的 `assets/shaders.dxil.pak`（0 运行时翻译），调原生 `ID3D12Device::CreateRootSignature` / `CreatePipelineState` 与磁盘 `ID3D12PipelineLibrary1` | **纯原生 D3D12 PSO 加载**：直接将离线 SM 6.6 DXIL 字节码交给 Windows `d3d12.dll` 创建原生 PSO 并持久化原生驱动缓存，零运行时着色器翻译。 |
| [descriptors.rs](runtime/native/src/descriptors.rs) 中的 `ID3D12DescriptorHeap` + `360,448` 槽 CPU 非可见源堆 | *(核心堆部分)* | 创建 Shader-Visible `CBV_SRV_UAV` / `SAMPLER` 堆、RTV/DSV 堆，以及供 `ID3D12Device::CopyDescriptors` 读取的 CPU-only 源堆 | **D3D12 规范强制**（提示词已明确列举：*"以及 D3D12 规范强制的内容（例如 CPU 侧描述符句柄的 shadow copy）"*）：D3D12 规范禁止 `CopyDescriptors` 以 `SHADER_VISIBLE` 堆作为源，因此任何使用 `CopyDescriptors` 组装绑定表的原生 D3D12 游戏都必须持有非 `SHADER_VISIBLE` 的 CPU 源描述符堆。（注：该文件中的 `STRIDES_BUF`、`dyn_cbv`、`StaticBufCache`、`PlacedUavCache`、`Bounded Root-SRV` 已全部列入第三节 B-02/B-03/B-05 删除！） |
| [fsr.rs](runtime/native/src/fsr.rs) | 312 | `LoadLibraryW("amd_fidelityfx_dx12.dll")` 调用 PC 官方 FidelityFX DX12 SDK 或数学 Halton 抖动序列 | **纯 PC 原生 SDK 调用**：已移除 `amd_fidelityfx_loader_xbox.dll` 导入，直接向 PC SDK 传真实 `ID3D12Device*` / `ID3D12GraphicsCommandList*`；1440p 基准测试下外部 Upscaler 关闭。 |
| [safety.rs](runtime/native/src/safety.rs) & `profile.rs` | 921 + 新增 | 40 GiB Job Object、3s GPU Fence / `inside_present` / `DeviceRemoved` 熔断器、15s 加载超时、默认关闭的 `GTA6_PROFILE=1` 剖析器 | **`AGENTS.md §2 / §6` 强制安全与诊断基础设施**：保护宿主系统不发生驱动死机，剖析器默认关闭（0 运行时开销）。 |
| `runtime/platform/src/{pc_audio, pc_bink, pc_input, pc_storage, pc_xgameruntime, pc_platform}.rs` *(纯系统能力部分)* | 5,425 | WASAPI 音频 + CPU Opus 解码、WMF 硬件/系统解码离线 `.mp4` 视频（HC-2）、XInput + Win32 键盘输入、多线程文件读取 + `zlib-rs` 解压、本地磁盘存档（`build/saves/`）、Win32 `VirtualAlloc` | **纯 Windows 平台系统服务（`AGENTS.md §2` 允许并鼓励）**：删掉它们少的是音频输出、手柄键盘输入、磁盘文件读取、视频解码、本地存档等任何 Windows 游戏本就必需的 OS 服务。（注：其中向 `gta6_native` 发送的 `on_dstorage_write` / PFN 脏通知及假 COM vtable 外壳已列入第三节 B-04/B-08 清理！） |


---

## 五、清桥前真卡 1440p 3D 稳态基线实测（Step 1，提交前实测）

- **测试条件**：`AMD Radeon RX 9070`，`2560x1440`（外部 Upscaler=OFF，FrameGen=OFF），`GTA6_PROFILE=1`，显卡体检 `0.01 ms` PASS，`ExitCode=0`，真卡熔断 `0 / 3`。
- **完整报告**：`build/profile_step1_baseline_1440p.txt`（`WORLD_ANCHOR = Frame #10670`，`Xbox DLLs loaded = 0`）。
- **稳态 3D 帧耗时**：**`1364.03 ms/帧`（`0.73 fps`）**（硬件 GPU Busy Union 仅 **`43.30 ms/帧`**：`Q_DIRECT_0=33.44 ms/f`、`Q_COMPUTE=5.76 ms/f`、`Q_UPLOAD=7.78 ms/f`；帧率卡在 0.73 fps 完全由 CPU 侧桥接拷贝与上传环回绕阻塞工作线程所致）。
- **7 项零目标基线计数（清桥前）**：
  1. `resolve_gpu_va / 帧`：`984.75`（总计 `7,878`）
  2. `t254 页表绑定 / 帧`：`8.75`（总计 `70`，缺页 `0`）
  3. `运行时 CopyBufferRegion 字节 / 帧`：`421,476,952 B`（**`401.952 MiB/帧`**，`24.75 次/帧`，`Q_UPLOAD` GPU 耗时 `7.785 ms/帧`）
  4. `运行时 shader 编译 / 帧`：`0.00`
  5. `动态 CBV + Bounded RootSRV 现建 / 帧`：`2,058.50`（`dyncbv=1,073.75/帧`，`bounded_rsrv=984.75/帧`）
  6. `纹理重传 reup / 帧`：`201.88`（总计 `1,615`，GPU 耗时 `1.574 ms/帧`）
  7. `TransientUploadRing 流量与回绕`：**`130.714 MiB/帧`**，回绕 **`2.250 次/帧`**（8 帧回绕 18 次）
  - 附加 Fixup：`ei_guard = 1,673.88/帧`，`depth_blit = 10.25/帧`。
- **全线程 CPU Top-10 热点表（`500 Hz` 栈采样 + PDB 符号）**：
  1. `2724.33 CPU-ms/f` `[运行时拷贝/翻译]` `gta6_native::descriptors::stream_to_transient_ring` (`descriptors.rs:661`)
  2. `116.53 CPU-ms/f` `[游戏自身]` `gta6pc.exe+0x221c3c2`
  3. `116.06 CPU-ms/f` `[运行时拷贝/翻译]` `KERNELBASE.dll!VirtualQuery`（由上传环 / `RootSrvBufCache` 页探测触发）
  4. `89.13 CPU-ms/f` `[原生 D3D12 本身]` `gta6_native::retire::drop_ready` (`retire.rs:100`)（主要由缓存淘汰资源销毁放大）
  5. `79.19 CPU-ms/f` `[游戏自身]` `gta6_platform::pc_storage::worker_loop` (`NtReadFile`)
  6. `56.81 CPU-ms/f` `[原生 D3D12 本身]` `win32u.dll!NtGdiDdDDIWaitForSynchronizationObjectFromCpu`
  7. `50.25 CPU-ms/f` `[游戏自身]` `zlib_rs::inflate::inflate_fast_help_avx2`
  8. `41.47 CPU-ms/f` `[运行时拷贝/翻译]` `gta6_native::tex_cooked::acquire_reup_slab` (`tex_cooked.rs:2391`)
  9. `37.86 CPU-ms/f` `[原生 D3D12 本身]` `gta6_native::buffer::create_d3d_buffer` (`buffer.rs:341`)
  10. `31.21 CPU-ms/f` `[原生 D3D12 本身]` `gta6_native::buffer::buf_destroy` (`buffer.rs:1229`)
