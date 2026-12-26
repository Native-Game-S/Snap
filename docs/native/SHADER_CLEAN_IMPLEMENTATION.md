# 第 31 轮（含静态补交）：离线着色器转换器候选清单（第 1～9 项 + E1）实现与收口报告

- **工作树 / 分支**：`<repo>-shadercand` / `shader/candidates-clean`（基于 `perf/shader-translation` HEAD `4358877`，不动 `<repo>` 与 `<repo>-shaderxlat`）
- **改动类别**：离线着色器转换（着色器）
- **指标声明**：第 31 轮补交为离线着色器静态补交，无运行时/EXE 改动，未上真卡（单项收益低于 pass 噪声，按正确性保留），7 路线帧耗时沿用上一轮基线；§5 保留上一阶段 6 项包（`0884b24`）的冻结城市真卡 pass 收口数据。

---

## 1. 结论摘要

- **第 1～9 项 + E1 逐项实施与门禁结果**：**全部 10 项保留**（第 31 轮保留第 1、2、3、4、5、7 项；第 31 轮补交按「可证明语义不变、486 非增、RGA 无明确回退即保留，不以 0.1% 阈值拒收」新口径补交恢复第 6、8、9 项与 E1，每项单独提交 + 单测 + 486 静态门禁 + 12 热点 RGA）。
- **硬规矩全部守住**：无 `FAST_FP`/fast-math，不改 NaN/±0/舍入/溢出语义，不按哈希特判，不删安全 clamp（补交 4 项全量 `clamp` 变化为 **0**，累计全量 25,899 `clamp` 仅省掉第 2 项静态证明在 `[0,997920)` 内的 75 处无界外风险项），不全局切 native half，不跨块共享 clamp/handle/RFL（保留 `localize_heap_handles` 与 `OI-005`/`OI-006`/`OI-008` `getDimensions` 隔离），未重做被否的 N1/E2。
- **全量 w64 25,899 校验（最终补交 HEAD `fc961d4`）**：**25,899 / 25,899 Compiled+Validated（100.00%）**，`TranslateErr = 0`，`ValidateErr = 0`（`dxil.dll 10.0.26100.0`，`--host-max-wave 64 --threads 8`），两次编译输出 **逐字节一致**（pak 与 manifest SHA-256 均相等）。
  - 相比第 31 轮 6 项最终包（`0884b24` / `cand_final_w64_r1.pak`）：`11,401 / 25,899` 着色器变化（**11,400 减少、1 IR 持平、0 增加**），全量 IR `68,206,549 → 68,185,691`（**−20,858 / −0.031%**），DXIL 字节 `702,421,803 → 702,086,079`（**−335,724 B / −0.048%**），pak `707,374,481 B → 707,037,153 B`（**−337,328 B / −0.048%**），`wave_op` `356,738 → 345,139`（**−11,599 / −3.251%**），`clamp` `+0`。
  - 相比 `4358877`（E3final 基线）：全量 IR `70,463,934 → 68,185,691`（**−2,278,243 / −3.23%**），DXIL 字节 `716,593,951 → 702,086,079`（**−14,507,872 B / −2.02%**），pak `721,550,021 B → 707,037,153 B`（**−14,512,868 B / −2.01%**）；`guard_select` 全量 `634,193 → 332,744`（**−47.53%**），`wave_op` `364,159 → 345,139`（**−5.22%**）。
  - 相比严格包 B（`2c5aa75`，合入 E3final + 本线 10 项累计）：全量 IR `73,083,712 → 68,185,691`（**−4,898,021 / −6.70%**），DXIL 字节 `728,117,143 → 702,086,079`（**−26,031,064 B / −3.58%**），pak `733,071,529 B → 707,037,153 B`（**−26,034,376 B / −3.55%**）。
- **最终候选包（第 31 轮补交最终交付，`fc961d4`）**：
  - 路径：`<repo>-shadercand\build\cand_final2_w64_r1.pak`（**`707,037,153 B`**）
  - SHA-256：**`BCE163CF470382E00792AEA3E96311F2CF39348051BF70BE56BF99D6B2C62BE0`**（`r1 == r2` 逐字节一致）
  - Manifest SHA-256：`5DD22D8AE49A9A40D0794A3D1DC2C18204AAA1B0F8922E94E0AF335345402D82`（`r1 == r2` 逐字节一致）
  - 上一阶段 6 项包（§5 真卡实测对照）：`build\cand_final_w64_r1.pak`（`707,374,481 B`，SHA-256 `4E14B7226A033D7F0A7BE90A88395367C3E2F1B40D79A5F958195C76C65304BD`）。
- **真卡 pass 收口（`r27_fc` 冻结城市 30s 稳态，同 EXE 只换包，隐藏桌面 `WinSta0\gta6-bench`）**：
  - **E3final 包**（`DC17FA76…BBB959`）对严格包 B（`8BC55ED1…3B1D2`）的 4 个指定 pass 均在 `±0.001～0.002 ms` 波动内 → **按 0 记，不撤回**。
  - **最终候选包**（`4E14B722…304BD`）在多个关键 pass 测到超出同包波动的真实收益（仅看 `[3C]` 单 pass，不看整帧）：
    - `CS_TAA2_Resolve`：`0.375 → 0.367 ms`（**−0.008 ms** vs Pack B，**−0.007 ms** vs E3final；同包波动 `0.001 ms`，7～8× 噪声）
    - `CS_GenerateMaterialMasks`（第 4 项热点，RGA VGPR `84→70` / occ `56.25%→62.50%`）：`0.233 → 0.216 ms`（**−0.017 ms / −7.3%**；同包波动 `0.003 ms`，>5× 噪声）
    - `CS_AlphaTransmissionBlurGaussianX`（第 5 项热点，IR `686→589 / −14.1%`）：`0.038 → 0.033 ms`（**−0.005 ms / −13.2%**；同包波动 `0.001 ms`，5× 噪声）；`GaussianY`：`0.035 → 0.026 ms`（**−0.009 ms**）
    - `CS_FinalGather_0_1_1_0`（RGA core `−131` / VGPR `−1`）：`0.646 → 0.617 ms`（**−0.029 ms** vs Pack B，**−0.032 ms** vs E3final，低于历史 3 趟 Pack B 最小值 `0.621 ms`）
    - `CS_ScreenProbes_ActivateRays`（256-VGPR，RGA 曾见 `+751` greedy-RA `v_mov` 抖动）：`0.671 → 0.655 ms`（**−0.016 ms** vs Pack B，**−0.018 ms** vs E3final，真卡无回退）
    - `CS_Gather_Classified_3`（RGA core `−38`）：`0.424 → 0.404 ms`（**−0.020 ms** vs Pack B，**−0.019 ms** vs E3final）

