# 平均帧与 1% low 专项冲刺：GPU 空等 / `ActivateRays` DAG 塌缩 / Mesh Shader 审计 / BLAS 观测 / 流送预算与核心隔离 / 多帧在途取证

> **日期**：2026-12-25  
> **仓库与基线**：`<repo>`（分支 `master`，回滚 tag **`pre-perf-sprint` = `e8bea05`**、**`pre-perf-exe-rewrites` = `ad9fa18`**；保留提交链 **`d7f3f26` → `78f0adf` → `ad9fa18` → `7b4eff7`**）  
> **静态复盘输入**：[`PERF_BOTTLENECK_STATIC_20261224.md`](PERF_BOTTLENECK_STATIC_20261224.md)  
> **架构红线**：纯 Windows / D3D12 原生，**0 新增运行时翻译/模拟桥**（`bridge_guard` 桥特征标记维持 **`5`** [`DepthUavBlitter: 5`]）、**0 厂商运行时渲染分支**、**0 画质/分辨率/RT/XSS 降级**、**不锁帧/不开 VSync**、**不放宽看门狗**、**未推 GitHub、未发版**。  
> **原始证据目录**：`<repo>\build\runs\20261225_perf_sprint_*`（终态双卡：`20261225_perf_sprint_final_rx9070\`、`20261225_perf_sprint_final_nv4060ti\`）

---

## 1. 第一步先测量：诊断一趟结论（提交 `d7f3f26`，类别：诊断，默认关闭）

在动手改渲染/着色器/EXE 前，先在 `d7f3f26` 落地两项默认关闭的精确探针（仅 `GTA6_PROFILE=1` / `GTA6_DIAG_GPU_AUDIT=1` 启用）：① `ID3D12CommandQueue::GetClockCalibration` 对齐 CPU 提交时间戳与 GPU 执行时间戳；② 剔除全零头误报后的精确 1:1 非零纹理「退役→重建」时间间隔直方图。

### 1.1 GPU 帧内空等拆解（回答：1.5 ms GPU 空等究竟是「等 CPU 提交」还是「等跨队列 Fence / 驱动调度」？）

在 RX 9070 `2560×1440` 1:1 `city_1209_diag1`（`n=1,809` 帧，61 次 `GetClockCalibration`，`384,127` 条 CL，`sub→gpu lead min=2.917 ms, avg=15.298 ms, neg>0.1ms=0`）与终态 `city_1209_final_prof` / `drive_real_final_prof` 上得到明确结论：

| 指标（`[3F-4]` 时钟对齐拆解） | `city_1209_diag1` (`d7f3f26`) | `city_1209_final_prof` (`7b4eff7`) | `drive_real_final_prof` (`7b4eff7`) | 结论 |
|---|---:|---:|---:|---|
| 帧内 Q_DIR `cpu_late`（等 CPU 晚提交） | **`0.071 ms/f`** | **`0.010 ms/f`** | **`0.000 ms/f`** | 稳态平均帧 **几乎不等 CPU 提交**（CPU 领先 GPU `11.6–21.7 ms`） |
| 帧内 Q_DIR `post_sub`（已提交，等 Fence/WDDM/调度） | **`1.991 ms/f`** | **`2.306 ms/f`** | **`1.573 ms/f`** | **96%–100% 的常规帧内空洞发生在提交之后** |
| 其中 `Diff-batch RAGE cross-Q WAIT` | `0.799 ms/f` (`10.0/f`, `Q_COMP busy=0.431`) | **`0.504 ms/f`** (`9.1/f`, `comp=0.226`) | **`0.374 ms/f`** (`11.7/f`, `comp=0.093`) | Step 3 省略已完成 GPU Wait 后显著收敛 |
| 其中 `Diff-batch upload_epoch WAIT` | `0.012 ms/f` (`1.0/f`) | **`0.000 ms/f` (`0.0/f`)** | **`0.000 ms/f` (`0.0/f`)** | 冗余等待归零 |
| 帧间空洞 `Inter-frame gap` | `0.274 ms/f` (`cpu_late=0.123`) | **`0.120 ms/f`** (`cpu_late=0.000`) | **`0.102 ms/f`** (`cpu_late=0.000`) | — |
| 尾帧尖峰（例：`diag1 Frame #26499` / `final Frame #27910`） | `GAP#03 = 43.756 ms` (`cpu_late=40.583 ms`) | `GAP#02 = 23.154 ms` (`cpu_late=10.927 ms`) | — | **1% low 尖峰才是 CPU 晚提交断粮**（`max_inflight=1` 无缓冲余量） |

> 注：`drive_diag1` 曾误用默认存档导致回放中途切回菜单（`n=5,861` 含菜单帧），不作 3D 稳态基线；真实 3D 驾驶时钟拆解统一以 `xgamesave_backup_20261219_2148` 上的 `drive_real_final_prof`（`n=1,546` 帧）为准。

### 1.2 纹理「退役→重建」精确 1:1 非零验证与间隔分布

