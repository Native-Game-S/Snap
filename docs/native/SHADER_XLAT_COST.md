# Xbox GFX10.3 → PC SM 6.6 着色器翻译开销审计（离线任务）

- **指标行：帧耗时本轮未测（离线任务）。** 本文所有 GPU 毫秒数均为既有 profile 的 pass 级输入（用于范围选择和估算），不是真卡帧耗时；所有 RGA VGPR/SGPR/指令/occupancy 均为离线静态编译指标。
> **2026-12-16 6A-1 复核更正（本轮新增，取代旧文关于 `cs_521283e5` 的两条判断）**：
> 1. 旧文「`cs_521283e5` 的 256 VGPR / 2400B scratch 纯属驱动 RA，翻译器无法控制」**撤回**：6A-1 的 FMAD 与 fast-math 会显著改变驱动 RA/代码生成（见 §13：`full6a1` 相对 `pre6a1` core -6.35%、scratch -416B、`v_readfirstlane` -2696；去掉标志又保留 Bfrev 常量折叠会触发 16,459 条 `s_xor_b32` 交换风暴，core +10,401）。256 VGPR 上限与 31.2% occupancy 在本轮各变体中未动，不能据此推出 RA 完全不可影响。
> 2. 旧文用「loops 488→9」描述驱动展开循环**口径有误**：488/9 只是地址反向分支计数；按支配关系求真正自然回边得到原版 **11**、DXIL **11**、PC（pre6a1）**10**，PC 最大自然循环仍覆盖 96,112/100,064 条指令（96.0%）；没有数百层循环展开。

> **2026-12-17 统一值/空边块 + 严格 Bfrev 复核（本轮新增，见 §14/§15）**：
> 1. 统一值丢失根因重定位（与 §13.4 旧「成立（主因）」表述统一）：RFL×11.96 的现象成立，但主因是 CFG 空边块/phi/RA 边界复制放大，**而不是数据流 uniform 值丢失**；数据流上 `Reg::S` 来源值 0 个直接 divergent，PC 基线 23,646 条 RFL 中 82.9% 来自 `v_mov`/`v_cndmask`/`scratch_load`/`v_swap` 等 phi/RA 边界复制，直接 typed-load 只占 1.9%。无脑给 load/scalar/phi 加 `waveReadLaneFirst` 全部变差（+1,364 / +2,073 / +4,007 core）。
> 2. 通用修法 `fold_empty_edges`：移除单可达前驱的空 `br` 过渡块并把 join phi 前驱改指真实前驱，cs5212 DXIL 4,062→1,743 块、空边块 2,408→89；53 primary Σcore 491,806→490,709（-1,097）、ΣRFL 24,811→24,177（-634）、ΣVOPD 21,406→19,699（-1,707）。提交 `2365b96`。
> 3. 严格语义下恢复整数 Bfrev 常量折叠（不写任何 FastMathFlags）并与 `fold_empty_edges` 组合：cs5212 core 90,164→**85,397**，beat 旧 `full6a1` 86,717 达 **-1,320**，`s_xor_b32` 从 `noflags` 的 16,459 回落到 10；53 primary Σcore 485,942（相对严格基线 -5,864，相对 noflags -16,265）。w64/w32 全量包均 25,899/25,899 通过；帧耗时本轮未测（离线任务）。

- **工作树与分支**：`<repo>-shaderxlat`，分支 `perf/shader-translation`，基线 `e15b7cd`。只在本分支提交，未修改 `<repo>` 的 `master` 工作区或历史。
- **参考原件（只读）**：`<xbox-1.0.2.1-original-dir>/shaders.rpf`、`<xbox-1.0.2.1-original-dir>/game_scarlett_master.exe`。
- **本轮交付**：
  1. 通用修复 #1：原生 wave32 compute 在支持 wave64 的宿主包中显式写入 `WaveSize(32)`（w64 包；w32 包不写）。
  2. 通用修复 #2：动态描述符堆索引与像素 `waveReadLaneFirst` 的支配块缓存（不改变指令语义、不缓存 Handle、不删 clamp）。
  3. 已完全回退的 native f16/half 原型实验记录（阴性/不稳定结果，不交付）。
  4. 本文档 + 逐行数据表 `docs/native/shader_xlat_cost.tsv`（74 stage 行）与 `docs/native/shader_xlat_cost_w32.tsv`（w32 包对照）。

---

## 0. 结论摘要

1. **全量审计与验证**：原版审计 25,899 个键、scratch=0；最终源码重建的 w64 与 w32 包均 **25,899/25,899 Compiled+Validated，0 TranslateErr，0 ValidateErr**（分别约 111.5 s / 118.5 s，701.0 MB / 725.2 MB）。
2. **范围与基线**：从城市 `[3C]` profile 总 GPU 22.060 ms/f 中取 43 行（累计 15.478 ms/f，70.1%）作为范围；其中 32 个 CS 唯一键映射 27 个 CS pass（5.452 ms/f），21 个 GFX PSO 映射 12 个 GFX pass（7.345 ms/f），其余 3 个 RTAS 行（2.464 ms/f）与 1 个 Clear 行（0.217 ms/f）无着色器翻译；另有 74 个 stage 行（53 primary + 21 companion）。
3. **翻译开销规模**：53 个 primary 原版 288,618 条指令 → 基线 PC **637,599** 条（core 去 `s_delay_alu`/`s_wait_alu` 后 **496,942**，×1.72）。其中驱动调度类 `s_delay_alu`/`s_wait_alu` 单列 **140,657** 条（占 PC 总指令 22.1%），不属于翻译器语义开销；VALU 153,102→310,756（物理 VALU；另有 VOPD 双发 20,706 条与逻辑 VALU 331,462 次），SALU 67,069→107,616，f16 相关 889→5,438，`v_readfirstlane` 2,813→24,967。
4. **修复 #1（WaveSize(32)）——已按真卡结果撤回**：离线 RGA 曾显示范围 10 个原生 wave32 CS 的 DXIL 增加 `WaveSize=32` 后，4 个原被驱动选 W64 的 shader 恢复 W32，occupancy 升到 75/100/100/100%、core 降 0.8%~12%（`cs_7238682a`、`cs_02ded43d`、`cs_39f4c2a2`、`cs_0f42d8e0`）。但主窗口真卡 A/B（同一 EXE 只换着色器包，冻结城市与 drive 各 30 s，12-16 20:39~21:02）显示这 4 个 CS 合计 **city 0.562→0.791 ms（+0.229 ms）**、**drive 0.489→0.720 ms（+0.231 ms）**，其中 RadianceSpatialFilter 慢 66%；RDNA4 驱动自己选的 W64 更快。**修复 #1 已从本分支撤回，`WaveSize(32)` 不交付；RGA 静态 occupancy 不能预测 RDNA4 实际耗时。**
5. **修复 #2（堆索引/广播支配缓存）**：范围 7 个 PS 的优化后 DXIL 发生变化；其中最大热点 `gb6_d564` 的 `waveReadLaneFirst` 调用 **259→73**、`select` 998→812，RGA 总指令 15,442→13,178（**-14.66%**）、core 11,982→10,555（**-11.91%**），VALU 7,764→6,593、SALU 1,744→1,503；RGA 中 64-bit 活跃掩码查找簇（`s_ctz_i32_b64` 等）179→59，`v_cndmask_*` 合计减少约 240 条。7 个 PS core 共 **-1,496**、总指令 **-2,356**；其中 `gb6_adea` -1.17% core、`gb6_2895` -2.42%、`te_e045` -0.15%、`te_c942` -0.03%，而 `gb3_790b` +0.78%、`te_eb43` +0.03% 为少量回退（驱动寄存器分配/调度噪声）。
6. **修复后 53 primary 合计（含现已撤回的 #1）**：旧静态表的总指令 637,599→633,523（-4,076）、core 496,942→494,189（-2,753）中包含了修复 #1。修复 #1 撤回后，本分支保留的修复 #2 静态变化为 GFX 7 个 PS core 共 **-1,496**、总指令 **-2,356**；主窗口真卡显示 **GBuffer 6RTV 2.347→2.297 ms（-0.050 ms）**、**GFX 合计 -0.119 ms**，方向与静态预测一致但幅度远小于静态外推。6A-1 与严格 FP 收口见第 13 节。
7. **已证伪/不可删项**：原生 f16 原型收益不稳定且会触发 VGPR 跨占用档（`gb6_2895` 56.25%→50%），未保留；`legacy_mul` 的 0×Inf/NaN 守卫、堆边界 clamp、`localize_heap_handles` 的逐块 Handle 本地化、NaN 语义的 `med3`/`fract` 均属语义或 AMD 驱动崩溃规避，不能为省指令删除。
8. **帧时间**：本离线轮次**帧耗时本轮未测（离线任务）**；RGA 静态指令/occupancy 不等于动态耗时，不能直接换算为帧时间。主窗口真卡 A/B 已给出 #1 撤回依据与 #2 小收益（见上）；第 9 节的原静态估算已按真卡结果标注更正。

---

## 1. 交付内容、验证与复现

### 1.1 代码改动（仅 2 个源文件）

| 文件 | 改动 |
|---|---|
| `tools/shader_compiler/gfx10_dxil/src/emit/lower.rs` | 修复 #1（`keep_wave32`，line 1555）；修复 #2（`SoKey` line 47、`idom_dominates` line 57、`heap_indices`/`first_lane_indices`/`idom` 字段 lines 279-283、idom 初始化 lines 1662-1666、`cached_dominating`/`cache_in_entry`/`pixel_first_lane_heap_index` lines 7394-7446、`heap_index` line 7851）；新增纯单测 `dominance_walk_rejects_unreachable_blocks_and_stops_at_the_entry`（line 13541）。 |
| `tools/shader_compiler/gfx10_dxil/src/emit/valu_tests.rs` | 新增纯单测 `native_wave32_compute_declares_wavesize_only_on_wave64_hosts`（line 202）：宿主 max_wave=64 时写 `Some(32)`，max_wave=32 或未知时不写；并抽出 `build_cs_lowered` 复用。 |

未改 `bitcode.rs`、`shader.rs`、`spirv/emit.rs`、pack 格式或运行时；未添加按哈希特判或运行时分支。`git diff --check` 通过。

### 1.2 单测与全量验证

- `cargo test -p gfx10_dxil --lib native_wave32_compute_declares_wavesize_only_on_wave64_hosts`：1 passed。
- `cargo test -p gfx10_dxil --lib dominance_walk_rejects_unreachable_blocks_and_stops_at_the_entry`：1 passed。
- `cargo test -p gfx10_dxil --lib --no-run`、`cargo test -p shader_compiler --no-run`：编译通过。按硬约束**未运行**任何 GPU/WARP 测试体（`valu_tests`/`diff_tests` 中会下发硬件的用例未执行）。
- 最终源码重建（`--threads 8`，DXC/`dxil.dll` 10.0.26100.0）：
  - w64：`Total: 25899 | Compiled+Validated: 25899 (100.00%) | TranslateErr: 0 | ValidateErr: 0`，111.5 s，701.0 MB。
  - w32：`Total: 25899 | Compiled+Validated: 25899 (100.00%) | TranslateErr: 0 | ValidateErr: 0`，118.5 s，725.2 MB。
- 主工作树 `<repo>` 只读运行 `python tools/arch_guard/bridge_guard.py --report`：exit 0；输出 `runtime/ 总行数: 63347（native=55693, platform=7628, minidump.rs=26）`、桥特征标记 9、虚拟盘符桥 0、Xbox 风格导出 0、EXE 补丁 1189（改调导出436/返回常量159/RawBytes594）、离线禁用40、R2 剩余5（R2-03/04/07/09/10）。未写入或修改该工作树。

### 1.3 复现命令

```powershell
# 工作目录：<repo>-shaderxlat
cargo build --release -p shader_compiler

target/release/shader_compiler.exe `
  --shaders-rpf <xbox-1.0.2.1-original-dir>/shaders.rpf `
  --exe <xbox-1.0.2.1-original-dir>/game_scarlett_master.exe `
  --out build/final_w64.pak --host-max-wave 64 --threads 8 `
  --dxil-dll 'C:/Program Files (x86)/Windows Kits/10/bin/10.0.26100.0/x64/dxil.dll'

target/release/shader_compiler.exe `
  --shaders-rpf <xbox-1.0.2.1-original-dir>/shaders.rpf `
  --exe <xbox-1.0.2.1-original-dir>/game_scarlett_master.exe `
  --out build/final_w32.pak --host-max-wave 32 --threads 8 `
  --dxil-dll 'C:/Program Files (x86)/Windows Kits/10/bin/10.0.26100.0/x64/dxil.dll'
```

RGA 每批均先运行 `<repo>/target/release/gpu_healthcheck.exe 100`（全部 `GPU_HEALTHCHECK PASS`，submit_wait≈0.01 ms），再经 `<gpu-queue>/queue.ps1 -Run -Owner shaderxlat -Minutes <6~10> -Command ...` 执行；未直接绕过队列。

---

## 2. 范围选择、数据来源与 RGA 条件

### 2.1 Profile 范围

- **城市 `[3C]` profile**：总 GPU 22.060 ms/f；前 43 行累计 **15.478 ms/f（70.1%）**（`build/xlat_scope.json`）。
- 43 行拆分：27 个 CS pass **5.452** + 12 个 GFX pass **7.345** + 3 个 RTAS 行 **2.464** + 1 个 Clear 行 **0.217** = 15.478 ms/f。
- **开车 `drive` profile**：总 GPU 23.142 ms/f；top5：GBuffer 6RTV 3.861、GBuffer 3RTV 1.389、CascadeShadows(1024) 1.159、RTAS BLAS Dynamic 0.830、CS_ScreenProbes_ActivateRays 0.778 ms。用于确认选中 shader 非单场景偶然热点；RGA 基线仍来自城市范围。
- **53 primary = 32 CS 唯一键 + 21 GFX PSO**；连同 companion 共 **74 stage 行**。
  - CS：32 键覆盖 27 个 pass（部分 pass 多键，如 `CS_RaytracingResolve`×3；`cs_c9ba3fca` 对应 2 个 GI pass）。
  - GFX（21 PSO）：GBuffer6RTV `gb6_d564/c876/adea/2895`；GBuffer3RTV `gb3_790b/da2a`；Deferred Lighting `dl_456c/dd02/4cdf`；CascadeShadows `cs_263c/250f/b007`；DepthPrepass `dp_270b/725c/4d3a`；PS_Textured_Eight `te_e045/c942/eb43`；CompositeNMB `cn_348a`；PuddleDetect `pd_e698/9524`。
  - companion 含 MS 的 LDS ABI 与 456c 的 VS。
- **pass 级 GPU 毫秒计数口径（关键）**：表内 `gpu_ms` 为 **pass 级**，不是逐 shader 毫秒。多个 PSO 共享同一 pass 时（如 GBuffer 6RTV 的 4 个 PSO 均标 3.624 ms），直接相加 53 行会重复得到 29.617 ms，**不能**当 GPU 总时间；唯一映射 pass 之和为 12.797 ms/f（CS 5.452+GFX 7.345）。第 5 节加权排行将 pass ms 在各入选 PSO 间均分，仅作估算。

### 2.2 原版审计与消息分类

- `build/xlat_audit_w64.tsv`：25,899 键全部有 DXIL，原版 `scratch=0`。
- 原版指令来自 console FMA/ALU 统计；PC 指令来自 RGA gfx1201 ISA（首 `s_code_end` 截断）。PC 分类：VALU（`v_pk_*` 之外 `v_*` 物理首 op）、PK16、SALU、SMEM、VMEM、LDS、BRANCH、WAIT、SCHED、OTHER；VOPD 第二 op 单列到 `vopd_*`/`pc_valu_ops`，不混入物理首 op。
- `s_delay_alu`/`s_wait_alu` 是 RDNA4 调度提示/等待，不计 core，汇总与逐行表在 `sched` 单列。VOPD 双发不等于免费：额外 op 仍在 `vopd_extra` 单列。

### 2.3 RGA 2.15 环境与限制

| 项 | 值 |
|---|---|
| 工具 | RGA 2.15（`<dev-root>/tools/rga-2.15/rga.exe`） |
| URL / SHA-256 | `https://github.com/GPUOpen-Tools/radeon_gpu_analyzer/releases/download/2.15/rga-windows-x64-2.15.zip` / `1dd6fc63baa3ea00f0c4daf208b6139ca924566dd4305a77da0b6c5e52df2377` |
| GPU/驱动/target | RX 9070（gfx1201，RDNA4），驱动 32.0.32029.2010，Windows 11 |
| DXC/`dxil.dll` | Windows SDK 10.0.26100.0 x64 |
| 基线包 | production `assets/shaders.w64.dxil.pak`；w32 对照 `assets/shaders.w32.dxil.pak` |
| RGA 输入 | 既有 `rs.bin` + `pso.gpso`（若存在）+ 各 stage DXIL；输出 `gfx1201_out_{vert,pixel,comp,mesh}.{stats,isa}` |

1. **离线静态编译**：不执行 shader、不产生真实帧时间，也不能精确反映动态循环次数。occupancy 为静态资源公式上限：原版按 RDNA2（W32 gran=16/总1024，W64 gran=8/总512）；PC 按 RDNA4（W32 gran=24/总1536，W64 gran=12/总768）；workgroup 另受 LDS 128 KiB 与 wave/SIMD 上限约束。跨架构 orig→PC occupancy 仅解释压力，非同一硬件对比。
2. **gpso 限制**：只含 InputLayout/Topology/RTV 格式；DSV、blend、rasterizer、sample count 取默认，DSV 特定优化可能未完全体现；无 gpso 的 CS 不受影响。
3. **PS 的 LDS/scratch 多为 N/A，但 N/A≠0**：RGA stats 中 d564 等 PS 显示 N/A，而 `dl_456c` 实测 `SCRATCH_MEM=480`（`scratch_*` 179 条）、`cs_521283e5` 实测 `SCRATCH_MEM=2400`（`scratch_*` 4,498 条）；逐行表保留 N/A。
4. **`s_code_end` 截断**：RGA ISA 在第一个 `s_code_end` 后可能列出尾部噪声；解析器必须于首个 `s_code_end` 停止，否则会虚增指令（例如 `cs_39f4c2a2` 不截断会多算数千条）。本文全部数据按首 `s_code_end` 截断重解析。
5. **基线包元数据核对**：53 primary 基线 RGA 用主工作区 `assets/shaders.w64.dxil.pak`。它相对 `e15b7cd` 重编的 73 个范围键：65/73 字节相同，8 个 PS 仅元数据 shader flags 0x8 差异（指令体相同）；对这 8 个做 RGA 基线复核，VGPR/SGPR/wave/总指令/core 全部与 assets 基线一致。10 个 CS 与 d564/adea/2895 共 13 个修复键在 assets 与 HEAD 重编间字节相同；另 4 个堆缓存受影响 PS（790b/c942/e045/eb43）本身属于上述 8 个 metadata-flag 差异键，但已用 pristine HEAD 重编复核 RGA 指标完全一致，故修复前后 RGA 对比仍可比。

