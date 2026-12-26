# GTA VI 原生 D3D12「GPU 写、CPU 读」纹理全量盘点与设计（`CPU_READBACK.md`）

## 1. 背景与根因

在 Xbox Series 主机 UMA 架构下，线性布局（`swizzle_code == 0`，行距按 256 字节对齐）的 `ALLOW_RENDER_TARGET` / `ALLOW_UNORDERED_ACCESS` 纹理与 CPU 共享物理内存，GPU 通过 UAV / RTV 写入后，CPU 可在数帧后直接按创建期保存的线性地址或 `Map(READ)` 指针读取水面高度图、流向图、海面区域图、水面物理查询结果、地形拖痕图、自动曝光统计与 1K 遮挡块。

在 Windows 独立内存（RAM）+ 独立显存（VRAM）原生架构下，GPU 渲染/计算目标必须位于 `D3D12_HEAP_TYPE_DEFAULT`。此前手玩出现**「水面托不起物体（船只下沉）」**的根因有两处：

1. **创建期 CPU 视图路径（水面 A/B 组、海面区域图、32 项水面查询）**：`0x04fd2940`（`sga::Image::GetCpuAddr` → `0x04fd2980` `res_get_gpu_va`）在对 `fallback_addr == 0` 的 `DEFAULT` 纹理求取 CPU 线性地址时，落入了 `ensure_cpu_tex_linear_ptr` 分配的纯零初始化 `VirtualAlloc` 内存，且 GPU 从未向该内存回拷数据，导致 CPU 船体/浮力物理每帧恒读到 `0.0f` 水面高度与流向。
2. **回读项（`ReadbackItem` `0x009799e0`）与 `ReadbackTarget`（`0x05bca600`）路径**：
   - `0x009799e0` 尾部（`0x00979af9`）在 PC `DEFAULT` 纹理（`GetGPUVirtualAddress() == 0` 且 `[img + 0x30] == 0`）上未能分配目标缓冲，`[item + 0x50]` 与 `[item + 0x18]` 保持为 `0`，使得 `0x00979650`（`gctx_copy_from_texture_memory_q`）直接空返回；
   - `image.rs:img_init` 在创建 `Case 6` `DEFAULT` 堆 RT/UAV 纹理时保留了 `[img + 0x10]` 中的 `cpu_access == 2` 位（`0x10`），导致引擎自带的 `0x05bca600`（`sga::ReadbackTarget::Init`）误判该 `DEFAULT` 纹理可直接由 CPU 读取，跳过了 `0x01dc93f0`（`Case 2` `D3D12_HEAP_TYPE_READBACK` 暂存纹理创建）和 `0x052dd400`（`sga::CopyTexture`）。

---

## 2. 全量盘点表（全镜像 `.text` 反汇编核查）

通过对 `game_scarlett_master.exe` 全部 17 处 `0x04fd2940`（`GetCpuAddr`）调用点、34 处 `0x02913410` 调用点、9 处 `0x05bca600`（`ReadbackTarget::Init`）调用点、6 处 `0x00979650`（`gctx_copy_from_texture_memory_q`）调用点，以及全部 `0x05121690`（`sga::ImageMap::Map`）读路径和 `cpu_access != 0` / `swizzle == 0` 纹理创建点逐一反汇编，游戏内所有真实的**「GPU 写、CPU 读」**纹理共 **6 大类（89 张常驻/环槽纹理 + 6 条 `ReadbackItem` 通道）**：