| 场景（30 s 稳态） | `win_created`（非零） | `legacy256` 命中 | **精确 1:1 非零重建** | `same_va` 占比 | 间隔中位数 `p50` | `p25 / p75 / p90` | 物理性质判定 |
|---|---:|---:|---:|---:|---:|---|---|
| RX 9070 `city_1209_diag1` | 45,961 | 23,838（含 16 全零误报） | **9,307**（`1,100.64 MiB`） | `6,099`（65.5%） | **`0.240 s`** | `0.102 / 5.838 / 9.665 s` | 高频短周期同 VA 复用为主（`<0.5s` 占 `5,257/9,307 = 56.5%`） |
| RX 9070 `city_1209_final_prof` | 13,800 | 9,737（`0` 全零） | **2,977**（`759.13 MiB`） | `1,265`（42.5%） | **`3.213 s`** | `0.792 / 10.834 / 21.280 s` | `legacy256` 高估 ~3.3× |
| RX 9070 `drive_real_final_prof` | 39,086 | 38,277（`0` 全零） | **24,219**（`1,383.11 MiB`） | **`21,970`（90.7%）** | **`0.120 s`** | `0.116 / 0.162 / 3.143 s` | **90.7% 为同 VA 槽 `~120 ms` 周期复写/重建，非 6.2 GiB 池耗尽** |
| RTX 4060 Ti `city_prof` | 11,568 | 8,204 | **2,507**（`724.34 MiB`） | `1,118`（44.6%） | `6.221 s` | `1.660 / 18.537 / 28.311 s` | 同上 |
| RTX 4060 Ti `drive_prof` | 16,551 | 15,804 | **7,201**（`771.63 MiB`） | `5,861`（81.4%） | `0.384 s` | `0.284 / 1.967 / 10.868 s` | 同上 |

---

## 2. 第二步：离线着色器编译器与 RGA `gfx1201` 实测（方向 C 审计 & 方向 E 落地）

### 2.1 方向 C：Mesh Shader 输出 LDS 瘦身 — RGA `gfx1201` 现态审计（已由 OPT4 解决）

静态复盘引用的“GBuffer MS LDS 22–26 KB、占用率 12.5–15.6%”出自早期 `SHADER_XLAT_COST.md`（OPT4 `c76541a` 之前）。本轮在当前代码上用 RGA `gfx1201` 实测 3 组最热 GBuffer/DepthPrepass MS×PS 管线（证据：`scratch/rga_base/ms_*`）：

| 热点 MS×PS 管线 | 历史旧值（OPT4 前） | **当前 RGA `gfx1201` `USED_LDS_BYTES`** | `USED_VGPRs` | `USED_SGPRs` | `SCRATCH` | `ISA_SIZE` |
|---|---|---:|---:|---:|---:|---:|
| `ms_21e46480_d564`（GBuffer 6RTV） | 22–26 KB | **`1,024 B`**（`ds=3`） | 77 | 80 | `0 B` | 8,996 B |
| `ms_5aea3935_da2a`（GBuffer 3RTV） | 22–26 KB（12.5% occ） | **`1,024 B`**（`ds=3`） | 145 | 100 | `0 B` | 13,832 B |
| `ms_8c8b3a63_2895`（GBuffer/Depth） | 22–26 KB | **`1,024 B`**（`ds=3`） | 71 | 88 | `0 B` | 8,232 B |

**审计结论**：OPT4（`c76541a` 动态 `setMeshOutputCounts` + 消除入口 prologue `emitIndices`）已将热点 Mesh Shader 的 `USED_LDS_BYTES` 从 22–26 KB 降至 **`1,024 B`**，且 `amdxc64` 链接期已按 PSO 自动死代码消除 PS 未读取的输出。继续做 MS×PS 静态特化会产生无收益的着色器膨胀，因此方向 C 按实测证据关闭，避免无谓改动。

### 2.2 方向 E：`CS_ScreenProbes_ActivateRays` 通用自验证决策 DAG 塌缩（提交 `78f0adf`，类别：离线着色器 / 离线转换）

- **根因定位**：`indirect_diffuse_lighting:CS_ScreenProbes_ActivateRays`（`521283e5...`）内含一个 32..2048 块规模的无环纯读早退 OR 决策 DAG，经控制流展开后生成 ~8.5 万条冗余路径指令与 `20,835` 次 `v_readfirstlane`，导致 RDNA4 后端寄存器分配器彻底爆掉（`VGPR = 256`、`SCRATCH = 1,952 B`、单支编译耗 `56.79 s`）。
- **通用离线实现（零哈希特判、零厂商分支）**：
  - 新增 [`tools/shader_compiler/gfx10_dxil/src/emit/bitcode/dag_collapse.rs`](tools/shader_compiler/gfx10_dxil/src/emit/bitcode/dag_collapse.rs)，接入 `opt.rs`（`localize_heap_handles` 之前）：对 32..=2048 块无环纯读早退 OR 决策 DAG 执行 32 位多项式地址规范化、外部句柄规范化与 `nonUniform` 保守并集，并通过 **$0..2^M$ 穷举真值表 + 单 cube 守卫等价证明** 后重写为结构化线性守卫加载链；附合成塌缩与非 cube XOR 拒绝单测。
  - 双波全量 `25,905/25,905` 重编译并通过 `dxil.dll` 校验（**0 错**）；`pak diff` 审计确认 Wave64 与 Wave32 全包均**仅 `CS_ScreenProbes_ActivateRays` 1 支变化**（`-58,804 B` / `-58,808 B`），同步烘焙 `shaders.rpf` / `shaders.w32.rpf` 与 `pc_rpf9_signatures.tsv`。