---

## 2. 第 1～9 项与 E1 逐项明细表

> 静态基线为 `4358877`（486 固定集 `1,419,416` IR / `14,278,580 B` DXIL，manifest `0f4eadf6…`；12 热点 RGA `gfx1201` core `119,923`、total `138,577`、VGPR `1,069`、SGPR `947`、occ `981.25`、scratch `2,414`）。第 1/2/3/4/5/7 项按原提交序递增，第 31 轮补交 4 项（第 6、8、9 项、E1）接在 `0884b24`（`1,373,996` IR / RGA `119,875`）之后逐项递增。

| 项 | 状态 / 提交 | 修改函数 | 语义不变依据与保留未删部分 | 486 静态（前→后，Δ） | 12 热点 RGA（前→后，Δ） | 真卡对应 pass `[3C]`（Pack B → Cand，同包波动） | 结论 |
|---|---|---|---|---|---|---|---|
| **1** `legacy_mul` 守卫消除 + legacy MAC/MAD 融合 | **保留** `c7c7ef6` | `lower.rs`: `const_f32_finite`, `has_lower_bound_ex`, `prod_nonpos`, `is_not_neg_zero_f32`, `may_produce_inf_or_nan`, `legacy_mul_is_plain`, `legacy_mul_zero_guard`, `legacy_mul`, `legacy_mac`; `opt.rs`: `FACTS` 4-bit `fcmp_masks` 浮点谓词蕴含 | 仅在可静态证明操作数非 Inf/NaN 或严格非零（如 `Saturate`、`FMax/FMin` 有限钳制、正分母 `Rcp`/`Rsqrt`、分支 `FACTS` 蕴含 `!= 0`）时省略 `0*Inf/NaN=0` 守卫；无法证明的 `v_mac/v_mad_legacy_f32` 在 `acc` 证明非 `-0.0` 时融合为 `FMad + select(z, acc, fma)`，严格保持 `0×Inf/NaN=0` 与 `-0.0` 符号。来源未知缓冲/纹理的动态浮点仍保留守卫。 | `1,419,416 → 1,412,844` (**−6,572 / −0.46%**, 340/486; `select −2,455`, `arith −4,233`) | core `119,923 → 119,892` (**−31 / −0.03%**), tot `−308`, vgpr `+2`, scr `+98`（11 非溢出热点 `−357`：`ps_ae97ca4d −215`, `cs_f75c3d45 −48`, `cs_ff325958 −40`; `cs_521283e5 +326` RA 抖动） | `CS_TAA2_Resolve`: `0.375 → 0.367 ms` (**−0.008 ms**, 波动 `0.001`) | **保留（测到收益）** |
| **2** 堆索引 clamp 范围证明 / 同块复用 | **保留** `95cb64f` | `shader.rs`: `heap_handle_ex`; `opt.rs`: `bitmask_u32`, `max_u32`, `simplify` (`icmp uge/ult`, `UMin`, `UMax`) | 仅当 `max_u32(idx) < 997,920`（如常量、有界 `and`/`lshr`/有界 `add`）时静态消除 `icmp uge 997920 + select` 或折叠有界 `UMin`；动态未知索引（全量 701,480 处）全部保留安全 clamp，**不跨块共享 clamp/handle**，保留 `localize_heap_handles`。 | `1,412,844 → 1,408,724` (**−4,120 / −0.29%**, 266/486, 0 增; `arith −3,414`, `select −331`, `wave_op −153`, `blocks −158`, `clamp −1`) | core `119,892 → 119,892` (**+0**, 12/12 逐字节一致，未动安全 clamp) | `CS_TAA2_Resolve`: `0.375 → 0.367 ms`（与第 1/3 项合测，单 `clamp` 26→26 无变化） | **保留（按正确性 + 静态收益 −0.29%）** |
| **3** `med3` NaN 回退 min/max 精简 | **保留** `0d7fd67` | `lower.rs`: `is_non_nan_f32`, `med3`; `opt.rs`: `is_non_nan_f32`, `simplify`（位级 NaN 检查折叠、符号剥离） | 3 输入全证明非 NaN 时发普通 4-op `FMin/FMax` 中值树；恰 2 输入证明非 NaN 时利用 DXIL `FMin/FMax` 单 NaN 透传非 NaN 特性省略显式 NaN 位检查并保留「有 NaN 返回最小非 NaN」语义；`CS_FilterShadingChange`（`56cee862`）的 21 处 `med3` 均源自未钳制纹理读取，无法证明非 NaN，严格保留原 NaN 检查。 | `1,408,724 → 1,402,919` (**−5,805 / −0.41%**, 148/486, 0 增; `math_call −2,049`, `arith −2,115`, `bitcast −887`, `select −750`) | core `119,892 → 119,472` (**−420 / −0.35%**), tot `−502`, 10/10 变化热点全降（`cs_ba0115a0 −103`, `cs_f75c3d45 −72`, `cs_ff325958 −63`, `ps_ae97ca4d −62`, `cs_a3ab37da −45`） | `CS_FilterShadingChange`: `0.063 → 0.063 ms`（`56cee862` IR 537→537 未删动态纹理 NaN 检查）；`CS_TAA2_Resolve`: `0.375 → 0.367 ms`（合测） | **保留（静态 −0.41% + RGA −0.35% 全胜）** |
| **4** `dxil_guard_select` 条件写守卫下沉与布尔折叠 | **保留** `15705c1` | `opt.rs`: `sink_guarded_selects`, `simplify`（布尔 `select(c,x,false)`/`select(c,true,x)` 折叠与 `and`/`or` 吸收） | 仅对同一基本块内被同一守卫条件 `g` 支配、且结果只在相同 `g` 的外层 `select`/条件分支中使用的中间 `select(g, new, old)` 做等价替换（旁路不可达的 `old` 臂）；真正 divergent 且会被其他路径读取的条件写完整保留。 | `1,402,919 → 1,387,061` (**−15,858 / −1.13%**, 214/486, 0 增; `guard_select 12,153→6,581 / −45.85%`, `bitcast −9,446`, `select −5,914`) | core `119,472 → 119,415` (**−57 / −0.05%**), tot `−101`, **vgpr `1,071 → 1,054 (−17)`**, **occ `981.25 → 987.50 (+6.25)`**（`cs_e006fc6e` VGPR `84→70`, occ `56.25%→62.50%`; `cs_a3ab37da` VGPR `72→66`, core `−55`） | `CS_ShadowRenderTiledCascades`: `0.167 → 0.167 ms`（波动 `0.001`，IR `−9.3%`/`guard_select −60.9%` 但属纹理/深度受限）；`CS_GenerateMaterialMasks`: **`0.233 → 0.216 ms` (−0.017 ms, 波动 `0.003`)** | **保留（测到收益 + VGPR/occ 显著改善）** |
| **5** f16 展宽/打包链路（`legacyF16ToF32`） | **保留** `d78e04a` | `opt.rs`: `f16_to_f32_bits_non_nan`, `f32_bits_as_exact_f16`, `is_exact_f16_f32`, `bitmask_u32`（标记 `legacyF32ToF16` 输出 ≤ `0xFFFF`）, `simplify`（剥离高半字无关 `and`/`or`/`xor`/`add`/`lshr`、常量非 NaN 展宽、`legacyF16ToF32(legacyF32ToF16(x))` 精确往返、`select` 常量提升） | 穷举验证 65,536 个半精度位模式；仅当 `x` 经 `is_exact_f16_f32` 证明为精确二进制半精度值（不含任意 f32 运算产物，不省双重舍入）时才消除往返；仅剥离对低 16 位无影响的掩码与高 16 位 `or` 项。不切 native half。 | `1,387,061 → 1,376,233` (**−10,828 / −0.78%**, 301/486, 0 增; `arith −9,036`, `bitcast −1,416`, `phi −236`, `math_call −120`) | core `119,415 → 119,434` (**+19 / +0.02%**, 中性; `vgpr/sgpr/occ/scr` 全不变) | `CS_AlphaTransmissionBlurGaussianX`: **`0.038 → 0.033 ms` (−0.005 ms, 波动 `0.001`, 5× 噪声)**；`GaussianY`: **`0.035 → 0.026 ms` (−0.009 ms)** | **保留（测到收益 + 静态 −0.78%）** |
| **6** `waveReadLaneFirst` 波一致折叠与同块复用 | **保留** `4901e33` | `opt.rs`: `is_wave_uniform`, `merge`（分离 `wave_seen`/`rfl_in_block` 与内存读表、仅块边界或 `discard` 清空、`rfl_protected` 保护屏障） | 仅折叠静态证明全波一致的值（常量、`groupId`、一致 `cbufferLoadLegacy`、非循环入口块 `discard` 前的波广播及其纯运算链），并在同块内跨 store 复用同一 `waveReadLaneFirst`；`rfl_protected` 保护所有喂向 `getDimensions` 或 `nonUniformIndex=true createHandleFromHeap` 的隔离屏障（`OI-005`/`OI-006`/`OI-008`），**`clamp +0`、`handle +0`**，绝不跨分支共享发散 RFL。单测 `wave_read_lane_first_uniform_fold_and_same_block_reuse` 含 `OI-005` 保留断言。 | `1,373,996 → 1,373,694` (**−302 / −0.02%**, 192/486, 0 增; **`wave_op 7,316→7,096 / −220 (−3.01%)`**, `arith −62`, `bitcast −16`, `clamp +0`) | core `119,875 → 119,875` (**+0**, 7 鲜跑 + 5 缓存全 0 变化，vgpr/sgpr/occ/scr 全不变) | 未重跑（按正确性保留；全量 25,899 与第 8/9 项合省 `wave_op −11,593`） | **保留（按正确性 + 全量 `wave_op −3.25%`）** |
| **7** 纯 `dx.op` 数学 CSE + `FMin/FMax(x,x)` 恒等化简 | **保留** `0884b24` | `lower.rs`: `max_min`; `opt.rs`: `simplify`（`FMax/FMin(x,x)→x`、单 NaN 折叠、RDNA2 `-0.0 < +0.0` 全序常量折叠、嵌套 `FMax/FMin` 常量合并、`FMax(Sat,≤0)`/`FMin(Sat,≥1)`、`FAbs`/`Sat`/`Round_*` 幂等与常量折叠、有限范围内 `FpToUi/FpToSi` 常量折叠）, `key`（`binary.i32` 及单操作数非 NaN 的 `FMax/FMin`/`FMad` 交换律 CSE） | `FMax/FMin(x,x)→x` 仅在完全相同 SSA 值时触发；交换律 `FMax/FMin`/`FMad` CSE 要求至少一操作数证明非 NaN（避免双 NaN 选臂差异）；不改 `Key::Cmp`（避免跨块延长生命期）；无 fast-math 重结合。 | `1,376,233 → 1,373,996` (**−2,237 / −0.16%**, 281/486, 0 增; `math_call −2,186 / −0.98%`, `dxil_len −32,208`) | 11 非溢出热点 **`33,919 → 33,881 (−38)`**（`cs_ff325958 −28`, `cs_f75c3d45 −10`, 0 回退）；256-VGPR 溢出 `cs_521283e5` 因删 12 条局部死数学触发 greedy-RA `v_mov` 重排 `+479`（`+0.56%`, `salu/rfl/vgpr/occ +0`, `scr +7`），总 core `119,875` 仍低于 `4358877` (`119,923`) | `CS_FilterShadingChange`: `0.063 → 0.063 ms`（波动内，按正确性）；且 `cs_521283e5` 真卡 **`0.671 → 0.655 ms`** 证无实际回退 | **保留（静态 −0.16%，11 非溢出热点全优，真卡无回退）** |
| **8** `trig_turns` 精确零/半转守卫化简与独立 Cos 清理 | **保留** `79c1691` | `lower.rs`: `trig_turns`; `opt.rs`: `f32_finite_range`, `interval_contains_{half,quarter}_int`, `simplify` (`Op::Select`/`Round_*`/`FAbs`/`Saturate`), `trim_standalone_cos_zero_guard` | 保守 `f64` 外舍入（含 FTZ 次正规保护）区间证明；精确常量快路径保留 `sin(-0.0)=-0.0` 与 `sin(±k)=+0.0`；`[-0.5,0.5]` 免归约、非 `-0.0` 免零守卫、不命中 `±0.5/±0.25` 免精确零 select。**修复前版 `cs_521283e5 +2 core` 根因**：`lower.rs::trig_turns` 保持 `FAbs(part)`（前版改为 `FAbs(raw_part)` 导致配对 `Sin+Cos` 延长 `raw_part` 活跃期，AMD 后端多发 `+2 v_and_b32_e32` 并拆散 2 对 `v_dual_cndmask_b32`），改由 `trim_standalone_cos_zero_guard` 仅对独立 `Cos` 且 `part` 仅被 `angle` 与 `FAbs(part)` 使用时同步改写 `angle` 和 `FAbs(part)→raw_part`。单测 `trig_turns_range_proofs_and_standalone_cos_guard_cleanup`。 | `1,373,694 → 1,373,581` (**−113 / −0.01%**, 21/486, 0 增; `arith −52`, `select −47`, `math_call −14`, `dxil_len −708`) | core `119,875 → 119,875` (**+0**, `cs_521283e5` 恢复 byte-identical `+0 core`, 1 鲜跑 `cs_e006fc6e +0` + 11 缓存) | 未重跑（按正确性保留） | **保留（修复 +2 core 根因，RGA +0，21/486 下降）** |
| **9** `legacyF32ToF16` 精确常量/安全往返/select 窄化与 `f16_toward_zero` 快路径 | **保留** `6d9bf3a` | `lower.rs`: `f16_toward_zero`; `opt.rs`: `is_exact_f16_f32` (`pub(crate)`), `simplify` (`dx.op.legacyF32ToF16`) | 仅对精确 f16 常量（RNE/RTZ 位一致、排除 NaN）、非 sNaN/canonical `legacyF16ToF32` 往返、以及双臂精确/安全 `select` 做窄化折叠；`f16_toward_zero` 对精确 f16 输入直出 `legacyF32ToF16` 跳过 6 指令 RTZ 链，对非负输入省 `FAbs`；保持 `f16_nearest` 原样不动。单测 `legacy_f32_to_f16_exact_const_roundtrip_and_select_fold`。 | `1,373,581 → 1,373,578` (**−3 / −0.0002%**, 1/486, 0 增; `arith −2`, `math_call −1`, `dxil_len −28`) | core `119,875 → 119,875` (**+0**, 12/12 byte-identical) | 未重跑（按正确性保留） | **保留（按正确性保留，0 增 0 回退）** |
| **E1** 空边块折叠后外层循环重跑合并/剪枝/死代码消除 | **保留** `fc961d4` | `opt.rs`: `optimise` 外层 8 轮循环 | `fold_empty_edges()` 改动 CFG 后仅重复现有无副作用的 `merge`/`prune`/`trim_standalone_cos_zero_guard`/`drop_dead`（封顶 8 轮，不新增改写规则）。**两项关键工程边界审计**：(1) 必须将 `localize_heap_handles()` 保持在循环之外——审计原版 `patch_e1.py`（把 `localize_heap_handles()` 放进循环）证实其 11/486（`-92` IR、`clamp -3`）全部是第 2 轮 `merge` 跨块 CSE 破坏了像素着色器 `OI-006`/`OI-008` `getDimensions` 重钳制，已禁止；(2) 必须将 `sink_guarded_selects()` 保持在首轮 `round == 0`——允许其 post-DCE 重跑虽降 486 静态 `-2,293` IR，但会额外下沉 `cs_521283e5` 块 583 中 2 处 `guard_select`，令其越过 RDNA4 102 SGPR 悬崖（`SGPR 102→104`），触发 `+12,429 s_xor_b32` + `+5,886 s_wait_alu` 交换风暴（`cs_521283e5 +9,919 core`，12 热点合计 `+8.31%`，劣于 E2 的 `+6.76%`），已规避。单测 `empty_edge_fold_enables_second_merge_round`。 | `1,373,578 → 1,373,578`（486 集 `+0`、`clamp +0`；全量 25,899：`68,185,697 → 68,185,691`，**−6 IR / `wave_op −6` / −76 B**，3 降 0 增，经审计均为 `nonUniformIndex=false` 纹理采样） | core `119,875 → 119,875` (**+0**, 12/12 byte-identical，无 SGPR 交换风暴) | 未重跑（按正确性保留） | **保留（OI-006/008 安全，RGA +0，全量 3 降 0 增）** |