---

## 3. 总体量化（53 primary；原版 console vs RDNA4 离线 PC）

| 指标 | 原版 | PC 基线（assets w64） | PC 修后（final w64） | 说明 |
|---|---:|---:|---:|---|
| 总指令 | 288,618 | 637,599 | **633,523** | 修后相对基线 -4,076（-0.64%） |
| core（去 sched） | — | 496,942 | **494,189** | 修后 -2,753（-0.55%）；core/orig=×1.71 |
| `s_delay_alu`+`s_wait_alu` | 0 | 140,657 | **139,334** | 单列，不是翻译语义成本 |
| VALU（物理 VALU） | 153,102 | 310,756 | **308,945** | VOPD 首 op 20,706；逻辑 VALU 共 331,462 次 |
| SALU | 67,069 | 107,616 | **106,946** | |
| PK16 (`v_pk_*`) | 82（2 shader） | 0 | 0 | 原版打包 f16 在 PC 展开 |
| f16 相关 SASS | 889 | 5,438 | **5,438** | 另有 IR f16 转换 2,394+502 |
| `v_readfirstlane` | 2,813 | 24,967 | **24,965** | 集中在 `cs_521283e5` |
| scratch 指令 | 0 | 4,677 | **4,677** | 5212=4,498；456c=179 |
| wave 分布 W64/W32 | 27/26 | 37/16 | **33/20** | W32→W64 不一致 10→6（余 6 个 PS） |
| GFX wave 不一致 | — | 10（4 CS+6 PS） | **6（全 PS）** | 4 CS 由修复 #1 修正 |

> 总指令比 2.21×、core 比 1.72×；这**不是**翻译器多生成 72% 无用指令。拆解见第 5–7 节：驱动调度/循环展开/RA、6 个 W32 PS 被迫 W64、像素堆索引/helper 安全、语义必需 legacy_mul 守卫与 select/phi、MESH LDS ABI 等。

### 3.1 修复分组净变化（静态 RGA）

| 组 | shader 数 | 总指令 Δ | core Δ | VALU Δ | SALU Δ | 备注 |
|---|---:|---:|---:|---:|---:|---|
| 修复 #1 WaveSize32（范围全部原生 W32 CS） | 10 | -1,720 | -1,257 | -579 | -416 | 4 个发生 W64→W32；6 个 ISA 不变 |
| 修复 #2 堆索引/广播支配缓存（范围 PS） | 7 | -2,356 | -1,496 | -1,232 | -254 | d564 占 core -1,427；2 个极小回退 |
| 合计 | 17 | **-4,076** | **-2,753** | **-1,811** | **-670** | 不含 6 个不可修 PS wall 不一致 |

---

## 4. 逐 shader 对比表（orig / DXIL / PC）

列说明：`O`=原版 console，`P`=PC 基线（assets w64），`F`=PC 修后（final w64）；未变化的列只写单值。`VGPR/SGPR` 为三列对比时以 `O / P / F` 表示。`inst` 为总指令（含 sched），`core` 为去 `s_delay_alu`/`s_wait_alu` 后（括号内为 core/原版总指令比值）。`DXIL sel/φ/bc/conv` = IR 中 `select` / `phi` / `bitcast` / `legacyF16ToF32+legacyF32ToF16` 次数。`LDS/scr O→P`：CS 为字节/指令数，**PS 的 RGA LDS 为 N/A**（scratch 可见时保留实际值，如 456c=480）；MS companion 见 4.3。`occ` 按 2.3 公式计算，O 为 RDNA2 口径，P/F 为 RDNA4 口径。`pass ms` 为 pass 级输入，共享 pass 重复出现（见 2.1）。

### 4.1 CS primary（32）

| job | pass ms | wave O→P→F | VGPR/SGPR O→P→F | LDS/scratch O→P | inst O→P→F | core P→F (×orig) | occ O→P→F | DXIL sel/φ/bc/conv | 备注 |
|---|---:|---|---|---|---|---:|---|---|---|
| cs_02ded43d | 0.139 | W32→W64→W32 | 51→67→74 / 97→60→72 | LDS 1536; S 0 | 1186→2315→2032 | 1761→1549 (×1.31) | 100.0→62.5→100.0 | 222/39/186/0 | WaveSize32 |
| cs_0f42d8e0 | 0.075 | W32→W64→W32 | 51→42→48 / 107→100→96 | LDS 3072; S 0 | 1619→5950→5260 | 4294→3801 (×2.35) | 100.0→65.6→100.0 | 244/84/276/36 | WaveSize32 |
| cs_189706aa | 0.349 | W32 | 78→84 / 97→92 | LDS 3072; S 0 | 1252→2019 | 1488 (×1.19) | 75.0→100.0 | 177/29/181/0 |  |
| cs_2b53ca68 | 0.093 | W64 | 47→48 / 79→76 | LDS 1536; S 0 | 1486→4121 | 3135 (×2.11) | 62.5→100.0 | 265/99/235/133 |  |
| cs_39f4c2a2 | 0.135 | W32→W64→W32 | 89→95→96 / 98→92→80 | LDS 2048; S 0 | 2829→6344→5741 | 4658→4135 (×1.46) | 62.5→50.0→100.0 | 558/321/634/0 | WaveSize32 |
| cs_3a127a8a | 0.080 | W32 | 142→144 / 107→103 | LDS 0; S 0 | 19149→56806 | 42152 (×2.20) | 43.8→62.5 | 3594/1621/3989/236 |  |
| cs_40a9a6b2 | 0.091 | W64 | 64→96 / 37→38 | LDS 16384; S 0 | 555→4226 | 3393 (×6.11) | 50.0 | 5/96/10/562 |  |
| cs_4791687e | 0.119 | W64 | 24→19 / 74→36 | LDS 1024; S 0 | 485→765 | 581 (×1.20) | 100.0 | 44/33/42/0 |  |
| cs_521283e5 | 0.857 | W32 | 49→256 / 101→98 | LDS 512; S 0→2400 | 74594→100064 | 92594 (×1.24) | 100.0→31.2 | 436/535/814/6 | scratch=2400 |
| cs_6086e106 | 0.079 | W64 | 39→42 / 98→82 | LDS 512; S 0 | 1677→3185 | 2453 (×1.46) | 75.0→100.0 | 282/88/90/6 |  |
| cs_669bbf77 | 0.123 | W64 | 84→67 / 95→100 | LDS 0; S 0 | 1379→2659 | 1987 (×1.44) | 31.2→62.5 | 222/63/247/0 |  |
| cs_6ac03a0d | 0.120 | W64 | 44→57 / 95→96 | LDS 512; S 0 | 2716→6274 | 4690 (×1.73) | 62.5→75.0 | 305/197/298/2 |  |
| cs_6e87de15 | 0.134 | W64 | 76→68 / 82→92 | LDS 512; S 0 | 1255→2725 | 1995 (×1.59) | 37.5→62.5 | 402/53/225/14 |  |
| cs_6f4a9607 | 0.080 | W32 | 164→168 / 107→92 | LDS 0; S 0 | 18697→36751 | 27321 (×1.46) | 31.2→56.2 | 3475/1590/3986/188 |  |
| cs_7238682a | 0.243 | W32→W64→W32 | 48→120→117 / 107→103 | LDS 512; S 0 | 1442→4723→4579 | 3678→3649 (×2.53) | 100.0→37.5→75.0 | 200/291/416/0 | WaveSize32 |
| cs_7b0054c2 | 0.114 | W32 | 146→121 / 107→100 | LDS 0; S 0 | 19576→52097 | 38963 (×1.99) | 37.5→62.5 | 2676/2194/3800/229 |  |
| cs_a2f46f58 | 0.267 | W32 | 144→162 / 96→103 | LDS 0; S 0 | 3614→5677 | 4366 (×1.21) | 43.8→56.2 | 411/358/790/17 |  |
| cs_a3ab37da | 0.380 | W32 | 63→72 / 98→80 | LDS 0; S 0 | 1416→2482 | 1830 (×1.29) | 100.0 | 251/88/364/0 | WaveSize32 |
| cs_a7f1dfbc | 0.082 | W32 | 141→144 / 98→103 | LDS 0; S 0 | 3258→5081 | 3924 (×1.20) | 43.8→62.5 | 390/243/648/0 | WaveSize32 |
| cs_aa46d0c1 | 0.117 | W32 | 64→94 / 48→53 | LDS 2048→4096; S 0 | 3437→4857 | 3734 (×1.09) | 100.0→50.0 | 164/321/160/4 |  |
| cs_aeafbb31 | 0.147 | W64 | 56→57 / 107→88 | LDS 8192; S 0 | 465→20168 | 16014 (×34.44) | 25.0 | 37/9/37/0 |  |
| cs_b3af4d43 | 0.080 | W32 | 143→142 / 107→100 | LDS 0; S 0 | 5246→8900 | 6635 (×1.26) | 43.8→62.5 | 999/423/1113/16 | WaveSize32 |
| cs_c143868f | 0.261 | W64 | 56→67 / 92→100 | LDS 0; S 0 | 5816→10366 | 7654 (×1.32) | 56.2→62.5 | 1477/610/1901/0 |  |
| cs_c557e10e | 0.122 | W64 | 24→56 / 98→68 | LDS 0; S 0 | 1123→2065 | 1654 (×1.47) | 100.0→75.0 | 125/202/400/0 |  |
| cs_c9ba3fca | 0.104 | W32 | 86→140 / 94→92 | LDS 2048→4096; S 0 | 9416→16591 | 12890 (×1.37) | 62.5→50.0 | 925/1044/899/60 |  |
| cs_cb4401d4 | 0.082 | W32 | 114→144 / 107→100 | LDS 0; S 0 | 15290→60895 | 45341 (×2.97) | 50.0→62.5 | 4434/1405/3442/241 |  |
| cs_cedd4718 | 0.129 | W32 | 71→89 / 49→63 | LDS 2048→4096; S 0 | 3934→6160 | 4681 (×1.19) | 75.0→50.0 | 237/285/161/2 |  |
| cs_d9c4384c | 0.081 | W32 | 141→144 / 98→103 | LDS 0; S 0 | 3258→5081 | 3925 (×1.20) | 43.8→62.5 | 390/243/648/0 | WaveSize32 |
| cs_e006fc6e | 0.247 | W64 | 71→84 / 86→92 | LDS 0; S 0 | 3119→5524 | 4255 (×1.36) | 43.8→56.2 | 540/750/703/4 |  |
| cs_f2dd09fc | 0.095 | W64 | 114→139 / 107→103 | LDS 512; S 0 | 15551→68271 | 50914 (×3.27) | 25.0→31.2 | 4283/1380/3346/241 |  |
| cs_f75c3d45 | 0.188 | W32 | 64→76 / 101→84 | LDS 0; S 0 | 2591→5278 | 4002 (×1.54) | 100.0 | 401/369/411/82 | WaveSize32 |
| cs_ff325958 | 0.749 | W32 | 64→69 / 84→80 | LDS 0; S 0 | 1901→4214 | 3149 (×1.66) | 100.0 | 323/212/250/82 | WaveSize32 |


### 4.2 GFX primary（21）

| job | pass ms | wave O→P→F | VGPR/SGPR O→P→F | LDS/scratch O→P | inst O→P→F | core P→F (×orig) | occ O→P→F | DXIL sel/φ/bc/conv | 备注 |
|---|---:|---|---|---|---|---:|---|---|---|
| cn_348a | 0.172 | W64 | 26→41 / 98→86 | LDS 0→N/A; S 0→N/A | 1038→1795 | 1360 (×1.31) | 100.0 | 115/61/241/0 |  |
| cs_250f | 0.884 | W64 | 4→6 / 26→18 | LDS 0→N/A; S 0→N/A | 43→86 | 70 (×1.63) | 100.0 | 3/0/1/0 |  |
| cs_263c | 0.884 | W64 | 4→6 / 34→26 | LDS 0→N/A; S 0→N/A | 47→98 | 79 (×1.68) | 100.0 | 4/0/1/0 |  |
| cs_b007 | 0.884 | W64 | 5→4 / 17→18 | LDS 0→N/A; S 0→N/A | 33→54 | 45 (×1.36) | 100.0 | 2/0/1/0 |  |
| dl_456c | 0.964 | W32→W64 | 244→256 / 100→104 | LDS 0→N/A; S 0→480 | 10519→19424 | 14684 (×1.40) | 25.0→12.5 | 1670/938/2458/46 | PS W32→W64(host); scratch=480 |
| dl_4cdf | 0.964 | W32→W64 | 96→181 / 98→94 | LDS 0→N/A; S 0→N/A | 3642→6860 | 5188 (×1.42) | 62.5→25.0 | 562/247/636/42 | PS W32→W64(host) |
| dl_dd02 | 0.964 | W32→W64 | 128→192 / 98 | LDS 0→N/A; S 0→N/A | 5575→10263 | 7807 (×1.40) | 50.0→25.0 | 828/393/1003/42 | PS W32→W64(host) |
| dp_270b | 0.575 | W64 | 12→2 / 20→9 | LDS 0→N/A; S 0→N/A | 51→4 | 4 (×0.08) | 100.0 | 2/1/6/0 |  |
| dp_4d3a | 0.575 | W64 | 28→6 / 49→16 | LDS 0→N/A; S 0→N/A | 640→86 | 70 (×0.11) | 100.0 | 46/90/238/0 |  |
| dp_725c | 0.575 | W64 | 8→2 / 34→9 | LDS 0→N/A; S 0→N/A | 92→4 | 4 (×0.04) | 100.0 | 8/2/12/0 |  |
| gb3_790b | 0.274 | W64 | 44→48 / 98→70 | LDS 0→N/A; S 0→N/A | 1200→2367→2385 | 1799→1813 (×1.51) | 62.5→100.0 | 137/60/142/50 | heap-index-cache |
| gb3_da2a | 0.274 | W64 | 83→80 / 65→96 | LDS 0→N/A; S 0→N/A | 2600→4827 | 3620 (×1.39) | 31.2→56.2 | 317/196/447/83 |  |
| gb6_2895 | 3.624 | W64 | 83→81→82 / 98→86 | LDS 0→N/A; S 0→N/A | 1745→3119→3030 | 2394→2336 (×1.34) | 31.2→56.2→56.25 | 221/88/380/76 | heap-index-cache |
| gb6_adea | 3.624 | W64 | 47→40 / 101→86 | LDS 0→N/A; S 0→N/A | 762→1452→1431 | 1109→1096 (×1.44) | 62.5→100.0 | 112/19/147/24 | heap-index-cache |
| gb6_c876 | 3.624 | W64 | 24→20 / 26→32 | LDS 0→N/A; S 0→N/A | 202→326 | 252 (×1.25) | 100.0 | 22/1/21/0 |  |
| gb6_d564 | 3.624 | W64 | 97→108 / 107→102 | LDS 0→N/A; S 0→N/A | 9663→15442→13178 | 11982→10555 (×1.09) | 25.0→43.8→43.75 | 998/2310/2614/12 | heap-index-cache |
| pd_9524 | 0.081 | W64 | 3→2 / 18→9 | LDS 0→N/A; S 0→N/A | 10→4 | 4 (×0.40) | 100.0 | 0/0/0/0 |  |
| pd_e698 | 0.081 | W64 | 3→2 / 18→9 | LDS 0→N/A; S 0→N/A | 10→4 | 4 (×0.40) | 100.0 | 0/0/0/0 |  |
| te_c942 | 0.336 | W32→W64 | 112→183 / 97→98 | LDS 0→N/A; S 0→N/A | 4601→14478→14477 | 10759→10756 (×2.34) | 56.2→25.0 | 675/315/880/96 | heap-index-cache; PS W32→W64(host) |
| te_e045 | 0.336 | W32→W64 | 129→192 / 107→96→100 | LDS 0→N/A; S 0→N/A | 6333→12087→12067 | 9161→9147 (×1.44) | 43.8→25.0 | 849/472/1259/126 | heap-index-cache; PS W32→W64(host) |
| te_eb43 | 0.336 | W32→W64 | 144→230 / 107→100→102 | LDS 0→N/A; S 0→N/A | 10480→22185→22206 | 16436→16441 (×1.57) | 43.8→18.8→18.75 | 2173/812/2479/138 | heap-index-cache; PS W32→W64(host) |

> 注：DP/PuddleDetect 等极小 shader 的 RGA core 可低于原版（gpso 与驱动优化消除输出/分支，原版仅几十条），表中按实测列出；另有 4 个 VS companion（456c/dd02/4cdf/cn_348a）在 TSV 中。

### 4.3 Companion 阶段（MS/VS；17 行 MS ABI 观察）

原版 MS 的 LDS 全为 0；PC RGA 为网格输出 ABI 使用 LDS，故无法保持同占用。该表是主机管线 ABI 结果，不是可删的翻译器临时变量。

| companion key | job | orig LDS / occ | PC LDS / occ | PC VGPR | 说明 |
|---|---|---:|---:|---:|---|
| 21e46480 | gb6_d564 | 0 / 43.8% | 25088 / 15.6% | 79 | mesh output 走 LDS（原版 MS 为 0） |
| c467a0f8 | gb6_c876 | 0 / 62.5% | 8192 / 50.0% | 62 | mesh output 走 LDS（原版 MS 为 0） |
| 7ef3295d | gb6_adea | 0 / 100.0% | 13824 / 28.1% | 44 | mesh output 走 LDS（原版 MS 为 0） |
| 8c8b3a63 | gb6_2895 | 0 / 50.0% | 23552 / 15.6% | 72 | mesh output 走 LDS（原版 MS 为 0） |
| 24db30f2 | gb3_790b | 0 / 62.5% | 22528 / 15.6% | 55 | mesh output 走 LDS（原版 MS 为 0） |
| 5aea3935 | gb3_da2a | 0 / 18.8% | 26624 / 12.5% | 148 | mesh output 走 LDS（原版 MS 为 0） |
| e348a800 | cs_263c | 0 / 100.0% | 4096 / 100.0% | 22 | mesh output 走 LDS（原版 MS 为 0） |
| 7bfc13c7 | cs_250f | 0 / 37.5% | 4096 / 56.2% | 83 | mesh output 走 LDS（原版 MS 为 0） |
| 05c43d02 | cs_b007 | 0 / 100.0% | 3072 / 100.0% | 19 | mesh output 走 LDS（原版 MS 为 0） |
| 970c9fea | dp_270b | 0 / 100.0% | 3072 / 100.0% | 17 | mesh output 走 LDS（原版 MS 为 0） |
| 970c9fea | dp_725c | 0 / 100.0% | 3072 / 100.0% | 17 | mesh output 走 LDS（原版 MS 为 0） |
| 17c5ddd8 | dp_4d3a | 0 / 100.0% | 3072 / 100.0% | 19 | mesh output 走 LDS（原版 MS 为 0） |
| c1ccbc37 | te_e045 | 0 / 25.0% | 24576 / 15.6% | 130 | mesh output 走 LDS（原版 MS 为 0） |
| 2b5d7c19 | te_c942 | 0 / 100.0% | 14336 / 28.1% | 42 | mesh output 走 LDS（原版 MS 为 0） |
| cb93ce7b | te_eb43 | 0 / 50.0% | 25088 / 15.6% | 70 | mesh output 走 LDS（原版 MS 为 0） |
| 0e675c2a | pd_e698 | 0 / 100.0% | 3072 / 100.0% | 22 | mesh output 走 LDS（原版 MS 为 0） |
| dea81eeb | pd_9524 | 0 / 31.2% | 3072 / 43.8% | 108 | mesh output 走 LDS（原版 MS 为 0） |