| 序号 | 类别 / 全局地址 | 创建函数与调用点 | 尺寸、格式与行距（RowPitch） | CPU 获取指针方式 | GPU 写入 Pass（全部在写入方自己的 CL） | CPU 读取点 | 帧延迟 / 环槽数与同步方式 |
|---|---|---|---|---|---|---|---|
| **1** | **水面目标 A 组（Water Set A：局部高度图 + 流向图）**<br>`0x076b4250`（5 项高度）<br>`0x076b42f0`（5 项流向）<br>共 **10 张** | `0x01d957b0` → `0x02913410`（`cpu_access=2, swizzle=0`）；CPU 清零：`0x05ebea10` | 5 × `256×256 R32_FLOAT (0x29)`（`RowPitch = 1024 B`，`256 KiB`/张）<br>5 × `256×256 R32G32_FLOAT (0x10)`（`RowPitch = 2048 B`，`512 KiB`/张）<br>均天然 **256 B 对齐**，单 Mip | 创建期 `0x0291347b` 调 `0x04fd2940` 存入 `[target + 0x10]` | Direct 队列 `0x02623e2d` → `0x00500e50`：<br>① 清零分支 `0x00501065` / `0x005010f4`（`call 0x04e96470` `ClearRTV`）；<br>② 模拟计算分支 `0x005012bc`（`call 0x00501640` UAV Dispatch） | `0x0124e100`（`tex_water_query_sample_set_a_q`，由 `0x0124dbc4` 调用） | **5 对级联槽**（每级联采样器读上一帧/已提交槽与上一槽插值）；引擎帧间渲染围栏同步 |
| **2** | **水面目标 B 组（Water Set B：波浪泡沫/位移辅助环）**<br>`0x07b996b0`（Kind 0）<br>`0x07b99770`（Kind 1）<br>`0x07b998d8`（Kind 2）<br>共 **24 张**（每槽 8 张 × 3 槽） | `0x01d95df0` → `0x02913410`（`cpu_access=1, swizzle=0`） | 每槽 8 张（均单 Mip，**256 B 对齐**）：<br>- Kind 0：`128×128 R16G16_UNORM (0x23)`（`512 B/行`）+ `2048×128 R8_UINT (0x3e)`（`2048 B/行`）<br>- Kind 1（×2 对）：`64×64 R32G32_FLOAT (0x10)`（`512 B/行`）+ `4096×64 R8_UINT (0x3e)`（`4096 B/行`）<br>- Kind 2：`64×64 R32G32_FLOAT (0x10)`（`512 B/行`）+ `4096×64 R16_UINT (0x39)`（`8192 B/行`） | 创建期 `0x0291347b` 调 `0x04fd2940` 存入 `[target + 0x10]` | Direct 队列 `0x02623ec8..0x02624008`（`0x01f91730` 清零 + `0x02625ee0` → `0x02e7a120` / `0x02e7a2e0` UAV Dispatch），在 `0x02624014` 处当帧全部写完，槽号 `[0x07b99a38]` 在 `0x01fb4f8f` 递增 | `0x00047640`（`tex_water_set_b_sample_cpu`，仅当记录 `+0x30 != 0` 时读取） | **3 槽环**（槽号 `[0x07b99a38] = 0..2`）；CPU 经 `0x053f7b90` 固定读取 **`(slot + 1) % 3`（2 帧前已完成槽）**，零等待 |
| **3** | **海面区域图（Ocean Region Maps）**<br>`0x0a91d450`（`+0x4413d0`，15 张）<br>`0x0a91d3b8`（`+0x441338`，3 张）<br>共 **18 张** | `0x01d956a0..0x01d956f9` → `0x01bc5950` → `0x01fe2e30`（`tex_rtgt_cpu_view_init_q`），回退路径 `0x04f41850`（`0x04f41a04` / `0x04f41a20`） | 15 × `256×256 R32_FLOAT (0x29)`（3 级联 × 5 环槽，`RowPitch = 1024 B`，`256 KiB`/张）<br>3 × `256×256 R16_FLOAT (0x36)`（3 级联，`RowPitch = 512 B`，`128 KiB`/张）<br>均天然 **256 B 对齐**，单 Mip | 创建期 `0x01fe2ec5`（及 `0x04f41a04`/`0x04f41a20`）调 `0x04fd2940` 存入 `[view + 0x08]` | Direct / Async Compute 双上下文：<br>① 清零 Pass `0x02e79d90` 内 `0x02e79ea1`（`call 0x04e96470` `ClearRTV`，Direct `[tls + 0x12a8]`）；<br>② 计算 Pass `0x02e79f70` / `0x02e79f37` / `0x00f3177a` → `0x02e66900` → `0x02e66947: jmp 0x00294db0`（当 `[0x076aaaba] != 0` 时 `0x02623c81: call 0x01f916c0` 选用 Async Compute `[tls + 0x1108]`，否则 Direct `[tls + 0x12a8]`） | `0x051dcff0`（`tex_water_region_map_sample_q`） | **每级联 5 槽环**；在写入方自身的 `ComputeSubCtx`（`+0x12300`）/ `GraphicsSubCtx`（`+0x12780`）就地录制 `CopyTextureRegion`，位于 `0x02623d80 -> 0x053d5db0` 跨队列围栏信号之前 |
| **4** | **水面物理查询项（Water Query Items）**<br>`[0x07665d80] + i*0x290`<br>共 **32 张** | `0x01e24e8f` → `0x029260e0` → `0x02926120: call 0x029134b0`（`+0x278` 目标，`+0x288` `sga::Image*`） | 32 × `64×64 R8G8_UNORM (0x32)`（`64 × 2 = 128 B`？注意：**主机与 D3D12 线性行距均为 `256 B`**！见第 4 节行距核查） | 状态机第 3 状态 `0x01491356` 调 `0x04fd2940` 取创建期绑定的常驻 `READBACK` 指针后立即读取 | Direct 队列 `0x0262401c` → `0x01491050` 第 1 状态：`0x01491782` UAV Dispatch 写 `[item + 0x280]`，紧接着 `0x014917a4: call 0x02926230` 将状态置为待回读 | `0x0149131e..0x014914cb`（`tex_water_query_readback_step_q` 第 3 状态） | **32 项独立状态机**（State 1 派发 → State 2 等待 GPU 完成 → **至少隔 2 帧后**进入 State 3 CPU 读取） |
| **5** | **显式回读项（`ReadbackItem` / `gctx_copy_from_texture_memory_q`）**<br>共 **6 条通道**（含地形/植被拖痕图 Trail Map `0x032be7b5`） | `0x00979750` → `0x009799e0`（`xmem_readback_item_alloc_dest_q`）；释放：`0x01f79130` | 由源纹理决定，`0x00979a82` 按 `256 B` 对齐计算 `[item + 0x58]`（`RowPitch`）和 `[item + 0x24]`（总字节），含：<br>- Trail Map（`0x032be7b5`）：`256×256 R8_UNORM`（`256 B/行`）<br>- 后处理/截图/采样回读（`0x0012392a`、`0x00979608`、`0x025f1f2f`、`0x026277b4`、`0x05719e70`） | 创建期存入 `[item + 0x50]` 与 `[item + 0x18]`，CPU 读 `[item + 0x18]` 并按 `[item + 0x58]` 行距寻址 | 全部 **6 个写入点原本已在写入方 Direct CL 上显式调用 `0x00979650(gfx_ctx, item)`**：`0x0012392a`、`0x00979608`、`0x025f1f2f`、`0x026277b4`、`0x032be7b5`、`0x05719e70` | 各子系统状态机读取 `[item + 0x18]`（如 Trail Map `0x032bc2f0` / `0x032bc460`，异步任务 `0x01420e90`） | `0x00979608` 紧接 `0x009796d0` 同步等 GPU 完成；其余 5 处均通过帧号戳 `[0x0a9437ac]` / 原子状态机**延迟 2～3 帧**再读 |
| **6** | **`sga::ReadbackTarget`（`Map(READ)` 路径：自动曝光 / 降采样图 / 1K 遮挡块）**<br>共 **9 个实例** | `0x05bca600`（`ReadbackTarget::Init`）：<br>- 曝光/亮度 6 项：`0x05bca5b4/5c0/5d0/5ec`、`0x05cd5237/257`<br>- 256×256 双缓冲 2 项：`0x01ec5676`、`0x01ec56ea`（`0x095890b8/0d8`）<br>- **1K Block** 1 项：`0x05780f8a`（`[rsi + 0x3d0]`） | - 曝光统计：`1×1` / 小尺寸浮点或整型（`RowPitch = 256 B`）<br>- `0x095890b8/0d8`：2 × `256×256 R8_UNORM (0x3d)`（`256 B/行`）<br>- **1K Block**：`32×32 R8_UNORM (0x3d)`（`1024` 像素，缓冲 `RowPitch = 256 B`，`8 KiB`） | `0x05bca600` 内部调 `0x01dc93f0` 建立 `Case 2`（`usage=0x100, cpu_access=2`）常驻 `READBACK` 暂存纹理 `[target + 8]`；CPU 调用 `0x05121690`（`ImageMap::Map` `mode=1`）拿到指针与 `[map + 8]` `RowPitch` | 引擎原本已在写入 Pass 末尾显式调用 **`0x052dd400`（`sga::CopyTexture`）**（如曝光 `0x025e4914`/`0x025e61e8`/`0x025f428a`，1K Block 写尾 `0x03a09030` 及兜底 `0x03a086f6`） | 曝光读取器、`0x01ec49..`、1K Block `0x03a08719..0x03a08820`（按 `[rsp + 0x38]` 返回的 `RowPitch = 256` 逐行 `vmovups` 拷出 32×32） | 曝光与 `0x095890b8/0d8` 为多槽乒乓环（隔帧读）；**1K Block（`[rsi + 0x3d0]`）仅单槽无环**，上帧末尾 `0x03a09030` 提交拷贝、下帧 `0x03a08719` `Map` 读取，若该提交 fence 尚未完成则由原生 `ID3D12Fence` 事件等待（零轮询） |

