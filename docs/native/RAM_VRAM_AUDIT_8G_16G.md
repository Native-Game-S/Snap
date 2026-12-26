# GTA VI Windows 原生版：内存与显存占用深度审计及 8 GiB 显存 / 16 GiB 内存可行性报告

> **审计日期**：2026-12-21  
> **审计分支 / 基线提交**：`audit/ram-vram-8g-16g`（基于 `master` `cc89684`，只读分析 + 真卡实测，未改动任何 `master` 二进制/源码/资产）  
> **测试平台**：AMD Radeon RX 9070（`15.81 GiB` 物理 VRAM，驱动 `32.0.32029.2010`，Wave64，支持 ReBAR），宿主机物理 RAM `47.15 GiB`（`50,628,546,560 B`）  
> **架构红线**：严格遵循 `AGENTS.md §1–§7`——全部优化方案均基于**纯原生 Windows/D3D12 架构、构建期 EXE 改写（`pe_relinker`）与引擎原生档位**，零兼容层、零 COM 包装桥、零运行时转发/翻译/伪造。

---

## 0. 核心结论（TL;DR）

1. **当前基线（`cc89684`，2560×1440 Series X 原生 1:1 + 光追开启）距离目标的真实缺口**：
   - **显存（`DXGI_Local_VRAM`）**：城市自由探索稳态 **`11,023.9 MiB`（`10.77 GiB`）**、驾驶稳态 **`10,644.9 MiB`（`10.40 GiB`）**、跨区卸载碎片峰值 **`11,851.3 MiB`（`11.57 GiB`）**；切到 `1920×1080` 原生 1:1 后为 **`9,649.3 MiB`（`9.42 GiB`）**。  
     8 GiB 显卡在 Windows WDDM 下扣除桌面（DWM）后真实可用预算约 **`6.8–7.1 GiB`（`6,960–7,270 MiB`）**，因此**需削减 `~4.2–5.0 GiB`（1440p）或 `~2.8–3.1 GiB`（1080p）**。
   - **物理内存（`WorkingSet`）与提交内存（`PrivateUsage`）**：3D 稳态物理工作集 **`15,814–16,359 MiB`（`15.4–16.0 GiB`）**、跨区峰值 **`17,190.6 MiB`（`16.79 GiB`）**；进程私有提交 **`27,905–28,704 MiB`**、跨区峰值 **`30,445.2 MiB`（`92.9%` of 32 GiB Job 上限，触发 `WARN [MEM_LIMIT_90PCT]`）**。  
     16 GiB 内存 PC 扣除系统与驱动（`~3.5–4.5 GiB`）后，游戏稳态物理工作集应压至 **`≤ 10.0–11.0 GiB`**（峰值 `≤ 11.8 GiB`，总提交 `≤ 18–20 GiB`），因此**需削减 `~5.5–6.5 GiB` 物理工作集**。

2. **是否还有优化空间？目标可行性判定**：
   - **目标一：16 GiB 内存可玩 —— 完全可行，优化空间极大（预计可压至 `7.5–9.0 GiB` 稳态工作集）**。  
     本轮审计发现了最关键的**历史回退证据**：早在 `2026-12-08`（`MEMORY_BUDGET.md` `Run #36`），在启用按需 PSO（`2,562` 个活跃 PSO）时，游戏在 1440p 10 分钟跨区移动下的物理工作集就已经只有 **`8.28–9.14 GiB`**（进 3D `6.09 GiB`）！此后 R41/R2-10 移除按需实例化、同步常驻 **`74,210` 个 PSO**（叠加 AMD `DxcCache` `11.1 GiB` `.parc` 索引与 `.g6rg` `392 MiB` 哈希表），把物理工作集单方面拉高了 **`+7.2–8.1 GiB`**。仅做 **Tier 1（零画质损失）** 即可把工作集拉回 **`~10.5–11.2 GiB`**；叠加 RAGE 原生内置的 **Series S 固定池（`-1.64 GiB`）与流送预算（`-1.1~1.3 GiB`）**（或离散显存 `Pool1` 纯 GPU 纹理页回收），工作集可稳定落在 **`~7.5–8.8 GiB`**，在 16 GiB 内存上留出 `6–8 GiB` 系统余量。
   - **目标二：8 GiB 显存可玩 —— 完全可行，但需要“零画质损失工程优化（Tier 1）+ 原生低显存画质/流送档位（Tier 2）”两步协同**：
     - **仅靠 Tier 1（零画质损失）**：可在 1440p 原生 1:1 下净降 **`~2.2–2.8 GiB`** 稳态显存（至 `~8.2–8.9 GiB`），在 1080p 原生 1:1 下压至 **`~7.8–8.4 GiB`**，并消除跨区卸载期 `~1.0–1.4 GiB` 碎片尖峰——足以让 **10–12 GiB 显卡** 流畅运行 1440p 原生，但对 **8 GiB 显卡** 仍超出真实预算约 `1.0–1.5 GiB`。
     - **叠加 Tier 2（纯引擎原生，无桥）**：在 `1920×1080` 下关闭 `4K Legacy UI`（`-79 MiB`）、启用原版 EXE 内置的 **Series S 流送预算（`0x02479690`：`6,236 → 3,977 MiB`）+ 高分辨率纹理 mip 档位**（`-1.0–1.5 GiB`）、并将 `RTAS` 软上限设为 `448–512 MiB`（对齐 Series S 原生 `0x0325e7d0` 档位，`-0.35–0.50 GiB`），稳态显存可稳定降至 **`~6.0–6.6 GiB`（峰值 `≤ 7.0 GiB`）**，真正达成 **8 GiB 显存真卡可玩**；若需 8 GiB 卡输出 `1440p`，配合引擎原生 TAA2U/FSR `0.67×–0.75×` 内部渲染比例亦可控制在 **`~6.5–7.0 GiB`**。

---

## 1. 真卡实测基线与全项指标（`cc89684`，RX 9070）

全部真卡跑测均经 `<gpu-queue>/queue.ps1` 排队、在隔离隐藏桌面 `WinSta0\gta6-bench`（`verified=HDESK+PEB`）执行，前后均通过 `gpu_healthcheck 100 PASS (0.01–0.02 ms)`，`d3d12_errors=0`，零显卡熔断。

### 1.1 四趟完整账本跑测 + 纯 `Diag-OFF` 稳态对照