- **RGA `gfx1201` 与 RX 9070 真卡 A/B 实测**：

| 指标（`CS_ScreenProbes_ActivateRays`） | 改前（`e8bea05` / `d7f3f26`） | 改后（`78f0adf`） | 变化 |
|---|---:|---:|---|
| RGA `gfx1201` `USED_VGPRs`（占用率） | `256`（`31.2%`） | **`60`（`100%`）** | **`-76.6%` / 占用率 3.2×** |
| RGA `gfx1201` `SCRATCH_MEM` | `1,952 B` | **`0 B`** | **`-100%`（零溢出）** |
| RGA `gfx1201` `ISA_SIZE` | `444,596 B` | **`40,392 B`** | **`-90.9%`（11.0× 缩减）** |
| RGA `gfx1201` 指令数 / `v_readfirstlane` | `85,601` / `20,835` | **`5,827` / `259`** | **`-93.2%` / `-98.8%`** |
| RGA 编译耗时（驱动实测） | `56.79 s` | **`1.09 s`（驱动 `0.308 s`）** | **`52×`（驱动 `184×`）** |
| **RX 9070 GPU 耗时（`city_1209`）** | **`0.624 ms/f`**（全 CS 第 1 / 总第 4） | **`0.049 ms/f`**（总第 58–59） | **`-92.1%`（12.7× 提速）** |
| **RX 9070 GPU 耗时（`drive_real`）** | **`0.659 ms/f`**（`6394175`） | **`0.050 ms/f`**（总第 64） | **`-92.4%`（13.2× 提速）** |
| RX 9070 `city_1209` 纯净帧耗时（`step2_clean`） | `18.47 ms`（`e8bea05`） | **`16.29 ms (61.37 fps)`** | **`-2.18 ms (+7.24 fps)`** |

---

## 3. 第三步：原生后端（方向 A 同步精简 & 方向 D BLAS 观测修正，提交 `ad9fa18`，tag `pre-perf-exe-rewrites`）

- **保留改动（类别：原生后端 / 诊断）**：
  1. **`queue.rs::can_elide_completed_wait(done, val, debug_layer)`**：在 `queue_exec_rage` 的 `buf`/`tex`/`dtex` 依赖等待与 `queue_sync_node_rage` 的 `NODE_TYPE_NATIVE_WAIT` 上，若目标 GPU Fence 已推进至 `>= val` 且未开 Debug Layer，直接跳过冗余 `ID3D12CommandQueue::Wait` 数据包（保留默认关闭开关 `GTA6_DIAG_NO_WAIT_ELIDE=1` 供 A/B 对照）。30 s 实测省略 **`33,013–34,162` 次** 冗余 GPU Wait（RTX 4060 Ti 亦省略 `15,809–17,722` 次），`RAGE cross-Q WAIT` 从 `0.799 → 0.504 ms/f`（`drive 0.374 ms/f`），`upload_epoch WAIT` 从 `0.012 → 0.000 ms/f`。
  2. **`profile.rs` + `cmdlist.rs` `PROF=1` RTAS 按批合并时间戳（方向 D 根因澄清）**：原有 `PROF=1` 在每条 `BuildRaytracingAccelerationStructure` 前后各插一次 GPU 时间戳查询（每帧 50+ 次强制管线排空），使 `PROF=1` 误报 `DynBLAS PERFORM_UPDATE = 1.725–1.908 ms/f`、`Q_COMP_union = 3.43–4.05 ms/f`。改为按批首尾（`pass_ts_before_rtas` / `pass_ts_on_barrier_if_rtas`）后，`DynBLAS PERFORM_UPDATE` 真实 GPU 耗时落回 **`0.197–0.253 ms/f`（`city`）/ `0.269 ms/f`（`drive`）**，`Q_COMP_union` 落回 **`1.67–1.78 ms/f`（`city`）/ `2.46 ms/f`（`drive`）**，且 `74%–78%` 与 `Q_DIR` 重叠——证实 AMD 并不存在 `1.7 ms` 串行动态 BLAS 瓶颈。
  3. **`buffer.rs` / `dxr.rs` / `diag_gpu_audit.rs`**：补充 READBACK 缓冲分配失败、compaction 空读回日志及 `[3G]` 已省略 Wait 计数。
- **A/B 证伪并回撤**：跨 slice 合并 `Q_DIRECT_0` `ExecuteCommandLists`（`PendingDirectBatch`）在 RDNA4 驱动上触发 `DXGI_ERROR_INVALID_CALL (0x887a0001)`，已当场撤除，保留原生每 slice 提交边界。