---

## 5. 原因排行（GPU 耗时 × 静态膨胀，估算）

**口径与免责声明**：53 primary 的 pass 级 `gpu_ms` 按同一 pass 内入选 PSO 数均分（`cs_c9ba3fca` 有两个 pass，均分别计入），得到分配毫秒 `alloc_ms`；`静态 excess = pc_fix_core - orig_inst`，`score = alloc_ms × excess / pc_fix_core`。这是把静态膨胀按占 core 比例折算到该 shader 分配到的 pass 毫秒的**启发式暴露估算**，不是实测动态指令占比，不能跨行相加作为帧收益；GFX pass 内各 PSO 的真实耗时占比未测。`score` 仅用于排序，故部分大表读数的排序可能把 driver 调度（sched 已排除在 core 外）与翻译器混在一起，归因列给出各 shader 的主导成分而非可加总拆分。

| # | shader | 分配 pass ms（估算） | orig→PC core | ×core | 静态 excess | 估算暴露 ms（×static） | 主要归因（非加总） |
|---:|---|---:|---:|---:|---:|---:|---|
| 1 | cs_ff325958 | 0.749 | 1901→3149 | 1.66 | +1248 | 0.297 | 句柄/guard/f16/调度混合；WaveSize32 |
| 2 | gb6_adea | 0.906 | 762→1096 | 1.44 | +334 | 0.276 | 像素堆索引缓存 |
| 3 | gb6_2895 | 0.906 | 1745→2336 | 1.34 | +591 | 0.229 | 像素堆索引缓存 |
| 4 | gb6_c876 | 0.906 | 202→252 | 1.25 | +50 | 0.180 | guard/select/句柄/调度混合 |
| 5 | cs_521283e5 | 0.857 | 74594→92594 | 1.24 | +18000 | 0.167 | 驱动展开/RA（V256+scratch2400） |
| 6 | cs_7238682a | 0.243 | 1442→3649 | 2.53 | +2207 | 0.147 | 句柄/guard/f16/调度混合；WaveSize32 |
| 7 | cs_aeafbb31 | 0.147 | 465→16014 | 34.44 | +15549 | 0.143 | 驱动循环展开 ×34.4 |
| 8 | cs_263c | 0.295 | 47→79 | 1.68 | +32 | 0.119 | guard/select/句柄/调度混合 |
| 9 | cs_250f | 0.295 | 43→70 | 1.63 | +27 | 0.114 | guard/select/句柄/调度混合 |
| 10 | dl_4cdf | 0.321 | 3642→5188 | 1.42 | +1546 | 0.096 | 宿主 W64 运行 PS；guard/select/句柄/调度混合 |
| 11 | dl_dd02 | 0.321 | 5575→7807 | 1.40 | +2232 | 0.092 | 宿主 W64 运行 PS；guard/select/句柄/调度混合 |
| 12 | dl_456c | 0.321 | 10519→14684 | 1.40 | +4165 | 0.091 | 宿主 W64 运行 PS；guard/select/句柄/调度混合 |

### 5.1 原因类别、可控性与状态（按 5.1 表排序解释）

| 类别 | 静态证据（53 primary） | 影响面/GPU 暴露（估算） | 语义或驱动约束 | 本轮状态 |
|---|---|---|---|---|
| AMD driver 调度/循环展开/寄存器分配 | `sched=140,657`（PC 总指令22.1%）；`cs_aeafbb31` 465→16,014 core（×34.4，loops 3→0）；`cs_521283e5` VGPR 49→256、scratch 2,400B/4,498 条、loops 488→9 | 全范围；5212 的 0.857 ms/f、aeaf 0.147 ms/f 与 GBuffer 等多处 | 驱动后端行为；不是翻译器语义可删项 | 未改；只能靠更少/更简单的输入 IR间接影响 |
| 宿主 W64 运行原生 W32 图形 PS | 6 个 PS：456c/dd02/4cdf、e045/c942/eb43；occupancy 0.40–0.57×（例：456c 25→12.5%，c942 56.2→25%，e045 43.8→25%）；VGP 升到 181–256 | Deferred Lighting 0.964 + PS_Textured_Eight 0.336 = 1.300 ms/f，6 个 PSO 共享 | DXIL validator 只允许 compute/node 写 WaveSize；图形阶段是主机限制 | 不可修（w32 包也不解决，见第 10 节） |
| `legacy_mul` 0×Inf/NaN 守卫 | 原版 `legacy_mul` 29,999；IR `sel_zero_guard` 6,966（top：eb43 639、3a12 624、6f4a 607、cb52 526、f2dd 525） | 范围普遍；按 2 条/守卫上限估算 ~13.9k core（~2.8% core），属**估算** | D3D9 语义：0×Inf/NaN=0；删除改语义 | 未删；仅保留可证明 plain 的快路径 |
| select/cmp/minmax/phi/bitcast 控制流与谓词展开 | select 37,238；phi 21,280；bitcast 43,668；`dxil_guard_select=4,024`；`sel_other_*` 26k | 与守卫、helper、堆 clamp、med3/fract 重叠，不可独立相加 | 条件写/保留 NaN/谓词合并/SSA 需要的显式化；盲删会错语义或崩驱动 | 未删；只做支配块纯值复用（修复 #2） |
| 像素堆索引/helper-lane 与 Handle 本地化 | `sel_icmp_uge=3,585`（堆 clamp）；`createHandleFromHeap` IR 8,463；d564 IR 743 handles 中 185 个同(index,props)重复但分布于 consumer 块 | d564 属 GBuffer 6RTV 3.624 ms（4 PSO 共享）；修复 #2 后 d564 core -11.91% | `amdxc64` 空堆 Handle 跨块会崩；`localize_heap_handles` 必须逐块；LKI-05 需 `waveReadLaneFirst` | 部分修：只共享纯索引与广播，不共享 Handle、不删 clamp |
| f16 打包展开 | 原版 PK16 仅82/2 shader；PC PK16=0；f16 889→5,438；IR f16 转换 2,896；MatMul core 555→3,393（×6.11） | 主要 MatMul 0.091 ms/f 与部分 CS pass 0.075–0.114 ms/f；总体较小 | native half 需 16bit 容器/驱动支持，RDNA4 无 packed f16 收益 | 试过并回退（见 8.3） |
| RDNA4 寄存器/occupancy 与 warp32 策略 | 5212 100→31.25%；aa46 100→50%；4cdf 62.5→25%；c942 56.2→25% | 5212 0.857、aa46 0.114、4cdf 0.321/c942 0.336 等 | VGPR 压力、LDS 与 wave 选择混合；只有 wave32 CS 可注 | #1 已修 4 CS；其余未修 |
| MESH 输出 LDS ABI | 原版 MS LDS=0；PC MS LDS 3,072–26,624B（d564 25,088B，occ 43.8→15.6%） | 所有 17 个 MS companion；GBuffer/TexturedEight/Cascade 等 | 主机 mesh pipeline ABI，非翻译器临时值 | 不可修；禁止用运行时切管线 |
| 描述符访问宽度 | 例 5212 原版 `s_load_dwordx4` 2,453 → PC `s_load_b128` 410 等；d564 原版 s_load_dwordx4/x8 481/271 → PC b256/b128 | 跨范围合并 | 不是膨胀源；宽度合并不增加访问数 | 无需修 |

---

## 6. 八个假设逐条核验

1. **假设：原生 wave 宽度不一致是主要 occupancy 损失源之一。→ 离线静态部分成立，但真卡 A/B 推翻修复 #1，现已撤回。** 基线 10 个 W32→W64 不一致（4 CS + 6 PS）。修复 #1 曾把 w64 包的 4 个 CS 强写回 W32，RGA occupancy 37.5→75.0、62.5→100、50→100、65.6→100%，core -0.8%~-12%；范围另外 6 个原生 W32 CS 只加元数据、驱动本来已选 W32。然而主窗口真卡 A/B（同一 EXE 只换包，冻结城市与 drive 各 30 s）显示这 4 个 CS 合计 city **0.562→0.791 ms（+0.229 ms）**、drive **0.489→0.720 ms（+0.231 ms）**，RadianceSpatialFilter 慢 66%：RDNA4 驱动自选 W64 更快，**修复 #1 已撤回**。剩下 6 个 PS 的 W32→W64 宿主限制仍不可由翻译器修；教训是 RGA 静态 occupancy 只能排序，不能预测 RDNA4 真卡方向。
2. **假设：打包 f16 被大量使用，翻译器全展开成 f32 是主要膨胀源。→ 前半不成立，后半局部成立。** 范围原版只有 82 条 `v_pk_*`、集中在 2 个 shader；PC 为 0。但原版 f16 相关 889 条在 PC 变为 5,438 条（6.1×），IR 有 2,394 `legacyF16ToF32` + 502 `legacyF32ToF16`；MatMul `cs_40a9a6b2` 的 f16 指令 160→1,604、core 555→3,393（×6.11）。原型 native half 结果不稳定（8.3），因此不能靠全局 native f16 解决。
3. **假设：`v_mul_legacy_f32` 的 0×Inf/NaN 守卫可批量删或重排。→ 方向不成立（语义必需），只有局部证明空间。** 原版 legacy_mul 29,999 条；IR 检出 `sel_zero_guard` 6,966 个。456c 的统计口径 515 个 zero-guard 来自 rsqrt/fdiv/sqrt/exp/log 等可产生 Inf/NaN 的路径；删守卫会把 0×Inf 结果从 D3D9 的 0 改为 NaN，改变像素与后续分支。每个单侧守卫约 2 条额外指令（上限 ~13.9k core，估算≤2.8% core），但不可整批删；仅当能证明操作数 finite/nonzero 时走 plain fmul/fuse。
4. **假设：select/phi/bitcast 的巨大计数大部分是翻译器冗余，可大规模消除。→ 大部分不成立。** 53 primary 有 select 37,238、phi 21,280、bitcast 43,668；其中 zero_guard 6,966、heap clamp `sel_icmp_uge` 3,585、helper 193、其余是 fcmp/icmp/逻辑/谓词条件写（`dxil_guard_select=4,024`）以及 med3/fract 的 NaN 语义展开。大量 select 对应原版 VALU 谓词写入、控制流汇合和 `v_cndmask` 语义；bitcast/phi 多被驱动折叠或用于寄存器搬运。盲删会改语义或让 AMD 后端崩溃；本轮只复用支配块中的纯索引/广播（7.2 节），d564 的 `select` IR 998→812，RGA core -11.91%。
5. **假设：堆 Handle 与描述符重复访问是主要可删开销。→ 一半错：Handle 本地化是驱动安全要求，纯索引/广播才可共享。** IR `createHandleFromHeap` 8,463；d564 有 743 个 handle 实例，按(index,props)去重后只有约286组唯一组合，185 个同(index,props)在多个 consumer 块重复出现。`opt.rs:249 localize_heap_handles` 注释明确这是为避免 `amdxc64` 在空堆 Handle 跨块或被 divergent getDimensions 使用时崩溃（0x8 访问违例），所以不能把 `createHandleFromHeap` 提回公共支配块；clamp（`sel_icmp_uge=3,585`）也不能删。可安全共享的是同一动态索引表达式及像素 `waveReadLaneFirst`；修复 #2 正是做到这点，d564 的 `v_readfirstlane` RGA 计数保持 191 而外围 64-bit 掩码簇下降。
6. **假设：像素 helper-lane / `waveReadLaneFirst` 重复是主要可控来源。→ 部分成立，已在有支配关系时修复。** 原版 `v_readfirstlane` 2,813→PC 24,967；其中 `cs_521283e5` 一家 1,989→23,800（并伴随 loops 488→9、VGPR 49→256、scratch 2400），属于驱动展开/RA，不是可跨块缓存的堆索引；d564 原版 0→PC 191。修复 #2 将 d564 IR 的 `waveReadLaneFirst` 259→73、select 998→812，RGA core 11,982→10,555（-11.91%）、总指令 -14.66%。`cs_521283e5` 的 23,800 条 readfirstlane 不满足同一支配块纯索引条件，未被本修复触及。
7. **假设：描述符访问被翻译器放大（次数更多或宽度更宽导致 SASS 更多）。→ 不成立。** 例：`cs_521283e5` 原版 s_load_dwordx4 2,453 条 → PC 主要为 `s_load_b128` 410 / `s_load_b256` 等更宽标量加载，加载**次数**反而大降；d564 原版 s_load_dwordx4 481 + s_load_dwordx8 271 → PC `s_load_b256`/`s_load_b128`。PC 多出来的是 SMEM 辅助/循环代码、helper 安全与寄存器分配，不是描述符加载次数膨胀。
8. **假设：RDNA4 64-lane 驱动策略、寄存器调度与循环展开是最大非翻译器项。→ 成立（最大单一非语义项）。** 53 primary 的 `s_delay_alu`/`s_wait_alu` 达 140,657（PC 总指令 22.1%）；VOPD 物理双发 20,706；`cs_aeafbb31` 原版 465→PC core 16,014（×34.4，loops 3→0）；`cs_521283e5` loops 488→9、VGPR 256、scratch 2,400B/4,498 条、occupancy 100→31.25%。这些是驱动后端选择，不能从翻译器侧删除；只能减少输入 IR 的锯齿/分支或通过 PSO 特化间接影响。宿主侧另有两项不可忽略的 ABI 成本：6 个 PS 的 W32→W64（假设 1）和 MS 输出 LDS（原版 MS LDS=0 → PC 3,072–26,624B，d564 MS 25,088B、occ 43.8→15.6%，见 4.3）。

---

## 7. 代码 / DXIL / ISA 三段证据（按原因）

### 7.1 修复 #1：原生 wave32 compute 的 WaveSize(32)（已按真卡 A/B 撤回）

> 本节记录旧离线结论；主窗口真卡 A/B 显示 4 个 CS 合计 city +0.229 ms / drive +0.231 ms，修复 #1 已撤回（见 §9.1、§13）。

- **代码（`lower.rs:1545-1557`）**：`let keep_wave32 = !x.native.wave64 && wave == 32 && host_max_wave() >= 64 && !SPIRV_MODE.get();`，仅在 compute 阶段且 `console_lanes || one_wave&&lds || keep_wave32` 时设 `s.wave_size = Some(wave)`。测试 `valu_tests.rs:202` 覆盖 host64→Some(32)、host32→None、无宿主→None。w32 包 `host_max_wave()==32`，不写固定 wave size，避免 32-lane-only/WARP 主机拒绝。
- **DXIL**：范围 10 个原生 W32 CS 的 dumpbin 差异**只有** `; WaveSize=32`、metadata `i32 11` 与 `!N = !{i32 32}` 共 8 行；无任何指令改动。基线 4 个 CS 缺失该元数据时驱动选 W64；6 个驱动启发式已选 W32，故 ISA 相同。
- **ISA/RGA**：`cs_7238682a` `s_version` W64→W32，occupancy 37.5→75.0%，VGPR120→117，总数 4,723→4,579；`cs_02ded43d` W64→W32，62.5→100%，VGPR67→74，1,761→1,549 core；`cs_39f4c2a2` 50→100%，6,344→5,741；`cs_0f42d8e0` 65.6→100%，5,950→5,260。

### 7.2 修复 #2：堆索引与像素 `waveReadLaneFirst` 的支配块缓存

- **代码（`lower.rs:47-72, 279-283, 7394-7446, 7851+`）**：`SoKey::{None,Uncached,I32(V),Bit(V),Value(Value)}` 保留 soffset 的 SSA 身份；`heap_indices` 以 `(sampler, base Value, off, SoKey)` 为键，仅在 IR 块入口 DXIL 块 `cache_in_entry`，且 `cached_dominating` 通过 `idom_dominates`（`lower.rs:57`，单测 `lower.rs:13541`）确认支配当前块才复用；miss 时保持原指令发射顺序。`pixel_first_lane_heap_index` 再按 raw index `V` 缓存 `waveReadLaneFirst` 同样做支配检查。**不缓存 Handle、不删 clamp、不跨块移动 Handle**；`localize_heap_handles` 继续运行。
- **DXIL/IR**：d564 优化后 DXIL `waveReadLaneFirst` 调用 259→73（`xlat_dxil_stats.tsv` 的 IR 计数 260 为未去声明/优化前口径），`select` 998→812；`createHandleFromHeap` 743 不变；adea 6→5，2895 13→9；e045/c942/eb43/790b 各只有极少量指令/顺序变化（RGA Δcore -0.15%~+0.78%）。
- **ISA/RGA**：d564 总指令 15,442→13,178（-14.66%），core 11,982→10,555（-11.91%），VALU 7,764→6,593，SALU 1,744→1,503；相同活跃掩码簇 `s_ctz_i32_b64` 179→59、`v_cmp_ne_u64_e32` 173→53、`v_lshlrev_b64_e32` 179→59、`v_subrev_nc_u32_e32` 189→69、`v_cmp_gt_u32_e32` 185→65、`v_and_b32_e32` 377→137、`v_mov_b32_e32` 1,396→1,201、`v_cndmask_b32_e32` 465→345、`v_cndmask_b32_e64` 798→678；`v_readfirstlane_b32` 191 不变。VGPR/SGPR 108/102、occupancy 43.75% 不变。

### 7.3 f16 展开与 native half 阴性实验

