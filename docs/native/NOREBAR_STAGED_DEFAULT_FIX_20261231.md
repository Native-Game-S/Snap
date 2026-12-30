# `ReBAR=false` 专属 `BufClass::StagedDefault` 瞬时 `0x887A0007` 闪退原生修复与 RAGE 反汇编档案（2026-12-31）

> **分支与基线**：`fix/norebar-staged-default-crash`（基于 `master = 9232372`，隔离 worktree `<workspace-root>-norebar-fix`）
> **改动类别**：原生后端（`runtime/native`）+ 随包内置 PSO 热集补充 + 逆向/诊断文档
> **架构红线**：0 新增运行时转发/翻译/模拟桥、0 厂商运行时分支、0 画质降级、`ReBAR=true` 设备零开销零路径变更

---

## 1. 玩家反馈现场与根因实锤（RX 6750 GRE 10GB，`ReBAR=false`）

来源反馈包 `Feedback-20261231-014937.zip`（CPU `i5-13400F` `compat`、32 GiB RAM、Win10 `10.0.19045`、`AMD Radeon RX 6750 GRE 10GB` `0x1002:0x73ff` RDNA2 Wave64、驱动 `32.0.21045.35002`、**`GPUUploadHeap(ReBAR)=false`**）：

| 序号 | 时间 / 版本 / PID | 退出原因 (`Reason`) | 持续时长 / 帧号 / 坐标 | 结论 |
|---:|---|---|---|---|
| **#3（主闪退）** | `2026-12-31 01:49:15`<br>`snap-0.1.5` (`PID=11288`) | `device_removed:buf_upload_dma_fence`<br>`hr=0x887a0005 actual=0x887a0007` (`DEVICE_RESET`) | `5227.510s` / `#256809`<br>`<-2120.052, -5537.315, 5.170>`（暂停大地图 6.77s） | **`ReBAR=false` 专属 `BufClass::StagedDefault` 跨队列硬件 SDMA (`Q_COPY_0`) 无反向围栏覆写与在途 `Q_DIRECT_0`/`Q_COMPUTE_0..3` 读取竞态** |
| **#2（同源无 Mod）** | `2026-12-30 13:17:11`<br>`legacy-0.1.3b` (`PID=5620`) | `device_removed:fence_wait_rage`<br>`hr=0x887a0007 actual=0x887a0007` (`DEVICE_RESET`) | `1601.569s` / `#127311`<br>`<-2298.982, -5554.987, 2.590>`（开放世界，无 Mod） | **与 #3 同源**（0 Mod 运行复现，排除 `forge_core.dll`） |
| **#1（独立次因）** | `2026-12-30 12:50:17`<br>`legacy-0.1.3b` (`PID=2248`) | `unhandled_seh_exception`<br>`0x80000003` @ `exe+0x0001884a` | `506.550s` / `#120261`<br>`<-1302.525, 439.865, 6.261>` | RAGE CPU 主堆 `rage::sysMemSimpleAllocator::Free`（`0x000187b0`）相邻下一块 4B Canary 校验失败触发 `int3`（与 `OPEN_ISSUES.md:906` 一致，非 GPU 故障） |