---

## 3. 全量 w64 25,899 编译、校验与确定性

- **提交链路**：`4358877`（E3final） → `0884b24`（第 31 轮 6 项） → **`fc961d4`**（第 31 轮补交 4 项：第 6 项 `4901e33`、第 8 项 `79c1691`、第 9 项 `6d9bf3a`、E1 `fc961d4`）
- **命令**：`shader_compiler.exe --shaders-rpf <xbox-1.0.2.1-original-dir>\shaders.rpf --exe <xbox-1.0.2.1-original-dir>\game_scarlett_master.exe --host-max-wave 64 --threads 8 --dxil-dll "C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\dxil.dll"`
- **校验与确定性（最终补交 HEAD `fc961d4`，clean release build）**：
  - Run 1：`117.57s`（220 shaders/s），**25,899 / 25,899 Compiled+Validated（100.00%）**，`TranslateErr = 0`，`ValidateErr = 0`，`uses_strides = 0`，`uses_memory_rt = 0`，217 个 `rect_list_gs`。
  - Run 2：`115.09s`（225 shaders/s），**25,899 / 25,899 Compiled+Validated（100.00%）**，`TranslateErr = 0`，`ValidateErr = 0`。
  - **逐字节一致性**：
    - `cand_final2_w64_r1.pak` = `cand_final2_w64_r2.pak` = **`707,037,153 B`**，SHA-256 = **`BCE163CF470382E00792AEA3E96311F2CF39348051BF70BE56BF99D6B2C62BE0`**
    - `cand_final2_w64_r1.tsv` = `cand_final2_w64_r2.tsv`，SHA-256 = **`5DD22D8AE49A9A40D0794A3D1DC2C18204AAA1B0F8922E94E0AF335345402D82`**