- **代码（现有 f16 路径）**：`lower.rs:3836 f16_toward_zero`、`3861 f16_nearest`、`9341 half_src`、`9393 write_half`、`9497 valu16_op`、`9794 packed_src`、`9818 packed16`。当前交付仍把 console f16 运算按 f32 精确模拟并打包回 legacyF32ToF16/legacyF16ToF32；没有引入 LLVM `half` 类型或 16-bit container flag。
- **DXIL/IR**：范围 IR 有 2,394 条 `legacyF16ToF32` + 502 条 `legacyF32ToF16`；原版 f16 相关 SASS 889→PC 5,438，PK16 82→0；`cs_40a9a6b2` f16 160→1,604、core 555→3,393。native half 原型在 DXC `-enable-16bit-types` 下生成 `half`/`fptrunc`/`fpext`/`dx.op.tertiary.f16(46)`/`dx.op.binary.f16`，需要容器 SFI0 feature `0x40000`、metadata shader flags bit5+bit23（`0x800020` 起）与自定义 bitcode writer `TypeDef::Half=10`；验证通过但未提交。
- **ISA/RGA**：原型的 RDNA4 后端把 `half` 算术编译为单半寄存器 `v_fma_f16`，没有 `v_pk_*` 打包收益。结果：`cs_f2dd09fc` 总指令 -2.6%/core -1.6%（VGPR139→142，occupancy 不变）；MatMul `cs_40a9a6b2` 总指令 +0.2%/core +3.0%（打包/位操作抵消收益）。
  `gb6_2895` 仅 native fpext 总指令 -3.2% 但 VGPR 81→89，occupancy 56.25%→50%；MatMul 仅 fpext 总指令 +5.8%。收益不稳定且会跨占用档，**全部回退，不交付**。

### 7.4 `legacy_mul` 的 0×Inf/NaN 守卫（语义必需）

- **代码（`lower.rs:4105 may_produce_inf_or_nan`、`4176 legacy_mul_is_plain`、`4202 legacy_mul`）**：只有常量非零 finite、a==b 或可证明两侧不产生 Inf/NaN 时走 plain fmul/FMad 融合；否则按哪侧可能 Inf/NaN 生成单侧或双侧 OEQ 0 比较，再 select(mask,0,mul)。这是 D3D9 语义的显式保持，不能改成 IEEE fmul。
- **DXIL/IR**：检出 `sel_zero_guard` 6,966（eb43 639、3a12 624、6f4a 607、cb52 526、f2dd 525、456c 515）；原版 legacy_mul 29,999。每个单侧守卫约多 2 条 SASS（cmp+select）；按全部可删算的静态上限约 13.9k core（占 PC core 2.8%，**估算**且不可实现）。
- **ISA/RGA**：456c RGA `v_cndmask_b32` 242→1,603、`v_cmp_neq_f32` 0→423、`v_cmp_class_f32` 0→78（部分来自守卫及 med3/NaN 展开）；te_c942 SEL/CMP/MINMAX 373→2,472、VALU 2,727→4,847；这些是语义保持的结果，不能当作可删膨胀直接扣除。


### 7.5 select/phi/bitcast、堆 clamp 与 Handle 本地化

- **代码**：`lower.rs:3944 med3` 对含 NaN 输入显式选 least（硬件 NaN 规则）；`3965 fract` 在 host 上防驱动把比较折叠成 FMNMX 吞 NaN；`shader.rs:468 heap_handle_ex` 对 `index>=VIEW_LIMIT`（及资源堆 index=0）改到 `limit+null_desc_offset_for_props(props.0)` 的精确类型 NULL 描述符，并打 `Tag::Clamp`；`opt.rs:249 localize_heap_handles` 将 createHandle/annotate 逐 consumer 块重放（防 amdxc64 空堆 Handle 跨块崩溃）。
- **DXIL/IR**：53 primary select 37,238、phi 21,280、bitcast 43,668；`dxil_guard_select=4,024`、`sel_icmp_uge`（堆 clamp）3,585、`sel_other_fcmp` 7,414、`sel_other_icmp` 9,615；`createHandleFromHeap` 8,463、`annotateHandle` 8,960。d564：743 handles / 2,310 phi / 2,614 bitcast / 286 clamp / 115 zero-guard；456c：198 handles、2,458 bitcast、113 clamp、515 zero-guard。
- **ISA/RGA**：d564 RGA 共 `v_cndmask_*` 1,263 条；456c `v_cndmask_b32` 242→1,603、`v_cmp_class_f32` 0→78、`v_cmp_ne_u64` 0→33（64-bit 地址/掩码与 NaN/边界安全共同贡献）。修复 #2 后 d564 的 IR select 998→812、RGA `v_cndmask_*` 减少约 240 条；但其余 clamp、Handle 本地化和条件写不能删除。

### 7.6 驱动调度/循环展开/RA 与 VOPD（与翻译器开销分离）

- **代码/口径**：`s_delay_alu`/`s_wait_alu` 在 ISA 解析中归 `sched` 并从 core 扣除（`build/parse_rga.py:7`）；VOPD 第二 op 归 `vopd_extra`，不混入物理首 op。翻译器源码中没有生成 `s_delay_alu`/`s_wait_alu` 或控制驱动 unroll 的逻辑。
- **DXIL/IR**：53 primary `sched=140,657`（PC 总指令 637,599 的 22.1%），VOPD 双发 20,706；RGA loops：`cs_521283e5` 488→9、`cs_aeafbb31` 3→0、`dl_456c` PS 10→7、`te_c942` PS 7→5；`cs_aeafbb31` 总指令 465→20,168、core 16,014（×34.44）。
- **ISA/RGA**：`cs_521283e5` VGPR 49→256、scratch 2,400B/4,498 条、`v_readfirstlane` 1,989→23,800、occupancy 100→31.25%；`dl_456c` VGPR 244→256、scratch 480B、occupancy 25→12.5%（叠加 PS W64）；d564 调度 3,460 条占 PC 总 15,442 的 22.4%。这些静态差异由 amdxc64 后端决定，不应算在翻译器语义膨胀上。

### 7.7 描述符访问宽度：不是膨胀源

- **代码/逻辑**：`shader.rs:468 heap_handle_ex` 生成 Handle，`lower.rs:7851 heap_index` 计算动态堆索引后交给 `createHandleFromHeap`；翻译器不会为每个标量读取复制一条同宽 `s_load`，而是让驱动按使用宽度合并。
- **ISA 原始计数（`build/orig_dump/*.orig.isa` 去重）**：`cs_521283e5` 原版 `s_load_dwordx4` 2,453 条 + `s_load_dwordx8` 31 条；PC 为 `s_load_b128` 410 + `s_load_b256` 34 + `s_load_b64` 1。`gb6_d564` 原版 `s_load_dwordx4` 481 + `s_load_dwordx8` 271；PC 为 `s_load_b256` 201 + `s_load_b128` 128 + `s_load_b32` 1。**加载次数下降约 4–5×**。
- **结论**：SMEM 膨胀来自驱动复制出的循环/辅助块、guard 与 handle 本地化，不是描述符访问次数或宽度本身；该假设不成立。

### 7.8 MESH 输出 LDS 主机 ABI

- **代码/口径**：mesh 阶段用 `dx.op.storeVertexOutput`/`storePrimitiveOutput` 输出到主机 mesh pipeline 的 LDS 区域；`lower.rs` 只为 MS 维护 `ms.lds_bytes`/`no_barrier` 和 mesh 所需 LDS 预留，不把 console 的 0-LDS MS 布局强搬到主机。原版审计 `orig_lds=0` 是所有 MS 的基准。
- **DXIL/IR**：PC RGA 的 MS `USED_LDS_BYTES` 为 3,072–26,624 B（17 个 MS companion：d564 25,088、e045 24,576、2895 23,552、790b 22,528、c942 14,336、adea 13,824、eb43 25,088、c876 8,192 等；见 4.3）。
- **ISA/RGA**：d564 MS VGPR 79、LDS 25,088，occupancy 43.8→15.6%；eb43 MS 25,088、15.6%；上述 MS 的 LDS 大小直接压低 workgroup 占用上限，不是翻译器可删的临时变量，也不能按任务约束改成运行时切 VS/PS 管线。

---

## 8. 通用修复、阴性实验与未修项

### 8.1 通用修复 #1：wave32 compute 显式 `WaveSize(32)`（已按真卡 A/B 撤回）

> 主窗口真卡实测该修复为负收益（city +0.229 ms、drive +0.231 ms），相关代码与单测已撤回；RGA 静态 occupancy 不能预测 RDNA4 实际耗时。

- **位置**：`lower.rs:1545-1557`，在 compute 阶段 wave 选择后覆盖 `s.wave_size = Some(wave)`；判据 `!x.native.wave64 && wave == 32 && host_max_wave() >= 64 && !SPIRV_MODE.get()`。
- **为什么只写 w64 包/非 SPIR-V**：32-lane-only 主机本来就跑 wave32；WARP（32-lane）拒绝固定 `WaveSize(32)`；SPIR-V 目标不需要 DXIL 元数据。`host_max_wave()>=64` 精确表示宿主也能跑 wave64，此时若不标注，amdxc64 可因寄存器/成本启发式选 W64，把每 wave 压力翻倍而不改任何操作。
- **为什么只对 compute**：DXIL validator 的 `WaveSize` 只允许 compute（及 node）shader；PS 等图形阶段写 `WaveSize` 会校验失败（此前试过并被 validator 拒绝，已删除）。
- **范围效果**：w64 包范围 10 个原生 W32 CS 的 DXIL 只增加 `WaveSize=32` 元数据；4 个原被驱动选 W64 的 CS 修回 W32（第 7.1 节 RGA 表），另外 6 个驱动本来选 W32、ISA 不变。w32 包 CS 与基线一致（按设计不写固定 WaveSize）。测试 `valu_tests.rs:202` 通过。

### 8.2 通用修复 #2：动态堆索引与像素 `waveReadLaneFirst` 的支配块缓存

- **位置**：`lower.rs:47-72`（`SoKey`、`idom_dominates`）、`279-283`（`heap_indices`/`first_lane_indices`/`idom` 字段）、`1662-1666`（IR idom 计算）、`7394-7446`（`ir_dominates`/`cached_dominating`/`cache_in_entry`/`pixel_first_lane_heap_index`）、`7851`（`heap_index`）。
- **缓存键与顺序**：`heap_indices` 键为 `(sampler: bool, base: Value, off: u32, SoKey)`，其中 `SoKey` 区分 none / 未 lowering 的 IR `Value` / 已 lowering 的 `I32(V)` 或 `Bit(V)`，保留 soffset 的 SSA 身份，避免把不同 scalar 来源误并，也避免改变 miss 时的指令发射顺序；`first_lane_indices` 再按 raw index `V` 缓存 `waveReadLaneFirst` 结果。
- **支配与入口约束**：只缓存定义在 IR 块入口 DXIL 块的值（`cache_in_entry` 比较 `self.block[cur_ir]==self.cur`），只在 `idom_dominates` 证明缓存 IR 块支配当前 IR 块（或同一块）时复用；若缓存发生在 guard/分支内部，不满足入口条件，永不跨块复用。`idom_dominates` 由纯单测 `lower.rs:13541` 覆盖不可达块与入口自环。
- **安全论证（不改语义）**：
  1. 被缓存的 raw heap index 是纯 SSA 值（`soffset`/base/offset 均为支配块内已定义值），同值复用不改变计算结果；
  2. 本修复没有扩大 `pixel_first_lane_heap_index` 的调用面：它仍只处理原本就会广播的像素波内一致动态堆索引（`Source::Loaded` 非 per-lane/非 waterfall 分支，以及 `Source::Phi`/`Select` 合并出的堆索引；per-lane/waterfall/Fetched/Lanes/LanePhi 走原有路径）。原版这类地址来自 SGPR，按 LKI-05 设计在活跃非 helper lane 间一致；实现在支配块复用已有的同一广播值，并不改变广播语义；若后续分支只剩 helper lane，复用早期合法值反而比在消费块重新 `waveReadLaneFirst` 更安全；
  3. 循环中：若缓存块支配循环体，缓存块每次迭代入口都会重新执行（SSA 定义随迭代更新）；若缓存值在循环外定义，则其 raw index 本身循环不变，复用合法；
  4. **不缓存 Handle、不移动/删除 clamp、不改变 `localize_heap_handles`**：仍满足 `amdxc64` 空堆 Handle 逐 consumer 块本地化要求。
- **范围实测（RGA，final w64 vs assets w64）**：

| shader | 总指令 Δ | core Δ | VGPR | SGPR | occ | 备注 |
|---|---:|---:|---:|---:|---:|---|
| `gb6_d564` | 15,442→13,178（-14.66%） | 11,982→10,555（-11.91%） | 108 | 102 | 43.75% | 主收益；IR waveRead 259→73 |
| `gb6_adea` | 1,452→1,431（-1.45%） | 1,109→1,096（-1.17%） | 40 | 86 | 100% | |
| `gb6_2895` | 3,119→3,030（-2.85%） | 2,394→2,336（-2.42%） | 81→82 | 86 | 56.25% | |
| `te_e045` | 12,087→12,067（-0.17%） | 9,161→9,147（-0.15%） | 192 | 96→100 | 25% | |
| `te_c942` | 14,478→14,477（-0.01%） | 10,759→10,756（-0.03%） | 183 | 98 | 25% | |
| `gb3_790b` | 2,367→2,385（+0.76%） | 1,799→1,813（+0.78%） | 48 | 70 | 100% | 极小回退（调度噪声） |
| `te_eb43` | 22,185→22,206（+0.09%） | 16,436→16,441（+0.03%） | 230 | 100→102 | 18.75% | 极小回退 |

### 8.3 阴性实验：native f16 / LLVM `half`（已完全回退，不交付）

- **原型内容**：在临时分支状态中给自定义 bitcode writer 增加 `TypeDef::Half`（=10），容器加 SFI0 native16 位 `0x40000`，metadata shader flags 加 bit5+bit23（`0x800020` 起），让 DXC `-enable-16bit-types` 接受 LLVM `half`/`fptrunc`/`fpext`/`dx.op.tertiary.f16(46)`/`dx.op.binary.f16`；完整 native half 算术+转换与仅 native `fpext` 两种方案都试过。
- **RGA 结果（相对基线）**：

| 实验 | shader | 总指令 | core | VGPR | occupancy | 结论 |
|---|---|---:|---:|---:|---:|---|
| 完整 native half | `cs_f2dd09fc` | -2.6% | -1.6% | 139→142 | 31.25% 不变 | 小利 |
| 完整 native half | `cs_40a9a6b2` MatMul | +0.2% | +3.0% | — | 50% 不变 | 反增（无 packed f16） |
| 完整 native half | 456c/te_c942 | 基本不变 | 基本不变 | — | — | 无收益 |
| 仅 native fpext | `gb6_2895` | -3.2% | — | 81→89 | 56.25%→50% | 跨占用档，得不偿失 |
| 仅 native fpext | `cs_40a9a6b2` | +5.8% | — | — | — | 反增 |
| 仅 native fpext | `cs_f2dd09fc` | -2.6% | — | — | 不变 | 局部 |

- **原因**：RDNA4 后端把 `half` 算术编译为单半寄存器 `v_fma_f16`/`v_mul_f16`/`v_add_f16`，没有 `v_pk_*` 打包收益；而现有 f32 路径的 FMad 融合与打包转换已被驱动处理得较好，native half 引入的寄存器/转换压力会把 VGPR 推过 RDNA4 的 12/24 granule，损失 occupancy。**全部改动已从 `bitcode.rs`/`shader.rs`/`spirv/emit.rs`/`lower.rs` 回退，当前 diff 不含 16-bit 类型或 container flag 改动。**


### 8.4 已修与未修清单

**已修（本轮提交）**：

1. ~~w64 包原生 W32 compute 的 `WaveSize(32)`~~（**已按真卡 A/B 撤回**：4 CS city +0.229 ms / drive +0.231 ms；见 §9.1）。
2. 动态堆索引与像素 `waveReadLaneFirst` 的支配块纯值缓存（范围 7 个 PS 受影响，其中 5 个净改善、2 个极小回退（790b +0.78%、eb43 +0.03%）；d564 核心收益 -11.91% core）。

**未修 / 不可修（以及原因）**：

| 项目 | 未修原因 | 备注 |
|---|---|---|
| 6 个 PS 的 W32→W64（456c/dd02/4cdf/e045/c942/eb43） | DXIL 校验器只允许 compute/node 写 WaveSize；w32 包在 RX9070 也被驱动选 W64 | 宿主/驱动策略，非翻译器可修 |
| `s_delay_alu`/`s_wait_alu` 140,657、VOPD 20,706、驱动 unroll/RA | amdxc64 后端决定；翻译器无 scheduling 控制 | 只能减少输入控制流/寄存器压力间接影响 |
| `legacy_mul` 0×Inf/NaN 守卫 6,966 | D3D9 语义必需；删除会改 NaN/Inf 行为 | 只有可证明 finite 的子集已有 plain 快路径 |
| 堆 clamp（`sel_icmp_uge` 3,585） | 越界索引必须导向类型匹配 NULL 描述符，避免崩溃/越界读 | `shader.rs:468 heap_handle_ex` |
| `localize_heap_handles` 的 Handle 重复 | `amdxc64` 空堆 Handle 跨块/分支使用会崩（0x8）；必须逐块重放 | `opt.rs:249`；只能共享纯索引/广播 |
| select/phi/bitcast 大部分 | 谓词写入、helper-lane、NaN 语义、控制流汇合所需 | 盲删会错语义 |
| f16 原生 half | RDNA4 无 packed f16；寄存器压力损 occupancy | 8.3 阴性实验 |
| MS 输出 LDS ABI 3,072–26,624 B | 主机 mesh pipeline ABI；禁止运行时切 VS/PS | 4.3 表；d564 MS occ 43.8→15.6% |
| `cs_521283e5` VGPR256/scratch2400/23800 readfirstlane | 驱动展开与 RA；非堆索引缓存可达 | occupancy 100→31.25%；range 0.857 ms/f |

---

## 9. 收益估算更正（RGA 静态估算 vs 主窗口真卡 A/B）

> 本节旧版用 RGA 静态 core 变化作线性估算；主窗口 12-16 真卡 A/B 已证明静态 occupancy 预测不了 RDNA4 实际耗时，故按实测更正。**本离线轮次帧耗时本轮未测（离线任务）**；以下真卡数字来自主窗口同一 EXE 只换着色器包的冻结城市/drive 各 30 s 对比。

### 9.1 修复 #1（4 个 W64→W32 CS）——真卡回退，已撤回