---

## 4. 第四步：平台服务与 EXE 改写实验（方向 B1/B2、F1/F2；仅保留纯原生 F2，提交 `7b4eff7`）

### 4.1 保留提交（`7b4eff7`，类别：平台服务，0 EXE 补丁）— 方向 F2：物理核心 0 隔离

- **改动**：[`runtime/platform/src/pc_audio.rs`](runtime/platform/src/pc_audio.rs) `clamp_affinity_mask_impl` 在 `>=8` 逻辑线程 PC CPU 上，对 RAGE 多核工作池掩码同时排除音频 `TIME_CRITICAL` 专属核（`0x2000`）与主线程物理核心 0 的 SMT 兄弟核对（`0x0003`）（16T 9800X3D 上掩码为 `0xdffc` = 13T，保留显式 `0x0003` 与单核绑定不变；4..7T 仍仅排除音频核）。
- **RX 9070 A/B 实测（`20261225_perf_sprint_step4b_core0only` vs `step3_final`）**：
  - `city_1209`：`17.33 → 16.37 ms (57.69 → 61.08 fps)`，1% low `25.74 → 25.57 ms`；
  - `drive_real`：`18.11 → 18.25 ms`，1% low `25.87 → 25.35 ms`，`>33.3 ms: 1 → 0`，`max: 36.73 → 32.83 ms`。

### 4.2 A/B 证伪并干净回撤/跳过项（不提交负收益代码）

| 实验方向 | 改动内容与证据目录 | A/B 实测结果 | 证伪根因与处置 |
|---|---|---|---|
| **B1. EXE 流送预算放大**（`0x02479690`） | `cat[0] 1855→4608 MiB`、`pool_budget 6236→8192 MiB`（`32 GiB` 预留），`20261225_perf_sprint_step4a_b1/` | `exact_1to1_nonzero_reloaded` **未降反升**（`2,388 → 2,765`）；DXGI VRAM 不变（`7.92 GiB`）；`drive_real` 均值 `18.11 → 18.32 ms`、1% low `25.87 → 26.79 ms`、`>33.3: 1 → 2` | RAGE 活跃占用（`cooked 1.7–1.8 GiB`, `live_vm 3.2–3.8 GiB`）从未触碰 Xbox 6.2 GiB 上限；实测 `drive` 重建中 90.7% 为同 VA `0.120 s` 周期复写。**已干净回撤。** |
| **B2. RT 线性纹理异步暂存** | 查 `PROF=1` RT 耗时与最慢帧栈 | RT `new_tex` 均值仅 `0.173–0.264 ms/f`，最慢 Top-2 帧为 `0.00 ms` | 非 1% low 尾帧主因。**跳过不改。** |
| **F1. EXE 任务线程 30 µs Dekker 自旋**（`0x0221c3b9`/`0x04da4240`） | `pc_task_spin.rs` 30 µs 用户态自旋，`20261225_perf_sprint_step4b_f/` vs `step4b_core0only/` | 虽将 `ZwSetEvent` 压降 `-56.4%`（`1.552 → 0.677 CPU-ms/f`），但 18 个 worker 在 13 核上空转消耗 **`8.28 CPU-ms/f`**（`7.033` 自旋 + `1.248` QPC），拖慢 `RT Record +0.61 ms` 与 `city_1209` `16.37 → 17.30 ms` / 1% low `25.57 → 26.68 ms` | 线程数 > 物理核数时用户态自旋造成严重抢核。**已干净回撤**，仅保留纯 Core 0 隔离（`7b4eff7`）。 |

---

## 5. 第五步：多 1 帧在途（`0x0247476d`）反汇编结论与 3D TDR 取证（已回撤，待用户决策）

1. **反汇编确认**：`exe+0x56a0d`（调用方 `0x4e7f358`）在 `0x0247476d` 维护一个 2 槽帧围栏环，每帧等待上一帧（`N-1`），即 RAGE 硬限制 **`max_inflight = 1`**（尽管 DXGI 侧已是 `SetMaximumFrameLatency(2)`）。全 EXE 静态扫描确认 `0x075ddb60/74/78` 无其他交叉引用。
2. **默认关闭 A/B 实验（`GTA6_EXP_INFLIGHT_2=1`）结果**：
   - 将围栏环扩至 4 槽（默认 `max_inflight = 1`，显式 `GTA6_EXP_INFLIGHT_2=1` 时切 `2`）后，**双套 Wave32 WARP 75 s Debug+GBV 菜单门禁（`OFF` 与 `ON`）均 `ExitCode=0 / total=0`**。
   - 上 RX 9070 真卡 3D（`20261225_perf_sprint_step5_inflight2/city_1209_inflight2_prof/`）后，在切入 3D 第 8 帧 **`Frame #25419 (wf=#8, t_anc=0.14 s)`** 后触发 **`DEVICE_REMOVED`（2.3 s GPU TDR）**（`POST gpu_healthcheck = 0.02 ms PASS`，显卡正常）。
