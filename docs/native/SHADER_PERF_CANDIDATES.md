# 着色器翻译性能候选清单（前 10 条）

- **指标行：帧耗时本轮未测（静态任务）。** 本文所有毫秒数来自既有 `r27_fc` 冻结城市 profile 的分 pass 时间与权重分配，用于排序和估算范围，不是本轮真卡实测；本轮未上真卡、未跑 WARP、未做新 RGA。
- 工作树：`<repo>-shaderxlat`，分支 `perf/shader-translation`；主工作树 `<repo>` 只读使用。

## 必要口径

### 审计表

- 输入包：`build/final_nobfrev_w64.pak`（SHA256 `ECD39179CBAEEB3853569118201162CC842785DD01DB78C28ABA4CAF040FB29C`）。
- 输出表：`build/xlat_audit_final_w64.tsv`，**25,900 行（表头 + 25,899 数据行）**，**63 列**：前 62 列与旧 `build/xlat_audit_w64.tsv` 表头逐列一致，末尾只新增 `nan_zero_emu_seq`。
- `dxil_ok=25899`；`dxil_err`、`orig_decode_err` 全空；与最终包 bitcode 逐行比对 `mismatches=0`、`audit_errors=0`。

### 新列 `nan_zero_emu_seq` 规则与合计

每行是该着色器中以下 NaN/±0 软件仿真/守卫序列的**处数**（不是条数加总）：

| 序列 | 规则（以 `tools/shader_compiler/gfx10_dxil/src/emit/lower.rs` 为准） | 全量处数 | 非零着色器 |
|---|---|---:|---:|
| `med3` | `FMin/FMax` 树 + `is_nan_f32` 检查 + OR + `select(least, median)`；按 cond 依赖 `is_nan` 且两臂均为 FMin/FMax 计数 | 58,125 | 8,024 |
| `legacy_mul` | 严格 `fmul` + `fcmp oeq 0`（单侧或双侧 OR）+ `select 0` 的 D3D9 0×Inf/NaN 守卫 | 1,614,149 | 18,425 |
| `f16_nearest` | f32→f16 舍入/NaN 修正 nearest 序列，计在消费嵌套 toward-zero 的最终 `select(up, hi, lo)` | 48 | 2 |
| `f16_toward_zero`（独立） | 未被 nearest 消费的 toward-zero 站点 | 0 | 0 |
| `f32_to_f16_plain` | 未被上述 f16 helper 消费的 `dx.op.legacyF32ToF16` 调用 | 153,253 | 11,639 |
| `max_min` ±0 fixup | w32 host 才发 `or/and 0x7fffffff → eq 0 → and/or sign → select`；w64 host 的 `max_min` 直接发单条 native `dx.op.binary.f32`，故计 0 | 0 | 0 |
| `fract` clamp | w64 下 f32 `v_fract` 直接发单条 `dx.op.unary.f32(22)`；f16 clamp 模式已实现但全包未命中 | 0 | 0 |
| `lds_float_pick` | `cmpxchg` 新值祖先含 `is_nan_f32` 或 sign-key 变换 | 0 | 0 |

- **合计 `nan_zero_emu_seq = 1,825,575`，非零 19,693 / 25,899 行（76.0%）**；其中加权已知权重里 1,133 个着色器有该列非零、加权处数 178,839（受影响着色器权重和 12.609 ms）。
- 库存计数（不计入新列）：native `FMin/FMax` 955,978 次（w64 为单条原生 op，不是软件序列）；`Frc` 84,387 次；`legacyF32ToF16` 总调用 153,301（含被 f16 helper 消费的 48 次）；`legacyF16ToF32` 总调用 531,347（14,014 个着色器）。
- 两个 `f16_nearest` 着色器：`31005d8dde852b38aa76691a0214951e`、`44fd3497cabd40bc7050f6ff3cd34897`，各 24 处；它们在 `r27_fc` 现有 profile 中对应不上 pass，权重为**未知**。
- 明确：w64 的 `max_min`/`fract`/`f16_toward_zero`/`lds_float_pick` 为 0 是 w64 快路径或实际未出现，不是漏数；不能把 0 说成「已消除的收益」。