- 旧静态估算曾外推 `0.243×0.79% + 0.139×12.04% + 0.135×11.23% + 0.075×11.48% ≈ 0.042 ms/f`（收益），并假设 occupancy 1.6–2.67× 可能带来更多收益。
- **主窗口真卡实测方向相反**：4 个 CS 合计 **city 0.562→0.791 ms（+0.229 ms）**、**drive 0.489→0.720 ms（+0.231 ms）**；其中 RadianceSpatialFilter 慢 **66%**。RDNA4 驱动自选 W64 更快。
- 结论：**修复 #1 已撤回，`WaveSize(32)` 强制标注不再写入**；旧 `0.042 ms/f` 估算**作废**。这条反例说明 RGA 静态 occupancy 只能用来排序/判断方向，不能当作 RDNA4 耗时预测。

### 9.2 修复 #2（GBuffer 6RTV 的 3 个受益 PS）

- 旧静态均分外推为约 `0.141 ms/f`（含 `gb6_d564` 0.108、`gb6_adea` 0.011、`gb6_2895` 0.022），仅作上界参考。
- **主窗口真卡实测**：**GBuffer 6RTV 2.347→2.297 ms（-0.050 ms）**；**GFX 合计 -0.119 ms**。修复 #2 有效，但收益小，方向与静态预测一致，幅度不能用静态比例外推。

### 9.3 合计与边界

- 旧静态合计 `0.042 + 0.141 = 0.183 ms/f` **不再有效**（其中 #1 是负收益且已撤回）。
- 当前真卡观测：#1 为 **+0.229（city）/+0.231（drive）ms** 且已撤回；#2 为 **GBuffer 6RTV -0.050 ms / GFX 合计 -0.119 ms**。两组来自不同 pass 统计口径，不能简单相加成整帧收益。
- 结论：**RGA 数字仅用于离线排序和方向筛选**；是否保留某项必须由主窗口真卡 A/B 决定。**本离线轮次帧耗时本轮未测（离线任务）。**

---

## 10. w32 / w64 包数据点（如实标注包差异）

- **包级审计**：基线 `assets/shaders.w32.dxil.pak` 与 `assets/shaders.w64.dxil.pak` 均含 25,899 键；范围 73 个唯一键中 **18 相同 / 55 不同**；六个点名 shader（`cs_521283e5`、`cs_ff325958`、`gb6_d564`、`dl_456c`、`te_c942`、`cs_7238682a`）的 target（含 companion）均不同。
- **原因**：w32 包以 `--host-max-wave 32` 生成，host wave 能力会改变 `max_min`/`fract`/wave64 形态程序的 lowering，导致代码长度与指令数不同；这不是本轮 `WaveSize(32)` 修复造成的（修复在 w32 包不写）。
- **RGA 数据点（从 `assets/shaders.w32.dxil.pak` 提取，reuse 既有 `rs.bin`/`pso.gpso`）**：

| shader | 目标 DXIL w32=w64? | w64 wave | w64 VGPR/SGPR | w64 inst (core) | w64 occ | w32assets wave | w32 VGPR/SGPR | w32 inst (core) | w32 occ | Δinst | Δcore |
|---|---|---|---:|---:|---:|---|---:|---:|---:|---:|---:|
| cs_521283e5 | false | W32 | 256/98 | 100064 (92594) | 31.2% | W32 | 256/102 | 101857 (94405) | 31.25% | +1.79% | +1.96% |
| cs_ff325958 | false | W32 | 69/80 | 4214 (3149) | 100.0% | W32 | 70/80 | 4561 (3383) | 100.0% | +8.23% | +7.43% |
| cs_7238682a | false | W64 | 120/103 | 4723 (3678) | 37.5% | W64 | 120/103 | 5142 (4005) | 37.5% | +8.87% | +8.89% |
| gb6_d564 | false | W64 | 108/102 | 15442 (11982) | 43.8% | W64 | 108/98 | 15840 (12247) | 43.75% | +2.58% | +2.21% |
| dl_456c | false | W64 | 256/104 | 19424 (14684) | 12.5% | W64 | 256/100 | 20329 (15256) | 12.5% | +4.66% | +3.90% |
| te_c942 | false | W64 | 183/98 | 14478 (10759) | 25.0% | W64 | 186/100 | 15473 (11378) | 25.0% | +6.87% | +5.75% |

- **解读**：
  1. 六个 shader 在 RX9070 上仍然全部跑 W64（`7238682a` 在 w32 包没有 `WaveSize=32`，驱动仍选 W64；PS 本来就不能标注），occupancy 与 w64 基线完全相同；
  2. w32 包在这些点上的指令反而多 1.8%–8.9%（`cs_ff325958` +8.23%、`cs_7238682a` +8.87%、`te_c942` +6.87%、`dl_456c` +4.66%、`gb6_d564` +2.58%、`cs_521283e5` +1.79%），因此 w32 包**不适合**作为 RX9070 的选包；
  3. w32 包是给真正 32-lane-only 主机（以及不能接受固定 `WaveSize(32)` 的环境）用的；本轮仍按交付要求完成 w32 全量 25,899 编译校验，且修复 #2 的 PS 堆索引缓存同样进入 final_w32（例如 d564 DXIL 字节 147,018→141,074），但 w32 baseline RGA 数据点按题意用 assets w32 包，不把 final_w32 与 w64 混比。

---

## 11. 下一轮真卡验证路线与计数

**本轮不执行真卡测帧、不启动游戏、不运行 WARP**；以下为下一轮有硬件窗口时的最小验证路线。

1. **对照与冷缓存**：保持同一 EXE/存档/时间天气/画面设置；A 组用基线 `assets/shaders.w64.dxil.pak`，B 组用本轮重建 `build/final_w64.pak`；先做 PSO 冷缓存预热，确认预热后 cache miss=0、重编译计数=0；两组均 `ProfileOn=0` 取 clean 帧时间。
2. **场景/路线**：复用现有 `city_walk` 与 `drive` 的 1440p clean 趟（`tools/routes/r18_city_walk.txt`、`tools/routes/r18_drive.txt`，设置与 `PERF_TABLES_R18.md` 一致），每格至少 3 趟有效 clean；另跑 `lite`/`full` 拆 pass。
3. **必须采集的计数**：
   - pass 级 GPU 毫秒：CS_ScreenProbes_RadianceSpatialFilter（`7238682a`）、ScreenSpaceBentConesCheckerboard（`02ded43d`）、ReconstructRaymarchClassifiedNoAlpha（`39f4c2a2`）、ScreenProbes_Inject（`0f42d8e0`）、GBuffer 6RTV（3.624 ms pass）；若有逐 PSO GPU timestamp/RGP，直接分离 `d564`/`adea`/`2895` 与 `c876`。
   - RGA 静态回归计数：wave、VGPR/SGPR/scratch、occupancy、core/总指令、`s_delay_alu`/`s_wait_alu`（`sched` 单列）、VOPD、`v_readfirstlane`、`s_ctz_i32_b64` 簇、`v_cndmask_*`。
   - 质量门：两包均 25,899/25,899 validate 0 错；运行无 TDR、无 device removed、无 shader 编译错误；桥守卫 `bridge_guard.py --report` 数值不退化（当前只读基线：桥标记9、虚拟盘符桥0、Xbox导出0、R2剩余5、离线禁用40）。
4. **通过标准（建议）**：`city_walk`/`drive` 1440p clean 的 P50、P99、1% low 不低于基线噪声带（不设真卡收益承诺）；受修 4 个 CS 的 occupancy 达到 75/100/100/100%，d564 保持 VGPR108/occ43.75% 且 core 不升；不相关 36 个 primary 的静态 core 与 occupancy 不变（本轮已由 RGA 验证 17 个受影响键之外不变）。
5. **w32 数据点后续**：在真正 32-lane-only 主机（或隔离的 32-lane 测试环境，不用 WARP 结果冒充硬件）验证 `host_max_wave=32` 包；本轮已完成 w32 包 25,899/25,899 离线编译校验与 RX9070 上的反例数据点（第 10 节）。

---

## 12. 完整性、限制与复现说明

> 注：第 12 节记录的是前一轮（修复 #1/#2）的提交范围；2026-12-16 的 6A-1 复核源码、全量包与桥守卫数值以第 13.5 节为准。

- **指标行**：**帧耗时本轮未测（离线任务）**。本文所有毫秒均为既有 profile pass 级输入或估算；没有真卡/游戏/WARP 测量数据。
- **未触碰项**：`<repo>` 主工作树未改；`<xbox-1.0.2.1-original-dir>/` 原件只读；未 force push、未改历史、未删 tag、未合并 master；未加运行时机制或按哈希特判。
- **改动范围**：仅 `tools/shader_compiler/gfx10_dxil/src/emit/lower.rs` 与 `tools/shader_compiler/gfx10_dxil/src/emit/valu_tests.rs` 两个源文件（加 docs 与 TSV）；`git diff --check` 通过。
- **测试范围**：`cargo test -p gfx10_dxil --lib --no-run`、`cargo test -p shader_compiler --no-run` 编译通过；运行的两个纯单测通过；按硬约束未运行 GPU/WARP 测试体。
- **RGA 统计口径**：首个 `s_code_end` 截断；`sched`（`s_delay_alu`/`s_wait_alu`）单列；VOPD 额外 op 单列；PS LDS/scratch 的 N/A 不当作 0；`orig` occupancy 用 RDNA2 公式、PC 用 RDNA4 公式；RGA 静态指令数不等于动态执行数。
- **数据表**：
  - `docs/native/shader_xlat_cost.tsv`：74 行（53 primary + 21 companion），每行含原版/ DXIL / PC 基线与修后（若有）字段：wave、VGPR、SGPR、LDS、scratch、总指令、core、VALU、SALU、f16、readfirstlane、sched、occupancy、IR select/phi/bitcast/f16 转换、修复标签与 Δ。
  - `docs/native/shader_xlat_cost_w32.tsv`：6 个 w32 包对照数据点。
  - 支撑原始数据位于 `build/xlat/`（`xlat_audit_w64.tsv`、`xlat_comparison.tsv`、`xlat_dxil_stats.tsv`、`rga_inputs_*`、`final_w64.pak`/`final_w32.pak`）与 `build/*.log`；均为本轮离线产物，不随仓库提交大包。
- **提交**：仅提交到 `perf/shader-translation` 分支；最终 commit 见本轮回复。

---

## 13. 6A-1（FastMathFlags + FMAD）收益拆分、全量语义审计与 8 条猜测复核（2026-12-16）

**指标行：帧耗时本轮未测（离线任务）。** 本节全部结论来自 queue 保护的离线编译、RGA 静态编译（每条 RGA 都经 `tools/bench/hidden_desktop.ps1` 在 `WinSta0\gta6-bench` 隐藏桌面执行，`rga.log` 均含 `[HIDDEN_DESKTOP] ... desktop='WinSta0\gta6-bench'` 标记）、DXIL dumpbin 与支配关系/活跃性离线分析；没有启动游戏、没有 WARP、没有真卡测帧。

### 13.1 合并基线与三版 53-primary RGA 拆分

- **合并基线**：当前分支已合入 master `a383725`（含 `fec1088`、`c14314c`，合入提交 `4189648`，父 `73951fc` 与本分支修复）；这轮开始时用合并后工作树重编的两个全量包为 `build/merged_w64.pak`、`build/merged_w32.pak`，均 **25,899/25,899 Compiled+Validated，TranslateErr=0，ValidateErr=0**（`build/merged_w64.log` 109.33s / 709.8 MB；`build/merged_w32.log` 115.49s / 732.9 MB）。
- **三版定义（均含分支原有修复 #1/#2 与 `fec1088`）**：
  1. `pre6a1`：在合并树逆向去掉 `c14314c` 的编译器改动（无 0x1F/0x18、无 FMAD 两处 hunk、无 BinStrict/NaN 位检验/Bfrev 修复）；
  2. `fmadonly`：`pre6a1` 只加两处 FMAD hunk（`v_mac_f32` 与非 legacy `v_mad_*` → `dx.op.tertiary.f32 FMad`）；
  3. `full6a1`：实际合并后的完整 `c14314c`（FMAD + 0x1F/0x18 + BinStrict/NaN 位检验 + Bfrev 常量折叠修复）。
- **范围与验证**：`build/scope_keys.txt` 73 个唯一键，三版范围包均 73/73 校验通过；53 个 primary（32 CS + 21 PS；21 个 GFX job 各另带 1 个 MS/VS companion，共 21 companion / 74 stage 行；companion 不计入 53 primary）各跑三版 RGA，复用各自 `rs.bin`/`pso.gpso`，全部 `ok=True`。每批先跑 `gpu_healthcheck` 并输出隐藏桌面标记；原始输出在 `build/xlat/rga_variants/{pre6a1,fmadonly,full6a1}/<id>/`，汇总表见 `docs/native/shader_xlat_cost_6a1_variants.tsv`（53 行，含每版 VGPR/SGPR/LDS/scratch/scratch_inst/inst/core/VALU/SALU/RFL/FMA/FMUL/FADD/sched/occupancy/loops 与逐项 Δ）。
- **53 primary 合计（RGA 静态，core 不含 `s_delay_alu`/`s_wait_alu`）**：

| 版本 | Σcore | vs pre6a1 | Σinst | ΣSALU | Σsched | Σv_readfirstlane | Σscratch_*（N/A 计 0） |
|---|---:|---:|---:|---:|---:|---:|---:|
| pre6a1 | 494,189 | — | 633,523 | 106,946 | 139,334 | 24,965 | 4,677 |
| fmadonly | 491,076 | -3,113 (-0.63%) | 629,884 | 106,666 | 138,808 | 24,811 | 4,535 |
| full6a1 | 485,078 | **-9,111 (-1.84%)** | 624,301 | 111,113 | 139,223 | 22,196 | 2,686 |
| full6a1 − fmadonly | — | **-5,998 (-1.22%)** | -5,583 | +4,447 | +415 | -2,615 | -1,849 |

- **变化分布**：`fmadonly` 相对 `pre6a1` 有 **26 改善 / 23 不变 / 4 回退**（回退仅 `dl_4cdf +6`、`cs_f75c3d45 +4`、`cs_189706aa +3`、`cs_a2f46f58 +2`）；`full6a1` 相对 `pre6a1` 为 **27 改善 / 9 不变 / 17 回退**，收益高度集中在少数 shader，同时有 17 个 primary core 回退；`fmadonly` 更稳定。
- **full6a1 的主要回退（primary）**：`cs_7238682a +170 (+4.66%)`、`cs_669bbf77 +51 (+2.57%)`、`cs_ff325958 +43 (+1.37%)`、`cs_189706aa +39 (+2.62%)`、`cs_a7f1dfbc +37 (+0.94%)`、`cs_d9c4384c +37 (+0.94%)`、`cn_348a +34 (+2.50%)`、`cs_39f4c2a2 +26`、`cs_cedd4718 +25`、`gb3_da2a +20`、`cs_7b0054c2 +18`、`cs_f75c3d45 +11` 等。
- **occupancy/wave**：三版 53 primary **wave 不一致均为 0**；`full6a1` 使 20 个 primary VGPR 变化，其中 2 个跨 RDNA4 12/24 granularity 导致 occupancy **下降**（`cs_a7f1dfbc`、`cs_d9c4384c`：VGPR 144→157，occupancy 62.5%→56.2%），无 occupancy 提升；`fmadonly` 无 occupancy 变化。
- **焦点 `cs_521283e5`（CS_ScreenProbes_ActivateRays）三版 RGA**：

| 指标 | pre6a1 | fmadonly | full6a1 | fmad−pre | full−fmad |
|---|---:|---:|---:|---:|---:|
| wave | W32 | W32 | W32 | 0 | 0 |
| VGPR / SGPR | 256 / 98 | 256 / 98 | 256 / 102 | 0 / 0 | 0 / +4 |
| LDS / scratch B | 512 / 2400 | 512 / 2416 | 512 / **1984** | 0 / +16 | 0 / **-432 (-17.9%)** |
| scratch_* 指令 | 4498 | 4357 | 2499 | -141 | -1858 (-42.6%) |
| 总指令 / core | 100064 / 92594 | 97820 / 90516 | 93891 / 86717 | -2244 / **-2078 (-2.24%)** | -3929 / **-3799 (-4.20%)** |
| VALU（valu_ops） | 47177 (50007) | 45279 (47813) | 42766 (45199) | -1898 (-2194) | -2513 (-2614) |
| SALU | 25001 | 24714 | 25984 | -287 | +1270 |
| v_readfirstlane | 23800 | 23646 | 21104 | -154 (-0.65%) | -2542 (-10.75%) |
| FMA / FMUL / FADD | 232 / 436 / 450 | 316 / 366 / 356 | 267 / 204 / 352 | +84 / -70 / -94 | -49 / -162 / -4 |
| sched（`s_delay_alu`+`s_wait_alu`） | 7470 | 7304 | 7174 | -166 | -130 |
| VOPD 行数 | 2830 | 2534 | 2433 | -296 | -101 |
| occupancy（limiter） | 31.2% (waves) | 31.2% (waves) | 31.2% (waves) | 0 | 0 |

**结论（本段回答「收益来自 FMAD 还是 fast-math」）**：
1. 对 `cs_521283e5`，`FMAD-only` 单独带来 core **-2,078 (-2.24%)**，占 `full6a1` 总 core 改善（-5,877）的 **35.4%**；VOPD 行数 -296、RFL -154、scratch_* -141，但 scratch 字节 +16。
2. `full6a1` 相对 `fmadonly` 再降 core **-3,799**（占总改善 **64.6%**）、scratch **-432B**、RFL **-2,542**；不过 `full6a1` 相对 `fmadonly` 还包含 BinStrict/NaN 位检验与 Bfrev 折叠修复，不能直接全归给 NoNaNs/NoInfs。§13.3 的隔离 RGA 表明：**NoNaNs|NoInfs 子集本身零收益；增益主要来自完整 fast-math（含 UnsafeAlgebra）与 Bfrev 常量折叠的相互作用**。
3. 三版 VGPR 均为 256、occupancy 均为 31.2%，说明这组翻译改动没有解除 VGPR 上限/occupancy 受限；但 core、RFL、scratch 字节与指令显然已受翻译输入影响，**不能再称「驱动 RA 与翻译器无关」**。

### 13.2 全量 25,899 shader 的 0x1F 语义审计