| 跑测名称（`build/runs/mem_audit_20261221/`） | 场景与口径 | 分辨率 | `DXGI_Local_VRAM`<br>稳态 / 峰值 | `DXGI_NonLocal`<br>共享系统内存 | `WorkingSet`<br>物理 RAM 稳态 / 峰值 | `PrivateUsage`<br>提交内存 稳态 / 峰值 | 备注 |
|---|---|---|---:|---:|---:|---:|---|
| `audit_city_walk_1440p_freeroam` | `r18_city_walk` 自由漫游存档 (`VramLedger+MemStats+HeapWalk`) | `2560×1440` | **`11,023.9`** / `11,026.4 MiB` | `2,096.7 MiB` | **`16,358.5`** / `16,383.0 MiB` | `28,704.4` / `28,815.4 MiB` (`87.9%`) | `explained>=100.0%`，城市高密基线 |
| `audit_drive_1440p` | `r18_drive` 自由漫游存档 (`VramLedger+MemStats+HeapWalk`) | `2560×1440` | **`10,644.9`** / `10,644.9 MiB` | `2,051.5 MiB` | **`15,814.3`** / `16,157.2 MiB` | `27,904.5` / `28,151.0 MiB` (`85.9%`) | `explained>=100.0%`，高速流送基线 |
| `audit_city_walk_1440p` | 监狱过场存档→传城切区卸载压测 (`VramLedger+MemStats+HeapWalk`) | `2560×1440` | **`11,851.3`** / `11,851.3 MiB` | `2,053.5 MiB` | `16,650.2` / **`17,190.6 MiB`** | `29,770.3` / **`30,445.2 MiB`** (`92.9%`) | 触发 `WARN [MEM_LIMIT_90PCT]`；暴露池碎片与 `vmem` 暖缓存尖峰 |
| `audit_city_walk_1080p` | 自由漫游原地 197s 驻留 (`VramLedger+MemStats+HeapWalk`) | `1920×1080` | **`9,649.3`** / `9,665.8 MiB` | `2,025.9 MiB` | `15,969.9` / `16,084.7 MiB` | `27,161.4` / `27,317.2 MiB` (`83.4%`) | `1440p→1080p` 实测 `img_rt_ds_uav` 降 **`-444.6 MiB`** |
| `audit_city_walk_1440p_diagoff` | 自由漫游原地 164.5s 纯 **`Diag-OFF`** 对照 | `2560×1440` | *(Diag-OFF)* | *(Diag-OFF)* | **`15,991.4`** / `16,114.3 MiB` | `27,736.1` / `27,893.8 MiB` (`85.1%`) | 证实 16 GiB WS 并非诊断开销；`30..160s` 稳态 `19.75 ms/f (50.62 fps)` |
| *历史对照：`2026-12-08 Run #36` (`MEMORY_BUDGET.md`)* | *10 分钟跨三区移动，按需 PSO (`2,562` live)* | *`2560×1440`* | *—* | *—* | **`8,279.1–9,141.7 MiB`** *(pk `11,725M`)* | *`21,442.5–22,688.6 MiB`* | *证明 R41 前 16 GiB RAM 已可流畅驻留* |

> **注（`AGENTS.md §4` 稳态性能与搬运量基线）**：
> - 纯 `Diag-OFF` 实测（同锁定构建 `cc89684`）：
>   - `audit_city_walk_1440p_diagoff`（本轮纯 `Diag-OFF` 1440p 自由漫游）：`t_anc=30.09..59.82s`（`1,500` 帧）平均 **`19.82 ms/f`（`50.45 fps`）**，`t_anc=30.09..159.88s`（`6,570` 帧）平均 **`19.75 ms/f`（`50.62 fps`）**（无 `VramLedger`/`MemStats` 下实测 `WorkingSet = 15,991.4 MiB`, peak `16,114.3 MiB`, `PrivateUsage = 27,736.1 MiB`，证实高内存占用与诊断开关无关）；
>   - `r61_secmotion/p2_city_center_unlocked_1440p`（`2560×1440` 市中心，`t_settle=2..32s`, `n=1351`）：平均 **`22.20 ms/f`（`45.05 fps`）**，`1% low = 35.85 ms (27.89 fps)`，`>33.3 ms = 27 帧 (2.0%)`；
>   - `r60_f15_cloth_fix/after_newgame_reg_1440p`（`2560×1440`）：30s 稳态 **`14.50 ms/f`（`68.99 fps`）**，`1% low = 29.33 ms`。
> - 运行时搬运量（全趟一致）：上传环 `upring = 0.0M (w=0/wt=0)`、每帧 BIG0 拷贝 `big0_cp = (0.00M/f, 0fl)`、纹理重传 `reup = 0`、原生新建描述符 `nat_desc = (0, 0, unres=0)`、动态 CBV `dc = 0`、`fg_fresh_pso = 0`。
> - 架构守卫 `python tools/arch_guard/bridge_guard.py --report`：
>   - `runtime/ 总行数: 81584（minidump.rs=183, native=72229, platform=9172）`
>   - `桥特征标记总数: 5 (DepthUavBlitter: 5)`，`虚拟盘符桥: 0`，`Xbox 风格导出项: 0`，`EXE 补丁: 1300`，`R2 剩余数: 2 -> R2-07(桥（仅 T1）), R2-09(桥)`。

---

## 2. 内存（RAM）全量拆账与根因定位

### 2.1 `PrivateUsage`（`28,704.4 MiB`）与 `WorkingSet`（`16,358.5 MiB`）100% 闭环拆账

以 `audit_city_walk_1440p_freeroam` `SETTLE_AUTO_EXIT`（`t_anc=65.03s`, `explained>=100.0%`）为准，将**不含物理 CPU RAM 的本地显存 WDDM 提交**（`DXGI_Local_VRAM = 11,023.9 MiB`）剥离后，**CPU 后备私有提交精确为 `17,680.5 MiB`**，逐项加和与 `WorkingSet = 16,358.5 MiB` 严密吻合：