### 权重口径与覆盖

- 来源：`build/runs/r27_fc/fc_p{1,2,3}_{A,B}/profile_report.txt` 六趟 `[3C]` 按 pass 求均值；A 包=master 6A-1，B 包=严格包 `5ce403f`。六趟 `[3C] Sum` 均值为 **17.025 ms/帧**（六趟 16.673–17.682；整帧 A/B 差被同包 0.566–0.801 ms 噪声淹没，只作分母，不作帧时结论）。
- GFX：读 `build/pso_hot_keys_w64_v5.bin` 的 **2,400** 个热点 PSO key；manifest `<repo>/tools/pso_prewarm/gfx_pso_manifest.tsv.gz` 命中 **2,398**，缺 2 个（`eea6ef0bcb67c6dad33b70f7f2a5d581`、`c753bdb0c3255c509079a12c3c2203d0`）→ 权重**未知**。主 stage 选择与 runtime `extract_gfx_primary_key` 一致：PS(1) > MS(3) > VS(0)；pass 家族用 `runtime/native/src/profile.rs::classify_gfx_group` 同规则（name/rtv/dsv，分辨率合并同组行求和）。同组 hot PSO 均分 pass 时间，只赋给主 stage shader，companion 与对应不上者写**未知**。2,398 个可读 manifest 的 hot PSO 中 **1,827** 命中现有 `[3C]` pass，571 个未命中（主要是 r27_fc 未绘制的 MirrorReflection 121、Particles/Alpha/VFX 67、PS_PuddleDetect 23、UI 13、GBuffer 1RTV 11 等）。
- CS：CS PSO 不在 hot-key 文件（runtime 对 compute 全量预热）；按 `profile.rs::classify_cs_group` 匹配 `[3C]` 的 `CS [module]: base` 行，同组 `assets/shaders.names.tsv` 键均分；8 个 GI `ExecInd` 行按方括号内 short key 匹配并均分（`c9ba3fca…` 同时对应 GI #1/#15 两个 pass）。
- 结果：**已知权重 1,390 / 25,899 着色器（5.4%）**（PS 1,007、CS 208、MS 168、VS 7）；**未知 24,509（94.6%）**。2,699 个 hot 引用唯一 stage key 中已知 1,182、未知 1,517。
- **权重覆盖 GPU 时间 14.187 ms/帧，占六趟 `[3C] Sum` 均值 17.025 ms 的 83.3%**：GFX 5.548 + CS 8.174 + GI 0.465 = 14.187（所有权重和亦为 14.187）。未覆盖 2.838 ms = 可见非着色器行 1.363 ms（RTAS 1.065 + Clear 0.211 + Native 0.087）+ `[3C]` 60 行后 `<0.015 ms` 未打印的小 pass 1.475 ms。
- 权重表：`build/xlat_weighted_final_w64.tsv`（对应不上者权重列写「未知」）；分 pass 明细：`build/xlat_weight_parts.tsv`。

### 估算与验证口径

- **静态上界**：`Σ_已知 W_s × min(可删 IR_s, dxil_total_s) / dxil_total_s`。`W_s` 为该着色器分配权重 ms；`可删 IR_s` 来自新列、审计列或最终 DXIL 逐点扫描（`build/xlat_candidate_patterns.tsv`，仅内部估算，不进入 63 列审计表）。
- 排序用的**保守预计 = 静态上界 × 25%**（考虑 AMD 后端可能已折叠、语义与驱动安全约束）；它是排序/噪声比较用估算，**不是真卡实测收益**。真卡收益必须做同 EXE 只换包 A/B。
- 同包波动：同一包 3 趟 pass mean 的 max−min；profile 打印到 0.001 ms，低于 0.001 按 0.001 读数。下文验证 pass 优先选候选暴露/波动信噪比高的 CS pass；GBuffer 6RTV 的 pass 绝对暴露虽常最大，但其同包波动已达 0.214–0.233 ms，远大于单类候选变化（各条注明）。
- 统一真卡验证场景（后续实现候选后才跑，**本轮未跑**）：`r27_fc` 冻结城市 30 s 稳态（`-Teleport city_center -FreezeWorld 1 -FreezeMode a -FreezeAfterSettleMs 18000 -PedDensity 0 -VehDensity 0`，2560×1440 Native，profile 窗口 30 s），同一测试 EXE 只换包，严格包 B 基线 vs 候选包，同包 3×30 s 重复取波动。