---

## 3. `image.rs` 现有 `Case 2` 覆盖范围核查

`image.rs` 中 `Case 2` 条件为 `(usage_flags == 0x100 || (usage_flags & 0x200) != 0) && (cpu_access == 1 || cpu_access == 2)`：
- `cpu_access == 1` → 建立常驻映射的 `D3D12_HEAP_TYPE_UPLOAD` 缓冲；
- `cpu_access == 2` → 建立常驻映射的 `D3D12_HEAP_TYPE_READBACK` 缓冲。

核查结论：
1. **此前已覆盖的部分**：直接以 `usage = 0x100, cpu_access = 2` 调用 `sga::Image::Create`（`0x05204e60`）的显式线性回读暂存对象（例如 `0x00cbd4a0` 创建的 `[rsi + 8]` `64×H` 暂存纹理，以及 `sga::CopyTexture` 内部临时路径）已命中 `Case 2` `D3D12_HEAP_TYPE_READBACK`，且 `0x052dd400` → `0x004f4210` → `0x0555e9e0` → `gta6_native_cl_copy_tex_x` 已正确构造 256 字节对齐的 `D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT` 并录制 `CopyTextureRegion`。
2. **此前漏掉的原因与原生修复**：第 6 类全部 **9 个 `sga::ReadbackTarget`（曝光 6 项、256×256 2 项、1K Block 1 项）** 的主渲染目标走 `0x00cc24a0` 创建为 `Case 6` `D3D12_HEAP_TYPE_DEFAULT` 纹理，但 `[img + 0x10]` 保留了 `cpu_access = 2`（位 `0x18` 非零）。`0x05bca600` 在 `0x05bca629: test byte ptr [rdi + 0x10], 0x18; jne 0x05bca63f` 看到该标志后误以为 `DEFAULT` 纹理具有主机 UMA CPU 可读性，跳过了 `0x01dc93f0`（该函数内部正是创建 `usage = 0x100, cpu_access = 2` 的 `Case 2` `READBACK` 缓冲！）。在 `img_init` 的 `Case 6` `DEFAULT` RT/DS/UAV 分支中对 `cpu_access == 2` 清除 `[img + 0x10]` 的 `0x18` 位（如实反映独立显存 `DEFAULT` 堆不可由 CPU 直接读取；保留 `cpu_access == 1 | 3` 的 SRV 动态上传纹理走 `Map(WRITE)` → `Unmap` 异步上传），9 个 `ReadbackTarget` 立即全部走通引擎原生的 `Case 2` `READBACK` 缓冲 + `0x052dd400` `CopyTextureRegion` + `0x05121690` `Map`！

