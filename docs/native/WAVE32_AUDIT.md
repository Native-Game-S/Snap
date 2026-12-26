# GTA VI 离线 Wave32 全量静态安全审计报告

面向 NVIDIA 等 `WaveLaneCountMax = 32` 主机架构，对 `shaders.rpf` + `game_scarlett_master.exe.bak` 中全部 **2,682** 个计算着色器（其中控制台 Wave64 CS **1,151** 个、原生 Wave32 CS **1,531** 个）开展修复前 / 修复后全量静态扫描。

> 审计工具：`shader_compiler --host-max-wave 32 --audit-wave32 <out.tsv>`（实现位于 `tools/shader_compiler/gfx10_dxil/src/emit/wave32_audit.rs`）。
>
> **2026-12-22 `master` 主线合入复验**：已将 `e875c3c`（仅保留非 `spirv` 路径并接入当前主线 `opt`/R56 SMH/R63 F-02/R64 F-03/R68 F-10）合入 `master` 并全量重跑复验：
> - `--audit-wave32` 全量 2,682 CS（1,151 控制台 Wave64）：`errors=0`，`total_risky_shaders=0`（A1/A2/A3/B/C 均为 `0`），路径分布精确一致（`lane_pairs(orig)=433`、`lane_pairs(no_early_bar)=11`、`exchange(orig)=6`、`half_contained=20`、`native_w32=1531`、`no_console_lanes=681`）；
> - `cargo test --release --offline -p gfx10_dxil wave32_equiv -- --test-threads=1`：`5/5 PASS`（`opt::tests` 33/33、`smh_time_reparam` 3/3、`weathering_stochastic_round` 3/3、`windnew_wake_dt` 3/3、`trailmap_stochastic_round` 3/3 全部通过）；
> - 全量双波重编 + Windows SDK `dxil.dll` 校验：Wave64 `25,905/25,905`（`TranslateErr=0, ValidateErr=0`）与合入前 `shaders.w64.dxil.pak` SHA-256 **逐字节完全一致**（`1d58571b...`，0 ULP / 0 字节回归）；Wave32 `25,905/25,905`（`TranslateErr=0, ValidateErr=0`，`shaders.w32.dxil.pak` SHA-256 `239beb2a...`），`rpf9_cooker cook-shaders` + `verify-shaders` 0 错 0 碰撞（`shaders.w32.rpf` TOC 签名更新至 `f90f3f4a...`）；
> - **未测项声明**：本机无 NVIDIA 显卡，**N 卡实机未测**，需 N 卡测试者使用新包复测。

## 1. 风险类别定义

| 类别 | 含义 | NVIDIA Wave32 实机后果 |
|---|---|---|
| **A1** (`A1_BARRIER`) | 最终 DXIL 中存在依赖非 group-uniform 条件（`WaveUniform` 或 `LaneVarying` 控制流，或 multi-wave 线程组在 `s_barrier` 前存在部分 wave 提前 `return`）的 `dx.op.barrier(GroupSync)` | NVIDIA `BAR.SYNC` 要求线程组内全部线程到达同一屏障，任一波次跳过即确定性 TDR（`0x887a0006` / LiveKernelEvent 141） |
| **A2** (`A2_LOOP`) | 为把 1 个控制台 Wave64 拆成 2 个主机 Wave32，经过 `without_early_outs` / `without_skips` / `widen` 改写后暴露出空 EXEC 非收敛循环，或多波次 `exchange` 引入非安全同步 | 线程在死循环中空转直至 GPU 看门狗超时，或跨半波交换死锁 |
| **A3** (`A3_IDLE_LDS`) | 被剥离跳过分支（`without_early_outs` / `without_skips` / `widen`）后，空闲 lane 执行未受 `EXEC` 保护的 `ds_read*`（LDS 越界读） | 读取未初始化/越界共享内存地址，污染计算或引发异常 |
| **B** (`B_SPIN`) | 多主机 wave 共享同一 LDS 时，控制台单波内自旋/CAS 等待（如 `64x1x1` 拆为 2x32）退化为跨主机 wave 忙等，违反无前向进展保证 | 在 Wave32 调度器下两个半波互相阻塞形成活锁/死锁 |
| **C** (`C_WIDTH`) | 控制台 Wave64 CS（`group > 32`）在降级到 32 宽度时未保持 64-lane 语义（`local_waves` / `own_bits` / 非 64-lane 宽度变化），导致循环退出条件依赖变窄后的波内规约/投票值 | 掩码/计数语义失真或循环提前/永不退出 |

## 2. 修复前 vs 修复后汇总

| 指标 | 修复前（`master` 基线 `1f55d87`） | 修复后（`nv/wave32-hang`） | 变化 |
|---|---:|---:|---:|
| 审计 CS 总数 | 2682 | 2682 | 0 |
| 控制台 Wave64 CS | 1151 | 1151 | 0 |
| 编译/审计错误数 | 0 | 0 | 0 |
| **总风险着色器数** | **316** | **0** | **-316** |
| **A1** 非 group-uniform GroupSync 屏障 | 74 | 0 | -74 |
| **A2** 不安全剥离/拓宽循环或跨半波交换 | 148 | 0 | -148 |
| **A3** 空闲 lane 无保护 LDS 读 | 116 | 0 | -116 |
| **B** 跨主机 wave 自旋等待 | 2 | 0 | -2 |
| **C** 循环退出依赖变宽后的波内值 | 122 | 0 | -122 |

### Lowering 路径分布对比

| 路径 | 修复前数量 | 修复后数量 | 说明 |
|---|---:|---:|---|
| `exchange(deep_skips)` | 19 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `exchange(deep_skips)+split_lds` | 4 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `exchange(deep_skips)+split_lds+lds_meet` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `exchange(no_early)` | 18 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `exchange(no_early)+split_lds` | 2 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `exchange(no_early)+split_lds+lds_meet` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `exchange(no_skips)` | 22 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `exchange(no_skips)+split_lds` | 14 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `exchange(no_skips)+split_lds+lds_meet` | 2 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `exchange(orig)` | 57 | 6 | 控制台 Wave64 CS，`group <= 32`（单主机波，零跨波屏障/交换） |
| `exchange(orig)+split_lds` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `exchange(orig)+split_lds+lds_meet` | 15 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `half_contained` | 22 | 20 | 控制台 Wave64 CS，仅含半波内（<=32）安全操作且无跨半波耦合 |
| `lane_pairs(no_early_bar)` | 0 | 11 | 先经 `ir::without_early_outs_before_barrier` 剥离 `s_barrier` 前的无副作用提前退出，再走 2-to-1 `lane_pairs` 降级 |
| `lane_pairs(orig)` | 0 | 433 | 2-to-1 lane-pair 通用降级：`[numthreads(ceil(G/64)*32, 1, 1)]` + `[WaveSize(32)]`，0 额外 LDS、0 额外组屏障 |
| `local_waves(orig)` | 17 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `native_w32` | 1531 | 1531 | 控制台原生 Wave32 CS（无需 64->32 转换） |
| `no_console_lanes` | 767 | 681 | 控制台 Wave64 CS，无跨 lane 语义且无需组内波级共享（直接按 32 宽度发射） |
| `split_lds(deep_skips)+split_lds+lds_meet` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `split_lds(no_early)+split_lds+lds_meet` | 7 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `split_lds(no_skips)+split_lds` | 27 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `split_lds(no_skips)+split_lds+lds_meet` | 15 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `split_lds(orig)+split_lds` | 2 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `split_lds(orig)+split_lds+lds_meet` | 59 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=1)` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=10)` | 2 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=10)+split_lds` | 3 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=11)+split_lds` | 3 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=12)` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=12)+split_lds` | 4 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=13)+split_lds` | 3 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=14)` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=14)+split_lds` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=15)` | 2 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=16)+split_lds` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=17)` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=19)+split_lds` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=2)+split_lds+lds_meet` | 4 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=20)+split_lds` | 2 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=23)+split_lds+lds_meet` | 2 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=24)+split_lds+lds_meet` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=25)` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=25)+split_lds` | 2 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=26)` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=26)+split_lds` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=28)` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=3)` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=3)+split_lds` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=3)+split_lds+lds_meet` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=32)+split_lds` | 2 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=36)+split_lds` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=4)` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=4)+split_lds` | 2 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=41)+split_lds` | 2 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=41)+split_lds+lds_meet+own_bits(1)` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=42)+split_lds+lds_meet+own_bits(1)` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=47)+split_lds` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=5)` | 2 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=5)+split_lds` | 2 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=51)` | 2 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=57)+split_lds` | 3 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=6)` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=6)+split_lds+lds_meet` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=64)+split_lds` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=7)` | 3 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=70)+split_lds` | 1 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=8)+split_lds` | 5 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=9)` | 2 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |
| `widen(widen_orig:b=9)+split_lds` | 2 | 0 | 旧版拆波/拓宽/跳过剥离/局域波路径（修复后已全部消除） |

## 3. 根因修复架构概述

本轮离线修复完全通用（**零哈希/名称特判、零循环截断、零运行时桥接**），一次性消除两类 NVIDIA Wave32 确定性挂死根因：

1. **2-to-1 `lane_pairs` 通用降级（`emit/lane_pairs.rs`）**：将需要 64-lane 语义或波内 LDS 通信的控制台 Wave64 CS（`group > 32`，共 444 个）映射为 `[numthreads(ceil(G/64)*32, 1, 1)]` + `[WaveSize(32)]`，每个主机 lane `l in 0..31` 同时模拟控制台 lane `l` 与 `l + 32`，维护精确 64-bit `(EXEC_LO, EXEC_HI)` 与波一致控制台 CFG。不需要把 1 个控制台 wave 拆成 2 个主机 wave，因此 **0 额外 LDS**、**0 额外 `GroupMemoryBarrierWithGroupSync`**，直接消除了 `CS_DefragHeap_ComputeRelocations`（`50cf28328b58053da89a8da01aa123c6`）的 `widen + split_lds` 挂死及全部 444 个复杂 Wave64 CS 的 A1/A2/A3/B/C 风险。
2. **屏障前无副作用提前退出剥离（`ir::without_early_outs_before_barrier`）**：全量审计额外发现 **11** 个多波次 CS 在 `s_barrier` 前存在 per-wave 提前退出（含 4 个 `CS_SSSPrefilter*` 与 `CS_AlphTransmissionPrefilterMip` 等 `16x16` 分块着色器，在 1920x1080 下因 `1080 % 16 = 8 != 0` 必然触发部分 wave 提前 return 而兄弟 wave 卡死在 `BAR.SYNC`）。新 pass 仅移除通向无副作用 `End` 链且另一分支可达 `s_barrier` 的 `execz`/`execnz`/`vccz`/`vccnz`/`scc0`/`scc1` 提前退出，使空闲波以 `EXEC = 0` 穿过屏障保持全组收敛；同时在 `host_max_wave() == 32` 下对 `Lower::ds` 的受保护 `ds_read*` 强制加 `begin_guarded` 防止空闲 lane 越界读 LDS，并在 `resource::Tracer` 中把指令级 `EXEC` guard 纳入 `known` 保持描述符分析精确。

### 重点命中 1：实机 TDR 定位着色器（`OP_EXACT op=115695`）

- **Key**: `50cf28328b58053da89a8da01aa123c6` (`vfx_triangleClip:CS_DefragHeap_ComputeRelocations_9e6def81_Wrapped`)
- **控制台属性**: `128x1x1`（2 个控制台 Wave64），LDS `4224` dwords
- **修复前**: 路径 `widen(widen_orig:b=32)+split_lds`，降级为 `128x1x1`（4 个主机 Wave32），LDS 膨胀到 `4229` dwords，sync barriers = `172`，风险 `A1_BARRIER(5)|A2_LOOP(11)|A3_IDLE_LDS(20)`
- **修复后**: 路径 `lane_pairs(orig)`，降级为 `64x1x1`（2 个主机 Wave32），LDS 保持 `4224` dwords，sync barriers = `5`，风险 `OK`

### 重点命中 2：本轮全量审计额外发现并根治的 11 个屏障前提前退出（1080p 死锁类）着色器