| # | CPU 内存来源（互斥分项） | 1440p 稳态<br>(`city_walk`) | 跨区卸载峰值<br>(Run 1) | 12-08 历史<br>(`Run #36`) | 物理 RAM 驻留特征与根因 |
|---:|---|---:|---:|---:|---|
| 1 | **引擎固定 CPU 分区池** (`0x06186250`, `>=128G_valloc`) | **`4,563.1 MiB`** | `4,563.1 MiB` | `4,563.1 MiB` | 含 `2199+1172+596+563+20+13 MiB` 6 块；因 `XSystemGetDeviceType` 返回 `1(PC)` 使 `IsLockhart()` 恒假，强制按 **Series X (13 GiB)** 档全额提交；进 3D 后约 `3.0–3.5 GiB` 触页进 WS |
| 2 | **`DefaultHeap_Commit`** (Win32 主堆：PSO + `.g6rg` + CRT/COM) | **`4,350.5 MiB`** | `4,361.7 MiB` | **`503.8–1,190.7 MiB`** | **最大回退源（`+3.16–3.85 GiB`）**：① **`74,210` 个常驻 PSO COM 对象**（RAGE + `PSO_SLOTS` 双重持有 `153,996` refs，0 驱逐，>95% 未绑定）；② `dxr_geom_sidecar.rs:186` **`4,336,695` 条 `FxHashMap`** 独立占 **`392.0 MiB` VAD**（`0x234abba0000`） |
| 3 | **`NativeVmem_Pool1`** (`vmem.rs` 64 KiB 流送虚拟池) | **`4,167.6 MiB`**<br>(`live 3,723.5 + warm 444.1`) | **`5,096.9 MiB`**<br>(`live 2,844.1 + warm 2,252.8`!) | `2,676.1 MiB`<br>(跨区峰 `4,545.5`) | ① **离散显存双份副本**：`.ttpf`/`.rpf` 纹理与静态 VB/IB 上传到 `DEFAULT` VRAM（`~4.2 GiB`）后，其 `Pool1` CPU 页从未回收；② **暖缓存失控 bug**（`vmem.rs:182-184`）：上限设为 `768 MiB`（注释仍写 256M），后台仅 `1 MiB/4ms` 慢速回收，切区卸载时 `warm_cache` 暴涨至 **`2,252.8 MiB`** |
| 4 | **`DXGI_NonLocal_SysRAM`** (D3D12 共享系统内存) | **`2,096.7 MiB`**<br>(`led 581.5 + unatt 1,515.2`) | `2,053.5 MiB` | `~450–650 MiB` | 含 `BIG0 238.5M` + `TexAsyncStaging 128M` + `DirectLinear 32M` + 未入账 `BufDmaStaging 64M`/`MappedUpPool 32M`/`DedBufRecycle 64M`/`DXR Pool A/B`/`BufUploadDed+Readback 28M` + 进 3D/传送后逐帧抬升的 D3D12 `CommandAllocator` 高水位与驱动缓冲（`+1,515 MiB` 未入账差额） |
| 5 | **`SecondaryHeaps_Commit`** (Win32 次级堆：AMD UMD / MF) | **`1,774.3 MiB`**<br>(`top1 = 1,772.1M`) | `1,774.9 MiB` | **`271.5–357.6 MiB`** | **第二大回退源（`+1.42–1.50 GiB`）**：在 `BOOT_FRAME_1 (1.36s)` 即已分配 `1024M + 512M` 私有 VAD；与 `%LOCALAPPDATA%\AMD\DxcCache\7009bd5c.*.parc`（`7,040 + 4,096 = 11,136 MiB`，精确对应 `MEM_MAPPED rw_views = 11,136.5 MiB`）的 93,808 PSO 缓存索引强相关 |
| 6 | **引擎启动大块 `VirtualAlloc`** (`Game_HeapAlloc >=64K`) | **`433.8 MiB`** | `433.8 MiB` | `433.8 MiB` | 5 块常驻（最大单块 `401.2 MiB`） |
| 7 | **其它** (`EXE_RW_Data 73.1M + ThreadStacks 14.3M + OOM Ballast 128M + Unatt`) | **`294.5 MiB`** | `~310 MiB` | `~150 MiB` | 含 `safety.rs:179` 128 MiB 未触页 OOM 压舱（0 WS）；另 3D 中 Bink 电视/广告牌若活跃 1 路 MF 解码器（`audit_drive` / `1080p` 实测 `live=1 tracks=1`），`msmpeg2vdec.dll` 额外吃 **`~200–355 MiB`**（`pc_bink.rs:378-406`） |
| — | **CPU 后备私有提交合计** | **`17,680.5 MiB`** | **`18,593.9 MiB`** | **`~10,900 MiB`** | 叠加 `DXGI_Local_VRAM` (`11,023.9M`) = **`28,704.4 MiB`** 总提交 |
| — | **实测物理工作集 `WorkingSet`** | **`16,358.5 MiB`** | **`17,190.6 MiB`** | **`8,279–9,142 MiB`** | **超出 16 GiB RAM 目标线（`10.0–11.0 GiB`）约 `+5.5–6.5 GiB`** |

### 2.2 四项最关键的 RAM 根因发现

1. **R41 取消按需 PSO 导致“三杀”（RAM `+4.5–5.0 GiB` + VRAM `+1.3 GiB`）**：
   - 源码实锤：`runtime/native/src/pipeline.rs:1-23` 取消了 `NativePso` 按需延迟编译，改为在材料加载时同步实例化真实 COM `ID3D12PipelineState*` 并写入 RAGE，同时在后台预热 `51,239` 个 PSO（`GTA6_PSO_BG_PREWARM` 默认开）。
   - `COM_NATIVE_RELEASE_AUDIT` 实锤：进程退出前同时存活 **`74,209` 个独立 COM PSO 对象**，总引用计数 **`153,996`**（RAGE 持 `79,787` refs，`PSO_SLOTS` 持 `74,209` refs，`retire_rel = 0` 零驱逐）。而 `MEMORY_BUDGET.md` 实测 10 分钟跨三区实玩仅实际绑定 **`2,562` 个 PSO（仅占 `3.45%`！）**。
   - **纯原生无桥修法**：无需退回 COM 包装桥！通过 `pe_relinker` 改写 RAGE PSO 初始化与 `SetPipelineState` 绑定点，加载期仅在 RAGE 对象内保存 32 位 `blueprint_id`（0 COM 分配），首次真正绘制/派发绑定时才经 `ID3D12PipelineLibrary1::LoadPipeline` 实例化真实原生 `ID3D12PipelineState*` 写入对象，并加 **`4,096–8,192` 条目 LRU 上限**（同时按内存/显存容量关闭 51k 后台预热、清理膨胀的 11.1 GiB `.parc` 缓存）。

2. **`dxr_geom_sidecar.rs:186` 全量索引常驻 `392.0 MiB` 私有堆**：
   - 启动时把全部 7 个 `.g6rg` 文件的 `4,336,695` 条几何索引全部装进 `FxHashMap<(u32,u32,u32), DiskGeomRecord>`（`8,388,608` 桶 × `48 B` + `8 MiB` 控制字节 = **`392.0 MiB`**，在 `MEM_BREAKDOWN [7. Top Other Private VADs]` 直接可见 `0x234abba0000:392.0M`！）。
   - 改为将 `.g6rg` 磁盘已有的 `geom_index`（`40 B × 4.33M = 165.4 MiB`）排序后用只读 `MapViewOfFile` 二分查找，直接省 **`392.0 MiB` 私有提交（0 Commit）** 与 **`~360+ MiB` 物理工作集**。

3. **`vmem.rs:182-184` 暖缓存上限与释放速率失配**：
   - `VMEM_LAZY_CACHE_PAGES = 12288`（**`768 MiB`**，而 `vmem.rs:139,525` 注释仍写 `256 MiB`），后台回收线程 `lazy_decommit_worker` 每 `4 ms` 仅 decommit `16` 页（`1 MiB`，速率上限 `250 MiB/s`）。切区卸载大量资源时（Run 1），`warm_cache` 瞬间冲到 **`2,252.8 MiB`**，单独把进程推过 `30.4 GiB`（`92.9%` Job 告警线）！
   - 将上限降至 `2,048` 页（`128 MiB`）并在超限时按批量加速 decommit（如 `64–128` 页/步），稳态立省 `300–400 MiB`，切区峰值立省 **`1.8–2.1 GiB`**。