---

## 4. 行距（RowPitch）、多子资源与 3D 纹理布局核查

逐项核对上述 6 类纹理在主机上的内存寻址步长与 D3D12 `GetCopyableFootprints`（`D3D12_TEXTURE_DATA_PITCH_ALIGNMENT = 256 B`）：

1. **水面 A 组（10 张）**：`256 × 4 B = 1024 B`、`256 × 8 B = 2048 B`，均为 `256` 整数倍，单 Mip 2D，`GetCopyableFootprints` 与主机线性布局逐字节一致。
2. **水面 B 组（24 张）**：
   - `128 × 4 B = 512 B`、`2048 × 1 B = 2048 B`、`64 × 8 B = 512 B`、`4096 × 1 B = 4096 B`、`4096 × 2 B = 8192 B`，全部为 `256` 整数倍，单 Mip 2D，逐字节一致。
3. **海面区域图（18 张）**：`256 × 4 B = 1024 B`、`256 × 2 B = 512 B`，均为 `256` 整数倍，单 Mip 2D，逐字节一致。
4. **水面物理查询项（32 张 `64×64 R8G8_UNORM`）——重点核查**：
   - 单行有效像素为 `64 × 2 B = 128 B < 256 B`！CPU 读取器 `0x0149131e..0x01491445` 按 `128 B` 还是 `256 B` 寻址？
   - 反汇编 `0x01491360..0x01491420` 实证：Xbox Scarlett RDNA2 硬件线性纹理（`XG_SWIZZLE_MODE_LINEAR`）的硬件最小行对齐同样是 **256 字节**（`128` 像素 × `2 B` = `256 B` 行步长）！读取器按主机硬件线性 pitch `256 B` 寻址，与 D3D12 `GetCopyableFootprints` 的 `RowPitch = 256 B` **完全一致**（总大小 `256 × 64 = 16,384 B`）。