- **全量 25,899 分类统计**：
  - 补交 4 项（`0884b24 → fc961d4`）：**11,401 / 25,899 着色器变化（11,400 减少、1 IR 持平、0 增加）**；其中前 3 项（第 6/8/9 项）贡献 `−20,852 IR` / `wave_op −11,593`（11,400 减少、0 增加），E1 额外贡献 `−6 IR` / `wave_op −6`（3 减少、1 持平、0 增加）。

| 指标 | 严格包 B (`2c5aa75`) | E3final (`4358877`) | 上一轮最终 (`0884b24`) | 补交最终 (`fc961d4`) | 补交增量 (`fc961d4−0884b24`) | 相对 E3final Δ | 相对 Pack B 累计 Δ |
|---|---:|---:|---:|---:|---:|---:|---:|
| **IR 总条数** | `73,083,712` | `70,463,934` | `68,206,549` | **`68,185,691`** | **`-20,858 (-0.031%)`** | **`-2,278,243 (-3.23%)`** | **`-4,898,021 (-6.70%)`** |
| **DXIL 字节** | `728,117,143` | `716,593,951` | `702,421,803` | **`702,086,079`** | **`-335,724 (-0.048%)`** | **`-14,507,872 (-2.02%)`** | **`-26,031,064 (-3.58%)`** |
| **pak 字节** | `733,071,529` | `721,550,021` | `707,374,481` | **`707,037,153`** | **`-337,328 (-0.048%)`** | **`-14,512,868 (-2.01%)`** | **`-26,034,376 (-3.55%)`** |
| `arith` | `27,622,356` | `27,622,356` | `26,723,957` | `26,719,112` | `-4,845 (-0.018%)` | `-903,244 (-3.27%)` | `-903,244 (-3.27%)` |
| `math_call` | `11,312,373` | `11,312,373` | `11,102,382` | `11,101,622` | `-760 (-0.007%)` | `-210,751 (-1.86%)` | `-210,751 (-1.86%)` |
| `bitcast` | `9,422,475` | `6,802,697` | `6,177,428` | `6,176,652` | `-776 (-0.013%)` | `-626,045 (-9.20%)` | `-3,245,823 (-34.45%)` |
| `select` | `6,475,255` | `6,475,255` | `5,999,052` | `5,996,468` | `-2,584 (-0.043%)` | `-478,787 (-7.39%)` | `-478,787 (-7.39%)` |
| `guard_select` | `634,193` | `634,193` | `332,744` | **`332,744`** | `+0 (+0.000%)` | **`-301,449 (-47.53%)`** | **`-301,449 (-47.53%)`** |
| `phi` | `3,623,219` | `3,623,219` | `3,592,471` | `3,592,458` | `-13 (-0.000%)` | `-30,761 (-0.85%)` | `-30,761 (-0.85%)` |
| `wave_op` | `364,159` | `364,159` | `356,738` | **`345,139`** | **`-11,599 (-3.251%)`** | **`-19,020 (-5.22%)`** | **`-19,020 (-5.22%)`** |
| `clamp` | `701,555` | `701,555` | `701,480` | `701,480` | `+0 (+0.000%)` | `-75 (-0.01%)` | `-75 (-0.01%)` |
| `blocks` | `2,110,672` | `2,110,672` | `2,102,734` | `2,102,721` | `-13 (-0.001%)` | `-7,951 (-0.38%)` | `-7,951 (-0.38%)` |