4. **RAGE 原生内置 Series S（`Lockhart`）低内存档位当前完全未启用**：
   - 反汇编 `game_scarlett_master.exe` 实锤：`XSystemGetDeviceType`（`0x055deb88`）在 PC 上返回 `1 (Pc)`，导致 `IsLockhart()`（`0x00075140`，全 EXE 共 **70 处调用**）恒为 `false`，全局落入 **Xbox Series X（13 GiB）档**。
   - **静态固定 CPU 分区表 `g_mem_memtype_size_table`（`0x06186250`，由 `0x01e1ced0` 选取、`0x01e1cf60` 提交）**：
     - Series X：`1,172 + 2,199 + 563 + 596 = 4,530 MiB`（+ `20 + 13 = 4,563 MiB`）
     - Series S：`1,162 + 1,277 + 194 + 258 = 2,891 MiB`（**原厂直接立省 `1,639 MiB` 固定 CPU 池！**）
   - **流送分页池总预算 `xmem_set_stream_budgets`（`0x02479690` → `[0x09c3e060]`）**：
     - Series X：**`6,236 MiB`**（主子预算 `[0x098d26e0] = 1,855 MiB`，次级 `246 / 200 / 64 / 64 MiB`）
     - Series S：**`3,977 MiB`**（**`-2,259 MiB` / `-36.2%`**；主子预算 `1,029 MiB` `-44.5%`，次级 `96 / 100 / 16 / 16 MiB`）
   - **离散显存额外潜力（`Pool1` 重复拷贝）**：`vmem.rs` 仅含 `vmem_commit_pages` / `vmem_flush_unmap_queue`，无物理页重映射搬运。当前 `NativeVmem_Pool1` 常驻的 `3,339–3,724 MiB` 中，绝大部分是已经拷进 `DEFAULT` VRAM（`CookedTex_VRAM 3.14 GiB` + `BufDefaultSlabs 1.1 GiB`）的 GPU 载荷。对确认纯 GPU 独占的 64 KiB 对齐 `.ttpf` 纹理页跨度，在异步上传 fence 完成后执行 `DiscardVirtualMemory` / `MEM_RESET`（或直通 Staging 绕过 `Pool1` 提交），可进一步释放 **`1.5–2.5 GiB`** 冗余 CPU 内存（需严格避开混存 `sys_seg` CPU 头的页）。

---

## 3. 显存（VRAM）全量拆账与浪费源清单

### 3.1 `DXGI_Local_VRAM` 全口径对比（1440p 城市 / 1440p 驾驶 / 1440p 切区 / 1080p）

| 显存类别（`vram_ledger`） | `city_walk` 1440p | `drive` 1440p | 切区卸载 1440p (Run 1) | `free-roam` 1080p | 实测利用率 / 核心浪费诊断 |
|---|---:|---:|---:|---:|---|
| **`tex_placed_heap`** (64M 纹理池) | `3,328.0 MiB`<br>*(live `3,021.5`)* | `3,392.0 MiB`<br>*(live `2,667.6`)* | **`3,840.0 MiB`**<br>*(live `2,388.0`, **空洞 `1,452.0M`!**)* | `3,264.0 MiB`<br>*(live `2,958.9`)* | 稳态浪费 `307–724M`，切区利用率跌至 **62.2%**；硬编码保底 `8×64M = 512M` (`tex_cooked.rs:614`) + `64M` 备胎；无 `4 KiB` 小纹理对齐；按 Series X 流送预算加载 |
| **`buf_slab`** (`DefaultSlabs` + `PlacedBuf`) | `2,112.0 MiB`<br>*(Def `1664`/used `1552` + Pl `448`)* | `1,984.0 MiB`<br>*(Def `1536`/used `1307` + Pl `448`)* | **`2,560.0 MiB`**<br>*(Def `1920`/used `818`, **空洞 `1,102M`!** + Pl `640`)* | `1,984.0 MiB`<br>*(Def `1536`/used `1340` + Pl `448`)* | ① **`dxr_geom_sidecar` 急迫全量上传**：占 `BufDefaultSlabs` 约 **`~650 MiB`（42–50%）**，但 **89–90% 几何体从未进过 BLAS**！② 切区利用率跌至 **42.6%**；③ 保底 `PlacedBuf 12×64M=768M` (`buffer.rs:931`) + `DefaultSlab 4×64M=256M` (`buffer.rs:1493`) + `64M` 备胎 |
| **`img_rt_ds_uav` + `img_default`** | `2,046.7 + 81.9`<br>= **`2,128.6 MiB`** | `2,050.9 + 89.9`<br>= **`2,140.8 MiB`** | `2,047.5 + 81.9`<br>= `2,129.4 MiB` | `1,606.3 + 81.4`<br>= **`1,687.7 MiB`** | ① `RG Pool #0`（`748.9M` @1440p → **`547.5M` @1080p**，省 `201.4M`）；② 非 RG 常驻 RT/DS/UAV（`1,297.8M` @1440p → **`1,058.8M` @1080p**，省 `239.0M`），含 **4K Legacy UI `63.8M`**（1080p 下额外在 RG 桶 2 顶高 `30.8M`，合计 **`78.6M`**）、固定阴影贴图 `294.2M`；③ `RelaxedFormatCasting` 最多附 19 格式可能阻断 DCC |
| **`unattributed_local_mb`** (未入账本地 VRAM) | **`1,664.4 MiB`** | **`1,657.6 MiB`** | **`1,663.6 MiB`** | **`1,630.2 MiB`** | 主体为 **`74,210` 个常驻 PSO 的 GPU Shader ISA 页**（`pipeline.rs` 0 处调用 `vram_ledger::track_pso`，致 `pso_live=2`），叠加未入账 `DYN_RTAS_UPLOAD_ARENA (16+M)`、`ResizeBuffers` SwapChain (`~42M`)、R-04 meta (`32M`) 等 |
| **`dxr_rtas`** (64M RTAS 池) | **`1,024.1 MiB`** | `768.1 MiB` | `1,088.1 MiB` | `448.1 MiB` | `dxr.rs:2309` 预算门控**错误扣减 `StaticBlasLru` 待命字节**（`366.8 MiB`），允许物理 RTAS 突破 `1024 + 384 = 1,408 MiB`；池保底 `4×64M = 256M` 永不释放 |
| **`tex_tile_heap`** (64M 稀疏瓦片池) | **`384.0 MiB`**<br>*(live `117.8`)* | `384.0 MiB`<br>*(live `179.3`)* | `320.0 MiB`<br>*(live `115.2`)* | `320.0 MiB`<br>*(live `146.4`)* | **利用率仅 `30.7%–46.7%`**！硬编码保底 **`12×64M = 768 MiB`**（`tex_cooked.rs:3136`）+ `64M` 备胎，且单 mip 全部瓦片强制单块连续分配 |
| **`buf_ded`** (独立缓冲 + `UPLOAD_SLABS`) | **`314.0 MiB`** | `263.9 MiB` | `308.0 MiB` | `263.9 MiB` | ① `UPLOAD_SLABS` (`GPU_UPLOAD` = 本地 ReBAR VRAM) `2×64M = 128M`（仅用 `77.2M`）永不回收；② 无 `DefaultUavSlab`，**`1,161` 个 256 B 小 UAV 缓冲各占 64 KiB = `72.6 MiB`（256 倍膨胀！）**；③ `buffer.rs:2221,3442` **`+4096` 防护字节 bug**把整 64 KiB 缓冲顶成 **128 KiB** |
| **其它** (`desc_heap 30.6M + tex_comm 16.4M + comp 7.5M`) | `54.5 MiB` | `54.5 MiB` | `54.5 MiB` | `51.5 MiB` | 描述符堆 100 万槽 (`30.5M`) 等 |
| **合计 `DXGI_Local_VRAM`** | **`11,023.9 MiB`** | **`10,644.9 MiB`** | **`11,851.3 MiB`** | **`9,649.3 MiB`** | **距离 8 GiB 卡预算（`~6.8–7.1 GiB`）差 `2.8–5.0 GiB`** |