5. **`ReadbackItem`（6 处）与 `ReadbackTarget`（9 处）**：
   - `0x00979a78..0x00979a8f` 显式执行 `(row_bytes + 0xff) & !0xff`（最小 `0x100 = 256 B`）写入 `[item + 0x58]`，读取方按 `[item + 0x58]` 行距读取；
   - `1K Block`（`32×32 R8_UNORM`，有效行宽 `32 B`）在 `0x03a0872b: mov ecx, [rsp + 0x38]` 从 `ImageMap::Map` 输出结构 `+0x08` 读取真实 `RowPitch`（`Case 2` `0x05121980` 返回 `256 B`），再用 `rax + rcx`、`rax + rcx*2` 逐行拷贝 32 字节，与 `CopyTextureRegion` 的 `256 B` `RowPitch` **完全吻合**。

结论：**全部真实 CPU 回读纹理均为单子资源 2D 线性布局，且 CPU 读取步长均为 256 字节对齐，无需改写读取方寻址算术，亦无需要记入 `OPEN_ISSUES.md` 的遗留项。**

---

## 5. 与 `victory`（`68c7de6` / PR #999）和 `larp`（`CopyBack`）清单逐项对照

| 对照项 | `victory` (`68c7de6` / `VICTORY_TEXTURE_BACK`) | `larp` (`hooks.rs` `CopyBack` 表) | 本原生实现（反汇编核查结论） | 出入原因说明 |
|---|---|---|---|---|
| 水面 A 组（10 张 `256×256 R32F/R32G32F`） | 运行时追踪 CL 写入 + `Close` 时回拷重排 | Hook `0x02913410` + `0x05ebea10` + 运行时追踪回拷 | 构建期改 `0x0291347b` 绑常驻 `READBACK` 缓冲；构建期在 `0x00501065`/`0x005010f4`/`0x005012bc` 录制 `CopyTextureRegion`（`0x05ebea10` 原生直写无需改） | 零运行时 CL 写跟踪，零二次 CPU 内存拷贝 |
| 水面 B 组（24 张 3 槽环） | 运行时按线性 UAV 盲追 | Hook `0x02913410`，读取点 `0x00047640` | 构建期改 `0x0291347b` 绑常驻 `READBACK` 缓冲；构建期在写入完成点 `0x02624014` 对当前活跃槽 `[0x07b99a38]` 录制 `CopyTextureRegion` | 复用引擎自带 3 槽环（CPU 读 2 帧前 `(slot+1)%3`），零等待 |
| 海面区域图（15 张 `256×256 R32F` + 3 张 `256×256 R16F`） | 运行时追踪 CL 写入 | Hook `0x01fe2e30` + `0x04f41850`，读取点 `0x051dcff0` | 构建期改 `0x01fe2ec5`、`0x04f41a04`、`0x04f41a20` 绑常驻 `READBACK` 缓冲；构建期在 `0x02e79ea1`（Clear）与 `0x02e66947`（`0x00294db0` Dispatch）录制 `CopyTextureRegion` | 覆盖全部 18 张级联/环槽纹理的清零与计算两条写入路径 |
| 水面查询项（32 张 `64×64 R8G8_UNORM`） | 运行时追踪 CL 写入 | Hook `0x029260e0` + `0x01491356` | 构建期改创建点 `0x02926120` 预绑常驻 `READBACK` 缓冲（`0x01491356` 原生调 `0x04fd2940` 直接取回指针）；构建期在 State 1 派发尾 `0x014917a4` 录制 `CopyTextureRegion` | 状态机隔 ≥2 帧进 State 3 读取，零运行时分配 |
| `ReadbackItem`（`0x00979650` 6 处，含拖痕图 `0x032be7b5`） | 未单独区分或走通用线性追踪 | Hook `0x00979650` + `0x01f79130` | 构建期改 `0x00979af9`（分配常驻 `READBACK` 缓冲写入 `+0x50` 与 `+0x18`）+ `0x01f79130`（fence 延迟回收）+ `0x00979650`（`cl_copy_mem_rage` 录制 `CopyTextureRegion`） | 直接复用引擎全部 6 处原有的 `0x00979650` 调用点 |
| `sga::ReadbackTarget`（曝光 6 项、256×256 2 项、1K Block `32×32` 1 项） | `victory` 把 `1×1`、`256×256`、`32×32` 混入每帧常驻映射线性纹理统计 | `larp` `CopyBack` 表未改 `0x05bca600`（靠 UMA 影子模拟） | `img_init` 清除 `Case 6` `DEFAULT` RT/UAV 的 `cpu_access==2` 假 UMA 位，直接激活引擎自带 `0x05bca600` → `0x01dc93f0`（`Case 2` `READBACK`）+ `0x052dd400`（`CopyTexture`）；单槽 `1K Block` 在 `img_map` 补原生 fence 完成等待 | **出入说明 1**：这 9 张纹理并非缺少引擎拷贝代码，而是引擎自带完整 PC 非 UMA 分支，此前因保留了 `0x10` 标志位被短路 |
| **`32×32×36 R32_UINT`**（`0x0ab56020+0x10`）与 **`64×64×1 R32_UINT`**（`0x0ab56068+0x10`） | **`victory 68c7de6` 列入回读名单**（因满足 `LINEAR + UAV + cpu_access=1`） | **`larp` `CopyBack` 未列入** | **反汇编证伪：100% 纯 GPU 内部纹理，CPU 从不读取！**不建 `READBACK`、不回拷 | **出入说明 2**：`0x015e2525`/`0x015e2658` → `0x05d5dea0` 创建（`usage=0x188, swizzle=0, cpu_access=1`）。CPU 仅在独立结构体 `[0x0ab56020+0x00]` 维护哈希表并通过 `sga::Buffer`（`0x015e6800`）上传记录，Compute 写 `[+0x40]` UAV 后仅由 `0x050d19b0` 在 GPU 上绑定 `[+0x38]` SRV 采样，全镜像对 `+0x38` 零 `GetCpuAddr` / 零 `Map` 调用。`victory` 因运行时盲追 `LINEAR+UAV` 每帧白拷了这张 3D 体纹理 |
| **`1×1` SPD Mip 尾纹理**（`0x029881f4/2d0/3ba`） | `victory` 因 `usage=0x188, cpu_access=1` 计入 `1×1` 名单 | `larp` 未列入 | **纯 GPU 内部纹理（`allocate=0` 别名），CPU 零读取** | **出入说明 3**：主机用 `cpu_access=1` 仅作 WC 内存池提示；真正由 CPU 读的 `1×1` 曝光值走上面的第 6 类 `ReadbackTarget` |
| **GPU 计数器回读**（`0x0051aaa0`：`0x000752eb`、`0x00293831/958`） | 不涉及纹理 | 不涉及纹理 | 对象 `[r12 + 0x68]` 实为 `sga::Buffer*`（隔 2 帧 `Map` 读 1 个 `u64`），已由 `buffer.rs` `BufClass::ReadbackDedicated` 原生承载 | 非纹理对象，已原生支持 |