---

## 0. 严格包 `5ce403f` 是否合并 — 结论：合并

- **对象**：提交 `5ce403f` 的严格包 B = `build/final_task3_w64.pak`，w64 SHA256 `8BC55ED12A46136DBBC3AAE97D2EF6B0517DA5ECD7D9DF5B86DBD6E80803B1D2`；对照 A 为 master 6A-1 w64（SHA256 `0c290257…f20bd2`）。
- **正确性/静态证据**：w64 全量 **25,899/25,899 Compiled+Validated，0 TranslateErr、0 ValidateErr**；严格 Bfrev 常量折叠恢复后 `cs_521283e5` 的 `s_xor_b32` 从 16,459 降到 10（§15 离线 RGA 证据）；统一值/空边块修复保留（`fold_empty_edges` 已在包内）。
- **真卡证据**：冻结城市六趟中 `CS_ScreenProbes_ActivateRays` 为 `0.680 / 0.684 / 0.686 / 0.685 / 0.687 / 0.688 ms`（六趟跨度 0.008 ms；A 包 3 趟极差 0.007、B 包 3 趟极差 0.004），A/B 无差；整帧同包自身差 0.566–0.801 ms，三对 A→B 差 `+0.4849 / +0.0832 / -0.7110 ms` 有正有负，**不能宣称整帧提速**，也没有观察到性能回退。
- **像素口径限制**：冻结城市同包 A1–A2 重复 MAE 中位 4.664 反而大于 A1–B1 的 3.349（场景冻结时刻/运行状态时变），冻结城市像素对照判为不可复现，不用于包判定。补充的 newgame 同固定锚点相位对齐帧 A–B MAE ≤1.470（高值帧与全局红/闪相位相关，30 组相关 0.811；对齐帧低于第 26 轮严格包基准 1.561），未见 `fold_empty_edges` 语义改坏像素的证据。
- **结论/验证**：**合并 `5ce403f` 到 `master`**（严格语义正确、静态/RGA 有改善、无真卡回退和像素反证；仅建议，本轮不动主工作树）。合并后复核场景同 `r27_fc` + newgame 固定锚点相位对齐帧，重点看 `ActivateRays` 是否仍在 0.680–0.688 ms（同包波动 0.007/0.004 ms）；帧时仍不作判据。

## 1. `legacy_mul` 0×Inf/NaN 守卫消除 + legacy MAC/MAD 融合

- **开销类别**：D3D9 0×Inf/NaN=0 的显式守卫（新列 `legacy_mul`）。
- **规模/权重**：全量 **18,425 着色器 / 1,614,149 处守卫**；加权已知 **1,125 着色器 / 162,329 处守卫**，这些着色器权重和 **12.468 ms**。单侧守卫 132,924 处、双侧 OR 守卫 29,405 处；可删守卫 IR（`fcmp`/`or`/`select`）加权 **383,468 条**（单侧 2 条、双侧 4 条）。
- **证据**：`ff325958…`（`CS_FinalGather_0_1_1_0`，w=0.6498 ms）124 处守卫/306 条守卫 IR，静态暴露上界 0.06135 ms；`e006fc6e…`（`CS_GenerateMaterialMasks`，w=0.2362 ms）170 处/428 条，上界 0.02026 ms；`189706aa…`（`CS_TAA2_Resolve`，w=0.3723 ms）48 处/108 条，上界 0.01718 ms。全类静态上界 **0.6449 ms**，保守预计（×25%）**0.1612 ms**。
- **通用修法**：改 `lower.rs` 的 `legacy_mul_is_plain` / `legacy_mul` / `may_produce_inf_or_nan` 与 `opt.rs` 的范围/有限性数据流：能把操作数证明为 finite/nonzero（含 FMin/FMax/clamp 上界）时直接 plain `fmul`；对仍不能证明的 `v_mac_legacy_f32` / `v_mad_legacy_f32`，改为 `FMad` 后再用原零判断 `select(0/acc, fma)` 保持 0×Inf/NaN=0 语义并恢复 FMA 融合（这部分额外 fadd/fmul 收益未计入上界）。不按哈希特判、不加 FAST_FP。
- **真卡验证**：看 `CS [TAA2]: CS_TAA2_Resolve`（均值 0.372333 ms；A 包 0.371–0.372、B 包 0.373–0.374，同包波动均为 **0.001 ms**）。该 pass 本类静态上界 0.01718 ms、保守预计 **0.00430 ms > 0.001 ms**，**可测**；注意 GBuffer 6RTV 上界仅 0.0946 ms，远小于其同包波动 0.214/0.233 ms，不要用 GBuffer 判本项。