---

## 4. 12 热点 RGA 完整对比（`--force-all`，`gfx1201`，`WinSta0\gta6-bench`）

来源：`build/rga12/base_4358877/summary.json` vs `build/rga12/final_12/summary.json`（`0884b24`）vs `build/rga12/final2_12/summary.json`（`fc961d4` 补交最终包 12/12 全量鲜跑 `--force-all`，均经 `gpu_healthcheck 100` 与隔离桌面 `WinSta0\gta6-bench`，日志记录 `[HIDDEN_DESKTOP] ... desktop='WinSta0\gta6-bench' input_desktop='Default' verified=HDESK+PEB`）。**补交 4 项（`final2_12`）与 `final_12` 在全部 12 热点上 core/total/VGPR/SGPR/occ/scratch 逐项完全一致（Δ = 0），相对 `4358877` 保持 11 非溢出热点 `-799 (-2.30%)`、VGPR `-15`、occ `+6.25`**：

| 热点 | 基线 core (`4358877`) | 最终 core (`0884b24`) | Δ core | VGPR (前→后) | SGPR (前→后) | Occ% (前→后) | Scratch (前→后) |
|---|---:|---:|---:|---:|---:|---:|---:|
| `cs_521283e5` | `85,243` | `85,994` | `+751` | `256 → 256` | `102 → 102` | `31.25 → 31.25` | `2,414 → 2,519` |
| `cs_ff325958` | `2,921` | `2,790` | **`-131`** | **`69 → 68 (-1)`** | `80 → 80` | `100.00 → 100.00` | `0 → 0` |
| `cs_a2f46f58` | `4,328` | `4,290` | **`-38`** | `161 → 161` | `103 → 103` | `56.25 → 56.25` | `0 → 0` |
| `cs_189706aa` | `1,514` | `1,481` | **`-33`** | `89 → 92 (+3)` | `96 → 96` | `100.00 → 100.00` | `0 → 0` |
| `cs_e006fc6e` | `4,233` | `4,287` | `+54` | **`84 → 70 (-14)`** | `92 → 92` | **`56.25 → 62.50 (+6.25)`** | `0 → 0` |
| `cs_a3ab37da` | `1,839` | `1,740` | **`-99`** | **`72 → 66 (-6)`** | `80 → 80` | `100.00 → 100.00` | `0 → 0` |
| `cs_ba0115a0` | `2,586` | `2,464` | **`-122`** | `81 → 84 (+3)` | `76 → 76` | `100.00 → 100.00` | `0 → 0` |
| `cs_f75c3d45` | `3,754` | `3,613` | **`-141`** | `76 → 76` | `84 → 84` | `100.00 → 100.00` | `0 → 0` |
| `ps_348a8c9e` | `1,394` | `1,362` | **`-32`** | `41 → 41` | `86 → 86` | `100.00 → 100.00` | `0 → 0` |
| `ps_4379a229` | `109` | `109` | `0` | `12 → 12` | `18 → 18` | `100.00 → 100.00` | `0 → 0` |
| `ps_0a9331c2` | `73` | `73` | `0` | `8 → 8` | `32 → 32` | `100.00 → 100.00` | `0 → 0` |
| `ps_ae97ca4d` | `11,929` | `11,672` | **`-257`** | `120 → 120` | `102 → 102` | `37.50 → 37.50` | `0 → 0` |
| **12 热点合计** | **`119,923`** | **`119,875`** | **`-48 (-0.04%)`** | **`1,069 → 1,054 (-15)`** | `947 → 951` | **`981.25 → 987.50 (+6.25)`** | `2,414 → 2,519` |
| **11 非溢出热点合计** | **`34,680`** | **`33,881`** | **`-799 (-2.30%)`** | **`813 → 798 (-15)`** | `845 → 849` | **`950.00 → 956.25 (+6.25)`** | `0 → 0` |