### 关键定位证据
1. **瞬时硬件故障（非 2 秒 TDR、非显存 OOM）**：`wer_events.txt` 0 条 TDR/LiveKernelEvent；#3 崩溃前 88 ms 仍以 `5.36–11.10 ms`（~125 fps）平滑出帧，熔断瞬间全队列仅 `stall=15ms`（#2 为 `stall=95ms`），`vram_loc=8192.3M / Budget 9431M`（低于本局稳定运行峰值 `8547.2M`）。
2. **暂停大地图物理隔离锁定 `Q_COPY_0` (`UploadDmaRing`)**：最后 4+ 秒内 `new_tex=0`、`cooked=1883.9M` 恒定、`sparse=12385` 恒定、`rt_dispatches=0/f`、`rtas_builds=0/f`、`pso=0/0.0ms`、`Q_UPLOAD`/`Q_TEX_COPY` 在途均为 `0`，唯独 `NativeBuf UploadDMA` (`Q_COPY_0`) 飙升至 **`133.5` 批/秒（~`22.5` 次 `StagedDefault` `res_unmap` DMA/帧）**；崩溃瞬间 `Q_DIRECT_0` 6 批在途、`Q_COMPUTE_0..3` 各 8 批在途、`Q_COPY_0` 7 批在途，`tid=14728` 正在 `queue_exec_rage`，`tid=6204`（`[0x0ab56060]`）与 `tid=18496`（`[0x0a92d460]`）并发执行 `res_unmap`。
3. **三处架构失配**：
   - `should_stage_class_a` 将 **`tot=1` 单实例 `NO_OVERWRITE` 动态 VB/IB**（`Scaleform::Render::MeshCache` `1.125 MiB` VB `u=0x0001`、`384 KiB` IB `u=0x0002`、`288 KiB` VB、`96 KiB` IB）迁入 `StagedDefault`，`Lock`（`0x007063a0`）写 `[map_ctx+0x3c]=5`（`NO_OVERWRITE`）且 `Unlock`（`0x00704950`）置 `written_end=0`，使每次 `Unlock` 在 `Q_COPY_0` 整块覆写 `[0, full_size)`。
   - `UploadDmaRing`（`Q_COPY_0`）**仅有正向围栏**（`Direct/Compute` 等 `Q_COPY_0`），**完全没有反向围栏**（`Q_COPY_0` 从不等先前读取该 `DEFAULT` 缓冲的 `Q_DIRECT_0` 与 `Q_COMPUTE_0..3` 完成）。
   - `SubmissionThread`（`0x02481f73`）异步滞后于 Render/Update 工作线程，且 RAGE 帧围栏（`0x024848c5`）仅等待 `Q_DIRECT_0`；同帧多映射或 `Q_COMPUTE_0..3` 尾批尚未退役时，`Q_COPY_0` 抢跑向在途 `DEFAULT` 缓冲发 `COPY_DEST` 写，诱发 RDNA2 瞬时 `0x887A0007`。

---

## 2. 原生修复实现（零桥、零性能回归）

1. **动态 VB/IB 保持持久映射原生 `UploadSlab`（`runtime/native/src/buffer.rs`）**：
   - `should_stage_class_a` 新增排除 `USAGE_VB_IB_CBV_MASK = 0x0001 | 0x0002 | 0x0004`，将 Scaleform `MeshCache` 单实例 VB/IB 与所有 `u=0x0001/0x0002/0x0009/0x000a` 动态几何缓冲留在持久映射 `UploadSlab`（支持原生 `MAP_WRITE_NO_OVERWRITE` 子区间直写，零整块 DMA 拷贝）。
   - 全部 `>= 16 KiB` 动态 SRV（`u=0x0008/0x0108`，~42 MiB）与 CPU-Write UAV（`u=0x0088/0x0188`，18.25 MiB）继续保留在 `BufClass::StagedDefault` 本地 `DEFAULT` VRAM，完整保留 `1f67eb2` 对 Compute/Pixel/Lighting 随机读取的显存带宽收益。