## 2. 堆索引 clamp 范围证明/同块复用（安全 clamp 不删）

- **开销类别**：`dx.op.createHandleFromHeap` 前为 view heap 越界索引发射的 `icmp uge 997920 + select` 安全重定向（审计列 `dxil_clamp`）。
- **规模/权重**：全量 **25,242 着色器 / 701,555 处**（加权已知 1,359 着色器 / 59,488 处，权重和 14.051 ms；2 条 IR/处 = 118,976 条）。
- **证据**：`521283e5…`（`CS_ScreenProbes_ActivateRays`，w=0.6850 ms）123 处，上界 0.01506 ms；`ff325958…`（`CS_FinalGather_0_1_1_0`，w=0.6498 ms）34 处，上界 0.01363 ms；`a2f46f58…`（`CS_Gather_Classified_3`，w=0.4070 ms）68 处，上界 0.00960 ms。全类静态上界 **0.3746 ms**，保守预计 **0.0936 ms**；同块完全相同 clamp 比较仅 264 处/加权 48 处，收益主要取决于范围分析命中率。
- **通用修法**：改 `emit/shader.rs:heap_handle_ex` 与 `lower.rs`/`opt.rs` 的索引分析：对常量、已知 `and`/`shr`/表内偏移等可静态证明落在 `[0,997920)`（或 `[1,997920)`）的索引省略 cmp+select；同基本块相同 `(index, props)` 的 clamp 结果做 CSE。**不删安全 clamp、不做跨块 clamp/handle 共享**（`amdxc64` 空堆 Handle 跨块崩溃，`localize_heap_handles` 逐块约束必须保留）。
- **真卡验证**：看 `CS [TAA2]: CS_TAA2_Resolve`（均值 0.372333 ms，同包波动 A/B 均 0.001 ms）。本类上界 0.00827 ms、保守预计 **0.00207 ms > 0.001 ms**，有窄可测窗口（范围证明命中 ≥约 12% 才可测；命中不足则**真卡测不出，只按正确性决定**）。GBuffer 6RTV 上界 0.0523 ms，小于其波动 0.214/0.233 ms，不可测。

## 3. `med3` NaN 回退 min/max 序列精简

- **开销类别**：hardware `v_med3_f32` 有 NaN 时返回三者最小值，宿主 FMin/FMax 会跳过 NaN，故翻译器发 `3×is_nan_f32 + 2×OR + least FMin + select`（新列 `med3`）。
- **规模/权重**：全量 **8,024 着色器 / 58,125 处**；加权已知 **863 着色器 / 8,462 处**，权重和 **10.362 ms**。逐点扫描守卫 IR（is_nan 的 and/cmp/bitcast、OR、least 与 select）加权 **58,249 条**。
- **证据**：`56cee862…`（`CS_TAA_Utilities:CS_FilterShadingChange`，w=0.0632 ms）21 处/273 条守卫 IR，静态上界 0.03211 ms（占该 pass 0.0632 ms 的约一半）；`189706aa…`（`CS_TAA2_Resolve`，w=0.3723 ms）14 处/140 条，上界 0.02227 ms；`ff325958…`（`CS_FinalGather_0_1_1_0`，w=0.6498 ms）11 处/75 条，上界 0.01504 ms。全类静态上界 **0.2009 ms**，保守预计 **0.0502 ms**。
- **通用修法**：改 `lower.rs:med3` / `is_nan_f32` 与 `opt.rs` 的有限值/NaN 传播：所有输入已证明非 NaN（如 FMin/FMax/clamp/常量）时走普通中值 min/max 树，跳过 NaN 检查与 `least`；对无法证明者，在支配块内共享 `is_nan_f32` 的 bitcast/检查结果（`as_int` 已有缓存可扩展），保留「有 NaN 返回最小值」的精确语义。不按哈希特判。
- **真卡验证**：看 `CS [TAA_Utilities]: CS_FilterShadingChange`（均值 0.063167 ms；A 0.063–0.064、B 0.063–0.063，同包波动 A 0.001、B 0.000（按 0.001 读数））。该 pass 本类静态上界 0.03211 ms、保守预计 **0.00803 ms**，明显大于波动，**可测**（信噪比约 32×，是本清单最干净的真卡验证点）。`TAA2_Resolve` 上界 0.02227 ms 同包波动 0.001 ms 亦可测。