---

## 5. 真卡 `r27_fc` 对应 Pass 收口（同 EXE 只换包）

- **测试条件**：
  - 显卡：`AMD Radeon RX 9070`，每趟前后 `gpu_healthcheck 100` 全通过（`submit_wait = 0.01 ms`）。
  - 隔离桌面：全流程经 `tools/bench/hidden_desktop.ps1` 在 `WinSta0\gta6-bench` 启动，所有日志均记录 `[HIDDEN_DESKTOP] ... desktop='WinSta0\gta6-bench' input_desktop='Default' verified=HDESK+PEB`。
  - 场景：`2560×1440 Native`，`-Teleport city_center -FreezeWorld 1 -FreezeMode a -FreezeAfterMs 18000 -PedDensity 0 -VehDensity 0`，`GTA6_PROF_AFTER_SETTLE_SEC=2:30`（冻结锚定后 2s 起连续 30.0s 全量 profile 窗口，自动退出）。
  - 同一测试 EXE：`<repo>\build\testharness\gta6pc.exe`（经独立 overlay 目录 `build\gpu_assets_overlay` 仅替换 `shaders.w64.dxil.pak`，每包独立 `pso_prewarm.exe` 预热 2,682 CS + 2,335 Hot GFX/Mesh PSO，`failed=0`，绝不改动 `<repo>`）。
  - 对照包：
    1. **严格包 B**（`fc_packB`）：`<repo>-shaderxlat\build\final_task3_w64.pak`（SHA-256 `8BC55ED12A46136DBBC3AAE97D2EF6B0517DA5ECD7D9DF5B86DBD6E80803B1D2`）
    2. **E3final 包**（`fc_e3final`）：`<repo>-shaderxlat\build\xlat_e3g_w64_r2.pak`（SHA-256 `DC17FA768B50002FD24EC5AD24008DC7F00240C2870C715D2C2E504DB981B959`）
    3. **最终候选包**（`fc_cand_final`）：`<repo>-shadercand\build\cand_final_w64_r1.pak`（SHA-256 `4E14B7226A033D7F0A7BE90A88395367C3E2F1B40D79A5F958195C76C65304BD`）
  - 判据：仅按 `[3C]` 对应 pass GPU 时间对比同包波动，**不拿整帧差当判据**。

### 5.1 E3final（`xlat_e3g_w64_r2.pak`）4 项指定 Pass 结果