- **方法**：把原 `Lower::may_produce_inf_or_nan`（深度 3、来源型判定）与 `const_f32_at_least`/`has_lower_bound`/`is_clamped_finite` 提升为 `Module` 方法，临时在 DXIL writer 对**实际写出 0x1F 的每条 f32 `Bin(Add|Sub|Mul)`** 逐操作数调它，按「非有限常量、未保护 div/rcp、log/exp、未保护 sqrt/rsqrt」拆来源；同时对 fp `Bin::SDiv`（实际写 0x18）统计分母是否安全。用 8 线程离线全量编译 25,899 键（7 个内置 1D fold CS 走 `--fold-1d-x4` 补测，共 **25,899/25,899** 审计行；临时审计代码已撤掉，不留在交付源码）。
- **全量汇总**（`docs/native/shader_xlat_cost_6a1_audit_summary.tsv`；完整 25,899 行在 `build/xlat/variant_results/audit6a1_full.tsv`，不随仓库提交）：

| 指标 | 数值 |
|---|---:|
| 总键 / 有 0x1F 的 shader / 至少 1 条可能 Inf-NaN 指令的 shader | 25,899 / 24,176 / **14,628**（占前者 60.5%） |
| 0x1F 指令总数 / 操作数槽位（2×） | **9,208,066** / 18,416,132 |
| 至少一侧操作数可能 Inf/NaN 的指令 | **720,049 (7.8198%)** |
| 可能 Inf/NaN 的操作数（来源可重复计次） | **828,484 (4.4987%)** |
| 两侧都可能 Inf/NaN 的指令 | 108,435 |
| 两侧均未检出 tracked 来源的指令（**不等于证明有限**） | 8,488,017 |
| 来源：rsqrt/sqrt / div-rcp / log-exp / 非有限常量 / 其他 | 471,796 / 241,636 / 119,108 / 27 / 0 |
| fp SDiv 0x18 指令 / 按该 helper 未证明安全分母 | 123,698 / 0 |
| 既有 FDivArcp（`v_rcp` 1-ULP 映射）总数 / 未证明安全分母 | 430,895 / 393,571 |

- **`cs_521283e5` 单项**：0x1F 指令 **452** 条；一侧可能 Inf/NaN **121 条（26.77%）**、操作数 **146/904（16.15%）**、两侧均可能 **25 条**；来源 div/rcp **18**、log/exp **1**、rsqrt/sqrt **127**、非有限常量 0；fp SDiv 0 条；FDivArcp 28 条（24 条分母未证明安全，属 `v_rcp_f32` 既有 1-ULP 硬件映射，不是 6A-1 新加标志）。该 shader 的 `unsafe_ops` 在 25,899 键中排 **第 1559**。
- **Top 20（按「至少一侧操作数可能 Inf/NaN 的 0x1F 指令数」降序；完整 key/name/各列见 `docs/native/shader_xlat_cost_6a1_audit_top20.tsv`）**：
  - 列：`# | key 前缀 | stage | 名称(截断) | 0x1F 指令 | 可能指令(比例) | 可能操作数 | 两侧均可能 | 来源 div/logexp/rsqrt/const | FDivArcp ops/unsafe_den（附列，非 0x1F 来源）`

| # | key | st | 名称(截断) | 0x1F | 可能指令 | 操作数 | 双可能 | div/log/rsq/const | arcp ops/den |
|---:|---|---:|---|---:|---:|---:|---:|---:|---:|
| 1 | `a62d11a6bef5…` | 2 | rtdirectionalshadows:CS_RTShadowTrace32Tem | 2752 | 720 (26.16%) | 870 | 150 | 108/204/558/0 | 144/126 |
| 2 | `b0e8dc468c12…` | 2 | rtdirectionalshadows:CS_RTShadowTrace32Tem | 2444 | 711 (29.09%) | 861 | 150 | 102/204/555/0 | 105/87 |
| 3 | `7e9f4d75149c…` | 2 | rtdirectionalshadows:CS_RTShadowTrace32HQ_ | 2153 | 710 (32.98%) | 860 | 150 | 103/204/553/0 | 94/79 |
| 4 | `9ee0d6f8fd87…` | 2 | rtdirectionalshadows:CS_RTShadowTrace32Tem | 2680 | 701 (26.16%) | 854 | 153 | 111/204/539/0 | 144/126 |
| 5 | `307c85a98da8…` | 2 | rtdirectionalshadows:CS_RTShadowTrace32HQ_ | 2093 | 694 (33.16%) | 844 | 150 | 107/204/533/0 | 94/79 |
| 6 | `6a22cbabc814…` | 1 | PS_DeferredTextured_4dbafe93_Wrapped | 1867 | 693 (37.12%) | 1056 | 363 | 981/0/75/0 | 54/45 |
| 7 | `8d36bcbc42e1…` | 1 | PS_MirrorReflectionDeferredTextured_5cbcac | 1917 | 693 (36.15%) | 1056 | 363 | 981/0/75/0 | 62/53 |
| 8 | `c1025d31fbc5…` | 1 | PS_DeferredTextured_4dbafe93_Wrapped | 1917 | 693 (36.15%) | 1056 | 363 | 981/0/75/0 | 62/53 |
| 9 | `c367e5e37d66…` | 1 | PS_DeferredTextured_AlphaClipNC_4dbafe93_W | 1878 | 693 (36.90%) | 1056 | 363 | 981/0/75/0 | 55/46 |
| 10 | `ca00bb690b59…` | 1 | PS_MirrorReflectionDeferredTextured_AlphaC | 1925 | 693 (36.00%) | 1056 | 363 | 981/0/75/0 | 63/54 |
| 11 | `d3a72dc28762…` | 1 | PS_MirrorReflectionDeferredTextured_AlphaC | 1878 | 693 (36.90%) | 1056 | 363 | 981/0/75/0 | 56/47 |
| 12 | `d56458920899…` | 1 | PS_DeferredTextured_AlphaClipNC_4dbafe93_W | 1925 | 693 (36.00%) | 1056 | 363 | 981/0/75/0 | 63/54 |
| 13 | `d8a6de640250…` | 1 | PS_MirrorReflectionDeferredTextured_5cbcac | 1867 | 693 (37.12%) | 1056 | 363 | 981/0/75/0 | 54/45 |
| 14 | `89db99696fc9…` | 2 | rtdirectionalshadows:CS_RTShadowTrace32Tem | 2372 | 693 (29.22%) | 844 | 151 | 105/204/535/0 | 104/86 |
| 15 | `6886df0f09d4…` | 1 | PS_TexturedLit_2f2b1ecc_Wrapped | 1866 | 690 (36.98%) | 1053 | 363 | 978/2/73/0 | 52/43 |
| 16 | `a43821238b09…` | 1 | PS_TexturedLit_2f2b1ecc_Wrapped | 1866 | 690 (36.98%) | 1053 | 363 | 978/2/73/0 | 52/43 |
| 17 | `83a1f5395988…` | 1 | PS_PuddleDetect_cf03bbb3_Wrapped | 1605 | 673 (41.93%) | 1037 | 364 | 979/0/58/0 | 61/51 |
| 18 | `5595bf8fa8a4…` | 1 | PS_VoxelizeVisiblity_225d1bd4_Wrapped | 1293 | 555 (42.92%) | 895 | 340 | 874/0/33/0 | 39/30 |
| 19 | `bbbfc89abb54…` | 1 | PS_VoxelizeVisiblity_225d1bd4_Wrapped | 1293 | 555 (42.92%) | 895 | 340 | 874/0/33/0 | 39/30 |
| 20 | `f4dc9420f3c9…` | 2 | standard_2lyr_curved_interior:CS_Raytracin | 4241 | 522 (12.31%) | 576 | 54 | 74/96/406/0 | 246/220 |
- **口径与限制（必须与结论一起读）**：
  1. `may_produce_inf_or_nan` 是**来源追踪**（depth=3，只覆盖 rsqrt/sqrt、未保护 div/rcp、log/exp、非有限常量及其浅层算术传播），**不是有限性证明**：它不覆盖 load/输入本身携带 NaN/Inf，不覆盖有限数加减乘溢出到 Inf，也不覆盖深层表达式。因此 `safe_ops=8,488,017` 只能叫「未检出 tracked 来源」，不能称「已证明有限」。
  2. 原版 `v_add_f32`/`v_sub_f32`/`v_mul_f32` 是严格 IEEE-754；6A-1 写入的 LLVM 3.7 FastMathFlags 为 `0x1F = UnsafeAlgebra(1)|NoNaNs(2)|NoInfs(4)|NoSignedZeros(8)|AllowReciprocal(16)`。NoNaNs/NoInfs 告诉驱动不会出现/产生 NaN/Inf，UnsafeAlgebra 允许重结合/收缩/恒等化简；`0x18 = NoSignedZeros|AllowReciprocal` 允许除变倒乘并改变 -0.0。即使被审计算作 safe 的操作，UnsafeAlgebra/NSZ/ARCP 仍会改变有限结果或舍入；**7.82% / 26.77% 是已能追溯出制造源的下限，不是安全边界。**
  3. c14314c 本身把显式 NaN 判定 `is_nan_f32`/`v_cmp_u/o` 改成整数位判断，正是为了不让上游 0x1F 把 NaN 测试折叠成常量——这本身就是 fast-math 会改变可观察语义的证据。

### 13.3 通用收窄方案、隔离 RGA 与「6A-1 应保留哪些标志」建议

- **收窄原型 `narrow`**：保留显式 FMAD 与既有 `v_rcp` 的 `FDivArcp`；对每条 fp Add/Sub/Mul，仅当两侧 `!may_produce_inf_or_nan(x,3)` 时写 **0x06 (NoNaNs|NoInfs)**，否则不写 flags；彻底去掉 UnsafeAlgebra/NoSignedZeros/AllowReciprocal；fp SDiv 不再写 0x18（严格除法）。这是题面示例的通用规则（无哈希特判），但如上所述仍不是有限性证明，只是缩小风险面。
- **为拆清各项做了额外隔离变体**（仍为 53 primary，全部 RGA 通过隐藏桌面与体检；表 `docs/native/shader_xlat_cost_6a1_isolation.tsv`，汇总 `docs/native/shader_xlat_cost_6a1_variant_summary.tsv`）：

| 变体 | 定义（都在隔离基线之上） | Σcore（53 primary） | cs5212 core | cs5212 VGPR/SGPR/scratch | cs5212 RFL |
|---|---|---:|---:|---|---:|
| pre6a1 | 无 6A-1 | 494,189 | 92,594 | 256/98/2400 | 23,800 |
| fmadonly | pre + 两处 FMAD | 491,076 | 90,516 | 256/98/2416 | 23,646 |
| nobfrev | full 的 FMAD+BinStrict/NaN 加固，但无 flags、无 Bfrev 折叠 | 491,806 | 90,520 | 256/98/2416 | 23,646 |
| flags_nobfrev | 上一行 + 0x1F/0x18（无 Bfrev 折叠） | 489,338 | 90,977 | 256/102/2416 | 23,599 |
| noflags | full 的 FMAD+加固+Bfrev 折叠，但无 flags | 502,207 | 100,921 | 256/104/1984 | 21,151 |
| narrow | noflags 但安全侧写 0x06、其余严格 | **502,207** | **100,921** | 256/104/1984 | 21,151 |
| full6a1 | 完整 c14314c（FMAD+0x1F/0x18+加固+Bfrev） | 485,078 | 86,717 | 256/102/1984 | 21,104 |

- **隔离 RGA 的关键读数**（严格按同一批 53 primary）：
  1. **`narrow` 与 `noflags` 在 53 个 primary 上逐 shader、逐指标完全相同**（Σcore 502,207、Σinst 649,606、ΣRFL 22,316、ΣSALU 122,190 等全同；cs5212 都是 core 100,921、`s_xor_b32` 16,459）。**只加 NoNaNs|NoInfs（0x06）不带来任何可测收益**，且仍带语义风险；收益需要 UnsafeAlgebra 等完整 fast-math 才会出现。
  2. **去掉 fast flags 但保留 Bfrev 常量折叠会造成 RGA 断崖**：`nobfrev → noflags` 全范围 Σcore **+10,401**，且这 +10,401 **全部来自 cs521283e5 一个 shader**（90,520→100,921）：SGPR 98→104（上限 106）、`s_xor_b32` 10→16,459（SGPR 交换风暴）、sched +8,263；其余 52 个 primary core 完全相同（0 差异）。
  3. **Bfrev 常量折叠与 fast flags 有强交互**：`flags_nobfrev → full6a1`（只加 Bfrev 折叠，flags 保持 0x1F）Σcore **-4,260**，也**只在 cs521283e5**（90,977→86,717，RFL -2,495，scratch 2416→1984B）；其他 52 个不变。无 flags 时它 +10,401，有完整 flags 时 -4,260。
  4. **纯 flags 效应（无 Bfrev 折叠）**：`nobfrev → flags_nobfrev` Σcore **-2,468**（29 改善 / 14 回退），但 cs521283e5 反而 **+457**（90,520→90,977）；主要改善来自 `cs_f2dd09fc -1190`、`cs_40a9a6b2 -396`、`cs_3a127a8a -336`、`cs_cb4401d4 -328`。
  5. **完整分解（Σcore，53 primary）**：`pre 494,189 → FMAD -3,113 → 加固 +730 → 无Bfrev的flags -2,468 → Bfrev与flags交互 -4,260 = full 485,078`（精确可加）。`cs_521283e5`：`92,594 → FMAD -2,078 → 加固 +4 → 无Bfrev的flags +457 → Bfrev×flags -4,260 = 86,717`。
- **建议（明确回答「6A-1 应保留哪些标志」）**：
  1. **保留：显式 FMAD 映射**（`v_fma*`、`v_fmac*`/`v_mac*`、非 legacy `v_mad*` 等→`dx.op.tertiary.f32(opcode 46)`）。它与原版单舍入融合乘加指令语义一致，在 53 primary 上稳定改善 26/53（合计 -3,113 core，cs5212 -2,078，回退仅 4 个且最多 +6 条）；不需要在普通 `fmul`/`fadd` 上加 fast-math。
  2. **不保留：普通 f32 Add/Sub/Mul 的 `0x1F`**，也**不保留 fp Div 的 `0x18`**。`NoNaNs|NoInfs` 单独（0x06）经 RGA 证明零收益（`narrow==noflags`）；`UnsafeAlgebra`/`NoSignedZeros`/`AllowReciprocal` 会改变 NaN/Inf、-0、重结合/收缩与除法舍入，无法用「两侧 may_produce=false」证明安全（loads/溢出/深层未覆盖）。若产品有明确快速数学授权，应作为独立选项整体开启并接受数值差异，不能作为严格平移默认。
  3. **保留：既有 `v_rcp_f32` 的 FDivArcp(1<<4)**（1-ULP 硬件 reciprocal 映射，不是 6A-1 新增）；`BinStrict`/NaN 位检验等加固可保留。
  4. **实现注意（通用、非哈希特判）**：若从 6A-1 中撤掉 fast flags，**必须同时撤掉 Bfrev 常量折叠修复**（或先修驱动 SGPR 分配），否则严格 FP 下 `cs_521283e5` 会出现上述 SGPR 交换风暴。Bfrev 折叠本身语义正确，但优化收益完全依赖 flags 交互。
- **本轮分支最终源码采用严格安全配置（`nobfrev` 等价）**：
  - `tools/shader_compiler/gfx10_dxil/src/emit/bitcode.rs`：`Op::Bin` 一律写 3 operand、不带 FastMathFlags；FMAD 的 `dx.op.tertiary.f32` 与 `FDivArcp` 不变；
  - `tools/shader_compiler/gfx10_dxil/src/emit/bitcode/opt.rs`：不常量折叠 `dx.op.unary.i32` opcode30（Bfrev），留待驱动；新增纯单测 `bfrev_constants_are_left_to_the_driver`（`cargo test -p gfx10_dxil --lib 'bitcode::opt::tests' --release`：**14 passed, 0 failed**）；
  - 清理了临时审计/重构/日志代码，无运行时机制、无按哈希特判。
  - 该配置的 RGA 预期即 `nobfrev` 行：53 primary Σcore 491,806（相对 pre6a1 **-2,383 / -0.48%**）、`cs_521283e5` core **90,520（-2,074 / -2.24%）**、scratch 2416B（+16B）、RFL 23,646（-154）、VGPR 256/SGPR 98/occupancy 31.2% 不变。**最终干净源码编译的 w64 全量包中，74 个范围 stage 的 DXIL 与 `nobfrev` RGA 变体哈希逐一相同（0 mismatch）**，所以该 RGA 数据就是最终实现的数据。
### 13.4 原题 8 条猜测在 `cs_521283e5` 上逐条结论

原版基线（`build/orig_dump/521283e50211e301e7faed9e0299dc22.orig.isa` + `build/xlat_audit_w64.tsv`）：W32、49 VGPR、101 SGPR、512 LDS、scratch 0、74,594 条指令、原版 occupancy 100%、`v_readfirstlane` 1,989、`v_readlane`/`v_writelane` 各 8、`v_mov_b32` 6,242、`v_cmp_ne_u32` 7、`v_mul_legacy_f32` 128、FMAs 337、`s_or_b32` 11,258、`s_and_b32` 4,121、`s_add_i32` 4,711、`s_mul_i32` 3,966、`s_brev_b32` 2,115、`s_getpc/setpc` 1,377 对、`s_load_dwordx4` 2,453、`buffer_load_format_x` 1,889。PC 基线（`pre6a1`）：256 VGPR、98 SGPR、512 LDS、scratch 2400B/4498 scratch 指令、100,064 条（core 92,594）、VALU 47,177、SALU 25,001、RFL 23,800、`s_mov_b32` 13,332、`v_swap` 2,816、`v_cmp_ne_u32` 4,047、`v_readlane` 4,870、VOPD 2,830 行、occupancy 31.2%。