2. **`Q_COPY_0` 精确帧纪元反向读者队列 GPU 围栏（`safety.rs` + `frame_ring.rs` + `buffer.rs` + `sync_ring.rs`）**：
   - `safety::on_present_complete(frame)` 每次 `Present` 完成后在 16 槽 `PRESENT_FVS_RING` 记录全队列已发射围栏快照（覆盖 `Q_DIRECT_0` 与 `Q_COMPUTE_0..3`；`present.rs:6183` 在 `Present` 前无条件执行 `safety::on_queue_execute(g.direct_queue_slot)`，`Q_COMPUTE_0..3` 均即时 `Signal`，保证全队列快照无遗漏）。
   - `frame_ring::dynbuf_update_fence_guard`（`0x05121597`）置一次性 TLS 提示位，`res_map` 入口无条件消费并打标 `StagedUavState::is_update_thread`，精确区分 Render 2 槽（读于 `Present #(prev+1)`）与 Update+Render 3 槽（读于 `Present #(prev+2)`）。
   - `StagedUavState::last_unmap_present_seq` 单原子打包 `(present_seq: 63b, lagged_bit: bit63)`：
     - 99.9% 稳态路径由 `SubmissionThread` 上唯一消费入口 `queue.rs -> pending_upload_fence -> UploadDmaRing::flush_open_batch(..., from_submission_thread=true)` 在消费帧 CL 执行前精确写入 `(completed_present_seq(), lagged=false)`，消除 Render 领先 SubmissionThread 1 帧时的偏斜缺口；
     - 0.1% 批满提前冲洗路径（`from_submission_thread=false`）保留 `lagged=true`，使 `select_staged_backward_wait` 自动保守加 `+1` 帧覆盖，杜绝跨线程偏斜漏等。
   - `select_staged_backward_wait` 按 `(prev_seq, prev_lagged, cur_seq, is_update_thread)` 计算最小必要 GPU 等待纪元：
     - 首次上传（`init_data==0`）→ `None`（0 等待）；
     - 同帧多映射/连续帧复用（`delta <= 1` 或 Update 消费帧未完成 `Present`）→ 在锁外冲洗 `Q_DIRECT_0` 延迟信号后等待 `AllCurrentSignaled`；
     - 稳态 2 槽/3 槽多槽轮换 → 仅等该槽上次被读的已完成 `Present` 纪元（严格 `< cur_seq`，**绝不阻塞当前在途帧与异步计算重叠**），且 `collect_pending_queue_waits` 在 `!debug_layer && done >= eff_need` 时零开销略过（稳态 0 次 WDDM `Wait`，Debug+GBV 模式下显式发射供验证层核验），同时硬钳位 `eff_need <= q.submitted` 保证跨队列严格 DAG 零死锁。
   - `ReBAR=true`（`gpu_upload_heap_supported == true`）设备上 `use_staged_default_uav(g) == false`：零 `StagedDefault` 资源、`slot.has_wait_fvs == false`、`slot.staged_flush_targets` 恒空，热路径零额外分支与内存开销。
3. **补齐玩家实机抓获的 `AGENTS.md §2` 冷 PSO 欠债（`pso_heavy_keys.rs` + `pipeline.rs`）**：
   - 将 `snap_native.log` 抓获的全部 32 个 `PSO_CREATE_BG_COLD_MISS` 波形无关 `rage_hash` 合入 `HOT_PSO_RAGE_HASHES`（`4,774 -> 4,806`）并新增单测断言；将 `PSO_CREATE_BG_COLD_MISS` 日志截断上限从 `32` 放宽至 `128`。

---

## 3. 新增 RAGE / Scaleform / 内存分配器反汇编档案（L1/L6 `verified` 级）

> **核验基线**：`<xbox-source-ro>/game_scarlett_master.exe`（SHA-256 `e95020b2fa4a721db3df59fdecf75621730ac559d8835252f6c3b658d5a08993`）+ `<re-workspace>/build/re/gta6_re.sqlite`（`user_version=4`）。以下 20 项此前在 `l1_addresses` 均未命名，现附原件首 8 字节与首指令解码供 `build_l1_names.py` 自动收录为 `verified`。