### 3.2 四项最关键的 VRAM 浪费与架构盲点

1. **`.g6rg` 几何体 Sidecar 急迫全量上传（实测浪费 `~580–615 MiB` VRAM + `9.95 GiB/3min` 闲置 PCIe 拷搬）**：
   - 全盘 7 个 `.g6rg` 统计：`4,336,695` 条几何体，均包 `15,011.8 B`（`VB_float3 7,276 B + IB_norm 3,859 B + IB_swap 3,859 B`，**100% 携带双份 IB**）。
   - 真卡实际进世界几何体更大：`audit_city_walk_1440p_freeroam` 中 `dma_up sc` 均值 **`22.9 KiB`**（`drive` **`23.5 KiB`**），活跃 **`28,980–30,952` 条** → 占据 `BufDefaultSlabs` 约 **`~648–692 MiB`**（总用量的 **42%–50%**）。
   - 然而 `StaticBlasLru SUMMARY` 实测：`city_walk` 全程仅对 **`3,409`** 个静态几何体建过 BLAS（**`11.0%`**），`drive` 仅 **`2,725 / 28,353`（`9.6%`**）！也就是说 **~89%–90% 上传进 VRAM 的侧车 VB/IB 永远不会被 DXR 读取**。
   - **注意 R-04 约束**：`dxr.rs:2553-2637` 证实 `R-04 BlasGeomMeta` 在光线命中着色时需读活跃 BLAS 的 `sc.vb_float3_va` / `sc.ib_norm_va`，因此**进入 TLAS 的 BLAS 不可释放侧车**；正确做法是在 `grmGeometry::Place` 仅登记 16 字节 `(aid, entry_idx, geom_sys_off)` 元数据，**延迟到 `dxr.rs` 首次建 BLAS 时才按需解码上传（并在 BLAS 退出 `StaticBlasLru` 时同步释放）**——零画质损失，立省 **`~550–615 MiB` VRAM**，同时根除 1080p 3 分钟原地驻留时 `sidecar` 暴涨至 `52,273` 条 / 累计 `9.95 GiB` DMA 上传的异常流送消耗！

2. **74,210 常驻 PSO 的 GPU ISA 页（`unattributed_local_mb = 1,664 MiB`）**：
   - 取消急迫实例化、改为绑定期按需加载 + `4,096` LRU 后，可同步回收 **`~1,100–1,350 MiB` 本地显存**（`pipeline.rs` 亦应补齐 `vram_ledger::track_pso` 消除账本盲区）。

3. **分配器硬编码保底、备胎堆、碎片空洞与小 UAV 256× 膨胀**：
   - `tex_cooked.rs:614,3136` + `buffer.rs:931,1493` + `dxr.rs` 合计硬保底 **`2,560 MiB`**（`512 + 768 + 768 + 256 + 256`）外加 **`192 MiB`**（3×64M）常驻备胎堆永不归还给 WDDM；
   - `buffer.rs:2221,3442` 缺少 `DefaultUavSlab` 导致 256 B UAV 占 64 KiB（`city_walk` 实测 `72.6 MiB`），且 `+4096` 防护字节使 64 KiB 缓冲倍增为 128 KiB；
   - Run 1 跨区卸载时，三池内部空洞之和高达 **`2,820 MiB`**（`tex_placed 1,452M + buf_slab 1,102M + tex_tile 266M`）；
   - `retire.rs:19` `RETIRE_FRAME_LAG = 8` 帧（稀疏瓦片 10 帧、R-04 meta 16 帧）人为拉长新旧区资源交叠期。

4. **PC 侧完全未感知真实显存容量，`device.rs:203` 预算变量成“死字段”**：
   - `adapter.rs:152-174` 已读取 `DedicatedVideoMemory` 与 `DXGI_MEMORY_SEGMENT_GROUP_LOCAL.Budget`，`device.rs:203-210` 也计算了 `vram_limit_bytes`，但**全仓没有任何模块消费 `vram_limit_bytes`**！
   - 唯一响应 DXGI 预算的只有 `dxr.rs:2308-2467`（超预算时把 `RTAS_SOFT_CAP` 从 `1024M` 降到 `768M`），且因扣减了 `366.8M` standby 导致实际物理占用仍超 1 GiB。
   - **4K Legacy UI（`queue.rs:686-693`）** 在 `1080p` 下仍强开 `3840×2160` UI，实测非 RG 占 `63.8 MiB`（`2×3840×2160`），经 `rg_pool_0_dump.tsv` 精确区间打包仿真确认：在 1080p 下 7 张并发 4K UI 表面（`242.4 MiB`）将桶 2 从 `256.8 MiB` 顶高至 `287.6 MiB`（`+30.8 MiB`），**关闭后 1080p 净省 `78.6 MiB` VRAM**（1440p 因 3D 峰值 `427M > 242M`，仅省 `~38 MiB`）。

---

## 4. 定量优化瀑布图（零重复计费）

### 4.1 显存瀑布图：从 `11.02–11.85 GiB` 降至 `≤ 6.5 GiB`（目标：8 GiB 显卡可玩）