| # | 猜测 | 结论 | 关键数字（cs_521283e5） | 简评 |
|---:|---|---|---|---|
| 1 | 16 位打包运算（`v_pk_*`/f16）被展开 | **不成立** | 原版 `v_pk_*`=0、f16 相关=2；PC 三版 `pk16=0`、f16=2；DXIL 无 f16 打包展开（全范围 f16 问题在其它 MatMul/PS，不在本 shader） | 本 shader 无 16 位打包负担 |
| 2 | 统一值丢失：SGPR->VGPR、readfirstlane/waterfall | **部分成立；根因重定位（见 §14）：边界/phi/RA 复制放大是主因，不是数据流 uniform 丢失** | SGPR 101->98、VGPR 49->256；RFL 1,989->23,800（×11.96，full 版仍 21,104）、`v_readlane` 8->4,870、`writelane` 8->86、`s_mov_b32` 100->13,332、`v_swap` 0->2,816、`v_cmp_ne_u32` 7->4,047；VALU 9,707->47,177、SALU 39,025->25,001；DXIL 仅 463 个显式 `waveReadLaneFirst`，PC 23,800 条 RFL 中约 23,337 条（98.1%）为驱动因 SGPR/域复制、phi/并行拷贝和寄存器分配插入 | RFL×11.96 现象成立，但 §14 复核证明主因为边界/phi/RA 复制放大而非数据流 uniform 丢失（直接 typed-load 仅 1.9%；给 load/scalar/phi 包 waveRead 均变差）；`full6a1` 的 RFL -2,696 / scratch -416B 仍说明翻译输入会显著影响该机制，但 VGPR 上限 256 与 occ 31.2% 未被解除 |
| 3 | 逐字精确降级：每指令写全部分量 + 条件写读旧值，拉长存活范围 | **不成立作为主因（机制存在但量小）** | 条件写 guard `Tag::Guard`/`dxil_guard_select` 仅 **23**（select 总数 436）；bitcast 816、extractvalue 541；优化后 DXIL 总函数指令约 15,142（含 br/phi/call）对比原版 74,594，没有「按分量膨胀」；DXIL 边界最大 live-in 133 个 SSA 值（平均 114），原版物理分配 101+49=150 | 23 条 guard 读旧值无法解释 +207 VGPR/2400B scratch/RFL 万级膨胀；长活跃/并行拷贝问题主要出现在驱动 SSA->机器 RA 阶段，而非条件写旧值 |
| 4 | 控制流结构化：非结构化跳转改写成标志变量，多出 VGPR/分支 | **不成立（无人工标志变量，也无分支膨胀；但 per-lane bool 展开归入 #2）** | DXIL 无 `switch`/合成状态标志变量，分支 **4,061** 条（条件 1,252 / 无条件 2,809）vs 原版 13,273；PC 分支 11,871（full 11,735）< 原版；真正自然循环回边（支配关系）原版 **11**、DXIL **11**、PC pre **10**（PC 大循环体 96,112/100,064 条=96.0%，非展开）；旧「488->9」是地址反向分支口径（488 个反向分支仅 132 个目标，多数为布局交叉边），不是循环数 | 分支没有变多；把 VCC/EXEC mask 变成 per-lane boolean/guard 会放大 v_cmp/v_cndmask/RFL，但那属于统一值与域转换问题 |
| 5 | 描述符访问：`s_load` vs heap index | **不成立（不是膨胀源）** | 原版 `s_load_dwordx4` 2,453 + `s_load_dwordx8` 31 + `s_buffer_load_dword` 37 -> PC `s_load_b128` 410 + `s_load_b256` 34 + `s_buffer_load_b32` 38；SMEM 类 2,546->517（-79.7%）；DXIL `createHandleFromHeap` 457 / `annotateHandle` 462 是堆 Handle 路径，不产生 VGPR 压力 | 加载次数/宽度反而下降；PC VGPR/RFL 与描述符访问无因果 |
| 6 | scratch/溢出：原版 0，PC 有 | **成立** | 原版 0 scratch / 49 VGPR / 101 SGPR / occ 100% -> PC pre 2400B / 4498 scratch 指令 / 256 VGPR / 98 SGPR / occ 31.2%；full6a1 1984B / 2499 条 / 256 VGPR / 102 SGPR / occ 31.2%；Bfrev×flags 交互单独把 scratch 2416->1984B、RFL -2,495、core -4,260；无 flags 保留 Bfrev 则 SGPR 104 触发 `s_xor_b32` 16,459 与 core +10,401 | 成立；但「纯驱动 RA 不可控」旧结论撤回：翻译输入与 RA 强耦合，VGP 256 上限本身仍主要由驱动分配策略决定 |
| 7 | `precise`/FMA：乘加被拆开不能 FMA；legacy_mul 融合不保守 | **部分成立；「乘加被拆开」已由 FMAD 修回，「处处 precise/legacy 不保守」非主因** | 原版 FMA 337、`v_mul_legacy_f32` 128；PC pre FMA 232、FMUL 436、FADD 450、legacy_mul 0；FMAD-only 把 147 对 mul+add 变成 FMAD（DXIL FMUL 472->325、FADD 199->52、tertiary 190->337），PC FMA 232->316、FMUL -70、FADD -94、core **-2,078**；`legacy_mul_is_plain` 只在可能 Inf/NaN 时加 0×x 守卫，未造成 RGA 膨胀 | FMAD 映射是稳定、语义贴合的收益（占 cs5212 总 core 改善 35.4%）；「处处 precise」未在此 shader 形成可测阻塞 |
| 8 | Wave64/Wave32 数据点 | **W32 匹配，非本 shader 损失源** | 原版 `wave64=false`->W32；三版 PC 全为 W32（wave 不一致 0）；`AVAILABLE_SGPRs=106`，使用 101（原版）/98（pre）/102（full）；VGPR 上限 256；本轮 53 primary 的 wave 不一致均为 0；4 个原被驱动选 W64 的 W32 CS 已由 #1 修回 W32；仍受宿主 W32->W64 限制的是 6 个图形 PS（不是 cs521283e5） | cs5212 的 occupancy 损失来自 VGPR 压力（256/31.2%），不是 wave 宽度错配；W64/W32 包差异见第 10 节 |

**对旧文的更正/撤回**：
- 旧 §5/§7.6 将 `cs_521283e5` 的 256 VGPR + 2400B scratch 归为「驱动展开/RA，翻译器侧无法控制」**不成立**：本轮翻译器层 6A-1/FMAD 改动使 core -5,877、scratch -416B、RFL -2,696；隔离变体更使 SGPR 在 98<->104 间切换并触发 0<->16,459 条 `s_xor_b32` / core 90,520<->100,921。正确表述是：**VGP 256/occ 31.2% 是驱动寄存器上限下的结果，但这个上限附近的分配对翻译输入高度敏感，可以通过通用规则改善或恶化**。
- 旧文「驱动展开循环 loops 488->9」**改为**：`488` 是 `parse_rga` 对地址反向分支的计数，不是自然循环；真正支配回边原版 11 / DXIL 11 / PC 10，PC 大循环仍包住 96% 指令，未发生数百次循环展开。

### 13.5 本轮最终验证、文件与限制

- **最终全量包（严格 FP + FMAD，无 0x1F/0x18、无 Bfrev 折叠，保留 c14314c 加固）**：
  - `build/final_nobfrev_w64.pak`（704.1 MB，`build/final_nobfrev_w64.log`：**25,899/25,899 Compiled+Validated，TranslateErr=0，ValidateErr=0**，109.60s）；
  - `build/final_nobfrev_w32.pak`（727.2 MB，`build/final_nobfrev_w32.log`：**25,899/25,899 Compiled+Validated，TranslateErr=0，ValidateErr=0**，115.15s）。
  - 对照：合并 full6a1 包 `build/merged_w64.pak`、`build/merged_w32.pak`（同 25,899 全过）保留供性能/数值对照；本轮两份最终包均走 queue 后台（`build/variants/queue_finalpack_driver.log`）。
- **测试**：`cargo test -p gfx10_dxil --lib 'bitcode::opt::tests' --release` -> **14 passed, 0 failed**（含新增 `bfrev_constants_are_left_to_the_driver`）；`cargo test -p gfx10_dxil --lib --no-run`、`cargo test -p shader_compiler --no-run` 编译通过；按硬约束未运行任何 GPU/WARP 测试体、未启动游戏、未真卡测帧。
- **主 worktree 只读桥守卫**（`cd <repo>; python tools/arch_guard/bridge_guard.py --report`，仅报告未改主树）：
  - runtime/ 总行数 **66,806**（native 58,546 / platform 8,234 / minidump 26）；桥特征标记 **9**（`run_cs211_guard` 4、`DepthUavBlitter` 5）；虚拟盘符桥 **0**；Xbox 风格导出项 **0**；
  - EXE 补丁 **1,192**（main.rs 861 + r2_08_patches.rs 331；改调导出 438 / 返回常量 159 / RawBytes·EmitStub 595）；离线禁用 **40**（hc_* 38、xgr_net_p_* 2；0x800704CF 37 / NULL 1 / InlineRet 2）；R2 剩余 **5**（R2-03/04/07/09/10，均标桥）。
- **本轮提交文件**：
  - 代码：`tools/shader_compiler/gfx10_dxil/src/emit/bitcode.rs`（严格 FP binary flags）、`tools/shader_compiler/gfx10_dxil/src/emit/bitcode/opt.rs`（停用 Bfrev 常量折叠 + 单测）；
  - 文档：本文件 §13 与顶部更正说明；
  - 数据表：`docs/native/shader_xlat_cost_6a1_variants.tsv`（53×三版）、`docs/native/shader_xlat_cost_6a1_isolation.tsv`（53×隔离变体）、`docs/native/shader_xlat_cost_6a1_variant_summary.tsv`、`docs/native/shader_xlat_cost_6a1_audit_top20.tsv`、`docs/native/shader_xlat_cost_6a1_audit_summary.tsv`；
  - 原始 25,899 行审计表、各版 RGA 原始输出、隐藏桌面日志与队列日志在 `build/xlat/variant_results/audit6a1_full.tsv`、`build/xlat/rga_variants/`、`build/xlat/rga_diag/`、`build/variants/queue_*.log`（不随仓库提交）。
- **遵从约束**：所有 RGA 批次通过 `<gpu-queue>/queue.ps1 -Run -Owner shaderxlat`，先跑 `gpu_healthcheck`，每条 RGA 经隐藏桌面包装且 `rga.log` 均含 `[HIDDEN_DESKTOP] ... desktop='WinSta0\gta6-bench'`；CPU 重活（25,899 全量审计、两全量包）也排队后台；未改主工作树 `<repo>`，未 force push/改历史/删 tag，未加运行时机制或按哈希特判。**帧耗时本轮未测（离线任务）。**

---

## 14. 统一值丢失复核与空边块折叠（任务 2，2026-12-17，提交 `2365b96`）

### 14.1 分类与数量（`cs_521283e5`）

以 `nobfrev` 严格基线为对照，先把原版/初译/驱动三段数据对齐。原版 `v_readfirstlane_b32` **1,989** 条、Program 13,890 块、66,501 条指令；翻译器 pre-opt Module 导出 **81,296** 个值，其中 `Reg::S` 来源 29,928、`Reg::V` 来源 5,863、结构值 45,505；Program scalar phi **3,966** 个（入参 12,185），相异入参的 scalar phi **2,809** 个、相同入参 1,147 个。最终 `nobfrev` DXIL 4,062 块、535 phis、463 个显式 `waveReadLaneFirst`、364 个 `bufferLoad`、66 个 `rawBufferLoad`、436 个 `select`、1,407 个 `icmp`。

| 类别 | 翻译侧数量（cs5212） | 驱动侧表现（PC SASS） | 结论 |
|---|---:|---|---|
| 显式 `v_readfirstlane -> waveReadLaneFirst` 桥接 | Program 1,989；pre-opt 1,989 个 `S<-V` waveRead；最终 DXIL 463（DCE 后） | 基线 RFL 23,646；到达定义源分类：`v_mov` 11,624（49.2%）、`scratch_load` 3,890（16.5%）、`v_cndmask` 3,077（13.0%）、入口/未定 2,808（11.9%）、`v_swap` 1,000（4.2%）、typed buffer load 444（1.9%）、其余算术约 0.8k | 直接 typed-load 广播只占 **1.9%**；RFL 爆炸主要是驱动复制/phi/RA 重放，不是显式 waveRead 不够 |
| phi / 合流和逐 lane `select` | scalar phi 3,966（2,809 差异入参）；基线 DXIL 535 phi；最终 v5 分歧分析：24 个 divergent 分支、191 个 divergent phi（其中 **10 个**全部入参一致但受 divergent 控制）、122 个 divergent select（45 个 cond 均匀） | 最大 join **222 前驱**、phi 15 种值；另一个 28 常量 phi；基线 4,062 块中 **2,408 个空 `br` 块**（2,321 个单前驱：618 无条件 +1,703 条件） | 数据流模型 v3 下 **0 个 `Reg::S` 值直接 divergent**；主要损耗来自 CFG 过渡块/phi 边界复制，使均匀值在 RA 阶段被搬运成 VGPR |
| `select` / guard | pre-opt `Reg::S` select 24 个，条件全为均匀/O；无 `S<-V` select；最终 436 select | PC `v_cndmask` 合计 1,969（基线） | 不是独立 uniform 泄漏源；由分散 phi/选择链和 RA 域转换共同放大 |
| 循环归纳 / 循环状态 | scalar phi 中大量循环携带；最终 24 个 divergent 分支 | micro_rfl m6（8 标量循环状态 + 循环 load+RFL）：17 RFL、0 scratch、0 `v_cmp`；m10/m11 真正每 lane 分歧状态：4 `v_cmp` + 4 `v_cndmask` + 2 RFL | 均匀循环状态本身可保住；真实分歧的 per-lane 状态必然向量化；本 shader 的大头不是归纳变量 |
| 统一地址 load / EXEC mask 标量化 | 最终 66 `rawBufferLoad`（多数常量/均匀索引），`loadrfl` 包 127 个标量 load 后仍无收益 | PC 约 72 条 `s_buffer_load_*`，驱动已把均匀 raw load 标量化 | 不是 loss；给 load 加广播反而更差 |
| 寄存器压力反馈（scratch / readlane / swap） | 基线 scratch 2,416B、readlane 4,015、writelane 86、`v_swap` 1,814 | `v_mov`/`scratch_load`/`v_swap`/`v_cndmask` 接着被 RFL 消费 | 空过渡块让每个 join 多出真实前驱块，驱动必须生成更多边界拷贝；这是本轮通用修法的靶点 |

**关键阴性实验（cs5212，单 RGA）**：
- `loadrfl`（给标量 buffer/code/memory 的 raw load 都包 `waveReadLaneFirst`）：core **91,884（+1,364）**，RFL 23,848（+202）。
- `scalarall`（给所有非 mask 的 `Reg::S` 写入包 `waveReadLaneFirst`）：core **92,593（+2,073）**，scratch 2,352，RFL 23,851。
- `phirfl`（给所有 `Reg::S` phi 结果包 waveRead）：core **94,527（+4,007）**，RFL 24,038。
- 结论：无脑把所有 scalar 写入/phi/load 标量广播会制造新的 RFL 与活得更长的 SGPR，**不正确**。
- 早期 `factor_phi_joins`（把 222 前驱按重复值分组成 15 入参）单独只 core 90,520→90,462（-58）、RFL +10；与 Bfrev 折叠一起虽能消除 XOR 风暴，但后来 `fold_empty_edges` 更直接且组合结果更好，故最终不保留该 pass。

### 14.2 三段对照片段（空边块 / phi 边界）

**原版**（`build/orig_dump/521283e5...orig.isa` 0x25xx 与 0x1468 附近）是直接标量比较与分支、标量寄存器搬运，没有分段空块：
```
002598 s_brev_b32 s12, 4
0025a0 v_readfirstlane_b32 s8, v13
0025a4 s_and_b32 s8, s8, s12
0025a8 s_cmp_eq_u32 s8, 0
0025ac s_cbranch_scc0 label_25C8
```
另一处 28 路 switch 链 `001468..0014a8` 为 `s_cmp_eq_u32 s74, k; s_cbranch_scc1 label_15D8; v_mov v18, const`，每条边直接是一个标量块。

**类别「typed buffer load -> 显式 waveRead」三段**：
- 原版（`00258c` 附近）：`buffer_load_format_x v13, ...; ...; v_readfirstlane_b32 s8, v13; s_and_b32 s8, s8, s12; s_cmp_eq_u32 s8, 0; s_cbranch_scc0 ...`。
- DXIL（`5212_nobfrev.ll` `%1730..%1735`）：`%1730 = call %dx.types.ResRet.f32 @dx.op.bufferLoad.f32(...)`；`%1731 = extractvalue ... 0`；`%1732 = bitcast float %1731 to i32`；`%1733 = call i32 @dx.op.waveReadLaneFirst.i32(i32 118, i32 %1732)`；`%1734 = and i32 %1729, %1733`；`%1735 = icmp ne i32 %1734, 0`。
- PC 基线（`nobfrev` ISA）：`buffer_load_b96 v[2:4], v2, s[12:15], null offen; s_wait_loadcnt 0x0; v_readfirstlane_b32 s1, v4; s_bfe_u32 s6, s1, 0x80008`。
- 结论：原版本来就有 1,989 条显式 RFL；最终 DXIL 的 463 条 waveRead 经驱动生成 23,646 条 RFL，其中到达定义直接来自 typed load 的只有 444 条（1.9%）。加广播/给 load 再包 waveRead 只会更差（见 14.1 阴性实验）。

**DXIL 基线**（`build/variants/5212_nobfrev.ll`，块 1530..1543）：27 个前驱是空 `br label %1543` 过渡块，合并块用 28 常量 phi 后立刻接 `waveReadLaneFirst`：
```
; <label>:1530
  br label %1543
...
; <label>:1543  ; preds = %1542, %1541, ... %1511
  %1544 = phi i32 [ 1, %1542 ], [ 4, %1541 ], [ 2, %1540 ], ... [ %1515, %1511 ]
  %1545 = call i32 @dx.op.waveReadLaneFirst.i32(i32 118, i32 %1544)
```
最大合流块 `%14204` 同样有 **222 个前驱、15 种不同入参**；其前驱中大量是空 `br` 块。

**PC 基线**（`build/xlat/rga_variants/nobfrev/cs_521283e5/gfx1201_out_comp.isa`，L1042..L1052）：驱动为这些空边/phi 逐个块补齐 VGPR->SGPR 拷贝，连续出现同样的 `v_readfirstlane` 桶：
```
L1042:
  v_readfirstlane_b32 s55, v199
  v_readfirstlane_b32 s53, v198
  s_branch L1051
L1043:
  v_readfirstlane_b32 s53, v198
  v_readfirstlane_b32 s55, v199
  s_branch L1051
L1044: ...（同样两条 RFL）
...
L1051:
  v_mov_b32_e32 v203, s52
```

### 14.3 通用原型：`fold_empty_edges`

实现位于 `tools/shader_compiler/gfx10_dxil/src/emit/bitcode/opt.rs`，作为 `Module::optimise` 末尾的通用 CFG 清理（不读环境变量、不按 shader 名/哈希特判、不加运行时机制）：
1. 从入口求可达块；只在可达图上统计前驱，避免把 Lower 遗留的不可达块写进可达 phi（首版曾因此触发 LLVM `Invalid record`，已修复并加回归单测）。
2. 找「无 phi、无 body、`br target`、恰有一个可达前驱 `p`」的空过渡块 `e`；要求 `p` 只引用 `e` 一次，且 `target` 的 phi 尚无来自 `p` 的项（否则跳过），若 `p` 的另一条边已直连 `target` 也跳过。
3. 把 `target` 的 phi 项 `e -> p`，把 `p` 的边重定向到 `target`，把 `e` 标记为不可达（`Ret`），增量维护前驱表并迭代至不动点。
4. 无任何指令被删除或改写语义；只减少空跳转与 phi 的边界块身份。