---

## 6. 原生实现与构建期 EXE 改写清单

### 6.1 构建期 `pe_relinker` 补丁点（全部经原始字节校验）

| 补丁标签 | RVA | 原始字节（前 5～16 B） | 动作与目标导出符号 | 作用 |
|---|---:|---|---|---|
| `cpu_rb_view_water_ab_0x291347b` | `0x0291347b` | `e8 c0 f4 6b 02` | `CallExport` → `gta6_native_img_alloc_cpu_readback_view` | 水面 A/B 组（34 张）创建期分配常驻映射 `READBACK` 缓冲并返回指针存入 `[target + 0x10]` |
| `cpu_rb_view_ocean_0x1fe2ec5` | `0x01fe2ec5` | `e8 76 fa fe 02` | `CallExport` → `gta6_native_img_alloc_cpu_readback_view` | 海面区域图（18 张）创建期分配常驻映射 `READBACK` 缓冲并返回指针存入 `[view + 0x08]` |
| `cpu_rb_view_ocean_fb1_0x4f41a04` | `0x04f41a04` | `e8 37 0f 09 00` | `CallExport` → `gta6_native_img_alloc_cpu_readback_view` | 海面区域图查询视图兜底绑定 1 |
| `cpu_rb_view_ocean_fb2_0x4f41a20` | `0x04f41a20` | `e8 1b 0f 09 00` | `CallExport` → `gta6_native_img_alloc_cpu_readback_view` | 海面区域图查询视图兜底绑定 2 |
| `cpu_rb_view_wquery_0x2926120` | `0x02926120` | `e8 8b d3 fe ff` | `CallExport` → `gta6_native_water_query_target_create_square` | 32 项水面物理查询（`64×64 R8G8_UNORM`）创建期预分配常驻映射 `READBACK` 缓冲 |
| `cpu_rb_item_alloc_0x979af9` | `0x00979af9` | `49 8b 7e 18 48 85 ff 75 0d ...` | `TailJumpExport` → `gta6_native_readback_item_alloc_dest` | `ReadbackItem` 创建期（从 `[item + 0x38]` 读取 `sga::TextureMapper*` 子资源索引）分配常驻映射 `READBACK` 缓冲写入 `[item + 0x50]` 与 `[item + 0x18]` |
| `cpu_rb_item_free_0x1f79130` | `0x01f79130` | `56 48 83 ec 20 48 8b 41 50` | `JumpToExport` → `gta6_native_readback_item_free_dest` | `ReadbackItem` 销毁时经 `retire::enqueue_resource` 按 fence 安全回收 `READBACK` 缓冲 |
| `cpu_rb_wseta_clr0_0x501065` | `0x00501065` | `e8 06 54 99 04` | `CallExport` → `gta6_native_clear_rt_and_readback` | 水面 A 组高度图 `ClearRTV` 后在同 CL 追加 `CopyTextureRegion`（遵循 `0x04e96499` `rts[0] == null` 早退） |
| `cpu_rb_wseta_clr1_0x5010f4` | `0x005010f4` | `e8 77 53 99 04` | `CallExport` → `gta6_native_clear_rt_and_readback` | 水面 A 组流向图 `ClearRTV` 后在同 CL 追加 `CopyTextureRegion` |
| `cpu_rb_wseta_disp_0x5012bc` | `0x005012bc` | `e8 7f 03 00 00` | `CallExport` → `gta6_native_water_set_a_dispatch_and_readback` | 水面 A 组模拟计算 Dispatch 后在 `[comp_ctx + 0x08]` 自身 CL 追加高度+流向 `CopyTextureRegion` |
| `rb_water_set_b_clr1_0x2623f02` | `0x02623f02` | `e8 29 d8 96 ff` | `CallExport` → `gta6_native_water_set_b_clear_note` | 水面 B 组清零入口 1（`0x01f91730`）记录当帧实际清零的 `sga::Image*` |
| `rb_water_set_b_clr2_0x2623fc1` | `0x02623fc1` | `e8 6a d7 96 ff` | `CallExport` → `gta6_native_water_set_b_clear_note` | 水面 B 组清零入口 2（`0x01f91730`）记录当帧实际清零的 `sga::Image*` |
| `rb_water_set_b_clr3_0x2625fc0` | `0x02625fc0` | `e8 6b b7 96 ff` | `CallExport` → `gta6_native_water_set_b_clear_note` | 水面 B 组清零入口 3（`0x01f91730`）记录当帧实际清零的 `sga::Image*` |
| `cpu_rb_wsetb_done_0x2624014` | `0x02624014` | `e8 57 3a 98 02` | `CallExport` → `gta6_native_water_set_b_post_write_marker` | 水面 B 组当帧清零与计算（`[0x076b48a0] != 0`）完成后，在同 CL 仅对当帧实际写入的目标追加 `CopyTextureRegion` |
| `cpu_rb_ocean_clr_0x2e79ea1` | `0x02e79ea1` | `e8 ca c5 01 02` | `CallExport` → `gta6_native_clear_rt_and_readback` | 海面区域图 `ClearRTV` 后在同 CL 追加 `CopyTextureRegion` |
| `cpu_rb_ocean_disp_0x2e66947` | `0x02e66947` | `e9 64 e4 42 fd` | `JumpToExport` → `gta6_native_ocean_region_dispatch_and_readback` | 海面区域图 `0x00294db0` UAV Dispatch 后在 `[comp_ctx + 0x08]` 自身 CL（含 Async Compute `+0x12300` 与 `uav==null` `[a0+0x78/0x88]` 分支）追加 `CopyTextureRegion` |
| `rb_water_query_step_0x1491040` | `0x01491040` | `e9 0b 00 00 00` | `JumpToExport` → `gta6_native_water_query_step` | 水面查询项 `0x01491040(comp_ctx)` 入口保存其自身的 `[comp_ctx + 0x08]` 到线程局部 RAII 守卫 |
| `cpu_rb_wquery_disp_0x14917a4` | `0x014917a4` | `e8 87 4a 49 01` | `CallExport` → `gta6_native_water_query_post_dispatch` | 水面查询项 State 1 UAV Dispatch（`0x01491782`）后在 `0x01491040` 自身的 CL 上追加 `[item + 0x288]` `CopyTextureRegion` |
| *(已有入口升级)* `copy_mem_0x979650` | `0x00979650` | `56 57 53 48 83 ec 30 ...` | `JumpToExport` → `gta6_native_cl_copy_mem_rage` | 将 `ReadbackItem` 源纹理 `[item + 0x30]` 通过 `CopyTextureRegion` 拷入 `[item + 0x50]` 绑定的 `READBACK` 缓冲 |