3. **根因取证**：反汇编 `0x024747c6..0x024747dc` 证实，RAGE 的每帧动态资源轮换索引 `[0x0a9437b0]` 对全局常量 **`[0x0a9437b4] = 2`** 取模（双缓冲）。一旦放宽到 `max_inflight = 2`，CPU 录制 Frame `N+2` 时就会复用并覆写仍在 GPU 上执行的 Frame `N` 的 2 槽活跃资源（`RTAS Pool A`、每帧动态缓冲/常量缓冲），引发 GPU 读坏数据/页错误并触发 TDR。
4. **处置（遵守 AGENTS §6.4 与用户“不默认开启、单独特报等决策”要求）**：**未原样重跑、未保留会触发 3D TDR 的崩溃开关**，已完整回撤回 `7b4eff7` 并登记至 [`OPEN_ISSUES.md`](OPEN_ISSUES.md)。若要安全落地 `max_inflight = 2` 以消除 `cpu_late` 断粮并压低 1% low，前置条件是另开专轮全量审计并扩容 RAGE `[0x0a9437b4]` 绑定的 2 槽资源环至 3 槽，留待用户决策。

---

## 6. 终态全量门禁与双卡验收实测（`HEAD = 7b4eff7`）

### 6.1 构建、单测、WARP 与 `bridge_guard` 门禁

- **6-crate 单元测试（`275 passed / 0 failed`）**：`gta6_native 92/92`、`gta6_platform 47/47`、`pe_relinker 33/33`、`rpf9_cooker 46/46`、`bink_cooker 8/8`、`gfx10_dxil 49/49`（`emit::bitcode 44 + wave32_equiv_tests 5`）。
- **`pe_relinker` 2-pass 逐字节确定性**：
  - `auto`：`83C74B0719F4F91FE17119170FAC5DC5F2B81C43565F63B46C0F76A15262DCCE`（pass1 == pass2）
  - `compat`（Intel i5-12490F 用）：`9BD9BDE2593384B5B8970CC271AD0E147D8D5C8CA7CE70A5D79BE275070407C4`（pass1 == pass2）
- **Wave32 WARP 75 s Debug + GBV 门禁**（`build/doomsday_native_warp_perf_sprint_final_75s.log`，`WinSta0\gta6-bench HDESK+PEB`）：`ExitCode=0`、`D3D12_DEBUG_SUMMARY: total=0 distinct_ids=0`、`DESC_UNALIGNED_STRUCT_SUMMARY: srv=0 uav=0`（已恢复 Wave64 `assets/shaders.rpf`）。
- **`python tools/arch_guard/bridge_guard.py --report --check-inventory`（`exit 0`）**：
  - `runtime/ 总行数: 121124`（`minidump.rs=183, native=95983, platform=24958`）
  - `桥特征标记总数: 5`（`DepthUavBlitter: 5`，0 新增）
  - `虚拟盘符桥: 0`，`Xbox 风格导出项: 0`
  - `EXE 补丁合计=1399`（`4B 358 / 5B 1399`），`离线禁用=40`，`R2 剩余数=2 -> R2-07(桥（仅 T1）), R2-09(桥)`

### 6.2 RX 9070 16 GB（Win11，1440p 1:1 最高画质）终态 3 趟纯净均值对照

> 口径：`t_settle_sec ∈ [2.0, 32.0]`，`1% low` = 最慢 `ceil(N/100)` 帧均值，`>33.3` 按 `>33.333 ms`；截图时机移至 `t_settle=33.0 s`（窗口外）以消除 `OUTDOOR_CAP` 同步读回（`+10.7 ms`）对测窗的污染；全部经 `queue.ps1 -Owner main`、`WinSta0\gta6-bench HDESK+PEB`、PRE/POST HC `0.02 ms PASS`、`fg_fresh_pso=0`、`d3d12_errors=0`。