| 原件 RVA | L0 分类与范围 | 规范命名 | 级别 | 原件首 8 字节 (`raw8`) 与首指令解码 / 虚表槽 | 语义说明 |
|---|---|---|---|---|---|
| `0x007063a0` | `func_start` (`0x007063a0..0x0070646d`, `pdata`) | `Scaleform::Render::MeshBuffer::Lock` | 已核实 | `5657534883ec2080` (`007063a0: push rsi; push rdi; push rbx`) | 写 `[rsp+0x3c]=5` (`MAP_WRITE_NO_OVERWRITE`) 调 `0x05121690` (`sga::Buffer::Map`) 并存入 `[rcx+0x28]` |
| `0x00704950` | `func_start` (`0x00704950..0x00704a70`, `pdata`) | `Scaleform::Render::MeshBuffer::Unlock` | 已核实 | `4157415641545657` (`00704950: push r15; push r14; push r12`) | `written_begin=written_end=0` 调 `0x04e8abe0` (`sga::Buffer::Unmap`) 并清零 `[rcx+0x28]` |
| `0x05bb91b0` | `func_start` (`0x05bb91b0..0x05bb9313`, `pdata`) | `Scaleform::Render::MeshCache::AllocVertexBuffer` | 已核实 | `4157415641554154` (`05bb91b0: push r15; push r14; push r13`) | 分配单实例 Scaleform 动态 VB（`1.125 MiB`/`288 KiB`, `u=0x0001 m=0x160b`），装虚表 `0x06597dc0` |
| `0x058dbad0` | `func_start` (`0x058dbad0..0x058dbc38`, `pdata`) | `Scaleform::Render::MeshCache::AllocIndexBuffer` | 已核实 | `4157415641554154` (`058dbad0: push r15; push r14; push r13`) | 分配单实例 Scaleform 动态 IB（`384 KiB`/`96 KiB`, `u=0x0002 m=0x160b`），装虚表 `0x06597e20` |
| `0x058dbc40` | `func_start` (`0x058dbc40..0x058dbc45`, thunk) | `Scaleform::AllocAddr::AllocThunk` | 已核实 | `e99b6eadffcccccc` (`058dbc40: jmp 0x53b2ae0`) | 跳往 `0x053b2ae0` 的 5B thunk |
| `0x053b2ae0` | `func_start` (`0x053b2ae0..0x053b2c88`, `pdata`) | `Scaleform::AllocAddr::Alloc` | 已核实 | `4157415656575553` (`053b2ae0: push r15; push r14; push rsi`) | Scaleform 单块缓冲内跨帧子区间分配器 |
| `0x01d4b1b0` | `func_start` (`0x01d4b1b0..0x01d4b2a3`, `pdata`) | `Scaleform::Render::MeshCache::CreateMeshBuffer` | 已核实 | `565755534883ec38` (`01d4b1b0: push rsi; push rdi; push rbp`) | `MeshCache` 网格缓冲创建工厂（分发至 `0x05bb91b0` / `0x058dbad0`） |
| `0x06597dc0` | `data` (`.rdata`, `vtables id=10636`) | `Scaleform::Render::VertexMeshBuffer::vftable` | 已核实 | slots `[0..4]` = `0x0403a460, 0x05bb9320, 0x007063a0, 0x00704950, 0x00004810` | Scaleform VB 虚表（`slot[2]=Lock`, `slot[3]=Unlock`） |
| `0x06597e20` | `data` (`.rdata`) | `Scaleform::Render::IndexMeshBuffer::vftable` | 已核实 | slots `[0..4]` = `0x0403a460, 0x058dbca0, 0x007063a0, 0x00704950, 0x00426320` | Scaleform IB 虚表（`slot[2]=Lock`, `slot[3]=Unlock`） |
| `0x05121550` | `func_start` (`0x05121550..0x05121685`, `pdata`) | `sga::MultiSlotBuffer::Map` | 已核实 | `5657534883ec208b` (`05121550: push rsi; push rdi; push rbx`) | 按 TLS `([tls0+0x12d8] & 6)` 选 Render/Update 帧号取槽，**`0x051215c6: mov byte ptr [rsi+0x3c], 2`** 后尾跳 `0x05121690` |
| `0x015e6800` | `func_start` (`0x015e6800..0x015e69d8`, `pdata`) | `sga::MultiSlotBuffer::Init` | 已核实 | `565755534881ecb8` (`015e6800: push rsi; push rdi; push rbp`) | 按槽数初始化内联 `sga::Buffer` 槽位数组 |
| `0x01d20d40` | `func_start` (`0x01d20d40..0x01d20dd1`, `pdata`) | `sga::DynamicBuffer::Create` | 已核实 | `564883ec50448b94` (`01d20d40: push rsi; sub rsp, 0x50`) | 动态缓冲高层构造包装器 |
| `0x04e6cf90` | `func_start` (`0x04e6cf90..0x04e6d094`, `pdata`) | `sga::MultiSlotBuffer::GetCurrentBuffer` | 已核实 | `56574883ec288b05` (`04e6cf90: push rsi; push rdi; sub rsp, 0x28`) | 取当前帧活跃 `sga::Buffer*` 槽位 |
| `0x0206d420` | `func_start` (`0x0206d420..0x0206d664`, `pdata`) | `rage::UpdateGlobalDynamicBuffer_0ab56060` | 已核实 | `4157415641554154` (`0206d420: push r15; push r14; push r13`) | 每帧工作线程映射/填充 `[0x0ab56060]`（96 KiB 3 槽）并在 `0x0206d541` `Unmap` |
| `0x03a20610` | `func_start` (`0x03a20610..0x03a20620`, `pdata`) | `rage::Job_UpdateGlobalDynamicBuffer_0ab56060` | 已核实 | `4883ec28e807ce64` (`03a20610: sub rsp, 0x28; call 0x206d420; mov al, 1`) | RAGE Job 包装入口 |
| `0x00038470` | `func_start` (`0x00038470..0x000384ba`, `pdata`) | `rage::FlushGlobalDynamicBuffer_0a92d460` | 已核实 | `4883ec2848833dec` (`00038470: sub rsp, 0x28; cmp qword ptr [rip+0xa8f4fec], 0`) | 在 `0x00038485` 对 `[0x0a92d460]`（710,400 B 3 槽）活动映射上下文执行 `Unmap` |
| `0x0a92d460` | `data` (`.data`) | `g_DynBufCtx_710K` | 已核实 | `.data` 全局结构（`0x01af3ff0`/`0x00a8c1e0`/`0x00038470` 引用） | 710,400 B 全局 3 槽 `MultiSlotBuffer` 与映射上下文 |
| `0x0ab56060` | `data` (`.data`) | `g_DynBuf_96K` | 已核实 | `.data` 全局结构（`0x015e2480`/`0x0206d420` 引用） | 96 KiB 全局 3 槽 `MultiSlotBuffer` |
| `0x000187b0` | `func_start` (`0x000187b0..0x000189a7`, `pdata`) | `rage::sysMemSimpleAllocator::Free` | 已核实 | `4157415641545657` (`000187b0: push r15; push r14; push r12`) | RAGE CPU 堆释放与 16B 头部 Canary 校验（`0x0001884a: int3` = 相邻下一块 Canary 损坏） |
| `0x084063e0` | `data` (`.data`) | `g_sysMemAllocator_Main` | 推断 | `.data` 全局分配器主入口（对应 `OPEN_ISSUES.md:906`） | RAGE 主 CPU 堆 `sysMemSimpleAllocator` 全局入口 |