## 4. `dxil_guard_select` 条件写守卫合并/全 lane 化

- **开销类别**：lanes 条件写回 VGPR/SGPR 时，每个受守卫的写各发一个 `select(guard, new, old)`（审计列 `dxil_guard_select`）。
- **规模/权重**：全量 **11,927 着色器 / 634,193 条**；加权已知 **973 着色器 / 67,833 条**，权重和 **11.773 ms**（1 条 IR/条）。
- **证据**：`c143868f…`（`CS_ShadowRenderTiledCascades`，w=0.1648 ms）409 条，上界 0.00648 ms；`e006fc6e…`（`CS_GenerateMaterialMasks`，w=0.2362 ms）127 条，上界 0.00601 ms；`6e87de15…`（`CS_DepthProcessingHBO`，w=0.1275 ms）87 条，上界 0.00576 ms。全类静态上界 **0.1398 ms**，保守预计 **0.0349 ms**。
- **通用修法**：改 `lower.rs` 的 `write`/guard 生成与 `opt.rs` 的 `all_lane_blocks`/统一性分析：对支配块内已证明所有到达 lane 都执行的 guard，省略 select；同一寄存器组连续受同一 guard 写入时合并/下沉到单次守卫；保留真正 divergent 的条件写，不盲删 select。
- **真卡验证**：看 `CS [cascadeshadows_rendering]: CS_ShadowRenderTiledCascades`（均值 0.164833 ms；A 0.164–0.165、B 0.165–0.166，同包波动均 **0.001 ms**）。本类上界 0.00648 ms、保守预计 **0.00162 ms > 0.001 ms**，属窄窗口（需消掉 ≥约 15% 守卫才可测）；达不到则**真卡测不出，只按正确性决定**。GBuffer 6RTV 上界 0.0207 ms 远小于其波动 0.214/0.233 ms，不可测。

## 5. f16 展宽/打包链路（`legacyF16ToF32`）

- **开销类别**：console f16 运算在 f32 中精确模拟，每个 f16 输入展宽为 `dx.op.legacyF16ToF32`，再在输出打包。
- **规模/权重**：全量 **14,014 着色器 / 531,347 次展宽**；加权已知 **921 着色器 / 41,815 次**，权重和 **8.863 ms**（1 条 IR/次）。
- **证据**：`ff325958…`（`CS_FinalGather_0_1_1_0`，w=0.6498 ms）81 次，上界 0.01624 ms；`a1be26dd…`（`CS_AlphaTransmissionBlurGaussianX`，w=0.0368 ms）66 次，上界 0.00353 ms；`f75c3d45…`（`CS_FinalGather_1_1_1_0`，w=0.1747 ms）81 次，上界 0.00343 ms。全类静态上界 **0.0858 ms**，保守预计 **0.0214 ms**。同块完全相同 `legacyF16ToF32` 重复为 0，因此收益只能来自跨块支配复用或精确的 f16 链 peephole。
- **通用修法**：改 `lower.rs` 的 `half_src` / `packed_src` / `valu16_op` / `float_result` 与 `opt.rs` peephole：同块/支配块内相同 packed half 只展宽一次；精确证明无双重舍入差异时合并 `f16→f32→f16` 往返。**不全局切换 native half**（此前原型在 RDNA4 上收益不稳定并回退）。
- **真卡验证**：看 `CS [alphaResolve]: CS_AlphaTransmissionBlurGaussianX`（均值 0.036833 ms；A 0.036–0.037、B 0.037–0.038，同包波动均 **0.001 ms**）。该 pass 本类静态上界 0.00353 ms，保守预计 **0.00088 ms < 0.001 ms** → **真卡测不出，只按正确性决定**。GBuffer 6RTV 上界 0.0188 ms，也远小于其波动 0.214/0.233 ms。