| 路线 / 阶段（`PROF=0`） | 趟次 | `N` | 平均 `ms/f` (`fps`) | `p50` | `p99` | **1% low (`ms`)** | **1% low / avg** | `max` | `>16.67` 占比 | `>33.3` 帧数 |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `city_1209` 基线 (`6394175`) | 3 趟均 | 1710 | 17.54 (57.00) | 17.44 | 21.59 | 22.72 | 1.295× | 29.08 | 72.4% | 0 (0/3r) |
| `city_1209` 冲刺前 (`e8bea05`) | 单趟 | 1624 | 18.47 (54.13) | 18.40 | 27.30 | 30.63 | 1.658× | 42.44 | 70.4% | 3 |
| **`city_1209` 终态 (`7b4eff7`)** | `r1` | 1816 | **16.51 (60.56)** | 16.52 | 23.80 | 26.36 | 1.596× | 35.49 | 48.2% | 2 |
| **`city_1209` 终态 (`7b4eff7`)** | `r2` | 1806 | **16.60 (60.22)** | 16.51 | 23.47 | 25.86 | 1.557× | 31.87 | 47.0% | **0** |
| **`city_1209` 终态 (`7b4eff7`)** | `r3` | 1810 | **16.57 (60.34)** | 16.41 | 23.33 | 25.82 | 1.558× | 40.99 | 45.6% | 1 |
| **`city_1209` 终态 3 趟均值** | **3r 均** | **5432** | **`16.56 (60.37)`** | **16.48** | **23.53** | **26.01**（池 `26.12`） | **1.571×**（池 `1.577×`） | 40.99 | **46.9%** | **3 (`2/3r`)** |
| `city_2148` 基线 (`6394175`) | 3 趟均 | 1691 | 17.74 (56.36) | 17.68 | 23.81 | 25.24 | 1.423× | 34.35 | 68.5% | 1 (1/3r) |
| **`city_2148` 终态 (`7b4eff7`)** | `r1` | 1815 | **16.53 (60.49)** | 16.42 | 23.50 | 26.20 | 1.585× | 44.48 | 45.1% | 1 |
| **`city_2148` 终态 (`7b4eff7`)** | `r2` | 1792 | 16.74 (59.74) | 16.54 | 24.66 | 26.12 | 1.560× | 31.77 | 48.4% | **0** |
| **`city_2148` 终态 (`7b4eff7`)** | `r3` | 1805 | **16.62 (60.17)** | 16.51 | 24.65 | 26.57 | 1.599× | 31.48 | 48.4% | **0** |
| **`city_2148` 终态 3 趟均值** | **3r 均** | **5412** | **`16.63 (60.13)`** | **16.49** | **24.27** | **26.30**（池 `26.46`） | **1.581×**（池 `1.591×`） | 44.48 | **47.3%** | **1 (`1/3r`)** |
| `drive` 基线 (`6394175`) | 3 趟均 | 1567 | 19.15 (52.22) | 19.21 | 23.84 | 24.64 | 1.287× | 27.83 | 86.6% | 0 (0/3r) |
| `drive` 冲刺前 (`e8bea05`) | 单趟 | 1547 | 19.39 (51.58) | 19.49 | 24.92 | 26.99 | 1.392× | 32.55 | 88.1% | 0 |
| **`drive_real` 终态 (`7b4eff7`)** | `r1` | 1634 | 18.36 (54.46) | 18.39 | 23.38 | 26.07 | 1.420× | 33.17 | 77.4% | **0** |
| **`drive_real` 终态 (`7b4eff7`)** | `r2` | 1634 | 18.36 (54.47) | 18.35 | 23.28 | 25.91 | 1.411× | 33.85 | 78.0% | 1 |
| **`drive_real` 终态 (`7b4eff7`)** | `r3` | 1653 | 18.15 (55.09) | 18.28 | 23.60 | 26.04 | 1.435× | 32.86 | 77.6% | **0** |
| **`drive_real` 终态 3 趟均值** | **3r 均** | **4921** | **`18.29 (54.67)`** | **18.34** | **23.42** | **26.01**（池 `26.07`） | **1.422×**（池 `1.425×`） | 33.85 | **77.7%** | **1 (`1/3r`)** |

> **关键亮点与诚实说明**：
> - **平均帧显著推进**：对比 `6394175` 3 趟均值，**`city_1209` `-0.98 ms`（`17.54 → 16.56 ms / 60.37 fps`，3/3 趟全破 60 fps）**、**`city_2148` `-1.11 ms`（`17.74 → 16.63 ms / 60.13 fps`，3 趟均值破 60 fps）**、**`drive_real` `-0.86 ms`（`19.15 → 18.29 ms / 54.67 fps`）**；对比本轮实际起点 `e8bea05`（`pre-perf-sprint`），`city_1209` 均值降 **`-1.91 ms`**、1% low 降 **`-4.62 ms`**（`30.63 → 26.01 ms`），`drive_real` 均值降 **`-1.10 ms`**、1% low 降 **`-0.98 ms`**（`26.99 → 26.01 ms`）。
> - **1% low 诚实说明**：虽然相较 `e8bea05` 大幅改善，但绝对值（`26.01–26.30 ms`）高于 `lowframe_20261224` 时期（`22.72–25.24 ms`），且在均帧压到 `16.56 ms` 后倍率放大至 `1.422×–1.581×`。`city_1209_final_prof` Top-5 慢帧证实 GPU Busy 仅 `16.97–18.71 ms`，多出的 10–22 ms 仍是 CPU/RT `desc=10.28–20.75 ms` 与后台解压抢占叠加 `max_inflight=1` 零缓冲（及本机相对 `6394175` 时期的常驻背景负载差异）。

### 6.3 RTX 4060 Ti 16 GB + i5-12490F（租机 `nvgpu`，Win10，1440p 1:1，全量预热零冷编）