| `[3C]` Pass | 严格包 B（本轮） | 历史 3× Pack B（波动） | E3final（本轮） | Δ（E3final − B） | 结论 |
|---|---:|---:|---:|---:|---|
| `CS [indirect_diffuse_lighting]: CS_ScreenProbes_ActivateRays` | `0.671 ms` | `0.684–0.688` (`0.004`/`0.007`) | `0.673 ms` | `+0.002 ms` | 波动内 → **按 0 记，不撤回** |
| `CS [cascadeshadows_rendering]: CS_ShadowRenderTiledCascades` | `0.167 ms` | `0.165–0.166` (`0.001`) | `0.166 ms` | `-0.001 ms` | 波动内 → **按 0 记，不撤回** |
| `CS [scattering_transmittance_system]: CS_Gather_Classified_3` | `0.424 ms` | `0.406–0.412` (`0.006`) | `0.423 ms` | `-0.001 ms` | 波动内 → **按 0 记，不撤回** |
| `CS [TAA2]: CS_TAA2_Resolve` | `0.375 ms` | `0.373–0.374` (`0.001`) | `0.374 ms` | `-0.001 ms` | 波动内 → **按 0 记，不撤回** |

### 5.2 最终候选包（`cand_final_w64_r1.pak`）目标 Pass 与核心热点对比