| 阶段 / 优化项 | 所属层级 | 类别（`AGENTS.md`） | 预计稳态 VRAM 收益 | 预计切区峰值额外收益 | 技术风险与依据 |
|---|---|---|---:|---:|---|
| **当前基线（1440p 城市 / 切区峰值）** | 基线 | — | **`11,024 MiB`** | **`11,851 MiB`** | RX 9070 实测 (`audit_city_walk_1440p*`) |
| **V1. 按需 Native PSO + `4,096` LRU（零 COM 包装）** | **Tier 1（0 画质损失）** | 原生后端 + EXE 改写 | **`-1,100 ~ -1,350 MiB`** | — | `74,210 → ~3,500` PSO，`unatt 1,664M` 大头消除 |
| **V2. `.g6rg` Sidecar 按需延迟上传（仅 BLAS 命中）** | **Tier 1（0 画质损失）** | 原生后端 | **`-520 ~ -600 MiB`** | `-150 MiB` | 实测 `89–90%` 侧车从未建 BLAS；保留 R-04 活跃命中 |
| **V3. 小 UAV Slab + 去 `+4096` bug + 降池保底/备胎 + `UploadSlab` 回收 + 4K 对齐 + `retire` 8→4 帧** | **Tier 1（0 画质损失）** | 原生后端 | **`-350 ~ -550 MiB`** | **`-800 ~ -1,400 MiB`** | 消除 `72.6M` 256B UAV 膨胀、`192M` 备胎及切区 `2.8 GiB` 碎片空洞 |
| **V4. 修复 `dxr.rs:2309` Standby 漏计 + 收紧待命池至 `128M`** | **Tier 1（0 画质损失）** | 原生后端 | **`-200 ~ -280 MiB`** | — | 修正 `live - standby` 双重放水 |
| **▶ Tier 1 小计（零画质损失，1440p 原生 1:1）** | — | — | **`~8,250 – 8,850 MiB`**<br>*(1080p: `~7,800 – 8,400M`)* | **`~8,600 – 9,200 MiB`** | **10–12 GiB 显卡可稳跑 1440p 原生；距 8 GiB 卡预算仍差 `~1.0–1.5 GiB`** |
| **V5. 1080p 输出 + 关闭 4K Legacy UI（可选 TAA2U `0.75×`）** | **Tier 2（可配画质档）** | 原生后端 | **`-530 MiB`**<br>*(开 TAA2U `0.75`: `-750M`)* | — | **真卡实测** `1440p→1080p` `-450M` + 仿真关 4K UI `-78.6M` |
| **V6. 按 DXGI VRAM 启用原版 Series S 流送预算 (`0x02479690`) + 纹理高分辨率 mip 档位（2K/4K 限级）** | **Tier 2（可配画质档）** | EXE 改写 + 原生后端 | **`-1,000 ~ -1,500 MiB`** | `-300 MiB` | 原版内置 `6,236 → 3,977 MiB`（`-36.2%`），`CookedTex` `3.14 GiB` 降约 `~1.1 GiB` + 网格流送降 `~0.2–0.35 GiB` |
| **V7. 8 GB 显卡 RTAS 档位（软上限 `448–512M` + `StaticBlasLru 0–64M` + `CSettings.bvhQuality=1`）** | **Tier 2（可配画质档）** | 原生后端 + EXE/配置 | **`-350 ~ -500 MiB`** | — | 对齐 Series S 原生 `0x0325e7d0` (`250M` Xbox 池) + `0xdeadbeef` 预设；若提供 RT 关闭档可再降 `~350–450M` |
| **▶ 最终目标（Tier 1 + Tier 2，1080p 中高画质 + RT 开）** | **8 GiB 目标** | 纯原生无桥 | **`~5,900 – 6,600 MiB`**<br>**(`5.8 – 6.4 GiB`)** | **`≤ 7,000 MiB`**<br>**(`≤ 6.84 GiB`)** | **✅ 稳定落在 8 GiB 显卡真实 DXGI 预算（`6.8–7.1 GiB`）以内** |

### 4.2 内存瀑布图：从 `16.36–17.19 GiB` 降至 `≤ 9.0 GiB`（目标：16 GiB 内存可玩）

| 阶段 / 优化项 | 所属层级 | 类别（`AGENTS.md`） | 预计物理 `WorkingSet` 收益 | 预计总 `PrivateUsage` 收益 | 证据与说明 |
|---|---|---|---:|---:|---|
| **当前基线（1440p 城市稳态 / 切区峰值）** | 基线 | — | **`16,359 MiB`** *(pk `17,191`)* | **`28,704 MiB`** *(pk `30,445`)* | CPU 后备提交 `17,681M` + 本地显存提交 `11,024M` |
| **R1. 按需 Native PSO + `4,096` LRU（与 V1 同步）** | **Tier 1A（0 画质损失）** | 原生后端 + EXE 改写 | **`-2,800 ~ -3,200 MiB`** | **`-3,900 ~ -4,550 MiB`** *(含 V1 VRAM)* | `12-08 Run #36` 历史实证 `DefaultHeap 4,350→1,191M` |
| **R2. 消除 `SecondaryHeaps` AMD `DxcCache` `.parc` 膨胀** | **Tier 1A（0 画质损失）** | 原生后端 | **`-1,100 ~ -1,400 MiB`** | **`-1,100 ~ -1,400 MiB`** | 恢复至 `12-08` 实测水位（`1,774 → 271–358M`） |
| **R3. `.g6rg` 索引由 `FxHashMap` 改为只读 `MapViewOfFile`** | **Tier 1A（0 画质损失）** | 原生后端 | **`-360 ~ -380 MiB`** | **`-392 MiB`** | 消除实测 VAD `0x234abba0000:392.0M` |
| **R4. `vmem.rs` 暖缓存 `768→128 MiB` + 加速后台 `MEM_DECOMMIT`** | **Tier 1A（0 画质损失）** | 原生后端 | **`-300 ~ -400 MiB`**<br>*(切区峰 **`-1,800 ~ -2,100M`**)* | **`-300 ~ -400 MiB`**<br>*(切区峰 `-2,000M`)* | 修复 Run 1 `warm_cache=2,252.8M` 失控尖峰 |
| **R5. 收敛 `DXGI_NonLocal`（CommandAllocator 定期重建 + Staging/Recycle 缩池 + Bink 闲置速收）** | **Tier 1A（0 画质损失）** | 原生后端 + 平台服务 | **`-400 ~ -800 MiB`** | **`-400 ~ -800 MiB`** | 收敛 `2,097M` NonLocal 及 `200–355M/路` MF 解码器 |
| **▶ Tier 1A 小计（零画质损失，1440p Series X 档）** | — | — | **`~10,200 – 11,200 MiB`**<br>**(`10.0 – 10.9 GiB`)** | **`~20,500 – 22,000 MiB`** | **已回归 `12-08` 区间，16 GiB 内存达到临界可玩线** |
| **R6. 离散显存 `Pool1` 纯 GPU `.ttpf` 纹理页上传后 `MEM_RESET`/`Discard`** | **Tier 1B（高收益架构）** | 原生后端 | **`-1,500 ~ -2,500 MiB`** | **`-1,500 ~ -2,500 MiB`** *(若 `DECOMMIT`)* | 消除离散 PC 独有的 `Pool1` 与 VRAM 双份像素冗余；需严格按页隔离 `sys_seg` |
| **R7. 启用原版 Series S 固定 CPU 分区池 (`0x06186250`: `4,530→2,891M`)** | **Tier 2（16 GB 档位）** | EXE 改写 | **`-1,000 ~ -1,300 MiB`** | **`-1,639 MiB`** | 原版 EXE 内置，直接按系统 RAM `<= 16 GiB` 选择 Series S 行 |
| **R8. 启用原版 Series S 流送预算 (`0x02479690`, 与 V6 联动)** | **Tier 2（16 GB/8 GB 联动）** | EXE 改写 | **`-1,100 ~ -1,300 MiB`** *(未做 R6 时)* | **`-1,100 ~ -1,300 MiB`** | 与 V6 同一开关，双端同时减负 |
| **▶ 最终目标（Tier 1A + R7 + R8，不依赖 R6 已达标！）** | **16 GiB 目标** | 纯原生无桥 | **`~7,600 – 8,800 MiB`**<br>**(`7.4 – 8.6 GiB`)** | **`~14,800 – 16,500 MiB`** *(含 6.2G VRAM)* | **✅ 16 GiB 物理内存留出 `6–8 GiB` 余量，零页面文件抖动** |