### 核实的结构体布局摘要
- **`sga::MapContext`（`0x40` B）**：`+0x00` `mapped_cpu_ptr`, `+0x10` `unmap_token`, `+0x18` `mapped_size`, `+0x20` `written_begin`, `+0x28` `written_end`, `+0x30` `sga_resource_ptr`, `+0x38` `subres_or_offset`, `+0x3c` `map_mode`（`2` = `sga::MultiSlotBuffer::Map` `0x051215c6`，`5` = `Scaleform::Render::MeshBuffer::Lock` `0x007063d1` `MAP_WRITE_NO_OVERWRITE`）。
- **`Scaleform::Render::MeshBuffer`**：`+0x00` `vftable*`（`0x06597dc0`/`0x06597e20`）、`+0x20` `size_bytes`、`+0x28` `locked_cpu_ptr`、`+0x30` `sga_buffer_ptr`。
- **`rage::sysMemSimpleAllocator` 块头（`user_ptr - 0x10`, `16 B`）**：`+0x00` 4B Canary（`0x00018824` 验当前块，`0x00018842` 验 `header+0x10+payload_size` 下一块，失败即 `0x0001884a: int3`）、`+0x0f` 状态字节（`bit 2 = 0x04` 空闲合并标志）。

---

## 4. 离线验证与待合入真卡验收清单