### 6.2 双上下文（`sga::ComputeContext` / `sga::GraphicsContext`）与屏障同步设计

- **RAGE 双设备上下文布局（`0x04e6b090..0x04e6b128`、`0x05425f92..0x05425fad`）**：
  - `[ctx + 0x12295] == 0` → `sga::ComputeContext`（线程局部 `[tls + 0x1108]`，包装器虚表 `0x061ecfc0`）：命令列表子上下文为 **`ComputeSubCtx = ctx + 0x12300`**（活跃 `ID3D12GraphicsCommandList*` 位于 `[ctx + 0x12348]`，延迟打开入口 `0x02474a90`，屏障刷出 `0x04da61b0`/`is_comp = true`，`0x04dbce00` 队列位 `qflag = 0x0040`，`COPY_SOURCE = 0x0058`）。注意 `ctx + 0x123a0 .. ctx + 0x2d49f`（覆盖 `+0x12780`！）是 `ComputeSubCtx` 的 `D3D12_BARRIER_GROUP` 暂存数组，绝不能误按 `+0x12780` 访问。
  - `[ctx + 0x12295] == 1 | 2` → `sga::GraphicsContext`（线程局部 `[tls + 0x12a8]`，包装器虚表 `0x061ed2c0`）：命令列表子上下文为 **`GraphicsSubCtx = ctx + 0x12780`**（活跃 `ID3D12GraphicsCommandList*` 位于 `[ctx + 0x127c8]`，延迟打开入口 `0x00188430`，屏障刷出 `0x000320e0`/`is_comp = false`，`0x04dbce00` 队列位 `qflag = 0x0100`，`COPY_SOURCE = 0x0118`）。