*(注：若同时实施 R6，即使保持 Series X 全量流送纹理不降画质，16 GiB 内存也同样宽裕。)*

---

## 5. 分阶段落地路线图（按投入产出比排序）

建议按以下 4 个可独立验证、可独立提交（按 `AGENTS.md §5` 打回滚 tag）的里程碑推进：

1. **Phase 1（最快止血，1–2 轮，0 画质损失，立省 `~1.5 GiB` VRAM + `~1.0–2.5 GiB` 峰值 RAM）**：
   - `.g6rg` 改为只读 `MapViewOfFile` 二分索引（`-392 MiB` RAM）+ 按需 BLAS 延迟上传（`-550~600 MiB` VRAM，根除闲置 `9.95 GiB` DMA 拷搬）；
   - `vmem.rs` 暖缓存上限 `768→128 MiB` + 加速后台 `MEM_DECOMMIT`（稳态 `-350 MiB`，切区峰值 `-2.0 GiB` RAM）；
   - `buffer.rs` 新增 `DefaultUavSlab`、删 `+4096` bug、`UPLOAD_SLABS` 空块回收；降低三池保底堆数（`8/12/12/4 → 2/2/2/2`）并在低显存关 3×64M 备胎堆；`retire.rs` 延迟 `8→4` 帧；
   - 修复 `dxr.rs:2309` `budget_ok` 不再扣减 `standby`；`pipeline.rs` 接入 `vram_ledger::track_pso` 并补齐 `dxr`/staging/allocator 的 NonLocal 入账，把账本盲区降到 `< 200 MiB`。

2. **Phase 2（核心决胜项，解决最大回退，0 画质损失，立省 `~4.0–4.6 GiB` RAM + `~1.1–1.35 GiB` VRAM）**：
   - 通过 `pe_relinker` 改写 RAGE PSO 初始化与绑定点，实现**纯原生无 COM 包装的按需 PSO 实例化 + `4,096` LRU**；
   - 根据系统物理内存/显存自动关闭 51k 后台预热，消除 `DefaultHeap`（`-3.0 GiB`）与 `SecondaryHeaps` AMD `.parc`（`-1.25 GiB`）双膨胀。

3. **Phase 3（PC 硬件自适应档位，解锁 8 GiB VRAM + 16 GiB RAM 达标，纯引擎原生无桥）**：
   - 激活 `device.rs:203` 闲置的 `vram_limit_bytes` 与宿主机 `GlobalMemoryStatusEx().ullTotalPhys`，建立 3 档原生硬件配置（`High >= 12G VRAM & >= 24G RAM`、`Medium 8–10G VRAM / 16G RAM`、`Low <= 8G VRAM`）；
   - 在 `<= 16 GiB RAM` 时于启动期选择原版 `0x06186250` Series S 固定 CPU 池（`-1.64 GiB`）；
   - 在 `<= 8 GiB VRAM` 时于 `0x02479690` 选择 Series S 流送预算（`3,977 MiB`）+ 纹理高分辨率 mip 限级、`queue.rs` 关闭非 4K 输出下的 4K Legacy UI（`-79 MiB` @1080p）、`dxr.rs` 启用 `448–512 MiB` RTAS 软上限与 `0–64 MiB` `StaticBlasLru` + `CSettings` 对应预设（并暴露给玩家画质设置菜单，包括 `TAA2U/FSR` 渲染比例与 RT 质量档）。

4. **Phase 4（离散显存架构进阶，可选）**：
   - 在严格验证页面归属与稀疏升级安全后，对 `Pool1` 纯 GPU `.ttpf` 纹理页实施上传后 `DiscardVirtualMemory` / `MEM_RESET` 回收（可再释放 `1.5–2.5 GiB` CPU 内存），并增加 4 KiB 小纹理子分配与池碎片整理，彻底消除跨区长跑碎片膨胀。

---

## 6. 原始证据与复现路径