| Key | 着色器名称 | 控制台线程组 | 降级后线程组 | LDS (dw) | 修复前风险 | 修复后路径 | 修复后状态 |
|---|---|---:|---:|---:|---|---|---|
| `08cf9d0e64e3` | `subsurfacescatter:CS_SSSPrefilterFull_MaterialTiles_fd35c341_Wrapped` | `256x1x1` | `128x1x1` | 1152 | `A1_BARRIER(1)` | `lane_pairs(no_early_bar)` | `OK` |
| `4cd054fb6dd4` | `cascadeshadows_classify:CS_WriteRasterClassificationResults_71bbdf9d_Wrapped` | `1024x1x1` | `512x1x1` | 896 | `A2_LOOP(1)|A3_IDLE_LDS(3)` | `lane_pairs(no_early_bar)` | `OK` |
| `4e77ec49f6f5` | `ped_morphable_model_cs:CS_MorphableReconstructNormals_4cf9f97d_Wrapped` | `512x2x1` | `512x1x1` | 3072 | `A1_BARRIER(1)` | `lane_pairs(no_early_bar)` | `OK` |
| `662bafddc215` | `ped_standard_head_cs:CS_ReconstructBlendshapeNormals_409d09f7_Wrapped` | `256x2x1` | `256x1x1` | 1536 | `A1_BARRIER(1)` | `lane_pairs(no_early_bar)` | `OK` |
| `72adc02dfd7d` | `cascadeshadows_classify:CS_CalcRasterClassificationListCounts_71bbdf9d_Wrapped` | `1024x1x1` | `512x1x1` | 896 | `A2_LOOP(1)|A3_IDLE_LDS(14)` | `lane_pairs(no_early_bar)` | `OK` |
| `b5b838548eaa` | `alphaResolve:CS_AlphTransmissionPrefilterMip_610a2fad_Wrapped` | `256x1x1` | `128x1x1` | 128 | `A2_LOOP(1)|A3_IDLE_LDS(3)` | `lane_pairs(no_early_bar)` | `OK` |
| `b62a0e495ddf` | `subsurfacescatter:CS_SSSPrefilterFull_892603fe_Wrapped` | `16x16x1` | `128x1x1` | 1152 | `A1_BARRIER(1)` | `lane_pairs(no_early_bar)` | `OK` |
| `ba31885d78ed` | `subsurfacescatter:CS_SSSPrefilterHalf_MaterialTiles_fd35c341_Wrapped` | `256x1x1` | `128x1x1` | 1152 | `A1_BARRIER(1)` | `lane_pairs(no_early_bar)` | `OK` |
| `bf6696531175` | `cascadeshadows_classify:CS_WriteRTClassificationResults_71bbdf9d_Wrapped` | `1024x1x1` | `512x1x1` | 896 | `A2_LOOP(1)|A3_IDLE_LDS(3)` | `lane_pairs(no_early_bar)` | `OK` |
| `c70c145bbb81` | `subsurfacescatter:CS_SSSPrefilterHalf_892603fe_Wrapped` | `16x16x1` | `128x1x1` | 1152 | `A1_BARRIER(1)` | `lane_pairs(no_early_bar)` | `OK` |
| `fee94f6603eb` | `cascadeshadows_classify:CS_CalcRTClassificationListCounts_71bbdf9d_Wrapped` | `1024x1x1` | `512x1x1` | 896 | `A2_LOOP(1)|A3_IDLE_LDS(14)` | `lane_pairs(no_early_bar)` | `OK` |

## 4. 修复前全部 316 个风险着色器完整清单（修复后全部为 `OK`）