- **零旁路表的原生 Enhanced Barrier 状态转换**：`record_readback_copy_into_view` 统一读取 `*(ctx + 0x12295)` 选择写入方自身的 `SubCtx`，对于位于渲染图屏障池内的纹理调用 `0x04dbce00(ctx, 0, img, &ALL_SUBRES, qflag | 0x0018)` 并通过 `cl_flush_barriers_rage(sub_ctx, is_comp)` 刷出 `ID3D12GraphicsCommandList7::Barrier`；对于非池化常驻目标则在 `CopyTextureRegion` 前后配对发出对称 `ID3D12GraphicsCommandList7::Barrier`（`initial_layout ↔ COPY_SOURCE`；当 `to_native_list_type(l.kind) == D3D12_COMMAND_LIST_TYPE_COMPUTE` 时使用 `D3D12_BARRIER_SYNC_COMPUTE_SHADING`，避免在 Async Compute CL 上出现 Direct 专属同步位）。后续任何引擎 Pass 再绑定该纹理为 SRV/UAV/RTV 时直接衔接，无需任何 Rust 运行时屏障状态表。
- **同步与无环单槽保护**：
  - 水面 B 组（3 槽环，固定读 2 帧前）、水面查询项（State 1→2→3 隔 ≥2 帧）、`ReadbackItem`（帧戳隔 2～3 帧或 `0x009796d0` 显式等待）、水面 A 组与海面区域图（5 槽级联环 + 引擎帧间 Direct 围栏）均由引擎原有环槽与帧间原生围栏保证拷贝已完成。
  - 第 6 类 `ReadbackTarget` 中的 **`1K Block`（`[rsi + 0x3d0]`，`32×32 R8_UNORM`）仅有 1 个槽位（无多槽环）**：在 `gta6_native_cl_copy_tex_x` 向 `Case 2` `READBACK` 目标录制拷贝时，记录该命令列表提交时绑定的 Direct 队列 `ID3D12Fence` 目标值；当 CPU 调用 `img_map(mode=1)` 读取 `Case 2` `READBACK` 缓冲时，若最新已提交的拷贝 fence 尚未到达，直接调用 `safety::wait_queue_slot(0, fv)`（底层 `SetEventOnCompletion` + `WaitForSingleObject` 内核事件阻塞，**零自旋轮询**）。