- **全量 PSO 预热（非 `--hot-only`）**：部署 `doomsday_compat.exe` + Wave32 `shaders.w32.rpf`（仅 `ActivateRays` 变更）后执行 `--prewarm-pso --fresh`，全量 **`96,376 / 96,376`**（CS `2,566` + Mesh `23,458` + Gfx `70,352`）`failed=0`，耗时 `671.9 s`，`pso_cache_w32_v6.bin = 687.12 MiB`（`720,498,940 B`），`NV_PerDriver_DXCache 489.34M → 681.34M (+192.00M)`，`PREWARM_SELFCHECK_VERDICT = PASS_FAST (60/60 hits, 0 miss, +0.00M)`，`remaining_device_refs=0`。
- **全部 6/6 趟 1440p 1:1 跑测（`WinSta0\gta6-bench`，PRE/POST HC `0`、`fg_fresh_pso = 0 (0/0/0)`、`d3d12_errors = 0`）**：

| 场景（RTX 4060 Ti 1440p 1:1） | 对照基线（`lowframe_20261224` 原始 / 去冷编） | **本轮终态（`7b4eff7`，全 0 冷编）** | `p50` / `p99` | **1% low (`ms`, 倍率)** | `max` | 备注 |
|---|---|---|---|---|---|---|
| `city_clean_r1` | `46.62` / `40.13`（含 2 帧冷编 `3762ms`） | **`41.64 ms (24.02 fps)`** | `41.36 / 56.27` | `71.96` (`1.728×`) | `97.43` | 0 冷编 |
| `city_clean_r2` | `42.97` / `41.27`（含 2 帧冷编 `780ms`） | **`40.48 ms (24.70 fps)`** | `40.32 / 50.30` | **`60.38` (`1.492×`)** | `79.95` | 0 冷编 |
| **`city_clean` 2 趟均值** | 原始 `44.80`（1% low `455.5`） | **`41.06 ms (24.36 fps)`** | `40.84 / 53.29` | **`66.17` (`1.612×`)** | `97.43` | 全量预热根除冷编毛刺；稳态受 128-bit `288 GB/s` 显存带宽主导 |
| `city_prof` (`PROF=1`) | `41.42` (`GPU 38.364`) | `42.36 ms (23.61 fps)` | `42.42 / 53.08` | `64.40` (`1.520×`) | `82.96` | `GPU 39.507 ms (93.2%)`，`ActivateRays 0.136 ms (#56)`，`elided waits=17,722`，搬运全 `0` |
| `drive_clean_r1` | `54.25` / `51.99`（含 1 帧冷编 `1301ms`） | `52.19 ms (19.16 fps)` | `51.25 / 68.95` | `140.89` (`2.700×`) | `452.99` | 0 冷编（单帧 CPU/OS 抖动 `452.99ms`） |
| `drive_clean_r2` | `52.59`（0 冷编，1% low `88.02`） | **`50.75 ms (19.71 fps)`** | `50.95 / 70.92` | `89.28` (`1.759×`) | `131.70` | 0 冷编，均值优于基线 `-1.84 ms` |
| **`drive_clean` 2 趟均值** | 原始 `53.42` | **`51.47 ms (19.43 fps)`** | `51.10 / 69.94` | `115.09` (`2.236×`) | `452.99` | 全 0 冷编 |
| `drive_prof` (`PROF=1`) | `51.17` (`GPU 48.438`) | `51.53 ms (19.40 fps)` | `51.98 / 67.53` | `77.76` (`1.509×`) | `105.31` | `GPU 48.891 ms (94.9%)`，`ActivateRays 0.120 ms (#69)`，`elided waits=15,809`，搬运全 `0` |

### 6.4 运行时搬运量与关键 Pass 对照（`PROF=1 + GPU_AUDIT=1`，4/4 趟全零搬运）

| 指标 | RX 9070 `city_prof` | RX 9070 `drive_prof` | RTX 4060 Ti `city_prof` | RTX 4060 Ti `drive_prof` |
|---|---:|---:|---:|---:|
| 上传环（`upring`） | **0.0 B/f (`wraps=0`)** | **0.0 B/f (`wraps=0`)** | **0.0 B/f (`wraps=0`)** | **0.0 B/f (`wraps=0`)** |
| `BIG0 CopyBufferRegion` | **0.0 B/f (`0`)** | **0.0 B/f (`0`)** | **0.0 B/f (`0`)** | **0.0 B/f (`0`)** |
| 纹理重传（`reup`） | **0.00/f (`0`)** | **0.00/f (`0`)** | **0.00/f (`0`)** | **0.00/f (`0`)** |
| 动态 CBV + BoundedSRV | **0.00/f (`0`)** | **0.00/f (`0`)** | **0.00/f (`0`)** | **0.00/f (`0`)** |
| 前台冷编 PSO（3D 窗） | **0 (`0.00 ms`)** | **0 (`0.00 ms`)** | **0 (`0.00 ms`)** | **0 (`0.00 ms`)** |
| 每帧新建描述符（持久 / big0 瞬态） | `24,186.59` (`50.04 / 24,136.55`) | `36,112.62` (`118.67 / 35,993.95`) | `24,231.38` (`101.60 / 24,129.78`) | `35,423.20` (`146.46 / 35,276.74`) |
| `Global GPU Busy` (% 帧) | **`16.242 ms (88.8%)`** | **`18.102 ms (93.3%)`** | `39.507 ms (93.2%)` | `48.891 ms (94.9%)` |
| `Q_DIR` / `Q_COMP` | `15.856 / 1.777 ms` | `17.729 / 2.459 ms` | `38.576 / 5.140 ms` | `47.150 / 6.225 ms` |
| `CS_ScreenProbes_ActivateRays` | **`0.049 ms` (`#58`)** | **`0.050 ms` (`#64`)** | `0.136 ms` (`#56`) | `0.120 ms` (`#69`) |
| `DynBLAS PERFORM_UPDATE` / `TLAS` | **`0.253` / `0.214 ms`** | **`0.269` / `0.312 ms`** | `0.567` / `0.375 ms` | `0.493` / `0.424 ms` |
| 已省略已完成 GPU Wait（30 s） | **`33,020`** | **`33,013`** | **`17,722`** | **`15,809`** |
| `Main Update` / `RT Record` | `14.29 / 16.73 ms` | `10.73 / 17.76 ms` | `26.37 / 38.95 ms` | `19.28 / 48.01 ms` |
| `DXGI LOCAL VRAM` | `7.71–7.99 GiB` | `7.03–7.25 GiB` | `6.91–7.17 GiB` | `6.53–6.61 GiB` |