| # | Key | 着色器名称 | 线程组 (前 -> 后) | LDS | 修复前路径 | 修复前风险 | 修复后路径 | 修复后状态 |
|---:|---|---|---|---:|---|---|---|---|
| 1 | `013926188d6b` | `GpuParticleUpdate:CS_UpdateAttachMeshParticles_5e6b644d_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `exchange(no_skips)+split_lds` | `A2_LOOP(22)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 2 | `0261cede6b13` | `scattering_transmittance_system:CS_GenerateLightImportanceSampleVolume_fa145260_Wrapped` | `4x4x4` -> `4x4x4` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `no_console_lanes` | `OK` |
| 3 | `02712b985c42` | `GpuParticleEmit:CS_Emit_Dynamic_Model_Edge_bc12bdd6_Wrapped` | `64x1x1` -> `32x1x1` | 7552 | `widen(widen_orig:b=70)+split_lds` | `A1_BARRIER(1)|A2_LOOP(3)|A3_IDLE_LDS(119)` | `lane_pairs(orig)` | `OK` |
| 4 | `028a1499c3c5` | `WaterSimMgr:CS_CompositeSimDataIntoOutputTexture0110_7fda90fe_Wrapped` | `64x1x1` -> `64x1x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `no_console_lanes` | `OK` |
| 5 | `02c1bfdde072` | `scattering_transmittance_system:CS_GatherCubeSkipSky_85a379e5_Wrapped` | `8x8x1` -> `8x8x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `no_console_lanes` | `OK` |
| 6 | `03b722493145` | `WaterSimMgr:CS_CompositeSimDataIntoOutputTexture0001_7fda90fe_Wrapped` | `64x1x1` -> `64x1x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `no_console_lanes` | `OK` |
| 7 | `0588a5453226` | `sr_tracing:CS_RayPrePass_Water_SSR_5f27049d_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `exchange(deep_skips)+split_lds` | `A2_LOOP(2)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 8 | `05eebfcf064a` | `cascadeshadows_classify:CS_ShadowTileClassify_06677d61_Wrapped` | `8x6x1` -> `8x6x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 9 | `06e4f5c5dedd` | `sr_denoising:CS_UpscaleOpaque_38354a09_Wrapped` | `8x8x1` -> `8x8x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 10 | `07d1ccf33c9b` | `GpuParticleUpdate:CS_UpdateSkinnedAttachMeshTreeParticles_d5e6e48d_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `exchange(no_skips)+split_lds` | `A2_LOOP(43)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 11 | `08b22a658eed` | `DepthOfField:CS_TileClassificationNeighborhoodBoundary_38d976c4_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `exchange(no_early)` | `A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 12 | `08cf9d0e64e3` | `subsurfacescatter:CS_SSSPrefilterFull_MaterialTiles_fd35c341_Wrapped` | `256x1x1` -> `128x1x1` | 1152 | `no_console_lanes` | `A1_BARRIER(1)` | `lane_pairs(no_early_bar)` | `OK` |
| 13 | `0902ff8fb1de` | `firevbuffer:CS_EntityFireReduceClassification_Scalarized_95c47341_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `exchange(deep_skips)` | `A2_LOOP(30)` | `lane_pairs(orig)` | `OK` |
| 14 | `096aadd75ed1` | `sr_denoising:CS_BilateralBlurAndUpdateHistory_e877ef6e_Wrapped` | `8x8x1` -> `8x8x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 15 | `09e069b2bd61` | `scattering_transmittance_system:CS_DensityShadowMapMips_794dc819_Wrapped` | `8x8x1` -> `32x1x1` | 256 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(17)` | `lane_pairs(orig)` | `OK` |
| 16 | `0a3f53a28830` | `sr_denoising:CS_UpscaleWater_ca412508_Wrapped` | `8x8x1` -> `8x8x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 17 | `0c3c877486e6` | `compute_graph_ops:CS_ReduceProductTechnique_da205a95_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds+lds_meet` | `A3_IDLE_LDS(15)` | `lane_pairs(orig)` | `OK` |
| 18 | `0c9a1df6e174` | `grass_batch_floating_veg_tess:MSTS_VS_Transform_AddWaterSurfaceDelta_e4f46870_Wrapped` | `128x1x1` -> `64x1x1` | 3072 | `no_console_lanes` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 19 | `0cdbec124003` | `sr_denoising:CS_UpscaleOpaque_FrameStatistics_Standard_38354a09_Wrapped` | `8x8x1` -> `8x8x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 20 | `0d48bea1b0fd` | `cascadeshadows_classify:CS_ShadowTileBalanceRTCost_03da1e4a_Wrapped` | `8x6x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(18)` | `lane_pairs(orig)` | `OK` |
| 21 | `0d5b80e9b6b0` | `InstanceCulling:CS_Simple_BatchCullReflect_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(22)` | `lane_pairs(orig)` | `OK` |
| 22 | `0dd55b09668a` | `InstanceCulling:CS_Prop_BatchNoCull_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `local_waves(orig)` | `C_WIDTH(43)` | `lane_pairs(orig)` | `OK` |
| 23 | `0f1ed76d28f3` | `vfx_proj_decal_trail:CS_DefragHeap_ProcessFreeRequests_e72cb06f_Wrapped` | `1024x1x1` -> `1024x1x1` | 3072 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 24 | `0fc5f6c65590` | `scattering_transmittance_system:CS_GatherDensityAreaForReadBack_a706e555_Wrapped` | `4x4x4` -> `32x1x1` | 0 | `widen(widen_orig:b=4)` | `A2_LOOP(3)` | `lane_pairs(orig)` | `OK` |
| 25 | `0fd3e17bb543` | `InstanceCulling:CS_Prop_BatchCull_ImposterOnly_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(8)` | `lane_pairs(orig)` | `OK` |
| 26 | `11f20e64179a` | `shadowmask:CS_TraceShadowRays_Full_457a0336_Wrapped` | `8x8x1` -> `32x1x1` | 1152 | `widen(widen_orig:b=6)+split_lds+lds_meet` | `A2_LOOP(150)` | `lane_pairs(orig)` | `OK` |
| 27 | `13276950a464` | `compute_graph_ops:CS_ReduceL2NormTechnique_da205a95_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds+lds_meet` | `A3_IDLE_LDS(15)` | `lane_pairs(orig)` | `OK` |
| 28 | `13b16a9f9fd2` | `vfx_proj_decal_trail:CS_RelocateProjDecalTrailNodes_541d800e_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(orig)+split_lds+lds_meet` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 29 | `13e005e9939b` | `GpuParticleCollision:CS_CollisionDepthBased_4232c537_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `local_waves(orig)` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 30 | `141448845c42` | `weatherParticle:CS_Sort_252c5221_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 31 | `144e5ba6e51a` | `InstanceCulling:CS_Simple_BatchCull_ImposterOnly_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(5)` | `lane_pairs(orig)` | `OK` |
| 32 | `15acf142ded1` | `InstanceCulling:CS_Slod_BatchCull_ValidateInstInv_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(orig)+split_lds+lds_meet` | `C_WIDTH(47)` | `lane_pairs(orig)` | `OK` |
| 33 | `17b4cce80865` | `InstanceCulling:CS_Tree_BatchNoCull_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `widen(widen_orig:b=41)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 34 | `18aa94dfcc59` | `RiverSimPacket:CS_HighDetailDeltas_ComputeDeltas_e22c508a_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `split_lds(orig)+split_lds+lds_meet` | `A1_BARRIER(2)` | `lane_pairs(orig)` | `OK` |
| 35 | `193c1ef2d8f1` | `smh_accessory:CS_GenerateAccessories0_38e43a0b_Wrapped` | `64x1x1` -> `64x1x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 36 | `19db0c8992e7` | `GpuParticleEmit:CS_Emit_Dynamic_Model_bc12bdd6_Wrapped` | `64x1x1` -> `32x1x1` | 1152 | `widen(widen_orig:b=13)+split_lds` | `A1_BARRIER(2)|A2_LOOP(4)|A3_IDLE_LDS(22)` | `lane_pairs(orig)` | `OK` |
| 37 | `1adb3354e076` | `ambient_map:CS_AmbientMapSkyClassified32_5f10d278_Wrapped` | `32x2x1` -> `32x1x1` | 896 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(70)` | `lane_pairs(orig)` | `OK` |
| 38 | `1b09e725510e` | `firevbuffer:CS_EntityFireResolve_Scalarized_51389984_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `widen(widen_orig:b=6)` | `A1_BARRIER(2)|A2_LOOP(37)` | `lane_pairs(orig)` | `OK` |
| 39 | `1b0e5892c8b4` | `sr_denoising:CS_TemporalResolve1_Opaque_f60c8f41_Wrapped` | `8x8x1` -> `32x1x1` | 256 | `split_lds(orig)+split_lds+lds_meet` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 40 | `1b789656110e` | `vfx_proj_decal_trail:CS_UpdateProjDecalTrails_1eec4017_Wrapped` | `64x1x1` -> `64x1x1` | 0 | `no_console_lanes` | `C_WIDTH(92)` | `no_console_lanes` | `OK` |
| 41 | `1e3505a4e7df` | `lens_flares:CS_ScanMip2_4d199c44_Wrapped` | `8x8x1` -> `32x1x1` | 1152 | `widen(widen_orig:b=8)+split_lds` | `A3_IDLE_LDS(27)` | `lane_pairs(orig)` | `OK` |
| 42 | `1ed7e377d2f4` | `cascadeshadows_rendering:CS_ShadowRenderTiledMiscCB_9945271c_Wrapped` | `8x16x1` -> `64x1x1` | 0 | `exchange(deep_skips)` | `A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 43 | `1f4597795b56` | `sr_denoising:CS_TemporalResolveAlpha_ddeadbb3_Wrapped` | `8x8x1` -> `32x1x1` | 384 | `split_lds(no_early)+split_lds+lds_meet` | `A3_IDLE_LDS(14)|C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 44 | `1f79637ee2e1` | `ped_standard_muv_diffraction_secmo:CS_RaytracingResolve_ae7b7f3c_Wrapped` | `32x1x1` -> `32x1x1` | 0 | `native_w32` | `A2_LOOP(77)` | `native_w32` | `OK` |
| 45 | `1f8aa4fa99b9` | `indirect_diffuse_lighting:CS_GenerateRayBinOffsets_d9de1a55_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `exchange(no_skips)` | `A2_LOOP(4)` | `lane_pairs(orig)` | `OK` |
| 46 | `20cbd0dbb1fd` | `sr_tracing:CS_DeferredFallbacksAlpha_SkyProbe_99ec4412_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `widen(widen_orig:b=17)` | `A2_LOOP(3)` | `lane_pairs(orig)` | `OK` |
| 47 | `21be391c47a5` | `vfx_triangleClip:CS_RelocateVfxStartIndexLocationAlt_319b1d7e_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds+lds_meet` | `A1_BARRIER(1)|A2_LOOP(3)|A3_IDLE_LDS(3)|C_WIDTH(3)` | `lane_pairs(orig)` | `OK` |
| 48 | `21f6ffe95899` | `gimg_renderer:CS_GenerateGeomImagePatches_aa53488c_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `exchange(no_early)` | `A2_LOOP(2)` | `lane_pairs(orig)` | `OK` |
| 49 | `24126c14dc76` | `water_shading:CS_TransmissionVolumetrics_Tiled_ff333313_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `widen(widen_orig:b=10)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 50 | `2430276f80e6` | `GpuParticleUpdate:CS_DrawBatch_678d221c_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(2)` | `lane_pairs(orig)` | `OK` |
| 51 | `2431bbe7dc15` | `GpuParticleUpdate:CS_Visibility_7226f52c_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `widen(widen_orig:b=4)+split_lds` | `A3_IDLE_LDS(2)` | `lane_pairs(orig)` | `OK` |
| 52 | `247f07129caa` | `ped_standard_muv_diffraction:CS_RaytracingResolve_ae7b7f3c_Wrapped` | `32x1x1` -> `32x1x1` | 0 | `native_w32` | `A2_LOOP(77)` | `native_w32` | `OK` |
| 53 | `249eb100b09f` | `indirect_light_probes:CS_Primary_CompressHQ_7e6843c0_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(3)` | `lane_pairs(orig)` | `OK` |
| 54 | `253337388fcd` | `indirect_diffuse_lighting:CS_ScreenProbes_TraceRays_BVH_Shared_ShaderBinning_WithFar_1b4df702_Wrapped` | `64x1x1` -> `32x1x1` | 1024 | `widen(widen_orig:b=2)+split_lds+lds_meet` | `A2_LOOP(6)` | `lane_pairs(orig)` | `OK` |
| 55 | `25499787c473` | `water_micro_geom_renderer:CS_GenerateWaterPatchWritingJobs_a1e1507e_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `exchange(no_skips)` | `A2_LOOP(2)` | `lane_pairs(orig)` | `OK` |
| 56 | `2691f27cd31f` | `voxelization:CS_AccelerationVolume_faaae216_Wrapped` | `4x4x4` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(8)` | `lane_pairs(orig)` | `OK` |
| 57 | `26afa8de3fb1` | `compute_graph_ops:CS_VecMatMulAlignedOperation_5ccdaacf_Wrapped` | `4x64x1` -> `4x64x1` | 512 | `no_console_lanes` | `A1_BARRIER(1)` | `no_console_lanes` | `OK` |
| 58 | `277f659e06f0` | `GpuParticleEmit:CS_Emit_Dynamic_Model_Skinned_bc12bdd6_Wrapped` | `64x1x1` -> `32x1x1` | 1152 | `widen(widen_orig:b=13)+split_lds` | `A1_BARRIER(2)|A2_LOOP(4)|A3_IDLE_LDS(17)` | `lane_pairs(orig)` | `OK` |
| 59 | `28e72ab791bc` | `scattering_transmittance_system:CS_GatherCubePreBake_85a379e5_Wrapped` | `8x8x1` -> `8x8x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `no_console_lanes` | `OK` |
| 60 | `29a01bff31bd` | `vfx_triangleClip:CS_DefragHeap_Defrag_8607a609_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds+lds_meet` | `A1_BARRIER(1)|A2_LOOP(3)|A3_IDLE_LDS(3)|C_WIDTH(3)` | `lane_pairs(orig)` | `OK` |
| 61 | `2ad2d045bdd8` | `InstanceCulling:CS_Prop_BatchCullReflect_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `local_waves(orig)` | `C_WIDTH(43)` | `lane_pairs(orig)` | `OK` |
| 62 | `2b53ca687fa9` | `sr_denoising:CS_TemporalResolve2_Opaque_FrameStatistics_357e0818_Wrapped` | `8x8x1` -> `32x1x1` | 384 | `widen(widen_orig:b=10)+split_lds` | `A1_BARRIER(1)|A2_LOOP(1)|A3_IDLE_LDS(18)` | `lane_pairs(orig)` | `OK` |
| 63 | `2bc2d85e0a0d` | `vfx_proj_decal_trail:CS_SpawnLiquidTrail_SampleDecalRaycastPrePass_b839de07_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `exchange(deep_skips)` | `A2_LOOP(4)` | `lane_pairs(orig)` | `OK` |
| 64 | `2bcf0150bf97` | `ambient_map:CS_AmbientMapSkyLocal32_c5465f20_Wrapped` | `32x2x1` -> `32x1x1` | 896 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(70)` | `lane_pairs(orig)` | `OK` |
| 65 | `2cdc63c7d22a` | `vfx_proj_decal_trail:CS_BuildProjDecalTrailProjectionBoxInstances_2342df81_Wrapped` | `512x1x1` -> `256x1x1` | 5248 | `widen(widen_orig:b=11)+split_lds` | `A1_BARRIER(6)|A2_LOOP(101)|A3_IDLE_LDS(13)` | `lane_pairs(orig)` | `OK` |
| 66 | `303d0e6f414b` | `compute_graph_ops:CS_ReduceArgMinTechnique_da205a95_Wrapped` | `64x1x1` -> `32x1x1` | 384 | `split_lds(no_skips)+split_lds+lds_meet` | `A3_IDLE_LDS(45)` | `lane_pairs(orig)` | `OK` |
| 67 | `31005d8dde85` | `compute_graph_ops:CS_TransposeVecMatMulAlignedOperation_81003b08_Wrapped` | `256x1x1` -> `128x1x1` | 0 | `exchange(no_early)` | `A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 68 | `332d34126160` | `ped_standard_lod_skin:CS_RaytracingResolve_b1139868_Wrapped` | `32x1x1` -> `32x1x1` | 0 | `native_w32` | `A2_LOOP(54)` | `native_w32` | `OK` |
| 69 | `33f4d86f45f9` | `sr_tracing:CS_RayPrePass_Opaque_a80bdf75_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `exchange(no_skips)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 70 | `348df788ab54` | `InstanceCulling:CS_Slod_BatchCullReflect_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(orig)+split_lds+lds_meet` | `C_WIDTH(37)` | `lane_pairs(orig)` | `OK` |
| 71 | `35c625366c37` | `shadowmask:CS_RTConstantCostShadowsTileClassificationNormalCones_ade1dbeb_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `widen(widen_orig:b=28)` | `A2_LOOP(21)` | `lane_pairs(orig)` | `OK` |
| 72 | `370e87ce062b` | `GpuParticleEmit:CS_Emit_Dynamic_Model_AttachMesh_bc12bdd6_Wrapped` | `64x1x1` -> `32x1x1` | 1152 | `widen(widen_orig:b=11)+split_lds` | `A1_BARRIER(2)|A2_LOOP(3)|A3_IDLE_LDS(22)` | `lane_pairs(orig)` | `OK` |
| 73 | `3846e694cde8` | `vfx_proj_decal_trail:CS_DefragHeap_ComputeRelocations_9e6def81_Wrapped` | `128x1x1` -> `64x1x1` | 4224 | `widen(widen_orig:b=32)+split_lds` | `A1_BARRIER(5)|A2_LOOP(11)|A3_IDLE_LDS(20)` | `lane_pairs(orig)` | `OK` |
| 74 | `39451eff92bc` | `vfx_triangleClip:CS_RelocateVfxStartIndexLocation_3f358874_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(orig)+split_lds+lds_meet` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 75 | `39d2983b3f1a` | `cascadeshadows_rendering:CS_ShadowRenderTiledCascadesPPPC_9945271c_Wrapped` | `16x16x1` -> `128x1x1` | 0 | `widen(widen_orig:b=26)` | `A1_BARRIER(1)|A2_LOOP(5)` | `lane_pairs(orig)` | `OK` |
| 76 | `3ac2384965c9` | `vfx_proj_decal_vbuffer:CS_CompactScalarizedClassification_17baf515_Wrapped` | `1024x1x1` -> `512x1x1` | 128 | `exchange(orig)+split_lds+lds_meet` | `A1_BARRIER(2)|A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 77 | `3b0004fd8f2b` | `water_underwater_mask:CS_CombineFacingCountWithNearPlaneContribution_neither_BoundsCheck_39516af1_Wrapped` | `16x16x1` -> `16x16x1` | 128 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 78 | `3b3d6392023c` | `ambient_map:CS_AmbientMapSkyCB32_c5465f20_Wrapped` | `16x4x1` -> `32x1x1` | 896 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(70)` | `lane_pairs(orig)` | `OK` |
| 79 | `3c5267a4fd5e` | `vfx_lightningStrike:CS_Lightning_PointSelection_404c97e4_Wrapped` | `64x1x1` -> `32x1x1` | 256 | `split_lds(deep_skips)+split_lds+lds_meet` | `A3_IDLE_LDS(23)` | `lane_pairs(orig)` | `OK` |
| 80 | `3ce0becd5aa6` | `ambient_map:CS_AmbientMapSkyClassified64_5f10d278_Wrapped` | `64x1x1` -> `32x1x1` | 896 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(84)` | `lane_pairs(orig)` | `OK` |
| 81 | `3e3d6288d626` | `Scopes:CS_ComputeWaveform_ad480f2d_Wrapped` | `32x32x1` -> `32x32x1` | 4096 | `no_console_lanes` | `A1_BARRIER(1)|C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 82 | `3f60537a8603` | `water_micro_geom_renderer:CS_GenerateWaterPatches_a1e1507e_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `exchange(no_early)` | `A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 83 | `40a029004d95` | `scattering_transmittance_system:CS_GatherCubeSkipSkyPreBake_85a379e5_Wrapped` | `8x8x1` -> `8x8x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `no_console_lanes` | `OK` |
| 84 | `40b353b4a749` | `vfx_proj_decal_vbuffer:CS_ProjDecalResolve_Vectorized_466256e5_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `widen(widen_orig:b=5)` | `A1_BARRIER(1)|A2_LOOP(52)` | `lane_pairs(orig)` | `OK` |
| 85 | `413d66a05bcf` | `GpuParticleEmit:CS_Emit_Static_Model_76708c80_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds` | `A2_LOOP(2)|A3_IDLE_LDS(2)|C_WIDTH(2)` | `lane_pairs(orig)` | `OK` |
| 86 | `419462ab3635` | `lens_flares:CS_ScanMip1_8da49b1b_Wrapped` | `8x8x1` -> `32x1x1` | 1152 | `widen(widen_orig:b=8)+split_lds` | `A3_IDLE_LDS(27)` | `lane_pairs(orig)` | `OK` |
| 87 | `435f174b04dd` | `indirect_diffuse_lighting:CS_ScreenProbes_TraceRays_Fallback_edd71083_Wrapped` | `128x1x1` -> `64x1x1` | 0 | `exchange(no_skips)` | `A1_BARRIER(1)|A2_LOOP(2)` | `lane_pairs(orig)` | `OK` |
| 88 | `43b8fad2fa19` | `tiled_lighting:CS_PrescalarizeLightLoop_68be7063_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(5)` | `lane_pairs(orig)` | `OK` |
| 89 | `44d0765de209` | `sr_tracing:CS_RayPrePass_Alpha_SSR_a80bdf75_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `exchange(deep_skips)+split_lds` | `A2_LOOP(2)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 90 | `44fd3497cabd` | `compute_graph_ops:CS_TransposeVecMatMulOperation_5b98b712_Wrapped` | `256x1x1` -> `128x1x1` | 0 | `exchange(no_early)` | `A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 91 | `465a9275af3b` | `sr_tracing:CS_RayBudgeting_Cull_RayBinning_7e56ad0f_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `split_lds(no_early)+split_lds+lds_meet` | `A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 92 | `46be936ef419` | `smh_modify:CS_InterpolateStrandStyle_6f35e8e0_Wrapped` | `64x1x1` -> `64x1x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 93 | `4787aca4bc3c` | `vfx_proj_decal_trail:CS_SpawnLiquidTrail_RandomTriangle_2e783dc7_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `local_waves(orig)` | `C_WIDTH(14)` | `lane_pairs(orig)` | `OK` |
| 94 | `489fa6032f23` | `vfx_proj_decal_vbuffer:CS_ProjDecalResolve_Scalarized_466256e5_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `widen(widen_orig:b=5)` | `A2_LOOP(41)` | `lane_pairs(orig)` | `OK` |
| 95 | `4940669946a7` | `cascadeshadows_rendering:CS_ShadowRenderTiledMiscPPPC_9945271c_Wrapped` | `16x16x1` -> `128x1x1` | 0 | `exchange(deep_skips)` | `A2_LOOP(5)` | `lane_pairs(orig)` | `OK` |
| 96 | `4998aad07454` | `vfx_proj_decal_vbuffer:CS_ProjDecalReduceClassification_Scalarized_98508564_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `exchange(deep_skips)+split_lds+lds_meet` | `A2_LOOP(28)|A3_IDLE_LDS(5)` | `lane_pairs(orig)` | `OK` |
| 97 | `4a0baa52a507` | `firevbuffer:CS_CompactVectorizedClassification_9bab7524_Wrapped` | `1024x1x1` -> `512x1x1` | 128 | `exchange(orig)+split_lds+lds_meet` | `A1_BARRIER(2)|A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 98 | `4ccc7f86b920` | `DepthOfField:CS_MainBlur_446b3af2_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `lane_pairs(orig)` | `OK` |
| 99 | `4cd054fb6dd4` | `cascadeshadows_classify:CS_WriteRasterClassificationResults_71bbdf9d_Wrapped` | `1024x1x1` -> `512x1x1` | 896 | `exchange(no_skips)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(3)` | `lane_pairs(no_early_bar)` | `OK` |
| 100 | `4e13aa943c37` | `vfx_proj_decal_vbuffer:CS_ProjDecalReduceClassification_Vectorized_98508564_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `split_lds(no_early)+split_lds+lds_meet` | `A1_BARRIER(1)|A2_LOOP(30)|A3_IDLE_LDS(1)|C_WIDTH(31)` | `lane_pairs(orig)` | `OK` |
| 101 | `4e1ca4457018` | `sr_tracing:CS_GenerateRayBinOffsets_895d2139_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `exchange(no_skips)` | `A2_LOOP(4)` | `lane_pairs(orig)` | `OK` |
| 102 | `4e77ec49f6f5` | `ped_morphable_model_cs:CS_MorphableReconstructNormals_4cf9f97d_Wrapped` | `512x2x1` -> `512x1x1` | 3072 | `no_console_lanes` | `A1_BARRIER(1)` | `lane_pairs(no_early_bar)` | `OK` |
| 103 | `4efcb0969365` | `InstanceCulling:CS_Slod_BatchCull_ImposterOnly_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(orig)+split_lds+lds_meet` | `C_WIDTH(11)` | `lane_pairs(orig)` | `OK` |
| 104 | `4f66304fdaba` | `vfx_proj_decal_trail:CS_DefragHeap_RelocateAllocations_8e9fa4c4_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(orig)+split_lds+lds_meet` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 105 | `4fa58320d761` | `water_shading:CS_TransmissionVolumetrics_VolumePortalsOnly_bd25dcd5_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `widen(widen_orig:b=25)+split_lds` | `A2_LOOP(6)|A3_IDLE_LDS(2)` | `lane_pairs(orig)` | `OK` |
| 106 | `50cf28328b58` | `vfx_triangleClip:CS_DefragHeap_ComputeRelocations_9e6def81_Wrapped` | `128x1x1` -> `64x1x1` | 4224 | `widen(widen_orig:b=32)+split_lds` | `A1_BARRIER(5)|A2_LOOP(11)|A3_IDLE_LDS(20)` | `lane_pairs(orig)` | `OK` |
| 107 | `510150ec52f5` | `grass_batch_floating_veg_tess:MSTS_VS_Transform_AddWaterSurfaceDelta_af3ee992_Wrapped` | `128x1x1` -> `64x1x1` | 3072 | `no_console_lanes` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 108 | `515a19ae6a7a` | `water_micro_geom_renderer:CS_CullWaterPatches_225903e1_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `exchange(no_skips)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(2)` | `lane_pairs(orig)` | `OK` |
| 109 | `522fb6da61fb` | `GpuParticleEmit:CS_EmitCounts_Dynamic_Edge_7dc2171b_Wrapped` | `64x1x1` -> `32x1x1` | 7552 | `widen(widen_orig:b=64)+split_lds` | `A3_IDLE_LDS(110)` | `lane_pairs(orig)` | `OK` |
| 110 | `5266d07c32a1` | `weatherParticle:CS_Emit_9eb74dff_Wrapped` | `256x1x1` -> `256x1x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 111 | `5293a9ef184f` | `vfx_proj_decal_trail:CS_SpawnLiquidTrail_SampleDecalRaycastTriangleTest_931d49f0_Wrapped` | `64x1x1` -> `32x1x1` | 512 | `widen(widen_orig:b=20)+split_lds` | `A1_BARRIER(1)|A2_LOOP(4)|A3_IDLE_LDS(10)` | `lane_pairs(orig)` | `OK` |
| 112 | `53546733874a` | `indirect_diffuse_lighting:CS_ResolveVBuffer_Voxels_07b1ef79_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `widen(widen_orig:b=12)` | `A2_LOOP(5)` | `lane_pairs(orig)` | `OK` |
| 113 | `581dab2cd8bc` | `sr_tracing:CS_Tiling_Generate_Opaque_fe0149af_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `widen(widen_orig:b=4)+split_lds` | `A1_BARRIER(2)|A2_LOOP(1)|A3_IDLE_LDS(2)` | `lane_pairs(orig)` | `OK` |
| 114 | `586bfec082f0` | `vfx_proj_decal_hit_detection:CS_HitDetectionPreSkin_a3ca385e_Wrapped` | `256x1x1` -> `256x1x1` | 0 | `native_w32` | `A1_BARRIER(1)` | `native_w32` | `OK` |
| 115 | `5949a79a4e04` | `smh_draw_64:CS_VisHair_969c6f85_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 116 | `5dcbb6983791` | `vfx_proj_decal_trail:CS_DefragHeap_Defrag_8607a609_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds+lds_meet` | `A1_BARRIER(1)|A2_LOOP(3)|A3_IDLE_LDS(3)|C_WIDTH(3)` | `lane_pairs(orig)` | `OK` |
| 117 | `5e9fcef8720e` | `cascadeshadows_rendering:CS_ShadowRenderTiledCascadesCB_9945271c_Wrapped` | `8x16x1` -> `64x1x1` | 0 | `exchange(deep_skips)` | `A1_BARRIER(1)|A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 118 | `5f1d2f315d91` | `sr_denoising:CS_TemporalResolveWater_8a99acdb_Wrapped` | `8x8x1` -> `32x1x1` | 384 | `split_lds(no_early)+split_lds+lds_meet` | `A3_IDLE_LDS(14)` | `lane_pairs(orig)` | `OK` |
| 119 | `5f6d22cfe611` | `scattering_transmittance_system:CS_WorldSpaceFogVolumeClusters_044ebe89_Wrapped` | `4x4x4` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 120 | `61172940e72a` | `vfx_proj_decal_trail:CS_UpdateProjDecalTrailMeshIndices_3e94584f_Wrapped` | `64x1x1` -> `32x1x1` | 4224 | `widen(widen_orig:b=12)+split_lds` | `A1_BARRIER(2)|A2_LOOP(7)|A3_IDLE_LDS(5)` | `lane_pairs(orig)` | `OK` |
| 121 | `611ce2146def` | `meshlet_culling:CS_BatchCullPreSkinnedMeshlets_ParaboloidShadows_Prev_b589f3cd_Wrapped` | `128x1x1` -> `64x1x1` | 896 | `no_console_lanes` | `A1_BARRIER(1)` | `lane_pairs(orig)` | `OK` |
| 122 | `63b775331356` | `lens_flares:CS_GenerateNonPowerOfTwoAlongXMips_fc908f05_Wrapped` | `8x8x1` -> `32x1x1` | 256 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(22)` | `lane_pairs(orig)` | `OK` |
| 123 | `6628fe927786` | `ptx_prerender:ptfx_CS_PreRenderTrail_810902d3_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `exchange(no_skips)` | `A2_LOOP(2)` | `lane_pairs(orig)` | `OK` |
| 124 | `662bafddc215` | `ped_standard_head_cs:CS_ReconstructBlendshapeNormals_409d09f7_Wrapped` | `256x2x1` -> `256x1x1` | 1536 | `no_console_lanes` | `A1_BARRIER(1)` | `lane_pairs(no_early_bar)` | `OK` |
| 125 | `669bbf774efa` | `scattering_transmittance_system:CS_SkyRadianceCache_6349d88b_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `lane_pairs(orig)` | `OK` |
| 126 | `66c26c6cbf87` | `cascadeshadows_rendering:CS_ShadowRenderTiledMisc_9945271c_Wrapped` | `16x16x1` -> `128x1x1` | 0 | `exchange(deep_skips)` | `A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 127 | `68bf77351adc` | `cascadeshadows_rendering:CS_ShadowRenderTiledMiscAlphaPPPC_9945271c_Wrapped` | `16x16x1` -> `128x1x1` | 0 | `widen(widen_orig:b=25)` | `A2_LOOP(5)` | `lane_pairs(orig)` | `OK` |
| 128 | `690da83a51ef` | `scattering_transmittance_system:CS_Gather_77d4e34b_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `widen(widen_orig:b=9)` | `A2_LOOP(5)` | `lane_pairs(orig)` | `OK` |
| 129 | `69c8ca4f2530` | `sr_denoising:CS_TemporalResolveAlpha_894cc1c8_Wrapped` | `8x8x1` -> `32x1x1` | 384 | `split_lds(no_early)+split_lds+lds_meet` | `A3_IDLE_LDS(14)` | `lane_pairs(orig)` | `OK` |
| 130 | `6a1fea4a58b7` | `vfx_proj_decal_trail:CS_UpdateProjDecalTrailAttachment_Nodes_8780f578_Wrapped` | `64x1x1` -> `32x1x1` | 5760 | `widen(widen_orig:b=25)+split_lds` | `A1_BARRIER(1)|A2_LOOP(7)|A3_IDLE_LDS(33)|B_SPIN(1)` | `lane_pairs(orig)` | `OK` |
| 131 | `6ac03a0da9b6` | `InstanceCulling:CS_Tree_BatchCull_ImposterOnly_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `widen(widen_orig:b=12)+split_lds` | `A2_LOOP(4)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 132 | `6d23ee25d296` | `water_combined_reflections:CS_CombinedReflections_fcd8420c_Wrapped` | `8x8x1` -> `8x8x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `no_console_lanes` | `OK` |
| 133 | `6f799adc6052` | `GpuParticleEmit:CS_Emit_Static_Model_AttachMesh_76708c80_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(2)` | `lane_pairs(orig)` | `OK` |
| 134 | `7099a57fded1` | `water_shading:CS_TransmissionVolumetrics_Tiled_LocalLights_ff333313_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `widen(widen_orig:b=14)+split_lds` | `A2_LOOP(3)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 135 | `72620bc81cad` | `shadowmask:CS_GenerateShadowMasks_13d14336_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `widen(widen_orig:b=23)+split_lds+lds_meet` | `A2_LOOP(1)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 136 | `72adc02dfd7d` | `cascadeshadows_classify:CS_CalcRasterClassificationListCounts_71bbdf9d_Wrapped` | `1024x1x1` -> `512x1x1` | 896 | `exchange(no_skips)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(14)` | `lane_pairs(no_early_bar)` | `OK` |
| 137 | `7319ba01184f` | `WaterSimMgr:CS_CompositeSimDataIntoOutputTexture0111_7fda90fe_Wrapped` | `64x1x1` -> `64x1x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `no_console_lanes` | `OK` |
| 138 | `73682c7e5bb2` | `sr_tracing:CS_RayPrePass_Water_5f27049d_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `exchange(deep_skips)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 139 | `7396cccca7ee` | `cascadeshadows_rendering:CS_ShadowRenderTiledMiscHairAlpha_9945271c_Wrapped` | `16x16x1` -> `128x1x1` | 0 | `exchange(deep_skips)` | `A1_BARRIER(1)|A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 140 | `73c576b563fc` | `lens_flares:CS_GenerateNonPowerOfTwoAlongYMips_fc908f05_Wrapped` | `8x8x1` -> `32x1x1` | 256 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(22)` | `lane_pairs(orig)` | `OK` |
| 141 | `751492cab00e` | `sr_denoising:CS_TemporalResolve1_Alpha_68979fba_Wrapped` | `8x8x1` -> `32x1x1` | 384 | `split_lds(orig)+split_lds+lds_meet` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 142 | `754099447d21` | `lens_flares:CS_ScanMip3_eb67b668_Wrapped` | `8x8x1` -> `32x1x1` | 1152 | `widen(widen_orig:b=8)+split_lds` | `A3_IDLE_LDS(27)` | `lane_pairs(orig)` | `OK` |
| 143 | `76892e3e72c3` | `vfx_proj_decal_trail:CS_BuildProjDecalTrailVertexBufferFromNodes_f859fb73_Wrapped` | `512x1x1` -> `256x1x1` | 5248 | `widen(widen_orig:b=12)+split_lds` | `A1_BARRIER(6)|A2_LOOP(56)|A3_IDLE_LDS(16)` | `lane_pairs(orig)` | `OK` |
| 144 | `771a569dd528` | `InstanceCulling:CS_Tree_BatchCullReflect_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `widen(widen_orig:b=41)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 145 | `77510107217b` | `cascadeshadows_rendering:CS_ShadowRenderTiledCascadesAlphaPPPC_9945271c_Wrapped` | `16x16x1` -> `128x1x1` | 0 | `exchange(deep_skips)` | `A1_BARRIER(1)|A2_LOOP(5)` | `lane_pairs(orig)` | `OK` |
| 146 | `77e8be7372d9` | `WindNew:CS_ApplyAeroWakesToWindField_c3811a3f_Wrapped` | `4x4x4` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 147 | `794035129173` | `vfx_proj_decal_trail:CS_PackProjDecalTrailVertexBuffer_7eb90277_Wrapped` | `64x1x1` -> `32x1x1` | 3328 | `widen(widen_orig:b=11)+split_lds` | `A1_BARRIER(1)|A2_LOOP(5)|A3_IDLE_LDS(2)` | `lane_pairs(orig)` | `OK` |
| 148 | `79c4fc6d8f0b` | `sr_denoising:CS_BilateralBlur_e877ef6e_Wrapped` | `8x8x1` -> `8x8x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 149 | `7a59ebe37c5e` | `scattering_transmittance_system:CS_GatherCubeFar_85a379e5_Wrapped` | `8x8x1` -> `8x8x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `no_console_lanes` | `OK` |
| 150 | `7c35397190cf` | `vfx_proj_decal_trail:CS_SpawnLiquidTrail_RandomTriangleSampleDecal_2e783dc7_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `local_waves(orig)` | `C_WIDTH(18)` | `lane_pairs(orig)` | `OK` |
| 151 | `7eb8a546934b` | `GpuParticleSort:CS_GpuSorting_Sort_b886dbb9_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 152 | `7f3fd5637a3f` | `InstanceCulling:CS_Grass_BatchCull_ImposterOnly_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(5)` | `lane_pairs(orig)` | `OK` |
| 153 | `80367fe70116` | `trailmapCompute:CS_TrailMapProcessRendered_Indirect_cc3eafe9_Wrapped` | `8x8x1` -> `8x8x1` | 0 | `no_console_lanes` | `C_WIDTH(3)` | `no_console_lanes` | `OK` |
| 154 | `804931b5d947` | `vfx_proj_decal_trail:CS_RelocateProjDecalTrailAlt_51cfa5f1_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds+lds_meet` | `A1_BARRIER(1)|A2_LOOP(3)|A3_IDLE_LDS(3)|C_WIDTH(3)` | `lane_pairs(orig)` | `OK` |
| 155 | `80fc24c85c81` | `cascadeshadows_rendering:CS_ShadowRenderTiledCascadesAlphaCB_9945271c_Wrapped` | `8x16x1` -> `64x1x1` | 0 | `exchange(deep_skips)` | `A1_BARRIER(1)|A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 156 | `81935bbfe653` | `cascadeshadows_classify:CS_ShadowUnifiedClearRaster_6bcdd348_Wrapped` | `16x16x1` -> `128x1x1` | 128 | `exchange(no_skips)+split_lds+lds_meet` | `A1_BARRIER(2)|A2_LOOP(1)|A3_IDLE_LDS(4)` | `lane_pairs(orig)` | `OK` |
| 157 | `8204eac935aa` | `InstanceCulling:CS_Slod_BatchCull_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(orig)+split_lds+lds_meet` | `C_WIDTH(47)` | `lane_pairs(orig)` | `OK` |
| 158 | `82efc9920a95` | `lens_flares:CS_GenerateNonPowerOfTwoAlongXYMips_fc908f05_Wrapped` | `8x8x1` -> `32x1x1` | 256 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(22)` | `lane_pairs(orig)` | `OK` |
| 159 | `8325c22ac50a` | `InstanceCulling:CS_Grass_BatchCull_ValidateInstInv_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(33)` | `lane_pairs(orig)` | `OK` |
| 160 | `83a4b028c7b7` | `cascadeshadows_rendering:CS_ShadowRenderTiledMiscAlpha_9945271c_Wrapped` | `16x16x1` -> `128x1x1` | 0 | `exchange(deep_skips)` | `A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 161 | `846fb6fb5fa1` | `shadowmask:CS_GenerateShadowMasks_Raytraced_59d8d235_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `widen(widen_orig:b=23)+split_lds+lds_meet` | `A2_LOOP(1)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 162 | `84a3d658f538` | `scattering_transmittance_system:CS_CloudMultiScatteringCache_TimeSliced_bc6ea203_Wrapped` | `4x4x4` -> `32x1x1` | 256 | `split_lds(orig)+split_lds+lds_meet` | `C_WIDTH(2)` | `lane_pairs(orig)` | `OK` |
| 163 | `858a65f944eb` | `WaterSimMgr:CS_CompositeSimDataIntoOutputTexture0010_7fda90fe_Wrapped` | `64x1x1` -> `64x1x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `no_console_lanes` | `OK` |
| 164 | `85a2553f2094` | `ambient_map:CS_AmbientMapSky32_c5465f20_Wrapped` | `32x2x1` -> `32x1x1` | 896 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(70)` | `lane_pairs(orig)` | `OK` |
| 165 | `876d1d0b3afa` | `lens_flares:CS_GeneratePowerOfTwoMips_fc908f05_Wrapped` | `8x8x1` -> `32x1x1` | 256 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(22)` | `lane_pairs(orig)` | `OK` |
| 166 | `8775a41c70b5` | `sr_denoising:CS_TemporalResolveOpaque2_6297ed0c_Wrapped` | `8x8x1` -> `32x1x1` | 512 | `widen(widen_orig:b=5)+split_lds` | `A1_BARRIER(1)|A2_LOOP(1)|A3_IDLE_LDS(19)` | `lane_pairs(orig)` | `OK` |
| 167 | `87f6d16d1b30` | `scattering_transmittance_system:CS_GatherDiffusion_1c21c47a_Wrapped` | `4x4x4` -> `32x1x1` | 0 | `widen(widen_orig:b=3)` | `A2_LOOP(2)` | `lane_pairs(orig)` | `OK` |
| 168 | `8825d2c0ca86` | `compute_graph_ops:CS_ReduceMeanTechnique_da205a95_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds+lds_meet` | `A3_IDLE_LDS(13)` | `lane_pairs(orig)` | `OK` |
| 169 | `88d35b750af5` | `compute_graph_ops:CS_ReduceMaxTechnique_da205a95_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds+lds_meet` | `A3_IDLE_LDS(15)` | `lane_pairs(orig)` | `OK` |
| 170 | `897b1425bab3` | `InstanceCulling:CS_Grass_BatchCullReflect_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(22)` | `lane_pairs(orig)` | `OK` |
| 171 | `89901cfe6286` | `InstanceCulling:CS_Slod_BatchCull_ValidateInst_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(orig)+split_lds+lds_meet` | `C_WIDTH(47)` | `lane_pairs(orig)` | `OK` |
| 172 | `89a7c0c9801f` | `indirect_light_probes:CS_IrradianceCache_ShadeSecondary_185f8341_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `widen(widen_orig:b=41)+split_lds+lds_meet+own_bits(1)` | `A2_LOOP(15)|C_WIDTH(23)` | `lane_pairs(orig)` | `OK` |
| 173 | `89c535a8a70e` | `RiverSimPacket:CS_HighDetailDeltas_SelectOutputPatches_68426264_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds` | `A1_BARRIER(1)|A2_LOOP(1)|A3_IDLE_LDS(2)|C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 174 | `8a6ffcb6b64a` | `vfx_proj_decal_trail:CS_RelocateProjDecalTrail_02d72b70_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(orig)+split_lds+lds_meet` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 175 | `8abc323157ac` | `ambient_map:CS_AmbientMapSkyCB16_c5465f20_Wrapped` | `16x4x1` -> `32x1x1` | 896 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(56)` | `lane_pairs(orig)` | `OK` |
| 176 | `8b4b2a84eaed` | `water_micro_geom_renderer:CS_GenerateWaterPatches_WithLODStitching_a1e1507e_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `exchange(no_skips)` | `A2_LOOP(2)` | `lane_pairs(orig)` | `OK` |
| 177 | `8ba8969c970f` | `sr_tracing:CS_ResolveVolumetrics_a82a83f4_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `widen(widen_orig:b=7)` | `A2_LOOP(2)` | `lane_pairs(orig)` | `OK` |
| 178 | `8bead5a1537c` | `compute_graph_ops:CS_ReduceVarianceTechnique_da205a95_Wrapped` | `64x1x1` -> `32x1x1` | 256 | `split_lds(no_skips)+split_lds+lds_meet` | `A3_IDLE_LDS(30)` | `lane_pairs(orig)` | `OK` |
| 179 | `8c66a167cee6` | `InstanceCulling:CS_Prop_BatchCull_ValidateInst_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `local_waves(orig)` | `C_WIDTH(57)` | `lane_pairs(orig)` | `OK` |
| 180 | `8f1fdbf6836b` | `DepthOfField:CS_TileClassificationNeighborhoodBoundaryWithLookingGlassMask_38d976c4_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `exchange(no_early)` | `A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 181 | `8fa0bcb64efb` | `indirect_diffuse_lighting:CS_ScreenProbes_TraceRays_BVH_Shared_ShaderBinning_1b4df702_Wrapped` | `64x1x1` -> `32x1x1` | 1024 | `widen(widen_orig:b=2)+split_lds+lds_meet` | `A2_LOOP(4)` | `lane_pairs(orig)` | `OK` |
| 182 | `9055bac81c0a` | `cascadeshadows_rendering:CS_ShadowRenderTiledMiscHairAlphaPPPC_9945271c_Wrapped` | `16x16x1` -> `128x1x1` | 0 | `exchange(deep_skips)` | `A1_BARRIER(1)|A2_LOOP(5)` | `lane_pairs(orig)` | `OK` |
| 183 | `92328756091f` | `ptx_prerender:ptfx_CS_lightAtlas_Sprite_7939318e_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `widen(widen_orig:b=10)` | `A2_LOOP(2)` | `lane_pairs(orig)` | `OK` |
| 184 | `92bd2f8d4d60` | `meshlet_culling:CS_BatchCullPreSkinnedMeshlets_b589f3cd_Wrapped` | `128x1x1` -> `64x1x1` | 896 | `no_console_lanes` | `A1_BARRIER(1)` | `lane_pairs(orig)` | `OK` |
| 185 | `932bce408fee` | `indirect_diffuse_lighting:CS_ScreenProbes_TraceRays_BVH_Mixed_ShaderBinning_WithFar_1b4df702_Wrapped` | `64x1x1` -> `32x1x1` | 1024 | `widen(widen_orig:b=2)+split_lds+lds_meet` | `A2_LOOP(6)` | `lane_pairs(orig)` | `OK` |
| 186 | `959acb5885ce` | `sr_tracing:CS_GenerateRayBins_377fda37_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(2)` | `lane_pairs(orig)` | `OK` |
| 187 | `96145550a0c6` | `cascadeshadows_rendering:CS_ShadowRenderTiledCascadesCBPPPC_9945271c_Wrapped` | `8x16x1` -> `64x1x1` | 0 | `widen(widen_orig:b=51)` | `A1_BARRIER(1)|A2_LOOP(9)` | `lane_pairs(orig)` | `OK` |
| 188 | `97dccd39038a` | `smh_accessory:CS_GenerateAccessories6_38e43a0b_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `lane_pairs(orig)` | `OK` |
| 189 | `989efda2024b` | `ambient_map:CS_LightMapPropagate_e1d93478_Wrapped` | `8x8x1` -> `32x1x1` | 256 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(18)` | `lane_pairs(orig)` | `OK` |
| 190 | `98a714063756` | `compute_graph_ops:CS_ReduceArgMaxTechnique_da205a95_Wrapped` | `64x1x1` -> `32x1x1` | 384 | `split_lds(no_skips)+split_lds+lds_meet` | `A3_IDLE_LDS(45)` | `lane_pairs(orig)` | `OK` |
| 191 | `99798a66d266` | `ShallowWaterSim:CS_AssembleComputeList_8e2594b9_Wrapped` | `16x16x1` -> `128x1x1` | 128 | `exchange(no_skips)+split_lds` | `A1_BARRIER(1)|A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 192 | `9a5a0f6ed2dc` | `InstanceCulling:CS_Slod_BatchNoCull_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(orig)+split_lds+lds_meet` | `C_WIDTH(37)` | `lane_pairs(orig)` | `OK` |
| 193 | `9b08183fa70b` | `indirect_diffuse_lighting:CS_DeferredFallback_Fallback_20b5550e_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `widen(widen_orig:b=14)` | `A2_LOOP(3)` | `lane_pairs(orig)` | `OK` |
| 194 | `9b0f7621f98d` | `InstanceCulling:CS_Prop_BatchCull_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `local_waves(orig)` | `C_WIDTH(57)` | `lane_pairs(orig)` | `OK` |
| 195 | `9be8c531e735` | `vfx_proj_decal_trail:CS_SpawnLiquidTrail_RandomTriangleSampleDecal_Nodes_2e783dc7_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `local_waves(orig)` | `C_WIDTH(18)` | `lane_pairs(orig)` | `OK` |
| 196 | `9ce17085d57e` | `scattering_transmittance_system:CS_GatherCube_85a379e5_Wrapped` | `8x8x1` -> `8x8x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `no_console_lanes` | `OK` |
| 197 | `9ea12096f39f` | `WaterSimMgr:CS_CompositeSimDataIntoOutputTexture0011_7fda90fe_Wrapped` | `64x1x1` -> `64x1x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `no_console_lanes` | `OK` |
| 198 | `9eb864cfb637` | `InstanceCulling:CS_Prop_BatchCull_ValidateInstInv_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `local_waves(orig)` | `C_WIDTH(57)` | `lane_pairs(orig)` | `OK` |
| 199 | `9f89bc971c27` | `smh_accessory:CS_GenerateAccessories4_38e43a0b_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `lane_pairs(orig)` | `OK` |
| 200 | `a0794f7fe808` | `scattering_transmittance_system:CS_CloudMultiScatteringCache_bc6ea203_Wrapped` | `4x4x4` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `lane_pairs(orig)` | `OK` |
| 201 | `a2a83b0c5101` | `InstanceCulling:CS_Tree_BatchCull_ValidateInstInv_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `widen(widen_orig:b=57)+split_lds` | `A2_LOOP(5)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 202 | `a56f41197e2d` | `vfx_proj_decal_trail:CS_UpdateProjDecalTrailAttachment_8780f578_Wrapped` | `64x1x1` -> `32x1x1` | 5760 | `widen(widen_orig:b=36)+split_lds` | `A1_BARRIER(1)|A2_LOOP(7)|A3_IDLE_LDS(49)|B_SPIN(1)` | `lane_pairs(orig)` | `OK` |
| 203 | `a622b89afa11` | `vfx_proj_decal_vbuffer:CS_CompactVectorizedClassification_92c2c97a_Wrapped` | `1024x1x1` -> `512x1x1` | 128 | `exchange(orig)+split_lds+lds_meet` | `A1_BARRIER(2)|A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 204 | `a7e039c3f900` | `ambient_map:CS_AmbientMapSky16_c5465f20_Wrapped` | `16x4x1` -> `32x1x1` | 896 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(56)` | `lane_pairs(orig)` | `OK` |
| 205 | `a89e04ab7baf` | `GpuParticleEmit:CS_EmitCounts_Dynamic_Triangle_7dc2171b_Wrapped` | `64x1x1` -> `32x1x1` | 1152 | `split_lds(no_skips)+split_lds` | `A1_BARRIER(1)|A2_LOOP(1)|A3_IDLE_LDS(5)|C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 206 | `aa9d76a9d8fa` | `smh_modify:CS_CalculateFireVolumes_a6f00f51_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `exchange(no_early)` | `A1_BARRIER(1)|A2_LOOP(2)` | `lane_pairs(orig)` | `OK` |
| 207 | `aaae5257e0f7` | `tiled_lighting:CS_ClusterLightsWorldSpaceIntensityBased_07a2af12_Wrapped` | `4x4x4` -> `32x1x1` | 0 | `widen(widen_orig:b=7)` | `A2_LOOP(3)` | `lane_pairs(orig)` | `OK` |
| 208 | `abdf35fa8101` | `sr_denoising:CS_TemporalResolveWater_c36b4d91_Wrapped` | `8x8x1` -> `32x1x1` | 384 | `split_lds(no_early)+split_lds+lds_meet` | `A3_IDLE_LDS(14)|C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 209 | `ad2176629270` | `firevbuffer_emissive:CS_EntityFireResolve_Vectorized_1925c0d1_Wrapped` | `64x1x1` -> `64x1x1` | 0 | `half_contained` | `C_WIDTH(42)` | `half_contained` | `OK` |
| 210 | `ad3583f95b9b` | `ShallowWaterSim:CS_MinTimestepReduce_5447091c_Wrapped` | `16x16x1` -> `16x16x1` | 1024 | `no_console_lanes` | `A1_BARRIER(1)` | `no_console_lanes` | `OK` |
| 211 | `ad9b9601bb2b` | `sr_tracing:CS_RayPrePass_Opaque_SSR_a80bdf75_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `exchange(no_skips)+split_lds` | `A2_LOOP(2)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 212 | `af3843eb0cf9` | `tiled_lighting:CS_MaterialTiles_d49ba56b_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `split_lds(orig)+split_lds+lds_meet` | `C_WIDTH(2)` | `lane_pairs(orig)` | `OK` |
| 213 | `afbb18cf4920` | `gimg_renderer:CS_RasterizeGeomImageIndirectSW_b40f0415_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(4)` | `lane_pairs(orig)` | `OK` |
| 214 | `b19b0c1c3629` | `water_micro_geom_renderer:CS_GenerateWaterPatchWritingJobs_WithLODStitching_a1e1507e_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `exchange(no_skips)` | `A2_LOOP(2)` | `lane_pairs(orig)` | `OK` |
| 215 | `b30a8c4ee58b` | `GpuParticleEmit:CS_Emit_Dynamic_Model_AttachMesh_Skinned_bc12bdd6_Wrapped` | `64x1x1` -> `32x1x1` | 1152 | `widen(widen_orig:b=12)+split_lds` | `A1_BARRIER(2)|A2_LOOP(3)|A3_IDLE_LDS(17)` | `lane_pairs(orig)` | `OK` |
| 216 | `b470f8491ce7` | `scattering_transmittance_system:CS_Gather_Reference_77d4e34b_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `widen(widen_orig:b=9)` | `A2_LOOP(5)` | `lane_pairs(orig)` | `OK` |
| 217 | `b4d1127b0b11` | `GpuParticleEmit:CS_Emit_Static_Cylinder_76708c80_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(2)|C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 218 | `b500dd1ef96c` | `GpuParticleEmit:CS_Emit_Static_Box_76708c80_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(2)|C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 219 | `b5b78cafea9d` | `sr_denoising:CS_SpatialFilter_Std_be0b86ce_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(3)` | `lane_pairs(orig)` | `OK` |
| 220 | `b5b838548eaa` | `alphaResolve:CS_AlphTransmissionPrefilterMip_610a2fad_Wrapped` | `256x1x1` -> `128x1x1` | 128 | `widen(widen_orig:b=3)+split_lds+lds_meet` | `A2_LOOP(1)|A3_IDLE_LDS(3)` | `lane_pairs(no_early_bar)` | `OK` |
| 221 | `b62a0e495ddf` | `subsurfacescatter:CS_SSSPrefilterFull_892603fe_Wrapped` | `16x16x1` -> `128x1x1` | 1152 | `no_console_lanes` | `A1_BARRIER(1)` | `lane_pairs(no_early_bar)` | `OK` |
| 222 | `b6ce2f6ce84a` | `water_underwater_mask:CS_CombineFacingCountWithNearPlaneContribution_neither_39516af1_Wrapped` | `16x16x1` -> `16x16x1` | 128 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 223 | `b77ecbe0d5f3` | `compute_graph_ops:CS_ReduceSumTechnique_da205a95_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds+lds_meet` | `A3_IDLE_LDS(15)` | `lane_pairs(orig)` | `OK` |
| 224 | `b85d78dd26e6` | `vfx_triangleClip:CS_CollectTriangles_Meshlets_cb481f38_Wrapped` | `1024x1x1` -> `512x1x1` | 8192 | `local_waves(orig)` | `C_WIDTH(2)` | `lane_pairs(orig)` | `OK` |
| 225 | `b8d80d0aa4b2` | `avgLuminanceCompute:ColorDownsampleInitCS_76a3ce48_Wrapped` | `16x16x1` -> `128x1x1` | 1024 | `no_console_lanes` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 226 | `ba31885d78ed` | `subsurfacescatter:CS_SSSPrefilterHalf_MaterialTiles_fd35c341_Wrapped` | `256x1x1` -> `128x1x1` | 1152 | `no_console_lanes` | `A1_BARRIER(1)` | `lane_pairs(no_early_bar)` | `OK` |
| 227 | `ba3f4457c59d` | `compute_graph_ops:CS_ReduceStdTechnique_da205a95_Wrapped` | `64x1x1` -> `32x1x1` | 256 | `split_lds(no_skips)+split_lds+lds_meet` | `A3_IDLE_LDS(30)` | `lane_pairs(orig)` | `OK` |
| 228 | `bb07e51de3b9` | `lens_flares:CS_ScanMip0_bc5bc6d8_Wrapped` | `8x8x1` -> `32x1x1` | 1152 | `widen(widen_orig:b=8)+split_lds` | `A3_IDLE_LDS(35)` | `lane_pairs(orig)` | `OK` |
| 229 | `bb4284910ec3` | `sr_denoising:CS_UpscaleAlpha_065b39e5_Wrapped` | `8x8x1` -> `8x8x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 230 | `bbb12270190f` | `shadowmask:CS_DenoiseShadowMaskPoissonDiscPacked_e4fc30f2_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `exchange(no_skips)+split_lds` | `A1_BARRIER(8)|A2_LOOP(8)` | `lane_pairs(orig)` | `OK` |
| 231 | `bd0c0025f3ff` | `firevbuffer:CS_EntityFireReduceClassification_Vectorized_95c47341_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `exchange(no_early)` | `A2_LOOP(33)` | `lane_pairs(orig)` | `OK` |
| 232 | `bd15fd90130d` | `GpuParticleEmit:CS_Emit_Static_Model_Skinned_bc12bdd6_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(2)|C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 233 | `bd5fdf782561` | `firevbuffer:CS_EntityFireClassify_b6c4f632_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `exchange(deep_skips)` | `A2_LOOP(13)` | `lane_pairs(orig)` | `OK` |
| 234 | `bdf7e3a9601f` | `vfx_proj_decal_trail:CS_RemoveDecalSetTrails_14d9b3fc_Wrapped` | `64x1x1` -> `64x1x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `no_console_lanes` | `OK` |
| 235 | `be2ed5267ea5` | `vfx_proj_decal_trail:CS_SpawnLiquidTrail_RandomTriangle_Nodes_2e783dc7_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `local_waves(orig)` | `C_WIDTH(14)` | `lane_pairs(orig)` | `OK` |
| 236 | `bf6696531175` | `cascadeshadows_classify:CS_WriteRTClassificationResults_71bbdf9d_Wrapped` | `1024x1x1` -> `512x1x1` | 896 | `exchange(no_skips)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(3)` | `lane_pairs(no_early_bar)` | `OK` |
| 237 | `c03eff8906e3` | `shadowmask:CS_GenerateShadowMasks_SampleHairScreenSpace_13d14336_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `widen(widen_orig:b=19)+split_lds` | `A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 238 | `c0f4a23caaa3` | `InstanceCulling:CS_Tree_BatchCull_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `widen(widen_orig:b=57)+split_lds` | `A2_LOOP(5)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 239 | `c143868fdbb1` | `cascadeshadows_rendering:CS_ShadowRenderTiledCascades_9945271c_Wrapped` | `16x16x1` -> `128x1x1` | 0 | `exchange(deep_skips)` | `A1_BARRIER(1)|A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 240 | `c2e2f3460059` | `sr_denoising:CS_SpatialFilter_be0b86ce_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(3)` | `lane_pairs(orig)` | `OK` |
| 241 | `c336cc0a3994` | `avgLuminanceCompute:ColorDownsampleCS_76a3ce48_Wrapped` | `16x16x1` -> `128x1x1` | 1024 | `no_console_lanes` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 242 | `c40bd953096e` | `water_shading:CS_TransmissionVolumetrics_bd25dcd5_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `widen(widen_orig:b=26)+split_lds` | `A2_LOOP(6)|A3_IDLE_LDS(2)` | `lane_pairs(orig)` | `OK` |
| 243 | `c420e5ee8f9e` | `sr_denoising:CS_UpscaleOpaque_FrameStatistics_38354a09_Wrapped` | `8x8x1` -> `8x8x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 244 | `c50e8d3d5edd` | `cascadeshadows_rendering:CS_ShadowRenderTiledCascadesAlpha_9945271c_Wrapped` | `16x16x1` -> `128x1x1` | 0 | `exchange(deep_skips)` | `A1_BARRIER(1)|A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 245 | `c6c1d399a6e3` | `smh_draw_128:CS_VisHair_969c6f85_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 246 | `c70c145bbb81` | `subsurfacescatter:CS_SSSPrefilterHalf_892603fe_Wrapped` | `16x16x1` -> `128x1x1` | 1152 | `no_console_lanes` | `A1_BARRIER(1)` | `lane_pairs(no_early_bar)` | `OK` |
| 247 | `c7dca6ffbfbf` | `InstanceCulling:CS_Simple_BatchCull_ValidateInst_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(33)` | `lane_pairs(orig)` | `OK` |
| 248 | `c96a0cbf768c` | `smh_accessory:CS_GenerateAccessories7_38e43a0b_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 249 | `cb4a1bae60f8` | `water_combined_reflections:CS_CombinedReflectionsHQ_fcd8420c_Wrapped` | `8x8x1` -> `8x8x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `no_console_lanes` | `OK` |
| 250 | `cba79ed7e1b4` | `ptx_prerender:ptfx_CS_lightAtlas_Trail_7939318e_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `widen(widen_orig:b=10)` | `A2_LOOP(2)` | `lane_pairs(orig)` | `OK` |
| 251 | `cc6a325bc317` | `InstanceCulling:CS_Tree_BatchCull_ValidateInst_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `widen(widen_orig:b=57)+split_lds` | `A2_LOOP(5)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 252 | `cd2065fdd292` | `sr_denoising:CS_TemporalResolveOpaque_FrameStatistics_6297ed0c_Wrapped` | `8x8x1` -> `32x1x1` | 512 | `widen(widen_orig:b=5)+split_lds` | `A1_BARRIER(1)|A2_LOOP(1)|A3_IDLE_LDS(51)` | `lane_pairs(orig)` | `OK` |
| 253 | `cdbeec94723f` | `sr_denoising:CS_TemporalResolve1_Water_68979fba_Wrapped` | `8x8x1` -> `32x1x1` | 256 | `split_lds(orig)+split_lds+lds_meet` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 254 | `cdecb85eed97` | `smh_modify:CS_ProjDecalCut_6f35e8e0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `lane_pairs(orig)` | `OK` |
| 255 | `d1c8c2f388b8` | `compute_graph_ops:CS_DotOperation_a213b674_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(13)` | `lane_pairs(orig)` | `OK` |
| 256 | `d1dcf91ba065` | `ambient_map:CS_AmbientMapSkyClassified16_5f10d278_Wrapped` | `16x4x1` -> `32x1x1` | 896 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(56)` | `lane_pairs(orig)` | `OK` |
| 257 | `d1eb6821559a` | `GpuParticleEmit:CS_EmitCounts_WaterSim_52fb6d0c_Wrapped` | `32x32x1` -> `512x1x1` | 0 | `exchange(no_early)` | `A1_BARRIER(1)|A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 258 | `d226e56be510` | `WaterSimMgr:CS_CompositeSimDataIntoOutputTexture0101_7fda90fe_Wrapped` | `64x1x1` -> `64x1x1` | 0 | `no_console_lanes` | `C_WIDTH(2)` | `no_console_lanes` | `OK` |
| 259 | `d25017ba71c7` | `cascadeshadows_rendering:CS_ShadowRenderTiledMiscHairPPPC_9945271c_Wrapped` | `16x16x1` -> `128x1x1` | 0 | `exchange(deep_skips)` | `A2_LOOP(5)` | `lane_pairs(orig)` | `OK` |
| 260 | `d5041666113e` | `meshlet_culling:CS_BatchCullPreSkinnedMeshlets_ParaboloidShadows_b589f3cd_Wrapped` | `128x1x1` -> `64x1x1` | 896 | `no_console_lanes` | `A1_BARRIER(1)` | `lane_pairs(orig)` | `OK` |
| 261 | `d72a21d5c94d` | `InstanceCulling:CS_Simple_BatchNoCull_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(22)` | `lane_pairs(orig)` | `OK` |
| 262 | `d7c29456c471` | `compute_graph_ops:CS_BiasedDotOperation_e3cfc971_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds` | `A3_IDLE_LDS(13)` | `lane_pairs(orig)` | `OK` |
| 263 | `d98bce24b989` | `smh_accessory:CS_GenerateAccessories5_38e43a0b_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 264 | `da34c5611114` | `GpuParticleEmit:CS_Emit_WaterSim_52fb6d0c_Wrapped` | `32x32x1` -> `512x1x1` | 0 | `exchange(no_early)` | `A1_BARRIER(1)|A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 265 | `db3bff2b4324` | `InstanceCulling:CS_Grass_BatchCull_ValidateInst_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(33)` | `lane_pairs(orig)` | `OK` |
| 266 | `dba59a0d9f3f` | `indirect_diffuse_lighting:CS_ScreenProbes_ActivateProbes_9083c094_Wrapped` | `8x8x1` -> `8x8x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 267 | `dc5a0dfd197a` | `firevbuffer_emissive:CS_EntityFireResolve_Scalarized_1925c0d1_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `exchange(deep_skips)` | `A1_BARRIER(2)|A2_LOOP(37)` | `lane_pairs(orig)` | `OK` |
| 268 | `dd425ed74e13` | `vfx_triangleClip:CS_DefragHeap_RelocateAllocations_8e9fa4c4_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(orig)+split_lds+lds_meet` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 269 | `dd607f0436e0` | `tiled_lighting:CS_ClusterLightsWorldSpace_07a2af12_Wrapped` | `4x4x4` -> `32x1x1` | 0 | `widen(widen_orig:b=7)` | `A2_LOOP(3)` | `lane_pairs(orig)` | `OK` |
| 270 | `ddbf5bcdd327` | `sr_denoising:CS_TemporalResolve1_Opaque_FrameStatistics_f60c8f41_Wrapped` | `8x8x1` -> `32x1x1` | 384 | `widen(widen_orig:b=10)+split_lds` | `A1_BARRIER(1)|A2_LOOP(2)|A3_IDLE_LDS(18)` | `lane_pairs(orig)` | `OK` |
| 271 | `de921085666a` | `EntityMask:CS_EntityMaskEdgeFade_99e38014_Wrapped` | `8x8x1` -> `32x1x1` | 256 | `split_lds(no_early)+split_lds+lds_meet` | `A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 272 | `df45402dff31` | `compute_graph_ops:CS_VecMatMulOperation_289cde74_Wrapped` | `4x64x1` -> `4x64x1` | 512 | `no_console_lanes` | `A1_BARRIER(1)` | `no_console_lanes` | `OK` |
| 273 | `df7e0b51b5af` | `water_micro_geom_renderer:CS_CullWaterPatchesUsingCalmingInfo_225903e1_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `exchange(no_skips)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(2)` | `lane_pairs(orig)` | `OK` |
| 274 | `e102a35d69ef` | `compute_graph_ops:CS_QuantizeU8Operation_6f4651fd_Wrapped` | `1024x1x1` -> `1024x1x1` | 0 | `no_console_lanes` | `A1_BARRIER(1)` | `no_console_lanes` | `OK` |
| 275 | `e178e9b7546f` | `trailmapCompute:CS_TrailMapProcessRenderedShallow_Indirect_0c0e144d_Wrapped` | `8x8x1` -> `8x8x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 276 | `e1f3f45f55ad` | `vfx_proj_decal_trail:CS_SpawnLiquidTrail_SampleDecalRaycastTriangleTest_Nodes_931d49f0_Wrapped` | `64x1x1` -> `32x1x1` | 512 | `widen(widen_orig:b=8)+split_lds` | `A1_BARRIER(1)|A2_LOOP(4)|A3_IDLE_LDS(10)` | `lane_pairs(orig)` | `OK` |
| 277 | `e2f218c06ad4` | `meshlet_culling:CS_BatchCullPreSkinnedMeshlets_Prev_b589f3cd_Wrapped` | `128x1x1` -> `64x1x1` | 896 | `no_console_lanes` | `A1_BARRIER(1)` | `lane_pairs(orig)` | `OK` |
| 278 | `e387b84fdc0c` | `cascadeshadows_rendering:CS_ShadowRenderTiledCascadesAlphaCBPPPC_9945271c_Wrapped` | `8x16x1` -> `64x1x1` | 0 | `widen(widen_orig:b=51)` | `A1_BARRIER(1)|A2_LOOP(9)` | `lane_pairs(orig)` | `OK` |
| 279 | `e491942bdcb5` | `GpuParticleEmit:CS_Emit_Dynamic_Model_EdgeHashGrid_bc12bdd6_Wrapped` | `64x1x1` -> `32x1x1` | 1152 | `widen(widen_orig:b=13)+split_lds` | `A1_BARRIER(2)|A2_LOOP(5)|A3_IDLE_LDS(16)` | `lane_pairs(orig)` | `OK` |
| 280 | `e4f1e2daf7fd` | `grass_batch_floating_veg_tess:MSTS_VS_Cascade_AddWaterSurfaceDelta_6b7634a1_Wrapped` | `128x1x1` -> `64x1x1` | 1536 | `no_console_lanes` | `C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 281 | `e5be278c9e3b` | `lens_flares:CS_MergeQuads_152b6c40_Wrapped` | `8x8x1` -> `32x1x1` | 896 | `exchange(no_early)+split_lds` | `A3_IDLE_LDS(7)` | `lane_pairs(orig)` | `OK` |
| 282 | `e7611b7d9e89` | `shadowmask:CS_DenoiseShadowMaskPoissonDisc_e4fc30f2_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `exchange(no_skips)+split_lds` | `A1_BARRIER(8)|A2_LOOP(8)` | `lane_pairs(orig)` | `OK` |
| 283 | `ea343a03f966` | `shadowmask:CS_TraceShadowRays_FullAdaptive_ae7b9cf0_Wrapped` | `4x8x1` -> `4x8x1` | 640 | `native_w32` | `A2_LOOP(280)` | `native_w32` | `OK` |
| 284 | `eab6fa08fce5` | `firevbuffer:CS_CompactScalarizedClassification_ba340dd7_Wrapped` | `1024x1x1` -> `512x1x1` | 128 | `exchange(orig)+split_lds+lds_meet` | `A1_BARRIER(2)|A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 285 | `ead53d2b9c04` | `shadowmask:CS_GenerateShadowMasksHairOnly_SampleHairScreenSpace_13d14336_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `widen(widen_orig:b=20)+split_lds` | `A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 286 | `eb1c062cf6b4` | `indirect_light_probes:CS_IrradianceCache_IntegrateIrradianceSH_cb05754f_Wrapped` | `64x1x1` -> `32x1x1` | 896 | `widen(widen_orig:b=9)+split_lds` | `A3_IDLE_LDS(84)` | `lane_pairs(orig)` | `OK` |
| 287 | `eb3ee54360ed` | `cascadeshadows_rendering:CS_DownsampleAlphaShadowMap_f8a27e00_Wrapped` | `16x16x1` -> `128x1x1` | 128 | `exchange(orig)+split_lds+lds_meet` | `A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 288 | `ecbe2fb52242` | `firevbuffer:CS_EntityFireResolve_Vectorized_51389984_Wrapped` | `64x1x1` -> `64x1x1` | 0 | `half_contained` | `C_WIDTH(41)` | `half_contained` | `OK` |
| 289 | `edeb7ce8a351` | `indirect_diffuse_lighting:CS_DeferredFallback_BVH_20b5550e_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `widen(widen_orig:b=15)` | `A2_LOOP(3)` | `lane_pairs(orig)` | `OK` |
| 290 | `ee48bcb1aac8` | `shadowmask:CS_GenerateShadowMasks_HairOnly_13d14336_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `widen(widen_orig:b=24)+split_lds+lds_meet` | `A2_LOOP(1)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 291 | `ee4b3370e5d2` | `cascadeshadows_classify:CS_ShadowUnifiedClearRT_45390227_Wrapped` | `16x16x1` -> `128x1x1` | 128 | `exchange(no_skips)+split_lds+lds_meet` | `A1_BARRIER(2)|A2_LOOP(1)|A3_IDLE_LDS(4)` | `lane_pairs(orig)` | `OK` |
| 292 | `f1f161e47eef` | `water_shading:CS_TransmissionVolumetricsSubmerged_bbfb2953_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `widen(widen_orig:b=47)+split_lds` | `A2_LOOP(12)|A3_IDLE_LDS(4)` | `lane_pairs(orig)` | `OK` |
| 293 | `f26d9e88200b` | `indirect_diffuse_lighting:CS_ScreenProbes_TraceRays_BVH_Mixed_ShaderBinning_1b4df702_Wrapped` | `64x1x1` -> `32x1x1` | 1024 | `widen(widen_orig:b=2)+split_lds+lds_meet` | `A2_LOOP(4)` | `lane_pairs(orig)` | `OK` |
| 294 | `f271a9e446b4` | `GpuParticleEmit:CS_Emit_Static_Sphere_76708c80_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(2)|C_WIDTH(1)` | `lane_pairs(orig)` | `OK` |
| 295 | `f2dd09fc9ee8` | `indirect_light_probes:CS_IrradianceCache_Shade_823aad37_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `widen(widen_orig:b=42)+split_lds+lds_meet+own_bits(1)` | `A2_LOOP(18)|C_WIDTH(26)` | `lane_pairs(orig)` | `OK` |
| 296 | `f35cfddc2cb6` | `vfx_proj_decal_trail:CS_RelocateProjDecalTrailNodesAlt_1a0caa8e_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds+lds_meet` | `A1_BARRIER(1)|A2_LOOP(3)|A3_IDLE_LDS(3)|C_WIDTH(3)` | `lane_pairs(orig)` | `OK` |
| 297 | `f400c2d62357` | `sr_denoising:CS_UpscaleOpaque_Standard_38354a09_Wrapped` | `8x8x1` -> `8x8x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 298 | `f47c051551e2` | `smh_accessory:CS_GenerateAccessories2_38e43a0b_Wrapped` | `64x1x1` -> `64x1x1` | 0 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 299 | `f4b4b3fb31f3` | `vfx_triangleClip:CS_CollectTriangles_cb481f38_Wrapped` | `1024x1x1` -> `512x1x1` | 8192 | `local_waves(orig)` | `C_WIDTH(2)` | `lane_pairs(orig)` | `OK` |
| 300 | `f56b00cf7f83` | `compute_graph_ops:CS_ReduceMinTechnique_da205a95_Wrapped` | `64x1x1` -> `32x1x1` | 128 | `split_lds(no_skips)+split_lds+lds_meet` | `A3_IDLE_LDS(15)` | `lane_pairs(orig)` | `OK` |
| 301 | `f5d10cde7433` | `water_shading:CS_TransmissionVolumetrics_GenerateTiles_e21fc394_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `exchange(no_skips)` | `A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 302 | `f61b48e9df3a` | `cascadeshadows_rendering:CS_ShadowRenderTiledMiscCBPPPC_9945271c_Wrapped` | `8x16x1` -> `64x1x1` | 0 | `exchange(deep_skips)` | `A2_LOOP(5)` | `lane_pairs(orig)` | `OK` |
| 303 | `f7244804c294` | `indirect_diffuse_lighting:CS_DeferredFallback_Voxels_20b5550e_Wrapped` | `8x8x1` -> `32x1x1` | 0 | `widen(widen_orig:b=15)` | `A2_LOOP(3)` | `lane_pairs(orig)` | `OK` |
| 304 | `f7781f7ec21a` | `cascadeshadows_rendering:CS_ShadowRenderTiledMiscHair_9945271c_Wrapped` | `16x16x1` -> `128x1x1` | 0 | `exchange(deep_skips)` | `A2_LOOP(1)` | `lane_pairs(orig)` | `OK` |
| 305 | `f7e1a034bd85` | `InstanceCulling:CS_Grass_BatchCull_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(33)` | `lane_pairs(orig)` | `OK` |
| 306 | `f859d239ed43` | `sr_tracing:CS_RayPrePass_Alpha_a80bdf75_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `exchange(deep_skips)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 307 | `f9e72896d5ec` | `shadowmask:CS_TraceShadowRays_ScreenSpaceOnlyFullRes_d4c65d34_Wrapped` | `8x8x1` -> `32x1x1` | 128 | `widen(widen_orig:b=9)+split_lds` | `A1_BARRIER(4)` | `lane_pairs(orig)` | `OK` |
| 308 | `fac76cdea71b` | `InstanceCulling:CS_Simple_BatchCull_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(33)` | `lane_pairs(orig)` | `OK` |
| 309 | `fd306e7dc98a` | `alphaResolve:CS_AlphaTransmissionDepthTileGenerationMip1_5ad8129c_Wrapped` | `256x1x1` -> `128x1x1` | 128 | `exchange(no_early)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
| 310 | `fd81f8c363cb` | `vfx_triangleClip:CS_DefragHeap_ProcessFreeRequests_e72cb06f_Wrapped` | `1024x1x1` -> `1024x1x1` | 3072 | `no_console_lanes` | `C_WIDTH(1)` | `no_console_lanes` | `OK` |
| 311 | `fdb7312e9cb7` | `scattering_transmittance_system:CS_SortRayTiles_663796eb_Wrapped` | `256x1x1` -> `128x1x1` | 640 | `exchange(no_skips)+split_lds` | `A1_BARRIER(4)|A2_LOOP(5)|A3_IDLE_LDS(2)` | `lane_pairs(orig)` | `OK` |
| 312 | `fe6bd6945116` | `ptx_prerender:ptfx_CS_PreRenderSprite_851f6c83_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `exchange(no_skips)` | `A2_LOOP(2)` | `lane_pairs(orig)` | `OK` |
| 313 | `fee94f6603eb` | `cascadeshadows_classify:CS_CalcRTClassificationListCounts_71bbdf9d_Wrapped` | `1024x1x1` -> `512x1x1` | 896 | `exchange(no_skips)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(14)` | `lane_pairs(no_early_bar)` | `OK` |
| 314 | `ff3a181447c6` | `InstanceCulling:CS_Grass_BatchNoCull_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(22)` | `lane_pairs(orig)` | `OK` |
| 315 | `ff4c2f06152e` | `InstanceCulling:CS_Simple_BatchCull_ValidateInstInv_c47eb2b0_Wrapped` | `64x1x1` -> `32x1x1` | 0 | `no_console_lanes` | `C_WIDTH(33)` | `lane_pairs(orig)` | `OK` |
| 316 | `ff9aae55aa67` | `shadowmask:CS_TraceShadowRays_Fullres_f554d195_Wrapped` | `8x8x1` -> `32x1x1` | 1152 | `widen(widen_orig:b=16)+split_lds` | `A2_LOOP(1)|A3_IDLE_LDS(1)` | `lane_pairs(orig)` | `OK` |