- 审计跑测目录：`<repo>\build\runs\mem_audit_20261221\`
  - `audit_city_walk_1440p_freeroam\`（`gta6_native.log`、`vram_ledger.tsv`、`vram_top_groups.tsv`、`vram_top_items.tsv`、`rg_pool_0_dump.tsv`、`hidden_desktop.log`）
  - `audit_drive_1440p\`（同上）
  - `audit_city_walk_1440p\`（切区卸载压测，同上）
  - `audit_city_walk_1080p\`（1080p 对照，同上）
  - `audit_city_walk_1440p_diagoff\`（纯 `Diag-OFF` 1440p 164.5s 稳态对照：`gta6_native.log`、`hidden_desktop.log`、`healthcheck_{pre,post}.txt`）
- 关键源码审计点：
  - `runtime/native/src/pipeline.rs:1-23`（同步常驻 74,210 PSO）
  - `runtime/native/src/dxr_geom_sidecar.rs:186, 593-748`（`392 MiB` `FxHashMap` + 急迫全量上传）
  - `runtime/native/src/vmem.rs:182-184, 549-620`（`768 MiB` 暖缓存 + `1 MiB/4ms` 慢释放）
  - `runtime/native/src/tex_cooked.rs:614, 1456, 2970, 3136`（`512 + 768 MiB` 保底 + 备胎堆 + 64 KiB 粒度）
  - `runtime/native/src/buffer.rs:550, 931, 972, 1493, 2221, 3442`（`768 + 256 MiB` 保底 + `UploadSlab` 不释放 + 无 UAV Slab + `+4096` bug）
  - `runtime/native/src/dxr.rs:85-86, 2308-2332, 2553-2637, 2731-2950`（`standby` 扣减 bug + R-04 依赖 + Pool A/B 未入账）
  - `runtime/native/src/device.rs:203-210, 272-291`（`vram_limit_bytes` 零消费方）
  - `runtime/native/src/queue.rs:658-708`（4K Legacy UI 强开 + 未调画质/流送字段）
  - `runtime/native/src/retire.rs:19`（`RETIRE_FRAME_LAG = 8`）
  - `runtime/platform/src/pc_bink.rs:309-406`（`200–355 MiB/路` MF 解码器）
- 原版只读 Xbox EXE（`<xbox-1.0.2.1-original-dir>\game_scarlett_master.exe` v1.0.2.1）反汇编 RVA：
  - `0x055deb88`（`XSystemGetDeviceType`）、`0x00075140`（`IsLockhart`，70 处调用）、`0x0501ad20`（`GetDeviceType`）
  - `0x01e1ced0` → `0x06186250`（`g_mem_memtype_size_table`：SX `4,530M` vs SS `2,891M`）
  - `0x02479690` → `[0x09c3e060]`（`xmem_set_stream_budgets`：SX `6,236M` vs SS `3,977M`）
  - `0x01d488a0`（RG 别名池：SX `710M` vs SS `297M`）、`0x0325e7d0`（RTAS 池目标：SX `500M` vs SS `250M`）、`0x05b56bc0`（`CSettings` 预设 `0xbeefbabe` vs `0xdeadbeef`）

---

## 7. 2026-12-23 实测更新：零画质降级纯原生释放/加载机制落地与 8 GB 显存诚实缺口

> **策略红线修订（2026-12-23）**：本阶段明确**禁用 §4/§5 中任何 Tier 2 / Xbox Series S（XSS）降质、降流送预算、降 mip 档位、降 RTAS 软上限或降分辨率方案**。在完全保持 `2560×1440` 1:1 原生 Series X 最高画质 + 光追开启的前提下，本轮仅靠纯原生释放/粒度/驱逐优化（详证见 [`MEM_TIER1_IMPL.md`](MEM_TIER1_IMPL.md) §10）已将显存与内存水位推进到以下实测值（RX 9070，证据目录 `build/runs/r_mem_release_opt/`）：

| 路线 / 压测（1440p 1:1 最高画质 RT ON） | `8edd3ad` 基线 `DXGI Local` | 本轮改后 `DXGI Local` | 净降幅 | 本轮改后 `WorkingSet` / `Commit` | 与 8 GB 卡真实可用预算（`~6.8–7.1 GiB`）的诚实关系 |
|---|---:|---:|---:|---:|---|
| `newgame`（开场 3D 过场） | `7.59 GiB` (`R69`) | **`6.70 GiB` (`6,862M` 峰)** | `-0.89 GiB` | `8.05 / 17.71 GiB` | ✅ 已落在 7.1 GiB 以内 |
| `r18_veg_walk`（高密植被） | `8.68 GiB` (`R69`) | **`6.96 GiB` (`7,127M` 峰)** | **`-1.72 GiB`** | `7.82 / 17.55 GiB` | ✅ 已落在 ~7.0 GiB 边界 |
| `r18_drive`（跨海高速驾驶） | `8.94 GiB` (`0.0.2`) | **`7.14 GiB` (`7,314M` 峰)** | **`-1.80 GiB`** | `8.37 / 18.37 GiB` | ⚠ 紧贴上限（超 ~0.1–0.3 GiB） |
| `r18_city_walk`（市中心高密） | `9.35 GiB` (`[B1]`) | **`7.64–7.70 GiB` (`7,827–7,885M`)** | **`-1.70 GiB`** | `9.18–9.31 / 19.74–19.93 GiB` | ⚠ 仍有 **`~0.6–0.8 GiB`** 缺口 |
| `zone_unload` 35s（8 GB 压力 `7168M`） | `10.65 GiB` (`[B2]`) | **`8.40 GiB` (`8,597M` 末 / `9,001M` 峰)** | **`-2.25 GiB`** | `8.18 / 19.44 GiB` | ⚠ 仍有 **`~1.4–1.8 GiB`** 缺口 |
| 10 分钟 7 站连续跨区（`[A3]`） | `11.83 GiB` (`[B3]` 峰) | **`10.26 GiB` 峰 → `10.04 GiB` 末** | **`-1.57 / -1.78 GiB`** | `10.41 / 23.31 GiB` | ⚠ 长时多区切换仍有 **`~3.0 GiB`** 碎片与活集缺口 |

- **16 GiB RAM 结论（零降质已充裕达标）**：自由漫游 3D 稳态物理工作集已压至 **`7.82–9.31 GiB`**（`zone_unload` 8 GB 压力下 `8.18 GiB`、10 分钟 7 站跨区末态 `10.41 GiB`），较早期基线（`16.36–17.19 GiB`）累计下降 **`6.8–8.5 GiB`**，在 16 GiB 内存 PC 上已具备 `5–7 GiB` 真实余量。
- **8 GiB VRAM 诚实缺口归因（1440p 1:1 最高画质 RT ON，零降质）**：
  1. 在不降画质、不改 Series X 流送预算的前提下，市中心高密稳态（`7.70 GiB`）与多区反复卸载后（`8.40 GiB`）仍距 8 GB 卡可用预算（`~6.8–7.1 GiB`）差 **`~0.6–1.4 GiB`**；
  2. `[A4]` 35s 停驻末态拆账显示残余缺口由三块物理硬底座构成：① D3D12 非迁移式 Placed 堆在多区交叠释放后的内部空洞（`Placed16M 2,208M` 仅 `1,073M` 活、`DefaultSlab16M 1,504M` 仅 `644M` 活，合计仍有 **`~1,995 MiB`** 不可直接搬迁的已分配碎片空洞）；② `ImgRT_DS_UAV = 1,427 MiB`（1440p 全渲染目标+阴影+GI 探针）与 `BufDefaultDed = 524 MiB`；③ RAGE 自身按 Series X 档位驻留的活跃几何/纹理工作集。
  3. 后续若继续在不降画质前提下压缩这 `~0.6–1.4 GiB`，纯原生工程方向为 **D3D12 在线纹理/缓冲堆拷贝重整（GPU `CopyResource` + 描述符重绑以合并碎片空洞）** 与 **8 GB 物理卡在 `1080p` 分辨率实机回传 F9 `mem_ledger.txt` 复测**（`1440p → 1080p` 仅靠正常分辨率渲染目标缩减即自然再省 `~450–500 MiB`）。