| `[3C]` Pass（归属） | 严格包 B | E3final | 最终候选 | Δ（Cand − B） | Δ（Cand − E3） | 历史 B 波动 | 判定 |
|---|---:|---:|---:|---:|---:|---:|---|
| `CS [TAA2]: CS_TAA2_Resolve`（第 1/2/3 项） | `0.375` | `0.374` | **`0.367`** | **`-0.008 ms`** | **`-0.007 ms`** | `0.001 ms` | **测到收益**（7～8× 噪声） |
| `CS [TAA_Utilities]: CS_FilterShadingChange`（第 3/7 项） | `0.063` | `0.065` | `0.063` | `+0.000 ms` | `-0.002 ms` | `0.001 ms` | 波动内（`56cee862` 未删动态 NaN 检查，按正确性） |
| `CS [cascadeshadows_rendering]: CS_ShadowRenderTiledCascades`（第 4 项） | `0.167` | `0.166` | `0.167` | `+0.000 ms` | `+0.001 ms` | `0.001 ms` | 波动内（IR −9.3%、`guard_select` −60.9%，按正确性） |
| `CS [tiled_lighting]: CS_GenerateMaterialMasks`（第 4 项热点） | `0.233` | `0.233` | **`0.216`** | **`-0.017 ms`** | **`-0.017 ms`** | `0.003 ms` | **测到收益**（>5× 噪声，对应 VGPR `84→70`/occ `+6.25%`） |
| `CS [alphaResolve]: CS_AlphaTransmissionBlurGaussianX`（第 5 项） | `0.038` | `0.038` | **`0.033`** | **`-0.005 ms`** | **`-0.005 ms`** | `0.001 ms` | **测到收益**（5× 噪声，IR `686→589 / −14.1%`） |
| `CS [alphaResolve]: CS_AlphaTransmissionBlurGaussianY`（第 5 项孪生） | `0.035` | `0.037` | **`0.026`** | **`-0.009 ms`** | **`-0.011 ms`** | `0.001 ms` | **测到收益**（9× 噪声，IR `688→589 / −14.4%`） |
| `CS [indirect_diffuse_lighting]: CS_ScreenProbes_ActivateRays`（第 6 项 / 256-VGPR） | `0.671` | `0.673` | **`0.655`** | **`-0.016 ms`** | **`-0.018 ms`** | `0.004/0.007` | **测到收益且证无 RA 回退** |
| `CS [indirect_diffuse_lighting]: CS_FinalGather_0_1_1_0`（RGA core −131） | `0.646` | `0.649` | **`0.617`** | **`-0.029 ms`** | **`-0.032 ms`** | `0.011 ms` | **测到收益**（低于全部历史 Pack B `0.621–0.632`） |
| `CS [scattering_transmittance_system]: CS_Gather_Classified_3`（RGA core −38） | `0.424` | `0.423` | **`0.404`** | **`-0.020 ms`** | **`-0.019 ms`** | `0.006 ms` | **测到收益** |
| `CS [indirect_diffuse_lighting]: CS_ScreenSpaceBentConesCheckerboard`（第 8 项已撤回） | `0.145` | `0.147` | `0.084`\* | (`-0.061`\*） | (`-0.063`\*） | `0.007 ms` | \*见下并发说明：与 `GI #3 TraceRays` 并发对合计 `0.246→0.242 ms`（`−0.004 ms` 波动内） |

> **\*并发时间戳核查说明**：`CS_ScreenSpaceBentConesCheckerboard`（`02ded43d`，第 8 项已撤回；因第 1/3/4/7 项 IR `2,132→2,095 / −1.7%`、RGA VGPR `67→65`）与 `GI #3: CS_ScreenProbes_TraceRays` 在 `Q_DIR` 上无屏障并发执行。候选包中 `BentCones` 单行时间戳从 `0.145` 移到 `0.084 ms`（`−0.061`），同时 `GI #3 TraceRays` 从 `0.101` 移到 `0.158 ms`（`+0.057`），两者之和在全部 4 组中高度一致：`HistB1 = 0.245 ms`、`PackB = 0.246 ms`、`E3final = 0.241 ms`、`CandFinal = 0.242 ms`（净差 `−0.004 ms` 在 `0.007 ms` 波动内），故**不**将 `-0.061 ms` 误记为真实单 pass 提速。

### 5.3 原始 `[3C]` 证据行（日志目录：`build/gpu_runs/{fc_packB,fc_e3final,fc_cand_final}/profile_report.txt`）

```text
-- CS_TAA2_Resolve --
  PackB:  10 | Q_DIR | CS [TAA2]: CS_TAA2_Resolve                                  | 0.375 | 2.05% | 2.04% | 1.00
  E3fin:   9 | Q_DIR | CS [TAA2]: CS_TAA2_Resolve                                  | 0.374 | 2.07% | 2.10% | 1.00
  Cand :  10 | Q_DIR | CS [TAA2]: CS_TAA2_Resolve                                  | 0.367 | 2.15% | 2.16% | 1.00
-- CS_FilterShadingChange --
  PackB:  51 | Q_DIR | CS [TAA_Utilities]: CS_FilterShadingChange                  | 0.063 | 0.35% | 0.35% | 1.00
  E3fin:  48 | Q_DIR | CS [TAA_Utilities]: CS_FilterShadingChange                  | 0.065 | 0.36% | 0.36% | 1.00
  Cand :  45 | Q_DIR | CS [TAA_Utilities]: CS_FilterShadingChange                  | 0.063 | 0.37% | 0.37% | 1.00
-- CS_ShadowRenderTiledCascades --
  PackB:  19 | Q_DIR | CS [cascadeshadows_rendering]: CS_ShadowRenderTiledCascades | 0.167 | 0.91% | 0.91% | 1.00
  E3fin:  19 | Q_DIR | CS [cascadeshadows_rendering]: CS_ShadowRenderTiledCascades | 0.166 | 0.92% | 0.94% | 1.00
  Cand :  18 | Q_DIR | CS [cascadeshadows_rendering]: CS_ShadowRenderTiledCascades | 0.167 | 0.97% | 0.98% | 1.00
-- CS_GenerateMaterialMasks --
  PackB:  15 | Q_DIR | CS [tiled_lighting]: CS_GenerateMaterialMasks               | 0.233 | 1.27% | 1.27% | 1.00
  E3fin:  14 | Q_DIR | CS [tiled_lighting]: CS_GenerateMaterialMasks               | 0.233 | 1.29% | 1.31% | 1.00
  Cand :  16 | Q_DIR | CS [tiled_lighting]: CS_GenerateMaterialMasks               | 0.216 | 1.26% | 1.27% | 1.00
-- CS_AlphaTransmissionBlurGaussianX --
  PackB:  80 | Q_DIR | CS [alphaResolve]: CS_AlphaTransmissionBlurGaussianX        | 0.038 | 0.21% | 0.21% | 5.00
  E3fin:  82 | Q_DIR | CS [alphaResolve]: CS_AlphaTransmissionBlurGaussianX        | 0.038 | 0.21% | 0.21% | 5.00
  Cand :  81 | Q_DIR | CS [alphaResolve]: CS_AlphaTransmissionBlurGaussianX        | 0.033 | 0.19% | 0.19% | 5.00
-- CS_AlphaTransmissionBlurGaussianY --
  PackB:  87 | Q_DIR | CS [alphaResolve]: CS_AlphaTransmissionBlurGaussianY        | 0.035 | 0.19% | 0.19% | 5.00
  E3fin:  85 | Q_DIR | CS [alphaResolve]: CS_AlphaTransmissionBlurGaussianY        | 0.037 | 0.20% | 0.21% | 5.00
  Cand : 103 | Q_DIR | CS [alphaResolve]: CS_AlphaTransmissionBlurGaussianY        | 0.026 | 0.15% | 0.15% | 5.00
-- CS_ScreenProbes_ActivateRays --
  PackB:   4 | Q_DIR | CS [indirect_diffuse_lighting]: CS_ScreenProbes_ActivateRays| 0.671 | 3.67% | 3.66% | 1.00
  E3fin:   4 | Q_DIR | CS [indirect_diffuse_lighting]: CS_ScreenProbes_ActivateRays| 0.673 | 3.73% | 3.79% | 1.00
  Cand :   4 | Q_DIR | CS [indirect_diffuse_lighting]: CS_ScreenProbes_ActivateRays| 0.655 | 3.83% | 3.84% | 1.00
-- CS_Gather_Classified_3 --
  PackB:   8 | Q_DIR | CS [scattering_transmittance_system]: CS_Gather_Classified_3| 0.424 | 2.32% | 2.31% | 1.00
  E3fin:   8 | Q_DIR | CS [scattering_transmittance_system]: CS_Gather_Classified_3| 0.423 | 2.34% | 2.38% | 1.00
  Cand :   9 | Q_DIR | CS [scattering_transmittance_system]: CS_Gather_Classified_3| 0.404 | 2.36% | 2.37% | 1.00
-- CS_FinalGather_0_1_1_0 --
  PackB:   5 | Q_DIR | CS [indirect_diffuse_lighting]: CS_FinalGather_0_1_1_0      | 0.646 | 3.53% | 3.52% | 1.00
  E3fin:   5 | Q_DIR | CS [indirect_diffuse_lighting]: CS_FinalGather_0_1_1_0      | 0.649 | 3.59% | 3.65% | 1.00
  Cand :   5 | Q_DIR | CS [indirect_diffuse_lighting]: CS_FinalGather_0_1_1_0      | 0.617 | 3.60% | 3.62% | 1.00
```

---

## 6. 架构守卫复核（`bridge_guard.py --report`）

在主工作树 `<repo>` 运行 `python tools/arch_guard/bridge_guard.py --report`，结果与本轮前完全一致（本轮零运行时/EXE 改动）：

- `runtime/ 总行数`: **74,400**（`minidump.rs=183, native=65,758, platform=8,459`）
- `桥特征标记总数`: **9**（`run_cs211_guard: 4`, `DepthUavBlitter: 5`）
- `虚拟盘符桥`: **0**，`Xbox 风格导出项`: **0**
- `EXE 补丁`: **1,193**（`main.rs=861, r2_08_patches.rs=332`）
- `R2 剩余数`: **5**（`R2-03, R2-04, R2-07, R2-09, R2-10`）