cs5212 结果：**4,062 块 → 1,743 块**，空 `br` 过渡块 **2,408 → 89**（折叠 2,319 个），非空主体块数保持 **1,654**；最大 phi 的 222 入参数仍保留（它反映真实原始前驱），但每条的边界块包装消失。

### 14.4 RGA 复测

**53 primary 汇总（严格 FP 基线 `nobfrev` 对照；RGA 只用于排序/方向，帧耗时未测）**：
| 指标 | `nobfrev` | `c_task2`（本提交） | 变化 |
|---|---:|---:|---:|
| Σcore | 491,806 | 490,709 | **-1,097（-0.22%）** |
| Σinst | 630,942 | 630,274 | -668 |
| ΣRFL | 24,811 | 24,177 | **-634（-2.56%）** |
| ΣVOPD | 21,406 | 19,699 | **-1,707（-7.97%）** |
| ΣVALU | 306,396 | 304,986 | -1,410 |
| Σscratch | 2,896B | 2,912B | +16B |
- 53 个 primary 逐 shader：**19 改善 / 13 回退 / 21 持平**；最大改善 `cs_3a127a8a -364`、`cs_521283e5 -356`、`cs_f75c3d45 -268`、`cs_7238682a -266`、`cs_c557e10e -248`、`cs_ff325958 -235`；回退最大 `cs_0f42d8e0 +491`、`cs_39f4c2a2 +292`、`cs_02ded43d +221`。

**`cs_521283e5` 单 shader**：
| 指标 | `nobfrev` | `c_task2` |
|---|---:|---:|
| core | 90,520 | **90,164（-356 / -0.39%）** |
| inst | 97,824 | 97,496 |
| RFL | 23,646 | **23,074（-572）** |
| VOPD | 2,534 | 2,486 |
| scratch | 2,416B | **2,400B** |
| SGPR / VGPR / occ | 98 / 256 / 31.2% | 102 / 256 / 31.2% |
| `v_cndmask` / `v_mov` / `v_swap` / `s_mov` | 1,969 / 9,113 / 1,814 / 13,014 | 1,832 / 9,611 / 1,769 / 13,016 |

### 14.5 验证

- 纯单测：`cargo test -p gfx10_dxil --lib "bitcode::opt::tests" --release` → **17 passed, 0 failed**（含新增 `empty_edge_blocks_fold_into_their_predecessor`、`empty_edge_fold_keeps_a_predecessor_already_in_the_phi`、`empty_edge_fold_ignores_unreachable_predecessors`，并更新 `a_branch_on_a_constant_goes_one_way` 的空块期望）；`cargo test -p gfx10_dxil --lib --no-run`、`cargo test -p shader_compiler --no-run` 编译通过。按硬约束未运行 GPU/WARP 测试体。
- 全量包（25899）：task2 提交源码重建 w64 **25899/25899（100.00%，116.69s，700.1 MB）**、w32 **25899/25899（100.00%，116.29s，723.3 MB）**，均 `TranslateErr=0, ValidateErr=0`。
- 归类：源码 CFG 结构通用修正；不改 FP 语义、不改运行时。

---

## 15. 严格语义下收回 Bfrev 折叠收益（任务 3，2026-12-17）

### 15.1 折叠常量怎么写进 DXIL、为什么会生成 16,459 条 `s_xor_b32`

`nobfrev` 中 `cs_521283e5` 共 **86 处** `dx.op.unary.i32(i32 30, i32 4)`（全部输入常量 `4`，bit-reverse 为 `0x20000000`，用于 bit29 测试）。`opt.rs` 的常量折叠把它写成 i32 字面量，DXIL 从：
```
%2584 = call i32 @dx.op.unary.i32(i32 30, i32 4)
%2585 = call i32 @dx.op.waveReadLaneFirst.i32(i32 118, i32 %2583)
%2586 = and i32 %2585, %2584
```
变为：
```
%2584 = call i32 @dx.op.waveReadLaneFirst.i32(i32 118, i32 %2583)
%2585 = and i32 %2584, 536870912
%2586 = icmp eq i32 %2585, 0
```
该折叠本身只影响 86 条整数 call，使 26 个相关 phi 被删；blocks/br/icmp 数不变。但在**没有空边块折叠的 `noflags` 变体**里，参与 bit 测试的值成为驱动可见的均匀 SGPR 后，SGPR 使用从 98 升到 **104/106**，AMD 后端在大量分支/环回边界为 SSA 目标寄存器生成循环并拷贝，用 3 条 XOR 实现无临时寄存器的双寄存器交换：
```
s_xor_b32 s10, s10, s49
s_xor_b32 s49, s10, s49
s_xor_b32 s10, s10, s49
```
`noflags` 中 `s_xor_b32` **16,459** 条（至少 874 个连续三元交换组，最长连续 36 条）、`s_wait_alu` 13,358、总指令 116,488、core 100,921；相对严格基线 core +10,401。按指令变化分解，Bfrev 折叠本身节省的 RFL/scratch/swap 等约为 **-6,048 core**，但 XOR 交换风暴 **+16,449** 条，净亏 +10,401。这就是旧文所说「没 flags 时 Bfrev 折叠触发 SGPR 交换悬崖」的机制。

### 15.2 通用写法：空边块折叠后重新启用整数 Bfrev 常量折叠

- 在 `opt.rs` 的 `simplify` 中恢复 `dx.op.unary.i32` opcode30 的常量折叠（输入输出均为运行时整数常量时折叠为 `x.reverse_bits()`；非常量调用保持原样）。
- 不写任何 FastMathFlags：`bitcode.rs` 的严格 FP 写出路径未改；Bfrev 是整数一元运算，不涉及 NaN/Inf/signed-zero。
- 与任务 2 的 `fold_empty_edges` 组合：空边块先被消掉，驱动不再在大量空边界块上形成 SGPR 循环并拷贝；`c_task3` 的 `s_xor_b32` 回到 **10 条**（0 个三元交换组），`s_wait_alu` 回落到 4,929，SGPR 102，strict FP 完全保留。
- 新单测 `bfrev_constants_fold_and_nonconstants_stay`：常量 `Bfrev(0x12345678)` 变 `0x1E6A2C48`，`undef` 输入的调用保留；`float_arithmetic_is_not_folded` 与全 opt 单测继续通过。

### 15.3 三段对照片段

- **原版** `002598`：`s_brev_b32 s12, 4; s_and_b32 s8, s8, s12; s_cmp_eq_u32 s8, 0; s_cbranch_scc0 ...`（标量 bit29 测试，随后分支）。
- **DXIL 未折叠 / 折叠**：见 15.1 两段（`call dx.op.unary.i32(30,4); and` versus `and ..., 536870912; icmp eq 0`）。
- **PC `noflags` 0xEB4 邻近**（交换风暴样本）：
```
000EB4 s_xor_b32 s10, s10, s49
000EC0 s_xor_b32 s49, s10, s49
000ED4 s_xor_b32 s10, s10, s49
```
- **PC 严格最终版 `c_task3`**：`s_xor_b32=10`，无交换三元组；同 shader 的 RFL 20,588、`v_swap` 1,474、`s_mov` 13,569。

### 15.4 RGA 复测（严格语义）

下表 RGA 仅作静态排序/方向；53 primary 口径与旧表一致（`role=primary`，不含 companion）：

| 变体 | 53 primary Σcore | cs5212 core | cs5212 RFL | cs5212 scratch | cs5212 SGPR/VGPR | 说明 |
|---|---:|---:|---:|---:|---|---|
| `nobfrev`（本分支严格基线） | 491,806 | 90,520 | 23,646 | 2,416B | 98 / 256 | 任务 2 前 |
| `c_task2`（空边块折叠） | 490,709 | 90,164 | 23,074 | 2,400B | 102 / 256 | 任务 2 提交 `2365b96` |
| `noflags`（严格+Bfrev，无空边折叠） | 502,207 | 100,921 | 21,151 | 1,984B | 104 / 256 | 旧 XOR 风暴 |
| `full6a1`（fast flags + FMAD + Bfrev） | 485,078 | 86,717 | 21,104 | 1,984B | 102 / 256 | 旧目标基线 |
| **`c_task3`（严格 + 空边块折叠 + Bfrev）** | **485,942** | **85,397** | **20,588** | **1,952B** | **102 / 256** | **本提交** |

- **`cs_521283e5` 达标**：严格语义下 core **85,397 ≤ full6a1 的 86,717**，超出目标 **-1,320（-1.52%）**；相对 `nobfrev` **-5,123（-5.66%）**，相对 `noflags` **-15,524（-15.38%）**。
- `c_task3` 相对 `c_task2`：53 primary 中 **仅 `cs_521283e5` 变化，其余 52 个逐指标完全相同**（仅 1 个改善、0 回退、52 持平）；cs5212 core **90,164→85,397（-4,767 / -5.29%）**、inst 97,496→92,399（-5,097）、RFL 23,074→20,588（-2,486）、VOPD 2,486→2,517（+31）、scratch 2,400→1,952B（-448B）、VALU 45,022→41,982（-3,040）、SALU 24,632→25,184（+552）、`n_scratch_ld` 3,371→1,909、`n_cndmask` 1,832→1,705、`v_mov` 9,611→8,913。
- `c_task3` 相对 `nobfrev`（53 primary）：Σcore **491,806→485,942（-5,864 / -1.19%）**；ΣRFL 24,811→21,691（-3,120）；ΣVOPD 21,406→19,730（-1,676）；Σscratch 2,896→2,464B（-432B）；19 改善/13 回退/21 持平。
- `c_task3` 相对 `full6a1`（53 primary）：Σcore **+864**（20 改善/24 回退/9 持平；因为其余 shader 没有 flags 的普通 FP 收益），但任务目标 `cs521283e5` 单 shader 从 86,717 降到 **85,397**；`full6a1` 的 fast-math 仍不进入严格配置。
- `c_task3` 相对 `noflags`：53 primary Σcore **-16,265（-3.24%）**；cs5212 **-15,524**，说明空边块折叠正是消除 SGPR 交换风暴的通用约束。

### 15.5 验证与约束

- 纯单测：`cargo test -p gfx10_dxil --lib "bitcode::opt::tests" --release` → **17 passed, 0 failed**（含 `bfrev_constants_fold_and_nonconstants_stay` 与 `float_arithmetic_is_not_folded`）；`cargo test -p gfx10_dxil --lib --no-run`、`cargo test -p shader_compiler --no-run` 通过。未运行 GPU/WARP 测试体。
- 全量包（25899）：`c_task3` 源码重建 w64 **25899/25899（100.00%，110.71s，699.1 MB）**、w32 **25899/25899（100.00%，119.17s，722.3 MB）**，均 `Compiled+Validated: 25899/25899, TranslateErr=0, ValidateErr=0`。
- 约束：只改 `tools/shader_compiler/gfx10_dxil/src/emit/bitcode/opt.rs` 与本文件；不写 FastMathFlags；无环境变量/哈希特判/运行时机制；未动 `<repo>`；未改历史/force push/删 tag；RGA 全部经 `queue.ps1 -Owner shaderxlat` 与隐藏桌面包装并含 `gpu_healthcheck`。
- **帧耗时本轮未测（离线任务）。**

## 16. r27 冻结城市真卡 A/B 记录：整帧被判据噪声淹没，ActivateRays 分 pass 无差（2026-12-17）

> 结论：冻结城市六趟（A/B 各三趟）虽然都通过了硬件、隐藏桌面、PSO 预热与 `d3d12_errors=0` 检查，但每趟的每帧 draw 数不同（同一包自身也在漂移），同包帧时差达 0.8 ms，三对 A/B 帧时差有正有负；因此**整帧平均帧时不能用来回答严格包（`5ce403f`）是否更快**。唯一直接相关的 `CS_ScreenProbes_ActivateRays` 分 pass 六趟全在 **0.680–0.688 ms**，A/B 无差；严格包没有在真卡上降低该 pass 的耗时。**不合并到 `master`**；严格包是否合并留给 [SHADER_PERF_CANDIDATES.md](SHADER_PERF_CANDIDATES.md) 第 0 项由反重力决定。

### 16.1 六趟冻结城市数据

来源：`build/runs/r27_fc/fc_p{1,2,3}_{A,B}/profile_report.txt`、`gta6_native.log`、`frame_times_3d.tsv`。参数 `-Teleport city_center -FreezeWorld 1 -FreezeMode a -FreezeAfterMs 18000 -PedDensity 0 -VehDensity 0`，profile 窗口 `t_settle=2..32 s`（30 s）。A 包为 master 6A-1（w64 SHA256 `0c290257…f20bd2`），B 包为 `5ce403f` 严格包（w64 SHA256 `8bc55ed1…03b1d2`），同一测试 EXE（SHA256 `c201c9e9…f3bce9166`）与 DLL。

| 对 | 包 | 每帧 draw（中位/常数） | 帧时均值 ms | Global GPU Busy ms | ActivateRays ms | GBuffer6RTV ms |
|---|---|---:|---:|---:|---:|---:|
| p1 A | 6A-1 | 4442 | 16.8492 | 15.716 | 0.680 | 2.428 |
| p1 B | strict | 4630 | 17.3341 | 16.195 | 0.684 | 2.565 |
| p2 A | 6A-1 | 4371 | 16.6851 | 15.539 | 0.686 | 2.307 |
| p2 B | strict | 4433 | 16.7683 | 15.626 | 0.685 | 2.355 |
| p3 A | 6A-1 | 4645 | 17.4860 | 16.333 | 0.687 | 2.540 |
| p3 B | strict | 4338 | 16.7750 | 15.620 | 0.688 | 2.351 |

- **冻结场景每趟 draw 数不同**：A 三趟为 `4442 / 4371 / 4645`（极差 274），B 三趟为 `4630 / 4433 / 4338`（极差 292）。同一趟内 draw 数恒定（min=median=max），但不同趟的间接剔除/绘制结果没有锁住，冻住的只是世界状态，不是每帧工作负载。
- **同包自身帧时差 0.8 ms**：A 三趟帧时 `16.685–17.486 ms`（极差 0.801 ms），Global GPU Busy `15.539–16.333 ms`（极差 0.794 ms）；B 三趟帧时 `16.768–17.334 ms`（极差 0.566 ms），Global GPU Busy `15.620–16.195 ms`（极差 0.575 ms）。三对 A→B 帧时差为 **+0.4849 / +0.0832 / −0.7110 ms**（有正有负），与 draw 数差方向也不一致；整帧 A/B 差值等于同包自身漂移，判据不可用。
- **ActivateRays 分 pass 一样**：六趟分别为 `0.680 / 0.684 / 0.686 / 0.685 / 0.687 / 0.688 ms`，总跨度仅 0.008 ms；三对 B−A 为 `+0.004 / −0.001 / +0.001 ms`。严格包没有降低该 pass 的真卡时间；整帧平均帧时也测不出 0.7 ms pass 上的细微差别。

### 16.2 同包像素对照（`r27_pix_control`）结论

按同一冻结参数运行（`-ProfileOn 1 -ProfAfterSettle 2.0:10.0 -MaxSeconds 120 -CapAfterSettle 8.00..11.60`），A 包跑两趟：`build/runs/r27_pix/pix_A` 与 `build/runs/r27_pix_control/pix_A2`（同 A 包、同缓存 SHA256 `4e7b271b…ab447e`、同 EXE/DLL）；B 包为 `build/runs/r27_pix/pix_B`。三趟各 44 张 2560×1440 抓帧，按最近 `t_settle` 一一匹配：

| 对照 | 抓帧对数 | MAE 中位（min–max） | 像素最大差中位 >64 的像素数 | 下采样 8× MAE 中位 |
|---|---:|---:|---:|---:|
| A1 vs A2（同 A 包重复） | 44 | **4.664**（3.924–4.692） | 67,554 | 3.290 |
| A1 vs B1（A vs 严格 B） | 44 | **3.349**（2.539–3.381） | 38,512 | 1.827 |
| A2 vs B1 | 44 | 4.077（3.293–4.114） | 51,864 | 2.637 |

全 44×44 抓帧对中取全分辨率最小 MAE：A1–A2 为 **3.8646**，A1–B1 为 **2.5148**，A2–B1 为 **3.2645**；A1/B1 有 8 个共同绝对帧号，MAE 3.3457–3.3995。三趟均 `Foreground fresh PSO compiles in 3D window: 0`、`fg_fresh_pso=(0/0/0)`、`d3d12_errors=0`。

**同包 A 的两次重复差（MAE 中位 4.664）反而大于 A 包与严格 B 的差（3.349）**，说明冻结城市抓帧仍有随运行/冻结时刻变化的场景状态（冻结时刻 `game_ms`、`game_gen` 等不同），不能用它把画面差归因于严格包或 `fold_empty_edges`。冻结城市像素 A/B 口径本轮判为**不可复现，不用于包判定**。

补充：newgame 同固定锚点（`t_anc=49.5/50.5/51.0/51.5/52.0s`，`/OutdoorCapSec` + `/AnchorExitSec=53.0`，A/B 各 5 张）A–B MAE 为 `1.275 / 2.955 / 2.713 / 1.470 / 1.403`；高值帧与全局红灯/闪光相位差一致（A/B 红通道均值差 ±4–5，30 组跨运行对照 MAE 与红通道差相关系数 0.811），相位对齐的 49.5/51.5/52.0 s 均 ≤1.470，低于第 26 轮严格包基准 1.561；newA–oldB 在 51.0 s 为 1.284、newB–oldB 在对齐帧为 1.243/1.381/1.422。没有观察到 `fold_empty_edges` 语义改坏像素的证据；像素记分同样受场景时变相位影响。

### 16.3 中止与未用于结论的 r27 任务

收到新的静态任务指令后，本窗口立即停止并解除所有 r27 排队/运行，不再启动真卡或 WARP。此前 `r27_fc_batch` 在 p1_B 启动后以 `0xC0000005` 退出（`d3d12_errors=0`、无 DeviceRemoved/无看门狗；与主线 native-port 正在复现的 RX 9070 city_walk 0xC0000005 同类）；`r27_drv_batch` 因 `r18_drive_lot` 不在当前分支 `tools/routes/teleport_presets.tsv` 而未进入游戏；`r27_fc_q1_A/B` 为探索趟。以上均不纳入结论。