## 6. `waveReadLaneFirst`/wave 广播的支配块复用扩展

- **开销类别**：uniform 值以 VGPR 保存并用 `dx.op.waveReadLaneFirst` 广播；像素堆索引与部分 helper 路径已由修复 #2 做支配块缓存，仍有剩余调用。
- **规模/权重**：最终 DXIL 中 `waveReadLaneFirst` 全量 **20,426 着色器 / 207,988 次**；加权已知 **1,098 着色器 / 17,067 次**，权重和 **12.036 ms**（1 条 IR/次）。审计列 `dxil_wave_op` 全量 364,159 次（加权 36,513）作总 wave 操作库存。
- **证据**：`521283e5…`（`CS_ScreenProbes_ActivateRays`，w=0.6850 ms）462 次，上界 0.02828 ms；`7238682a…`（`CS_ScreenProbes_RadianceSpatialFilter`，w=0.1713 ms）38 次，上界 0.00251 ms；`5f6d22cf…`（`CS_WorldSpaceFogVolumeClusters`，w=0.0517 ms）30 次，上界 0.00219 ms。全类静态上界 **0.0769 ms**，保守预计 **0.0192 ms**；但同块相同参数 RFL 重复为 0，常量参数 RFL 仅 192 次（加权 30 次），实际可删比例预计远低于上界。
- **通用修法**：改 `lower.rs` 的 `heap_indices`/`first_lane_indices` 缓存与 `opt.rs`：在支配关系成立且值可证明 wave-uniform 时复用已有 RFL 结果；不新增无依据的 RFL（§14 已证盲加会变差）。
- **真卡验证**：看 `CS [indirect_diffuse_lighting]: CS_ScreenProbes_ActivateRays`（均值 0.685000 ms；A 0.680–0.687、B 0.684–0.688，同包波动 A **0.007**、B **0.004 ms**）。本类上界 0.02828 ms，保守预计 0.00707 ms ≈ A 波动 0.007 ms；由于同块重复为 0、要消掉 >25% 调用才可能越过噪声，**真卡测不出，只按正确性决定**。

## 7. 纯 `dx.op` 数学 CSE + `FMin/FMax(x,x)` 恒等化简

- **开销类别**：同一基本块内重复的纯 `dx.op` 数学/转换调用（含重复 FMin/FMax），以及操作数相同的幂等 `FMin/FMax(x,x)`。
- **规模/权重**：同块重复纯数学调用全量 **14,776 着色器 / 138,970 条**（加权 923 / 14,385）；`FMin/FMax(x,x)` 全量 **15,779 着色器 / 96,565 条**（加权 940 / 9,287）；合计加权可删 **23,672 条**，受影响加权着色器权重和 11.855 ms。
- **证据**：`56cee862…`（`CS_FilterShadingChange`，w=0.0632 ms）51 条，上界 0.00600 ms；`ff325958…`（`CS_FinalGather_0_1_1_0`，w=0.6498 ms）19 条，上界 0.00381 ms；`189706aa…`（`CS_TAA2_Resolve`，w=0.3723 ms）21 条，上界 0.00334 ms。全类静态上界 **0.0622 ms**，保守预计 **0.0155 ms**。
- **通用修法**：改 `opt.rs`：新增基本块内纯 `dx.op` 调用 CSE（不跨副作用/控制流）；`FMin/FMax(x,x)` 仅在 x 已知非 NaN（或精确同值）时化简为 x；不得用 fast-math 重结合。注意：DXC/AMD 后端可能已做同类 CSE，若已折叠则真卡收益接近 0。
- **真卡验证**：看 `CS [TAA_Utilities]: CS_FilterShadingChange`（均值 0.063167 ms；A 0.063–0.064、B 0.063–0.063，同包波动 A 0.001、B 0.000（按 0.001 读数））。本类静态上界 0.00600 ms、保守预计 **0.00150 ms > 0.001 ms**，有可测窗口；若后端已 CSE（实际≈0），则**真卡测不出，只按正确性决定**。