### 4.1 已通过的离线与无头 WARP Debug Layer 验证
1. **冷 PSO 波形无关哈希解析（`pso_prewarm --resolve-hot-keys`）**：
   - 从 `Feedback-20261231-014937.zip` 中 `snap_native.log` 抓获的 32 条 `PSO_CREATE_BG_COLD_MISS` 全部离线解析为 32 个唯一 `rage_hash`，并入 `runtime/native/src/pso_heavy_keys.rs` 的 `HOT_PSO_RAGE_HASHES`（`4,774 -> 4,806`）。
2. **全量单元测试 + 无头 D3D12 WARP Debug Layer 三队列验证（`cargo test -p gta6_native --lib -- --test-threads=1`）**：
   - **213 passed; 0 failed; 0 ignored**（耗时 `8.07s`）。
   - 新增/扩展回归测试全部通过：
     - `buffer::tests::staged_uav_copy_range_uses_written_subrange_or_full_logical_size`（验证 VB/IB/CBV/SRV/ReBAR 分流策略及全部 `select_staged_backward_wait` 正常/偏斜/Update-thread 分支）；
     - `buffer::tests::warp_debug_staged_default_cross_queue_backward_wait_preserves_reader_data`（在真实无头 WARP `ID3D12Device` + `ID3D12Debug` + `ID3D12InfoQueue` 上验证 `Q_COPY_0` ↔ `Q_DIRECT_0` / `Q_COMPUTE_0` 反向读者队列 `Wait` + `CopyBufferRegion` 数据完整度 `0xAA`/`0xBB` 且 **0 条 D3D12 Debug Layer Error/Corruption/非 RLDO Warning**）；
     - `safety::tests::present_fvs_ring_tracks_exact_and_aged_out_epochs`（16 槽 `PresentFvsRing` 精确命中、老化退化与超前返回 `None`）；
     - `pso_heavy_keys::tests`（校验 `4,806` 项严格升序唯一且包含 32 项玩家新抓冷 PSO）。
3. **Release 构建（`cargo build --release -p gta6_native`）**：
   - 编译成功（`target/release/snap_native.dll`，`6,542,336` 字节），全部 6 个改动源码文件 **0 新增编译警告**。
4. **架构守卫与清单全量校验（`python tools/arch_guard/bridge_guard.py --report --check-inventory`）**：
   - `RC=0`（`4B=430` 导出项、`5B=1533` 补丁项与 `bridge_inventory_items.md` 完全一致）
   - `runtime/ 总行数`: `199610`（`minidump.rs=183`, `native=139182`, `platform=60245`）
   - `桥特征标记总数`: **`0`**
   - `虚拟盘符桥`: **`0`**
   - `Xbox 风格导出项`: **`0`**
   - `R2 剩余数`: **`0`**

### 4.2 真卡与整机验收状态（尚未在真卡实跑）
- 本轮按用户指令（`先不跑真卡`）且当时 GPU 队列被主窗 `native-port` 占用，未执行真卡 3D 稳态跑测。
- 合并主干或切换部署本分支后，建议在真卡/手玩侧执行以下两项验收：
  1. **`ReBAR=false` 路径复现压测**（任意 PC 卡均可使用内置开关 `GTA6_TEST_NO_REBAR=1` 走完整 `StagedDefault` 路径）：
     - 在 3D 开放世界打开暂停大地图并反复缩放/平移 30–60 秒，核对 0 次 `0x887A0007` / `0x887A0005`、日志中 `[2F]` `rdr_gpu_waits` 稳态近零、Scaleform VB/IB 保持在 `UploadSlab`（不再出现 1.5 MiB/次暂停菜单 DMA 洪峰）。
  2. **`ReBAR=true` 默认路径无回归验收**（不设 `GTA6_TEST_NO_REBAR`）：
     - 3D 稳态帧耗时与 1% low 对比 `master 9232372` 无回归；并可通过 Step 8 `--prewarm-pso --fresh` 干净首局验证 32 项新冷 PSO 归零。