### 6.5 画面回归与双卡开放世界目检（14/14 PNG `magenta=0`）

- **RX 9070 固定回归帧 `"是为了我妈才偷的"`**（`20261225_perf_sprint_final_rx9070/newgame_final_visual/captures/out_f29177_t51.0s.png`）：`2560×1440`，`magenta=0`，人物面部/皮肤/毛发/GI 反弹光/字幕与改前等价。
- **RX 9070 开放世界**（11/11 张 `2560×1440` 全 `magenta=0`，含 `city_1209_final_clean/captures/out_f29632_t63.1s.png`、`drive_real_final_clean/captures/out_f33020_t40.9s.png` 目检）：室内外间接 GI、水面折射/焦散、阴影与植被正常，无黑块/缺失/闪烁。
- **RTX 4060 Ti 开放世界**（2/2 张 `2560×1440` 全 `magenta=0`：`nv4060ti_ps_1440p_city_prof/captures/out_f17074_t69.1s.png`、`nv4060ti_ps_1440p_drive_prof/captures/out_f15676_t41.9s.png` 目检）：市中心车流/建筑/人物与海边码头/水下鱼群/人物均无黑块、无缺失、无品红。

---

## 7. AGENTS §4 三线达标评估与诚实边界

| AGENTS §4 指标（RX 9070 1440p 1:1） | 目标线 | `city_1209` (3r 均) | `city_2148` (3r 均) | `drive_real` (3r 均) | 判定（诚实评估） |
|---|---|---|---|---|---|
| **平均帧耗时** | `<= 16.67 ms` (`>= 60 fps`) | **`16.56 ms` (`60.37 fps`)** | **`16.63 ms` (`60.13 fps`)** | `18.29 ms` (`54.67 fps`, `+1.62 ms`) | **`city_1209` 与 `city_2148` 均达标；`drive_real` 未达标** |
| **1% low 倍率** | `<= 1.25×` | `1.571×` (`26.01 ms`) | `1.581×` (`26.30 ms`) | `1.422×` (`26.01 ms`) | **三条路线均未达标** |
| **`>33.3 ms` 帧数** | `= 0` | `3` 帧（`2/3r`：`2, 0, 1`） | `1` 帧（`1/3r`：`1, 0, 0`） | `1` 帧（`1/3r`：`0, 1 [33.85ms], 0`） | **三条路线均未稳定清零** |

### 诚实边界与后续路线
1. **`drive_real` 平均帧剩余 `+1.62 ms` 为纯 GPU 工作量地板**：`Global GPU Busy = 18.102 ms`（`Q_DIR = 17.729 ms`），主开销在 `GBuffer 6RTV/3RTV`、`DepthPrepass 1024²`（`1.445 ms`）与 `FinalGather` 光追 GI；在不降画质/不降分辨率/不开升采样前提下，需更深层 GPU 着色器/光栅 Pass 级优化或原生升采样器。
2. **1% low 与 `>33.3 ms` 尾帧受制于 RAGE `max_inflight = 1` 与 CPU 描述符快照/录制尾**：`city_1209_final_prof` 最慢帧 GPU Busy 仅 `16.97–18.71 ms`，但 `desc = 10.28–20.75 ms` + 后台解压瞬时拉长 CPU 录制并直接暴露为 `cpu_late = 10.9–40.6 ms` 气泡。进一步压低 1% low 的两条原生路径为：① 审计并扩容 RAGE `[0x0a9437b4]` 2 槽每帧资源环至 3 槽，以安全启用 `max_inflight = 2`（需用户权衡 +1 帧输入延迟）；② 中期改用持久描述符 + 根常量索引以削减 `14k–18k/f` `pc_snapshots` 与 `88k–124k/f` `CopyDescriptors` 尖峰。