## 8. `trig_turns` sin/cos 精确零/半转守卫化简

- **开销类别**：`lower.rs:trig_turns` 对 sin/cos 的精确零（`fcmp oeq 0 + select`）和半/四分之一转（`fabs + fcmp oeq + select`）各发守卫，每处约 5 条额外 IR。
- **规模/权重**：DXIL `dx.op.unary.f32` 的 sin/cos（opcode 12/13）站点全量 **12,396 着色器 / 56,473 处**；加权已知 **634 着色器 / 3,824 处**，权重和 6.558 ms；每处按 5 条守卫 IR 计，加权 19,120 条。
- **证据**：`02ded43d…`（`CS_ScreenSpaceBentConesCheckerboard`，w=0.1463 ms）34 处/170 条，上界 0.01155 ms；`521283e5…`（`CS_ScreenProbes_ActivateRays`，w=0.6850 ms）8 处/40 条，上界 0.00245 ms；`2ca7bbf7…`（`CS_ScreenProbes_PrefilterRadianceMips`，w=0.0467 ms）22 处/110 条，上界 0.00096 ms。全类静态上界 **0.0514 ms**，保守预计 **0.0128 ms**。
- **通用修法**：改 `lower.rs:trig_turns`：当输入由范围/常量分析证明非零、非半/四分之一转时省掉对应 cmp/select；对无法证明者保留精确 `-0`/半转结果语义，并可共享 `fabs(part)` 等已有计算（不再增加新 pass）。
- **真卡验证**：看 `CS [indirect_diffuse_lighting]: CS_ScreenSpaceBentConesCheckerboard`（均值 0.146333 ms；A 0.142–0.145、B 0.150–0.153，同包波动 A **0.003**、B **0.007 ms**）。本类上界 0.01155 ms，保守预计 **0.00289 ms < 0.003/0.007 ms** → **真卡测不出，只按正确性决定**。

## 9. `legacyF32ToF16` 收窄/打包冗余

- **开销类别**：f16 运算结果每个输出调用 `dx.op.legacyF32ToF16` 打包，另有 f32→f16 舍入/NaN helper 路径（新列 `f32_to_f16_plain` / `f16_nearest`）。
- **规模/权重**：`legacyF32ToF16` 总调用全量 **11,639 着色器 / 153,301 次**（其中 153,253 为未消费 plain，48 次在 `f16_nearest` 内）；加权已知 **620 着色器 / 8,048 次**，权重和 5.307 ms。`f16_nearest` 全量 48 处/2 着色器，**加权 0**。
- **证据**：`a1be26dd…`（`CS_AlphaTransmissionBlurGaussianX`，w=0.0368 ms）44 次，上界 0.00236 ms；`d7e39445…`（`CS_AlphaTransmissionBlurGaussianY`，w=0.0355 ms）44 次，上界 0.00226 ms；`2ca7bbf7…`（`CS_ScreenProbes_PrefilterRadianceMips`，w=0.0467 ms）140 次，上界 0.00122 ms。全类静态上界 **0.0240 ms**，保守预计 **0.0060 ms**；同块完全相同 F32ToF16 重复为 0。
- **通用修法**：改 `lower.rs` 的 f16 pack/write 路径与 `opt.rs` peephole：合并相邻的 f32↔f16 打包/解包与重复打包，证明舍入与 NaN 行为不变时复用已打包值；保留 `f16_nearest` 的精确最近偶数舍入，不全局引入 native half。
- **真卡验证**：看 `CS [alphaResolve]: CS_AlphaTransmissionBlurGaussianX`（均值 0.036833 ms；A 0.036–0.037、B 0.037–0.038，同包波动均 **0.001 ms**）。该 pass 上界 0.00236 ms、保守预计 **0.00059 ms < 0.001 ms** → **真卡测不出，只按正确性决定**。
